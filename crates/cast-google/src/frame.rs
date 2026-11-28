//! Types shared by the platform picture pipelines (`video` on Windows, `video_mac` on
//! macOS) and the session wiring.

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Instant;

pub struct VideoFrame {
    /// Annex B access unit.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Capture time since the session's `t0`.
    pub pts_us: u64,
    pub captured: Instant,
}

#[derive(Default)]
pub struct VideoCtl {
    pub stop: AtomicBool,
    pub want_keyframe: AtomicBool,
    /// Size actually encoded, set once the encoder is open (w << 32 | h).
    pub size: AtomicU64,
    /// macOS: system sound comes out of the same ScreenCaptureKit stream as the picture, so
    /// the picture pipeline feeds this tap and the sound clock reads it. `None` before
    /// macOS 13 (no ScreenCaptureKit audio).
    #[cfg(target_os = "macos")]
    pub audio_tap: Option<std::sync::Arc<nanocast_mac::audio::AudioTap>>,
}

impl VideoCtl {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            audio_tap: nanocast_mac::sources::audio_supported().then(nanocast_mac::audio::AudioTap::new),
            ..Default::default()
        }
    }
}
