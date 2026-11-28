//! Picture source for Google Cast on macOS, built from nanocast-mac's pieces:
//! ScreenCaptureKit (NV12 already scaled to the canvas on the GPU) -> VideoToolbox H.264
//! (real-time, Main profile, no B-frames, keyframe every `gop_frames` or on request).
//! A simplified `nanocast_mac::session` loop without the NANOCast control channel.
//!
//! The same SCStream also taps system sound (macOS 13+) into `VideoCtl::audio_tap`, which
//! the sound clock (`crate::sound`) reads.

use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use log::{info, warn};
use nanocast_mac::capture::{self, CaptureCounters, CaptureFlags, CapturedFrame, PixelBuffer, Source};
use nanocast_mac::convert::fit_size;
use nanocast_mac::sources;
use nanocast_mac::vt_encoder::{EncodedFrame, EncoderConfig, VtEncoder};

pub use crate::frame::{VideoCtl, VideoFrame};
use crate::{CastConfig, SourceSpec};

/// Longest gap between two frames while the screen does not change: ScreenCaptureKit
/// sends nothing then, but the Cast receiver and players keep a steady clock.
const REPEAT_AFTER: Duration = Duration::from_millis(250);

/// Nothing to set up per thread on macOS (Windows initialises Media Foundation here).
pub struct Runtime;

pub fn runtime() -> Result<Runtime> {
    Ok(Runtime)
}

/// `SourceSpec` -> nanocast-mac `Source`: monitor 0 = the main display, n = one-based
/// index as in `nanocast_mac::sources::list_monitors`.
pub fn resolve_source(spec: &SourceSpec) -> Result<Source> {
    Ok(match *spec {
        SourceSpec::Monitor(0) => {
            let monitors = sources::list_monitors();
            let m = monitors
                .iter()
                .find(|m| m.primary)
                .or(monitors.first())
                .context("không tìm thấy màn hình nào (NANOCast đã có quyền Ghi màn hình chưa?)")?;
            Source::Monitor(m.index)
        }
        SourceSpec::Monitor(i) => Source::Monitor(i),
        SourceSpec::Window(id) => Source::Window(id as isize),
    })
}

/// Runs capture + encoder on the calling thread until `ctl.stop`; every encoded frame goes
/// to `on_frame`.
pub fn run(
    spec: &SourceSpec,
    cfg: &CastConfig,
    gop_frames: u32,
    t0: Instant,
    ctl: &VideoCtl,
    mut on_frame: impl FnMut(VideoFrame),
) -> Result<()> {
    let source = resolve_source(spec)?;
    // A display keeps its aspect ratio (capped at the requested size); a window is fitted
    // into a full frame so resizing it never needs a new stream.
    let canvas = match &source {
        Source::Monitor(_) => {
            let (w, h) = capture::source_size(&source)?;
            fit_size(w, h, cfg.width, cfg.height)
        }
        Source::Window(_) => (cfg.width & !1, cfg.height & !1),
    };
    let fps = cfg.fps.clamp(1, 60);
    let enc_cfg = EncoderConfig { width: canvas.0, height: canvas.1, fps, bitrate_bps: cfg.bitrate_bps, gop_frames };
    let mut enc = VtEncoder::open(&enc_cfg).context("máy Mac không mở được bộ mã hoá H.264 (VideoToolbox)")?;

    let (tx, rx) = sync_channel::<CapturedFrame>(1);
    let counters = Arc::new(CaptureCounters::default());
    let flags = CaptureFlags {
        tx,
        min_interval: Duration::from_micros(1_000_000 / fps as u64),
        canvas,
        counters: counters.clone(),
        audio: ctl.audio_tap.clone(),
    };
    let capture = capture::start(&source, flags).context(
        "không chụp được màn hình / cửa sổ (bật quyền Ghi màn hình cho NANOCast trong Cài đặt hệ thống > Quyền riêng tư & Bảo mật)",
    )?;
    ctl.size.store((canvas.0 as u64) << 32 | canvas.1 as u64, Ordering::Relaxed);
    info!("cast video: {}x{} @ {fps} fps, {} kbps, GOP {gop_frames}, {}", canvas.0, canvas.1, cfg.bitrate_bps / 1000, enc.name);

    let produced = Cell::new(0u64);
    let mut emit = |f: EncodedFrame| {
        produced.set(produced.get() + 1);
        on_frame(VideoFrame {
            data: f.data,
            keyframe: f.keyframe,
            pts_us: (f.pts_hns.max(0) / 10) as u64,
            captured: f.capture_instant,
        })
    };
    let pts_hns = |at: Instant| at.duration_since(t0).as_nanos() as i64 / 100;
    // The newest picture, sent again while the screen is still (ScreenCaptureKit then
    // delivers nothing). Holds one buffer of SCK's pool, which the queue depth allows.
    let mut last: Option<PixelBuffer> = None;
    let mut last_input = Instant::now();
    let mut last_alive = Instant::now();
    let mut retried_normal = false;

    let result = loop {
        if ctl.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        if capture.is_finished() {
            break Err(anyhow!("cửa sổ / màn hình đang chiếu đã đóng"));
        }
        if let Source::Window(id) = source {
            if last_alive.elapsed() >= Duration::from_secs(1) {
                last_alive = Instant::now();
                if !sources::window_alive(id) {
                    break Err(anyhow!("cửa sổ đang chiếu đã đóng"));
                }
            }
        }
        if ctl.want_keyframe.swap(false, Ordering::Relaxed) {
            enc.request_keyframe();
        }
        let submitted = match rx.recv_timeout(Duration::from_millis(4)) {
            Ok(frame) => {
                last_input = Instant::now();
                let r = enc.submit(&frame.pixels, pts_hns(frame.captured), frame.captured);
                last = Some(frame.pixels);
                r
            }
            Err(RecvTimeoutError::Timeout) => match &last {
                Some(pixels) if last_input.elapsed() >= REPEAT_AFTER => {
                    let now = Instant::now();
                    last_input = now;
                    enc.submit(pixels, pts_hns(now), now)
                }
                _ => Ok(()),
            },
            Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("capture ended")),
        };
        if let Err(e) = submitted.and_then(|()| enc.poll_output(&mut emit)) {
            // A low-latency session that fails before its first frame gets one retry with
            // the normal rate controller (same rule as nanocast-mac's own session).
            if produced.get() > 0 || retried_normal || !enc.low_latency {
                break Err(e.context(format!("bộ mã hoá H.264 lỗi ({})", enc.name)));
            }
            warn!("cast video: {} failed before its first frame ({e:#}); retrying without low-latency rate control", enc.name);
            retried_normal = true;
            enc = match VtEncoder::new(&enc_cfg, false) {
                Ok(e) => e,
                Err(e) => break Err(e),
            };
            enc.request_keyframe();
        }
    };
    drop(last);
    if let Err(e) = capture.stop() {
        warn!("capture stop: {e:#}");
    }
    drop(rx);
    drop(enc);
    result
}
