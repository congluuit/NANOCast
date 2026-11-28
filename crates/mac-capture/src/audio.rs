//! System sound to the TV: ScreenCaptureKit audio (`capturesAudio`, macOS 13+, the same
//! SCStream as the picture) -> f32 stereo 48 kHz -> Opus 20 ms (`nanocast_core::audio`)
//! -> UDP AUDIO_PORT, same packets as the Windows sender (magic 0x4E41 | seq | pts_ms).
//!
//! Split in two like `nanocast_win::audio`:
//! - `AudioTap` lives inside the capture stream. Its callback converts each sample buffer
//!   and forwards it only while an `AudioSender` is connected; otherwise it returns at once.
//!   SCK keeps tapping the mix while the cast runs (cheap), so switching sound on or off
//!   mid-cast needs no stream reconfiguration.
//! - `AudioSender` owns the encoder thread (Opus, silence packets on a 20 ms clock while
//!   nothing plays, exactly like Windows).

use std::net::{SocketAddr, UdpSocket};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use log::{debug, info, warn};
use nanocast_core::audio::{to_stereo, AudioEncoder, Resampler};
use nanocast_core::protocol::{AUDIO_BITRATE, AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM, AudioStreamBasicDescription,
};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer,
};

/// Low complexity keeps the encoder at a fraction of one core (same as Windows).
pub const OPUS_COMPLEXITY: i32 = 3;
/// No capture data for this long = nothing is playing: switch to silence packets.
const SILENCE_AFTER: Duration = Duration::from_millis(60);
/// Samples queued between the capture callback and the encoder beyond this are dropped.
const MAX_PENDING_MS: usize = 100;

/// Counters shared with the session (stats) and the GUI (same fields as Windows).
#[derive(Debug, Default)]
pub struct AudioCounters {
    pub bytes: AtomicU64,
    pub packets: AtomicU64,
    pub silent_packets: AtomicU64,
    /// Capture is open and delivering (or waiting for) sound.
    pub running: AtomicBool,
    pub error: Mutex<Option<String>>,
    /// e.g. "ScreenCaptureKit system audio 48000 Hz 2 ch f32 planar".
    pub device: Mutex<Option<String>>,
}

#[derive(Default)]
struct TapState {
    /// Input rate the resampler was built for.
    rate: u32,
    resampler: Option<Resampler>,
    interleaved: Vec<f32>,
    stereo: Vec<f32>,
    warned: bool,
    /// Debug log every few seconds: buffers converted / failed and the loudest sample.
    ok: u64,
    failed: u64,
    peak: f32,
    report_at: Option<Instant>,
    /// `NANOCAST_AUDIO_DUMP=<file>`: what the tap hands on (raw f32 LE stereo 48 kHz), and
    /// `<file>.times` with one "<ms since start> <frames> <block bytes>" line per buffer.
    dump: Option<(std::fs::File, std::fs::File, Instant)>,
    dump_tried: bool,
    layout_logged: bool,
}

/// The capture-side end of the audio path; see the module docs.
#[derive(Default)]
pub struct AudioTap {
    tx: Mutex<Option<SyncSender<Vec<f32>>>>,
    state: Mutex<TapState>,
    /// Format of the first buffer seen, for `AudioCounters::device`.
    format: Mutex<Option<String>>,
}

impl AudioTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Starts forwarding converted sound (interleaved stereo f32 at 48 kHz) to `tx`.
    /// One consumer at a time: `AudioSender` here, or the Google Cast sound clock.
    pub fn connect(&self, tx: SyncSender<Vec<f32>>) {
        *self.tx.lock().unwrap() = Some(tx);
    }

    /// Stops forwarding; the consumer's receiver then ends.
    pub fn disconnect(&self) {
        self.tx.lock().unwrap().take();
    }

    fn format(&self) -> Option<String> {
        self.format.lock().unwrap().clone()
    }

    /// Called on the SCK audio queue for every audio sample buffer.
    pub(crate) fn push(&self, sample: &CMSampleBuffer) {
        let Some(tx) = self.tx.lock().unwrap().clone() else { return };
        let mut st = self.state.lock().unwrap();
        let result = unsafe { convert(sample, &mut st, &self.format) };
        match &result {
            Ok(Some(chunk)) => {
                st.ok += 1;
                st.peak = chunk.iter().fold(st.peak, |m, x| m.max(x.abs()));
            }
            Ok(None) => {}
            Err(_) => st.failed += 1,
        }
        if st.report_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)) {
            if st.report_at.is_some() {
                debug!("audio tap: {} buffers ok, {} failed, peak {:.3}", st.ok, st.failed, st.peak);
            }
            (st.ok, st.failed, st.peak, st.report_at) = (0, 0, 0.0, Some(Instant::now()));
        }
        match result {
            Ok(Some(chunk)) => {
                // Full queue = encoder thread stalled; drop rather than block SCK.
                let _ = tx.try_send(chunk);
            }
            Ok(None) => {}
            Err(e) if !st.warned => {
                warn!("audio buffer skipped: {e:#}");
                st.warned = true;
            }
            Err(_) => {}
        }
    }
}

/// One CMSampleBuffer of LPCM float -> interleaved stereo at 48 kHz.
unsafe fn convert(sample: &CMSampleBuffer, st: &mut TapState, format: &Mutex<Option<String>>) -> Result<Option<Vec<f32>>> {
    if !sample.is_valid() || !sample.data_is_ready() {
        return Ok(None);
    }
    let frames = sample.num_samples().max(0) as usize;
    if frames == 0 {
        return Ok(None);
    }
    let desc = sample.format_description().context("no format description")?;
    let asbd: &AudioStreamBasicDescription =
        CMAudioFormatDescriptionGetStreamBasicDescription(&desc).as_ref().context("not an audio format")?;
    if asbd.mFormatID != kAudioFormatLinearPCM || asbd.mFormatFlags & kAudioFormatFlagIsFloat == 0 || asbd.mBitsPerChannel != 32 {
        bail!("unexpected audio format id {:#x} flags {:#x} bits {}", asbd.mFormatID, asbd.mFormatFlags, asbd.mBitsPerChannel);
    }
    let channels = asbd.mChannelsPerFrame.max(1) as usize;
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    let rate = asbd.mSampleRate.round() as u32;
    {
        let mut f = format.lock().unwrap();
        if f.is_none() {
            *f = Some(format!(
                "ScreenCaptureKit system audio {rate} Hz {channels} ch f32{}",
                if planar { " planar" } else { "" }
            ));
        }
    }

    // Read the samples straight from the sample buffer's data block.
    // CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer fails on every SCK buffer
    // on macOS 26 with kCMSampleBufferError_ArrayTooSmall (-12737), even with a list far
    // larger than the size it asks for. The block holds the planes back to back when
    // planar (left frames, then right frames), else interleaved frames.
    let block = sample.data_buffer().context("audio sample has no data buffer")?;
    let len = block.data_length();
    let want = frames * channels * 4;
    if len < want {
        bail!("short audio data block ({len} B for {frames} frames x {channels} ch)");
    }
    if !st.layout_logged {
        st.layout_logged = true;
        debug!("audio block: {frames} frames x {channels} ch, {len} B (packed {want} B), planar {planar}");
    }
    if !st.dump_tried {
        st.dump_tried = true;
        if let Some(path) = std::env::var_os("NANOCAST_AUDIO_DUMP") {
            let times = std::path::PathBuf::from(format!("{}.times", path.to_string_lossy()));
            match (std::fs::File::create(&path), std::fs::File::create(&times)) {
                (Ok(a), Ok(b)) => st.dump = Some((a, b, Instant::now())),
                _ => warn!("NANOCAST_AUDIO_DUMP: cannot create {path:?}"),
            }
        }
    }
    let mut raw = vec![0f32; frames * channels];
    let dest = NonNull::new(raw.as_mut_ptr().cast::<std::ffi::c_void>()).context("audio buffer")?;
    let status = block.copy_data_bytes(0, want, dest);
    if status != 0 {
        bail!("CMBlockBufferCopyDataBytes failed ({status})");
    }

    st.interleaved.clear();
    if planar {
        st.interleaved.reserve(frames * channels);
        for i in 0..frames {
            st.interleaved.extend((0..channels).map(|c| raw[c * frames + i]));
        }
    } else {
        st.interleaved.extend_from_slice(&raw);
    }

    st.stereo.clear();
    to_stereo(&st.interleaved, channels, &mut st.stereo);
    if st.resampler.is_none() || st.rate != rate {
        st.rate = rate;
        st.resampler = Some(Resampler::new(rate, AUDIO_SAMPLE_RATE));
    }
    let mut out = Vec::with_capacity(st.stereo.len() + 16);
    let TapState { resampler, stereo, .. } = st;
    resampler.as_mut().unwrap().process(stereo, &mut out);
    if let Some((pcm, times, t0)) = st.dump.as_mut() {
        use std::io::Write as _;
        let bytes: Vec<u8> = out.iter().flat_map(|x| x.to_le_bytes()).collect();
        let _ = pcm.write_all(&bytes);
        let _ = writeln!(times, "{} {frames} {len}", t0.elapsed().as_millis());
    }
    Ok(Some(out))
}

pub struct AudioSender {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioSender {
    /// Starts encoding what `tap` captures and sending it to `addr` (the receiver's
    /// AUDIO_PORT). Failures end up in `counters.error`.
    pub fn start(addr: SocketAddr, tap: Arc<AudioTap>, counters: Arc<AudioCounters>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("audio".into())
                .spawn(move || {
                    *counters.error.lock().unwrap() = None;
                    if let Err(e) = run(addr, &tap, &stop, &counters) {
                        warn!("audio: {e:#}");
                        *counters.error.lock().unwrap() = Some(format!("{e:#}"));
                    }
                    tap.disconnect();
                    counters.running.store(false, Ordering::Relaxed);
                })
                .expect("spawn audio thread")
        };
        Self { stop, thread: Some(thread) }
    }

    /// Records why audio cannot run (e.g. macOS 12) without starting a thread.
    pub fn unavailable(reason: &str, counters: &AudioCounters) {
        *counters.error.lock().unwrap() = Some(reason.into());
        counters.running.store(false, Ordering::Relaxed);
    }

    /// Stops without waiting for the thread (it exits within ~10 ms).
    pub fn stop_detached(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take();
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(addr: SocketAddr, tap: &AudioTap, stop: &AtomicBool, counters: &AudioCounters) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("audio UDP socket")?;
    sock.connect(addr).with_context(|| format!("audio UDP to {addr}"))?;

    let (tx, rx) = sync_channel::<Vec<f32>>(32);
    tap.connect(tx);
    counters.running.store(true, Ordering::Relaxed);
    info!("audio (ScreenCaptureKit) -> {addr}");

    // Numbering continues across off/on within a cast (`packets` is per cast), as on Windows.
    let first_seq = counters.packets.load(Ordering::Relaxed) as u32;
    let mut encoder = AudioEncoder::starting_at(AUDIO_BITRATE, OPUS_COMPLEXITY, first_seq)?;
    let frame = Duration::from_millis(AUDIO_FRAME_MS as u64);
    let max_pending = AUDIO_SAMPLE_RATE as usize * 2 * MAX_PENDING_MS / 1000;
    let mut send_err_logged = false;
    let mut send = |pkt: Vec<u8>| {
        match sock.send(&pkt) {
            Ok(_) => {}
            // Receiver not listening yet (ICMP port unreachable): keep going.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset) => {}
            Err(e) => {
                if !send_err_logged {
                    warn!("audio send: {e}");
                    send_err_logged = true;
                }
            }
        }
        counters.packets.fetch_add(1, Ordering::Relaxed);
        counters.bytes.fetch_add(pkt.len() as u64, Ordering::Relaxed);
    };

    let mut last_data = Instant::now();
    let mut next_silence = Instant::now() + SILENCE_AFTER;
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(chunk) => {
                last_data = Instant::now();
                if encoder.pending() > max_pending {
                    warn!("audio encoder behind; dropping {} ms", encoder.pending() * 1000 / 2 / AUDIO_SAMPLE_RATE as usize);
                    encoder.clear_pending();
                }
                encoder.push(&chunk, &mut send)?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("audio tap closed"),
        }
        if counters.device.lock().unwrap().is_none() {
            if let Some(f) = tap.format() {
                info!("audio format: {f}");
                *counters.device.lock().unwrap() = Some(f);
            }
        }
        // Nothing captured lately (SCK sends no buffers while nothing plays): keep the
        // stream alive with silence packets on a 20 ms clock.
        let now = Instant::now();
        if now.duration_since(last_data) >= SILENCE_AFTER {
            if next_silence < last_data + SILENCE_AFTER {
                next_silence = last_data + SILENCE_AFTER;
            }
            while next_silence <= now {
                encoder.push_silence(&mut send);
                next_silence += frame;
            }
        }
    }
    counters.silent_packets.store(encoder.silent_frames(), Ordering::Relaxed);
    tap.disconnect();
    info!("audio stopped");
    Ok(())
}
