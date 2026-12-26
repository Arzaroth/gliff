//! A session that runs one app on its private screen: the app starts on a
//! workspace of its own pinned to the session's headless output, and its
//! first window opens fullscreen, above the bar the remote's shell puts on
//! every screen. The session follows the
//! app's title and ends when its last window closes; ending the session
//! first closes the app as its close button would, waiting for a window
//! still to come for as long as the app may take to open one.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// How long an app may take to open its first window.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the app's windows are listed.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub enum Poll {
    Title(String),
    Closed,
}

/// The processes of an app's windows and their descendants, which the
/// session sends the sound of. The app's watcher keeps it current.
#[derive(Clone, Default)]
pub struct Processes(std::sync::Arc<std::sync::Mutex<Vec<u64>>>);

impl Processes {
    pub(crate) fn set(&self, roots: Vec<u64>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = roots;
    }

    /// Whether `pid` is one of the roots or descends from one.
    pub fn contains(&self, pid: u64) -> bool {
        let roots = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut pid = pid;
        for _ in 0..64 {
            if roots.contains(&pid) {
                return true;
            }
            match parent(pid) {
                Some(parent) if parent > 1 => pid = parent,
                _ => return false,
            }
        }
        false
    }
}

fn parent(pid: u64) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The running app. A thread lists its windows, since a slow compositor
/// would hold up the session's loop, and reports a new title or the close.
pub struct App {
    instance: hypr_ipc::Instance,
    workspace: String,
    stop: Option<std::sync::mpsc::Sender<()>>,
    watcher: Option<std::thread::JoinHandle<Watch>>,
    launched: bool,
    processes: Processes,
}

struct Watch {
    instance: hypr_ipc::Instance,
    workspace: String,
    started: Instant,
    opened: bool,
    title: String,
    processes: Processes,
}

impl App {
    /// Start `command`; its title changes and its close arrive on the
    /// returned channel.
    pub fn launch(
        instance: &hypr_ipc::Instance,
        output: &str,
        command: &str,
    ) -> Result<(Self, tokio::sync::mpsc::UnboundedReceiver<Poll>)> {
        let workspace = format!("gliff-app-{}", std::process::id());
        let (polls, polled) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = std::sync::mpsc::channel();
        let processes = Processes::default();
        let mut watch = Watch {
            instance: instance.clone(),
            workspace: workspace.clone(),
            started: Instant::now(),
            opened: false,
            title: String::new(),
            processes: processes.clone(),
        };
        let watcher = std::thread::Builder::new()
            .name("gliff-app".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(POLL_INTERVAL)
                {
                    let poll = watch.poll();
                    let closed = matches!(poll, Some(Poll::Closed));
                    if let Some(poll) = poll {
                        if polls.send(poll).is_err() || closed {
                            break;
                        }
                    }
                }
                watch
            })?;
        // The app exists before the command runs, so a failed start below
        // still closes whatever opened.
        let mut app = Self {
            instance: instance.clone(),
            workspace,
            stop: Some(stop),
            watcher: Some(watcher),
            launched: false,
            processes,
        };
        instance
            .bare_workspace_on(&app.workspace, output)
            .context("pin the app's workspace to the private screen")?;
        // Hyprland does not switch to the workspace of a window that opens
        // without the focus, as one that asked for activation early does.
        instance
            .show_workspace(&app.workspace)
            .context("show the app's workspace")?;
        instance
            .exec_on_workspace(&app.workspace, command)
            .context("start the app")?;
        app.launched = true;
        tracing::info!(command, workspace = app.workspace, "app started");
        Ok((app, polled))
    }

    pub fn processes(&self) -> Processes {
        self.processes.clone()
    }
}

impl Watch {
    fn poll(&mut self) -> Option<Poll> {
        let windows = match self.instance.clients() {
            Ok(clients) => on_workspace(clients, &self.workspace),
            Err(e) => {
                tracing::debug!(error = %e, "cannot list the app's windows");
                return None;
            }
        };
        let Some(first) = windows.first() else {
            if self.opened || self.started.elapsed() >= OPEN_TIMEOUT {
                tracing::info!(opened = self.opened, "app closed");
                return Some(Poll::Closed);
            }
            return None;
        };
        self.opened = true;
        self.processes.set(
            windows
                .iter()
                .filter_map(|w| u64::try_from(w.pid).ok())
                .collect(),
        );
        if first.title != self.title {
            self.title = first.title.clone();
            return Some(Poll::Title(self.title.clone()));
        }
        None
    }
}

impl Drop for App {
    fn drop(&mut self) {
        drop(self.stop.take());
        let watch = self.watcher.take().and_then(|w| w.join().ok());
        let (started, mut opened) = watch.map_or((Instant::now(), true), |w| (w.started, w.opened));
        opened |= !self.launched;
        if !opened {
            tracing::info!("waiting for the app's first window to close it");
        }
        loop {
            let windows = self
                .instance
                .clients()
                .map(|clients| on_workspace(clients, &self.workspace))
                .unwrap_or_default();
            opened |= !windows.is_empty();
            for window in windows {
                if let Err(e) = self.instance.close_window(&window.address) {
                    tracing::warn!(error = %e, "cannot close the app's window");
                }
            }
            if opened || started.elapsed() >= OPEN_TIMEOUT {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

fn on_workspace(clients: Vec<hypr_ipc::Client>, workspace: &str) -> Vec<hypr_ipc::Client> {
    clients
        .into_iter()
        .filter(|c| c.workspace.name == workspace)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_workspace_counts() {
        let clients: Vec<hypr_ipc::Client> = serde_json::from_str(
            r#"[
                {"address": "0x1", "title": "app", "workspace": {"id": -1337, "name": "gliff-app-7"}},
                {"address": "0x2", "title": "other", "workspace": {"id": 1, "name": "1"}},
                {"address": "0x3", "title": "else", "workspace": {"id": -1338, "name": "gliff-app-77"}}
            ]"#,
        )
        .unwrap();
        let ours = on_workspace(clients, "gliff-app-7");
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0].address, "0x1");
    }

    #[test]
    fn processes_are_the_roots_and_their_descendants() {
        let me = u64::from(std::process::id());
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let processes = Processes::default();
        assert!(!processes.contains(me));
        processes.set(vec![me]);
        assert!(processes.contains(me));
        assert!(processes.contains(u64::from(child.id())));
        assert!(!processes.contains(parent(me).unwrap()));
        assert!(!processes.contains(1));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
