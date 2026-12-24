use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Incoming audio sample rate from the phone (48 kHz mono).
pub const SAMPLE_RATE_48K: usize = 48_000;
/// One 20 ms frame at 48 kHz mono.
pub const FRAME_SAMPLES_48K: usize = 960;
/// Target playout depth (~40 ms at 48 kHz) used when trimming idle clock drift.
pub const TARGET_BUFFER_SAMPLES: usize = 1_920;
/// Hard ceiling while idle (80 ms at 48 kHz). Exceeding this drops oldest
/// samples down to `TARGET_BUFFER_SAMPLES` so idle latency never drifts.
pub const MAX_BUFFER_SAMPLES: usize = 3_840;
/// Generous ceiling while actively recording or armed for an incoming burst
/// (12 seconds at 48 kHz mono, ~2.3 MB). Ensures recovered TCP retransmit
/// bursts and phone-side outage spools are preserved verbatim for dictation.
pub const RECORDING_MAX_BUFFER_SAMPLES: usize = SAMPLE_RATE_48K * 12;
/// How long an incoming `trigger_start` pre-arms burst buffering while waiting
/// for Handy's `TranscriptionCoordinator` to open `RemoteMicRecorder::start`.
const PRE_RECORDING_ARM_TTL: Duration = Duration::from_secs(5);

struct BufferInner {
    samples: VecDeque<f32>,
    armed_until: Option<Instant>,
}

/// Thread-safe adaptive ring buffer holding 48 kHz mono `f32` samples.
///
/// - **Idle mode:** caps depth to 80 ms (trimming to 40 ms) so standby latency
///   stays ultra-tight.
/// - **Recording / burst-armed mode:** expands cap to 12 s so intermittent
///   Wi-Fi TCP bursts and phone outage spools never drop syllables.
pub struct AudioRingBuffer {
    inner: Mutex<BufferInner>,
    recording: AtomicBool,
}

impl AudioRingBuffer {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BufferInner {
                samples: VecDeque::with_capacity(MAX_BUFFER_SAMPLES + FRAME_SAMPLES_48K),
                armed_until: None,
            }),
            recording: AtomicBool::new(false),
        }
    }

    fn is_burst_mode_locked(&self, inner: &mut BufferInner) -> bool {
        if self.recording.load(Ordering::Acquire) {
            return true;
        }
        if let Some(deadline) = inner.armed_until {
            if Instant::now() < deadline {
                return true;
            }
            inner.armed_until = None;
        }
        false
    }

    /// Pre-arms burst-safe buffering immediately when a remote start trigger
    /// arrives on TCP, protecting audio bursts that land in the few
    /// milliseconds before `RemoteMicRecorder::start()` completes.
    pub fn arm_recording_burst(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.armed_until = Some(Instant::now() + PRE_RECORDING_ARM_TTL);
    }

    /// Transitions between active recording (12 s burst-safe cap) and idle
    /// standby (80 ms low-latency drift cap).
    pub fn set_recording(&self, active: bool) {
        self.recording.store(active, Ordering::Release);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.armed_until = None;
        if !active && inner.samples.len() > MAX_BUFFER_SAMPLES {
            let excess = inner.samples.len().saturating_sub(TARGET_BUFFER_SAMPLES);
            inner.samples.drain(..excess);
        }
    }

    /// Returns `true` when either actively recording or burst-armed for an
    /// imminent recording start.
    pub fn is_burst_mode(&self) -> bool {
        if self.recording.load(Ordering::Acquire) {
            return true;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.is_burst_mode_locked(&mut inner)
    }

    /// Appends signed 16-bit little-endian PCM bytes (`i16le`) converted to
    /// normalized `f32` samples in `[-1.0, 1.0)`.
    pub fn push_pcm_i16le(&self, bytes: &[u8]) {
        if bytes.len() < 2 {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        for chunk in bytes.chunks_exact(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            inner.samples.push_back(f32::from(sample) / 32768.0);
        }

        if self.is_burst_mode_locked(&mut inner) {
            if inner.samples.len() > RECORDING_MAX_BUFFER_SAMPLES {
                let excess = inner
                    .samples
                    .len()
                    .saturating_sub(RECORDING_MAX_BUFFER_SAMPLES);
                inner.samples.drain(..excess);
            }
        } else if inner.samples.len() > MAX_BUFFER_SAMPLES {
            let excess = inner.samples.len().saturating_sub(TARGET_BUFFER_SAMPLES);
            inner.samples.drain(..excess);
        }
    }

    /// Pops one 20 ms (`960`-sample) 48 kHz frame into `out` if available.
    /// Returns `false` without mutating `out` when fewer than `960` samples are
    /// currently buffered.
    pub fn try_pop_frame(&self, out: &mut [f32; FRAME_SAMPLES_48K]) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if inner.samples.len() < FRAME_SAMPLES_48K {
            return false;
        }

        for slot in out.iter_mut() {
            *slot = inner.samples.pop_front().unwrap_or(0.0);
        }
        true
    }

    /// Pops one 20 ms (`960`-sample) 48 kHz frame into `out`, or fills `out`
    /// with digital silence (`0.0`) when fewer than `960` samples are queued.
    #[cfg(test)]
    pub fn pop_frame_or_silence(&self, out: &mut [f32; FRAME_SAMPLES_48K]) {
        if !self.try_pop_frame(out) {
            out.fill(0.0);
        }
    }

    /// Drains every remaining sample currently buffered (used when stopping a
    /// recording so the tail arriving right before `trigger_stop` is never lost).
    pub fn drain_remaining_samples(&self) -> Vec<f32> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.samples.drain(..).collect()
    }

    /// Clears queued audio only when idle (not recording or burst-armed) so
    /// already-received speech before a mid-take socket drop is preserved.
    pub fn clear_if_idle(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.is_burst_mode_locked(&mut inner) {
            inner.samples.clear();
        }
    }

    /// Clears all queued audio unconditionally (for example on explicit mute).
    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.samples.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .samples
            .len()
    }
}

impl Default for AudioRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_i16le_to_f32_and_pops_frame() {
        let buf = AudioRingBuffer::new();
        let mut bytes = Vec::with_capacity(FRAME_SAMPLES_48K * 2);
        for i in 0..FRAME_SAMPLES_48K {
            let sample: i16 = if i % 2 == 0 { 16384 } else { -16384 };
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        buf.push_pcm_i16le(&bytes);

        let mut out = [0.0f32; FRAME_SAMPLES_48K];
        buf.pop_frame_or_silence(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);

        // Next pop with empty buffer yields silence.
        buf.pop_frame_or_silence(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn idle_clock_drift_guard_trims_to_target_depth() {
        let buf = AudioRingBuffer::new();
        // Push 100 ms (4800 samples) while idle -> exceeds 80 ms ceiling (3840).
        let bytes = vec![0u8; 4800 * 2];
        buf.push_pcm_i16le(&bytes);
        assert_eq!(buf.len(), TARGET_BUFFER_SAMPLES);
    }

    #[test]
    fn recording_mode_preserves_multi_second_tcp_recovery_burst() {
        let buf = AudioRingBuffer::new();
        buf.set_recording(true);

        // Push 4.0 seconds (200 frames = 192,000 samples) as a single burst.
        let total_samples = SAMPLE_RATE_48K * 4;
        let mut bytes = Vec::with_capacity(total_samples * 2);
        for i in 0..total_samples {
            let sample = ((i % 1000) as i16) * 10;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        buf.push_pcm_i16le(&bytes);
        assert_eq!(buf.len(), total_samples);

        // Verify oldest sample (0) is intact — nothing was discarded.
        let mut frame = [0.0f32; FRAME_SAMPLES_48K];
        assert!(buf.try_pop_frame(&mut frame));
        assert!((frame[0] - 0.0).abs() < 1e-6);
        assert!((frame[1] - (10.0 / 32768.0)).abs() < 1e-6);

        // Stopping trims excess back down to idle target depth.
        buf.set_recording(false);
        assert_eq!(buf.len(), TARGET_BUFFER_SAMPLES);
    }

    #[test]
    fn arm_recording_burst_and_clear_if_idle_protect_spooled_audio() {
        let buf = AudioRingBuffer::new();
        buf.arm_recording_burst();
        assert!(buf.is_burst_mode());

        // 1.5 seconds arriving right after trigger_start before recorder.start().
        let bytes = vec![0u8; (SAMPLE_RATE_48K + SAMPLE_RATE_48K / 2) * 2];
        buf.push_pcm_i16le(&bytes);
        assert_eq!(buf.len(), SAMPLE_RATE_48K + SAMPLE_RATE_48K / 2);

        // Mid-take disconnect must not erase already-buffered speech.
        buf.clear_if_idle();
        assert_eq!(buf.len(), SAMPLE_RATE_48K + SAMPLE_RATE_48K / 2);

        // Drain all remaining samples on stop.
        let drained = buf.drain_remaining_samples();
        assert_eq!(drained.len(), SAMPLE_RATE_48K + SAMPLE_RATE_48K / 2);
        assert_eq!(buf.len(), 0);

        // Back to idle -> clear_if_idle clears cleanly.
        buf.set_recording(false);
        buf.push_pcm_i16le(&vec![0u8; FRAME_SAMPLES_48K * 2]);
        assert_eq!(buf.len(), FRAME_SAMPLES_48K);
        buf.clear_if_idle();
        assert_eq!(buf.len(), 0);
    }
}
