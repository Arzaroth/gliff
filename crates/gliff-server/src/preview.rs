use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use gliff_proto::{color::downscale_bgra, ServerMsg, PREVIEW_SIDE};
use hypr_capture::{BgraImage, CaptureConfig, CaptureEvent, CaptureMode, Capturer, SizeLimit};
use hypr_wl::Target;
use tokio::task::JoinHandle;

type Packet = (ServerMsg, Vec<u8>);

#[derive(Default)]
pub struct Previews {
    request: u64,
    pending: std::vec::IntoIter<String>,
    running: Option<JoinHandle<Option<Packet>>>,
}

impl Previews {
    pub fn replace(&mut self, request: u64, names: Vec<String>) {
        self.request = request;
        self.pending = names.into_iter();
    }

    pub async fn next(&mut self, target: &Target) -> Packet {
        loop {
            if let Some(task) = &mut self.running {
                let result = task.await;
                self.running = None;
                if let Ok(Some(packet)) = result {
                    if matches!(packet.0, ServerMsg::OutputPreview { request, .. } if request == self.request)
                    {
                        return packet;
                    }
                }
            }
            let Some(name) = self.pending.next() else {
                return std::future::pending().await;
            };
            let target = target.clone();
            let request = self.request;
            self.running = Some(tokio::task::spawn_blocking(move || {
                match capture(target, &name) {
                    Ok(image) => Some(thumbnail(request, name, image)),
                    Err(e) => {
                        tracing::debug!(output = name, error = %e, "no screen preview");
                        None
                    }
                }
            }));
        }
    }
}

fn open_capture(target: Target, name: &str) -> Result<(Capturer, mpsc::Receiver<CaptureEvent>)> {
    let mut config = CaptureConfig::new(name);
    config.target = target;
    config.mode = CaptureMode::Shm;
    config.cursor = false;
    config.buffers = 1;
    config.max_size = Some(SizeLimit {
        side: 8192,
        pixels: 7680 * 4320,
    });
    let (tx, rx) = mpsc::channel();
    let capturer = Capturer::start(
        config,
        Box::new(move |event| {
            if matches!(
                event,
                CaptureEvent::Frame(_) | CaptureEvent::Error(_) | CaptureEvent::Stopped
            ) {
                let _ = tx.send(event);
            }
        }),
    )?;
    Ok((capturer, rx))
}

fn capture(target: Target, name: &str) -> Result<BgraImage> {
    let (capturer, rx) = open_capture(target, name)?;
    capturer.request_frame()?;
    let event = match rx.recv_timeout(Duration::from_millis(250)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {
            capturer.recapture()?;
            rx.recv_timeout(Duration::from_millis(500))?
        }
        other => other?,
    };
    let CaptureEvent::Frame(frame) = event else {
        anyhow::bail!("preview capture stopped");
    };
    anyhow::ensure!(frame.extent().0 > 0 && frame.extent().1 > 0);
    Ok(frame.read_bgra()?)
}

fn thumbnail(request: u64, name: String, image: BgraImage) -> Packet {
    let (w, h) = (image.width, image.height);
    let longest = w.max(h);
    let side = longest.min(PREVIEW_SIDE as usize);
    let width = (w * side / longest).max(1);
    let height = (h * side / longest).max(1);
    let bgra = downscale_bgra(&image.pixels, w, h, width, height);
    let rgb = bgra
        .chunks_exact(4)
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    (
        ServerMsg::OutputPreview {
            request,
            name,
            width: width as u32,
            height: height as u32,
        },
        rgb,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgra_to_rgb_and_fits_both_orientations() {
        for (width, height, w, h) in [(640, 360, 256, 144), (480, 640, 192, 256), (4, 2, 4, 2)] {
            let image = BgraImage {
                width,
                height,
                pixels: [1, 2, 3, 0].repeat(width * height),
            };
            let (msg, pixels) = thumbnail(4, "DP-1".into(), image);
            assert_eq!(
                msg,
                ServerMsg::OutputPreview {
                    request: 4,
                    name: "DP-1".into(),
                    width: w,
                    height: h
                }
            );
            assert_eq!(pixels, [3, 2, 1].repeat((w * h) as usize));
        }
    }
}
