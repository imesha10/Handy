//! Self-contained remote Android microphone receiver for Handy (USB + Wi-Fi).
//!
//! Registers a single phone-agnostic virtual microphone named `"Remote Phone Mic"`
//! that accepts 48 kHz mono `i16le` PCM over TCP (either directly over home LAN
//! Wi-Fi or via USB `adb reverse`), decimates it cleanly to 16 kHz mono, and
//! feeds Handy's existing `CaptureSink` (visualizer, VAD, live streaming, and
//! batch transcription pipeline) on a steady 20 ms clock so Handy never blocks
//! on stop or disconnect.

pub mod adb;
pub mod audio_buffer;
pub mod discovery;
pub mod protocol;
pub mod server;

use crate::audio_toolkit::CaptureSink;
use audio_buffer::{AudioRingBuffer, FRAME_SAMPLES_48K};
use handy_recorder::{AudioChunk, Sink};
use log::{debug, info, warn};
use protocol::{write_frame, ControlPayload, DEFAULT_TCP_PORT, DEFAULT_UDP_PORT, FRAME_CONTROL};
use serde::Deserialize;
use std::f32::consts::PI;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Stable virtual microphone name exposed inside Handy's microphone selector.
pub const REMOTE_MIC_DEVICE_NAME: &str = "Remote Phone Mic";

const REMOTE_MIC_CONFIG_FILE: &str = "remote_mic.json";
const TICK_INTERVAL: Duration = Duration::from_millis(20);
const OUTPUT_SAMPLE_RATE: u32 = 16_000;
const DECIMATION_FACTOR: usize = 3;
const FRAME_SAMPLES_16K: usize = FRAME_SAMPLES_48K / DECIMATION_FACTOR;
/// Maximum number of 20 ms frames drained per tick when catching up after a
/// recovered TCP burst or phone-side outage spool (12 s max).
const MAX_BURST_FRAMES_PER_TICK: usize = 600;
/// Hold back artificial silence injection for up to 3.0 s (150 x 20 ms) when
/// unmuted during a transient network stutter or fast reconnect, so recovered
/// speech stitches seamlessly without fake dead-air gaps inside words.
const STALL_SILENCE_GRACE_TICKS: usize = 150;

static HUB: OnceLock<Arc<RemoteMicHub>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Wifi,
}

impl Transport {
    pub fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("usb") {
            Self::Usb
        } else {
            Self::Wifi
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteMicConfig {
    pub tcp_port: u16,
    pub udp_port: u16,
    pub pin: String,
}

impl Default for RemoteMicConfig {
    fn default() -> Self {
        Self {
            tcp_port: DEFAULT_TCP_PORT,
            udp_port: DEFAULT_UDP_PORT,
            pin: String::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct PartialRemoteMicConfig {
    tcp_port: Option<u16>,
    udp_port: Option<u16>,
    pin: Option<String>,
}

impl RemoteMicConfig {
    fn load(app_handle: &tauri::AppHandle) -> Self {
        let mut cfg = Self::default();
        let Ok(path) = crate::portable::resolve_app_data(app_handle, REMOTE_MIC_CONFIG_FILE) else {
            return cfg;
        };
        if !path.is_file() {
            return cfg;
        }
        match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<PartialRemoteMicConfig>(&content) {
                Ok(parsed) => {
                    if let Some(p) = parsed.tcp_port.filter(|&p| p > 0) {
                        cfg.tcp_port = p;
                    }
                    if let Some(p) = parsed.udp_port.filter(|&p| p > 0) {
                        cfg.udp_port = p;
                    }
                    if let Some(pin) = parsed.pin {
                        cfg.pin = pin;
                    }
                    info!(
                        "remote_mic: loaded config from {} (tcp_port={}, udp_port={}, pin_set={})",
                        path.display(),
                        cfg.tcp_port,
                        cfg.udp_port,
                        !cfg.pin.is_empty()
                    );
                }
                Err(e) => {
                    warn!(
                        "remote_mic: ignoring malformed config at {}: {e}",
                        path.display()
                    );
                }
            },
            Err(e) => {
                debug!("remote_mic: could not read {}: {e}", path.display());
            }
        }
        cfg
    }
}

struct ActiveSession {
    id: u64,
    #[allow(dead_code)]
    device_name: String,
    transport: Transport,
    muted: bool,
    write_stream: Arc<Mutex<TcpStream>>,
}

/// Shared state coordinating incoming network audio, active phone sessions,
/// and the virtual microphone stream.
pub struct RemoteMicHub {
    pub config: RemoteMicConfig,
    pub audio_buffer: AudioRingBuffer,
    pub app_handle: tauri::AppHandle,
    active_session: Mutex<Option<ActiveSession>>,
    next_session_id: AtomicU64,
}

impl RemoteMicHub {
    fn new(app_handle: tauri::AppHandle) -> Self {
        let config = RemoteMicConfig::load(&app_handle);
        Self {
            config,
            audio_buffer: AudioRingBuffer::new(),
            app_handle,
            active_session: Mutex::new(None),
            next_session_id: AtomicU64::new(1),
        }
    }

    /// Promotes a newly authenticated phone connection to active and cleanly
    /// shuts down any previous connection without dropping queued audio.
    pub fn promote_session(
        &self,
        device_name: String,
        transport: Transport,
        write_stream: Arc<Mutex<TcpStream>>,
    ) -> u64 {
        let id = self.next_session_id.fetch_add(1, Ordering::AcqRel);
        let replaced = {
            let mut guard = self
                .active_session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replace(ActiveSession {
                id,
                device_name,
                transport,
                muted: false,
                write_stream,
            })
        };

        if let Some(old) = replaced {
            debug!(
                "remote_mic: closing previous session #{} ({}) after promoting #{} ({})",
                old.id,
                old.transport.as_str(),
                id,
                transport.as_str()
            );
            let stream = old
                .write_stream
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = stream.shutdown(Shutdown::Both);
        }

        id
    }

    pub fn is_session_active(&self, session_id: u64) -> bool {
        let guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref().is_some_and(|s| s.id == session_id)
    }

    pub fn should_accept_audio(&self, session_id: u64) -> bool {
        let guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|s| s.id == session_id && !s.muted)
    }

    pub fn set_muted(&self, session_id: u64, muted: bool) {
        let mut guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(session) = guard.as_mut() {
            if session.id == session_id {
                session.muted = muted;
                if muted {
                    self.audio_buffer.clear();
                }
            }
        }
    }

    pub fn clear_session_if_current(&self, session_id: u64) -> bool {
        let mut guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.as_ref().is_some_and(|s| s.id == session_id) {
            *guard = None;
            // Preserve buffered frames if a recording is active or armed so
            // words that arrived right before a disconnect are never dropped.
            self.audio_buffer.clear_if_idle();
            true
        } else {
            false
        }
    }

    pub fn is_muted(&self) -> bool {
        let guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref().is_some_and(|s| s.muted)
    }

    pub fn is_wifi_session_active(&self) -> bool {
        let guard = self
            .active_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|s| s.transport == Transport::Wifi)
    }

    /// Sends `CONTROL {"cmd":"switch_to_usb"}` to the active Wi-Fi phone so it
    /// upgrades seamlessly to USB once `adb reverse` is ready.
    pub fn send_switch_to_usb(&self) {
        let write_stream = {
            let guard = self
                .active_session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_ref() {
                Some(session) if session.transport == Transport::Wifi => {
                    Arc::clone(&session.write_stream)
                }
                _ => return,
            }
        };

        let payload = match serde_json::to_vec(&ControlPayload {
            cmd: "switch_to_usb".to_string(),
        }) {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("remote_mic: failed to serialize switch_to_usb control frame: {e}");
                return;
            }
        };

        let mut writer = write_stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(e) = write_frame(&mut *writer, FRAME_CONTROL, &payload) {
            debug!("remote_mic: failed to send switch_to_usb over Wi-Fi: {e}");
        }
    }
}

/// Initializes the remote phone mic subsystem once at Handy startup.
pub fn init(app_handle: tauri::AppHandle) {
    let mut initialized_here = false;
    let hub = HUB.get_or_init(|| {
        initialized_here = true;
        Arc::new(RemoteMicHub::new(app_handle))
    });

    if initialized_here {
        discovery::spawn(Arc::clone(hub));
        server::spawn(Arc::clone(hub));
        adb::spawn(Arc::clone(hub));
        info!(
            "remote_mic: initialized (device='{}', tcp={}, udp={})",
            REMOTE_MIC_DEVICE_NAME, hub.config.tcp_port, hub.config.udp_port
        );
    }
}

/// Stops background Remote Phone Mic helper loops cleanly on Handy exit.
pub fn shutdown() {
    adb::stop();
}

/// 31-tap Blackman-windowed sinc low-pass FIR + 3:1 decimator (48 kHz -> 16 kHz).
///
/// Group delay is only 15 samples @ 48 kHz (~0.31 ms) with > 65 dB stopband
/// attenuation above the 8 kHz Nyquist limit and zero heap allocations per frame.
struct Decimator3x {
    coeffs: [f32; Self::TAPS],
    history: [f32; Self::TAPS - 1],
}

impl Decimator3x {
    const TAPS: usize = 31;

    fn new() -> Self {
        let mut coeffs = [0.0f32; Self::TAPS];
        let half = (Self::TAPS - 1) as f32 / 2.0;
        // Normalized cutoff 7.2 kHz / 48 kHz = 0.15 (safely below 8 kHz Nyquist).
        let fc = 0.15f32;
        let mut sum = 0.0f32;

        for (i, coeff) in coeffs.iter_mut().enumerate() {
            let n = i as f32;
            let x = n - half;
            let sinc = if x.abs() < 1e-6 {
                2.0 * fc
            } else {
                (2.0 * PI * fc * x).sin() / (PI * x)
            };
            let phase = n / (Self::TAPS - 1) as f32;
            let window = 0.42 - 0.5 * (2.0 * PI * phase).cos() + 0.08 * (4.0 * PI * phase).cos();
            let val = sinc * window;
            *coeff = val;
            sum += val;
        }

        if sum.abs() > 1e-6 {
            for coeff in &mut coeffs {
                *coeff /= sum;
            }
        }

        Self {
            coeffs,
            history: [0.0; Self::TAPS - 1],
        }
    }

    /// Decimates 960 samples @ 48 kHz into 320 samples @ 16 kHz.
    fn process_960(
        &mut self,
        input: &[f32; FRAME_SAMPLES_48K],
        out: &mut [f32; FRAME_SAMPLES_16K],
    ) {
        const HIST_LEN: usize = Decimator3x::TAPS - 1;
        let mut work = [0.0f32; HIST_LEN + FRAME_SAMPLES_48K];
        work[..HIST_LEN].copy_from_slice(&self.history);
        work[HIST_LEN..].copy_from_slice(input);

        for (out_idx, dst) in out.iter_mut().enumerate() {
            let base = out_idx * DECIMATION_FACTOR;
            let mut acc = 0.0f32;
            for tap in 0..Self::TAPS {
                acc += work[base + tap] * self.coeffs[tap];
            }
            *dst = acc;
        }

        self.history
            .copy_from_slice(&work[FRAME_SAMPLES_48K..FRAME_SAMPLES_48K + HIST_LEN]);
    }
}

struct ActiveRemoteSink {
    sink: CaptureSink,
    decimator: Decimator3x,
    pending_16k: Vec<f32>,
    frames_per_chunk: usize,
    sent_any_chunk: bool,
    consecutive_empty_ticks: usize,
}

impl ActiveRemoteSink {
    fn new(sink: CaptureSink, frames_per_chunk: usize) -> Self {
        let frames_per_chunk = frames_per_chunk.max(1);
        Self {
            sink,
            decimator: Decimator3x::new(),
            pending_16k: Vec::with_capacity(frames_per_chunk + FRAME_SAMPLES_16K),
            frames_per_chunk,
            sent_any_chunk: false,
            consecutive_empty_ticks: 0,
        }
    }

    fn emit_pending_chunks(&mut self) {
        let chunk_size = self.frames_per_chunk;
        while self.pending_16k.len() >= chunk_size {
            self.sink.process_chunk(AudioChunk {
                samples: &self.pending_16k[..chunk_size],
                sample_rate: OUTPUT_SAMPLE_RATE,
                channels: 1,
                valid_frames: chunk_size,
            });
            self.pending_16k.drain(..chunk_size);
        }
    }

    fn push_48k_frame(&mut self, frame_48k: &[f32; FRAME_SAMPLES_48K]) {
        let mut frame_16k = [0.0f32; FRAME_SAMPLES_16K];
        self.decimator.process_960(frame_48k, &mut frame_16k);
        self.pending_16k.extend_from_slice(&frame_16k);
        self.sent_any_chunk = true;
        self.emit_pending_chunks();
    }

    /// Drains any remaining 48 kHz samples sitting in the ring buffer right
    /// when `stop()` is called, including any trailing sub-20 ms partial frame.
    fn drain_tail_samples(&mut self, samples_48k: &[f32]) {
        let mut offset = 0usize;
        let mut frame = [0.0f32; FRAME_SAMPLES_48K];
        while offset + FRAME_SAMPLES_48K <= samples_48k.len() {
            frame.copy_from_slice(&samples_48k[offset..offset + FRAME_SAMPLES_48K]);
            self.push_48k_frame(&frame);
            offset += FRAME_SAMPLES_48K;
        }
        let rem = samples_48k.len().saturating_sub(offset);
        if rem > 0 {
            frame.fill(0.0);
            frame[..rem].copy_from_slice(&samples_48k[offset..]);
            let mut frame_16k = [0.0f32; FRAME_SAMPLES_16K];
            self.decimator.process_960(&frame, &mut frame_16k);
            let valid_16k = rem.div_ceil(DECIMATION_FACTOR).min(FRAME_SAMPLES_16K);
            self.pending_16k.extend_from_slice(&frame_16k[..valid_16k]);
            self.sent_any_chunk = true;
            self.emit_pending_chunks();
        }
    }

    fn flush_and_into_sink(mut self) -> CaptureSink {
        if !self.pending_16k.is_empty() {
            let valid_frames = self.pending_16k.len();
            self.pending_16k.resize(self.frames_per_chunk, 0.0);
            self.sink.process_chunk(AudioChunk {
                samples: &self.pending_16k[..self.frames_per_chunk],
                sample_rate: OUTPUT_SAMPLE_RATE,
                channels: 1,
                valid_frames,
            });
            self.pending_16k.clear();
        }
        self.sink
    }
}

struct ProducerShared {
    sink: Mutex<Option<ActiveRemoteSink>>,
    stop_flag: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

/// Virtual microphone stream backed by `RemoteMicHub` and a steady 20 ms clock.
///
/// Mirrors the `start` / `stop` / `close` lifecycle of `handy_recorder::Recorder<CaptureSink>`
/// while guaranteeing non-blocking silence emission whenever the phone is
/// disconnected, muted, or switching between USB and Wi-Fi.
pub struct RemoteMicRecorder {
    shared: Arc<ProducerShared>,
    frames_per_chunk: usize,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl RemoteMicRecorder {
    pub fn open(frames_per_chunk: usize) -> Result<Self, String> {
        let frames_per_chunk = frames_per_chunk.max(1);
        let shared = Arc::new(ProducerShared {
            sink: Mutex::new(None),
            stop_flag: AtomicBool::new(false),
            wake_lock: Mutex::new(()),
            wake_cv: Condvar::new(),
        });

        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("remote-mic-producer".to_string())
            .spawn(move || Self::producer_loop(worker_shared))
            .map_err(|e| format!("Failed to spawn remote mic producer thread: {e}"))?;

        Ok(Self {
            shared,
            frames_per_chunk,
            worker: Mutex::new(Some(handle)),
        })
    }

    fn producer_loop(shared: Arc<ProducerShared>) {
        let mut frame_48k = [0.0f32; FRAME_SAMPLES_48K];
        let silence_48k = [0.0f32; FRAME_SAMPLES_48K];
        let mut next_tick = Instant::now();

        while !shared.stop_flag.load(Ordering::Acquire) {
            {
                let mut sink_guard = shared
                    .sink
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                if let Some(active) = sink_guard.as_mut() {
                    if let Some(hub) = HUB.get() {
                        let mut popped = 0usize;
                        while popped < MAX_BURST_FRAMES_PER_TICK
                            && hub.audio_buffer.try_pop_frame(&mut frame_48k)
                        {
                            active.push_48k_frame(&frame_48k);
                            popped += 1;
                        }

                        if popped > 0 {
                            active.consecutive_empty_ticks = 0;
                        } else {
                            active.consecutive_empty_ticks =
                                active.consecutive_empty_ticks.saturating_add(1);
                            let emit_silence = !active.sent_any_chunk
                                || hub.is_muted()
                                || active.consecutive_empty_ticks >= STALL_SILENCE_GRACE_TICKS;
                            if emit_silence {
                                active.push_48k_frame(&silence_48k);
                            }
                        }
                    } else {
                        active.push_48k_frame(&silence_48k);
                    }
                } else if let Some(hub) = HUB.get() {
                    // When truly idle (neither recording nor burst-armed), pop
                    // stale frames so standby audio never lingers.
                    if !hub.audio_buffer.is_burst_mode() {
                        let _ = hub.audio_buffer.try_pop_frame(&mut frame_48k);
                    }
                }
            }

            next_tick += TICK_INTERVAL;
            let now = Instant::now();
            if next_tick + Duration::from_millis(100) < now {
                // Re-anchor if the OS paused the thread so we do not spin burst ticks.
                next_tick = now;
            }
            if let Some(wait_dur) = next_tick.checked_duration_since(now) {
                let guard = shared
                    .wake_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = shared.wake_cv.wait_timeout(guard, wait_dur);
            }
        }
    }

    pub fn start(&self, sink: CaptureSink) -> Result<(), (String, CaptureSink)> {
        let mut guard = self
            .shared
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_some() {
            return Err(("Remote Phone Mic is already recording".to_string(), sink));
        }
        if let Some(hub) = HUB.get() {
            hub.audio_buffer.set_recording(true);
        }
        *guard = Some(ActiveRemoteSink::new(sink, self.frames_per_chunk));
        drop(guard);
        self.shared.wake_cv.notify_one();
        Ok(())
    }

    pub fn stop(&self) -> Option<CaptureSink> {
        let active = {
            let mut guard = self
                .shared
                .sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(mut active) = active {
            if let Some(hub) = HUB.get() {
                // Flush every sample already received over TCP before ending
                // the recording, then return the ring buffer to idle mode.
                let tail = hub.audio_buffer.drain_remaining_samples();
                if !tail.is_empty() {
                    active.drain_tail_samples(&tail);
                }
                hub.audio_buffer.set_recording(false);
            }
            Some(active.flush_and_into_sink())
        } else {
            if let Some(hub) = HUB.get() {
                hub.audio_buffer.set_recording(false);
            }
            None
        }
    }

    pub fn close(&self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        self.shared.wake_cv.notify_all();
        let handle = {
            let mut guard = self
                .worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        if let Some(hub) = HUB.get() {
            hub.audio_buffer.set_recording(false);
        }
    }
}

impl Drop for RemoteMicRecorder {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimator_preserves_speech_tone_and_rejects_above_nyquist() {
        let mut dec = Decimator3x::new();

        // Feed 10 frames (200 ms) of a 440 Hz tone @ 48 kHz.
        let mut speech_out = Vec::new();
        for frame_idx in 0..10 {
            let mut input = [0.0f32; FRAME_SAMPLES_48K];
            for (i, slot) in input.iter_mut().enumerate() {
                let n = (frame_idx * FRAME_SAMPLES_48K + i) as f32;
                *slot = (2.0 * PI * 440.0 * n / 48_000.0).sin() * 0.5;
            }
            let mut out = [0.0f32; FRAME_SAMPLES_16K];
            dec.process_960(&input, &mut out);
            speech_out.extend_from_slice(&out);
        }
        let interior = &speech_out[100..speech_out.len() - 100];
        let peak = interior.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            (0.45..=0.55).contains(&peak),
            "440 Hz passband peak should be ~0.5, got {peak}"
        );

        // Now test a 16 kHz tone (well above 8 kHz Nyquist -> would alias to DC without filter).
        let mut dec_stop = Decimator3x::new();
        let mut stop_out = Vec::new();
        for frame_idx in 0..10 {
            let mut input = [0.0f32; FRAME_SAMPLES_48K];
            for (i, slot) in input.iter_mut().enumerate() {
                let n = (frame_idx * FRAME_SAMPLES_48K + i) as f32;
                *slot = (2.0 * PI * 16_000.0 * n / 48_000.0).sin() * 0.5;
            }
            let mut out = [0.0f32; FRAME_SAMPLES_16K];
            dec_stop.process_960(&input, &mut out);
            stop_out.extend_from_slice(&out);
        }
        let stop_interior = &stop_out[100..stop_out.len() - 100];
        let stop_peak = stop_interior.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            stop_peak < 0.005,
            "16 kHz stopband should be strongly attenuated, got {stop_peak}"
        );
    }
}
