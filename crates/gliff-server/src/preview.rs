use std::time::Duration;

use anyhow::Result;
use gliff_proto::{color::downscale_bgra, ServerMsg, PREVIEW_SIDE};
use gliff_sw::{Encoder, EncoderSettings};
use hypr_capture::{BgraImage, CaptureConfig, CaptureEvent, CaptureMode, Capturer, SizeLimit};
use hypr_wl::Target;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

type Packet = (ServerMsg, Vec<u8>);

const FPS: u32 = 4;
const SIDE: usize = 192;

struct Request {
    id: u64,
    names: Vec<String>,
    live: bool,
}

#[derive(Default)]
pub struct Previews {
    pending: Option<Request>,
    workers: JoinSet<()>,
    frames: Option<mpsc::Receiver<Packet>>,
}

impl Previews {
    pub fn stop(&mut self) {
        self.pending = None;
        self.frames = None;
    }

    pub fn replace(&mut self, id: u64, names: Vec<String>, live: bool) {
        self.stop();
        self.pending = Some(Request { id, names, live });
    }

    pub async fn next(&mut self, target: &Target) -> Packet {
        if self.pending.is_some() {
            while self.workers.join_next().await.is_some() {}
            let Request { id, names, live } = self.pending.take().unwrap();
            let (tx, rx) = mpsc::channel(1);
            self.frames = Some(rx);
            if live {
                for name in names {
                    self.start(target.clone(), tx.clone(), id, vec![name], true);
                }
            } else {
                self.start(target.clone(), tx, id, names, false);
            }
        }
        if let Some(rx) = &mut self.frames {
            if let Some(packet) = rx.recv().await {
                return packet;
            }
            self.frames = None;
        }
        std::future::pending().await
    }

    fn start(
        &mut self,
        target: Target,
        tx: mpsc::Sender<Packet>,
        id: u64,
        names: Vec<String>,
        live: bool,
    ) {
        self.workers.spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(async {
                for name in names {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => break,
                        result = capture(&target, &name, id, live, &tx) => {
                            if let Err(e) = result {
                                tracing::debug!(output = name, error = %e, "no screen preview");
                            }
                        }
                    }
                }
            })
        });
    }
}

fn open_capture(
    target: Target,
    name: &str,
) -> Result<(Capturer, mpsc::UnboundedReceiver<CaptureEvent>)> {
    let mut config = CaptureConfig::new(name);
    config.target = target;
    config.mode = CaptureMode::Shm;
    config.cursor = false;
    config.buffers = 1;
    config.max_size = Some(SizeLimit {
        side: 8192,
        pixels: 7680 * 4320,
    });
    let (tx, rx) = mpsc::unbounded_channel();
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

async fn capture(
    target: &Target,
    name: &str,
    request: u64,
    live: bool,
    tx: &mpsc::Sender<Packet>,
) -> Result<()> {
    let (capturer, mut rx) = open_capture(target.clone(), name)?;
    let mut video = Video::default();
    let mut first = true;
    loop {
        capturer.request_frame()?;
        let event = if first {
            first = false;
            match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                Ok(event) => event,
                Err(_) => {
                    capturer.recapture()?;
                    tokio::time::timeout(Duration::from_millis(500), rx.recv()).await?
                }
            }
        } else {
            rx.recv().await
        };
        let Some(CaptureEvent::Frame(frame)) = event else {
            anyhow::bail!("preview capture stopped");
        };
        let next = tokio::time::Instant::now() + Duration::from_millis(1000 / FPS as u64);
        anyhow::ensure!(frame.extent().0 >= 2 && frame.extent().1 >= 2);
        let image = frame.read_bgra()?;
        drop(frame);
        if !live {
            let _ = tx.send(thumbnail(request, name.into(), image)).await;
            return Ok(());
        }
        if let Some(packet) = video.encode(request, name, image)? {
            if tx.send(packet).await.is_err() {
                return Ok(());
            }
        }
        tokio::time::sleep_until(next).await;
    }
}

#[derive(Default)]
struct Video {
    encoder: Option<Encoder>,
    previous: Vec<u8>,
}

impl Video {
    fn encode(&mut self, request: u64, name: &str, image: BgraImage) -> Result<Option<Packet>> {
        let (w, h) = (image.width, image.height);
        let longest = w.max(h);
        let fit = |n| ((n * longest.min(SIDE) / longest) as u32 & !1).max(16);
        let (width, height) = (fit(w), fit(h));
        let pixels = downscale_bgra(&image.pixels, w, h, width as usize, height as usize);
        let changed_size = self
            .encoder
            .as_ref()
            .is_none_or(|enc| (enc.settings().width, enc.settings().height) != (width, height));
        if changed_size {
            self.encoder = Some(Encoder::new(
                EncoderSettings {
                    width,
                    height,
                    bitrate: 72_000,
                    framerate: FPS,
                },
                false,
            )?);
        } else if self.previous == pixels {
            return Ok(None);
        }
        let data = self
            .encoder
            .as_mut()
            .unwrap()
            .encode_bgra(&pixels, changed_size)?
            .main;
        anyhow::ensure!(data.len() <= gliff_proto::MAX_PREVIEW_BYTES as usize);
        self.previous = pixels;
        Ok(Some((
            ServerMsg::PreviewFrame {
                request,
                name: name.into(),
                width,
                height,
                data_len: data.len() as u32,
            },
            data,
        )))
    }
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

    #[test]
    fn only_changes_produce_frames_and_rotation_starts_a_new_stream() {
        let image = |width, height, value| BgraImage {
            width,
            height,
            pixels: [value, value, value, 255].repeat(width * height),
        };
        let mut video = Video::default();
        for (w, h) in [(192, 108), (108, 192)] {
            let mut decoder = gliff_sw::Decoder::new(false, w, h).unwrap();
            for level in [20, 200] {
                let next = || image(2 * w as usize, 2 * h as usize, level);
                let (msg, data) = video.encode(11, "HDMI-1", next()).unwrap().unwrap();
                assert_eq!(
                    msg,
                    ServerMsg::PreviewFrame {
                        request: 11,
                        name: "HDMI-1".into(),
                        width: w,
                        height: h,
                        data_len: data.len() as u32
                    }
                );
                let decoded = decoder.decode(&data, &[]).unwrap().unwrap();
                assert!(decoded.pixels[0].abs_diff(level) < 10);
                assert!(video.encode(11, "HDMI-1", next()).unwrap().is_none());
            }
        }
    }
}
