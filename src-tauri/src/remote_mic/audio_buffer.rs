use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Incoming audio sample rate from the phone (48 kHz mono).
pub const SAMPLE_RATE_48K: usize = 48_000;
/// One 20 ms frame at 48 kHz mono.
pub const FRAME_SAMPLES_48K: usize = 960;
/// Most audio kept while recording or about to (12 seconds, ~2.3 MB), so that
/// what the phone held back during an outage arrives in full.
pub const MAX_BUFFER_SAMPLES: usize = SAMPLE_RATE_48K * 12;
/// How long audio is kept after the phone's start trigger, until the recording
/// begins. It can take a while if Handy is still busy with the last dictation.
const ARM_TTL: Duration = Duration::from_secs(30);
/// The same, once the phone has said stop: Handy may not have caught up yet.
const ARM_TTL_AFTER_STOP: Duration = Duration::from_secs(5);

struct BufferInner {
    samples: VecDeque<f32>,
    armed_until: Option<Instant>,
}

/// Holds 48 kHz mono `f32` samples between the network and the recording.
///
/// Only takes audio while recording, or while armed for a recording the phone
/// has just asked for. Anything else is discarded.
pub struct AudioRingBuffer {
    inner: Mutex<BufferInner>,
    recording: AtomicBool,
}

impl AudioRingBuffer {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BufferInner {
                samples: VecDeque::new(),
                armed_until: None,
            }),
            recording: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BufferInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_burst_mode_locked(&self, inner: &BufferInner) -> bool {
        self.recording.load(Ordering::Acquire)
            || inner.armed_until.is_some_and(|t| Instant::now() < t)
    }

    /// Starts keeping audio because the phone asked for a recording, which
    /// takes a moment to begin.
    pub fn arm(&self) {
        self.lock().armed_until = Some(Instant::now() + ARM_TTL);
    }

    /// The phone's dictation is over. If its recording still hasn't begun,
    /// waits a little longer for it.
    pub fn arm_briefly(&self) {
        let mut inner = self.lock();
        let limit = Instant::now() + ARM_TTL_AFTER_STOP;
        inner.armed_until = inner.armed_until.map(|t| t.min(limit));
    }

    /// Begins or ends a recording. It begins with whatever arrived while
    /// armed, and never with leftovers from an earlier one.
    pub fn set_recording(&self, active: bool) {
        let mut inner = self.lock();
        if active {
            if !self.is_burst_mode_locked(&inner) {
                inner.samples.clear();
            }
            inner.armed_until = None;
        } else {
            // Stays armed if the phone has already asked for the next one.
            inner.samples.clear();
        }
        self.recording.store(active, Ordering::Release);
    }

    /// Returns `true` when either recording or armed for an imminent start.
    pub fn is_burst_mode(&self) -> bool {
        self.is_burst_mode_locked(&self.lock())
    }

    /// Appends signed 16-bit little-endian PCM bytes (`i16le`) converted to
    /// normalized `f32` samples in `[-1.0, 1.0)`.
    pub fn push_pcm_i16le(&self, bytes: &[u8]) {
        let mut inner = self.lock();
        if !self.is_burst_mode_locked(&inner) {
            return;
        }
        for chunk in bytes.as_chunks::<2>().0 {
            let sample = i16::from_le_bytes(*chunk);
            inner.samples.push_back(f32::from(sample) / 32768.0);
        }
        let excess = inner.samples.len().saturating_sub(MAX_BUFFER_SAMPLES);
        inner.samples.drain(..excess);
    }

    /// Pops one 20 ms (`960`-sample) 48 kHz frame into `out` if available.
    /// Returns `false` without mutating `out` when fewer than `960` samples are
    /// currently buffered.
    pub fn try_pop_frame(&self, out: &mut [f32; FRAME_SAMPLES_48K]) -> bool {
        let mut inner = self.lock();
        if inner.samples.len() < FRAME_SAMPLES_48K {
            return false;
        }
        for slot in out.iter_mut() {
            *slot = inner.samples.pop_front().unwrap_or(0.0);
        }
        true
    }

    /// Drains every remaining sample currently buffered (used when stopping a
    /// recording so the tail arriving right before the stop is never lost).
    pub fn drain_remaining_samples(&self) -> Vec<f32> {
        self.lock().samples.drain(..).collect()
    }

    /// Clears queued audio unless recording or armed, so already-received
    /// speech before a mid-take socket drop is preserved.
    pub fn clear_if_idle(&self) {
        let mut inner = self.lock();
        if !self.is_burst_mode_locked(&inner) {
            inner.samples.clear();
        }
    }

    /// Clears all queued audio unconditionally (for example on explicit mute).
    pub fn clear(&self) {
        self.lock().samples.clear();
    }

    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.lock().samples.len()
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

    fn pcm(samples: usize) -> Vec<u8> {
        vec![1u8; samples * 2]
    }

    #[test]
    fn converts_i16le_to_f32_and_pops_frame() {
        let buf = AudioRingBuffer::new();
        buf.set_recording(true);
        let mut bytes = Vec::with_capacity(FRAME_SAMPLES_48K * 2);
        for i in 0..FRAME_SAMPLES_48K {
            let sample: i16 = if i % 2 == 0 { 16384 } else { -16384 };
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        buf.push_pcm_i16le(&bytes);

        let mut out = [0.0f32; FRAME_SAMPLES_48K];
        assert!(buf.try_pop_frame(&mut out));
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);
        assert!(!buf.try_pop_frame(&mut out));
    }

    #[test]
    fn audio_outside_a_dictation_is_discarded() {
        let buf = AudioRingBuffer::new();
        buf.push_pcm_i16le(&pcm(4800));
        assert_eq!(buf.buffered(), 0);

        buf.set_recording(true);
        buf.push_pcm_i16le(&pcm(4800));
        assert_eq!(buf.buffered(), 4800);

        // The tail of this take must not turn up in the next one.
        buf.set_recording(false);
        buf.push_pcm_i16le(&pcm(4800));
        assert_eq!(buf.buffered(), 0);
        buf.set_recording(true);
        assert_eq!(buf.buffered(), 0);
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
        assert_eq!(buf.buffered(), total_samples);

        // Verify oldest sample (0) is intact — nothing was discarded.
        let mut frame = [0.0f32; FRAME_SAMPLES_48K];
        assert!(buf.try_pop_frame(&mut frame));
        assert!((frame[0] - 0.0).abs() < 1e-6);
        assert!((frame[1] - (10.0 / 32768.0)).abs() < 1e-6);
    }

    #[test]
    fn keeps_at_most_the_last_12_seconds() {
        let buf = AudioRingBuffer::new();
        buf.set_recording(true);
        buf.push_pcm_i16le(&pcm(MAX_BUFFER_SAMPLES + 10));
        assert_eq!(buf.buffered(), MAX_BUFFER_SAMPLES);
    }

    #[test]
    fn audio_arriving_before_the_recording_begins_is_kept() {
        let buf = AudioRingBuffer::new();
        buf.arm();
        assert!(buf.is_burst_mode());

        // 1.5 seconds arriving right after trigger_start, before the recording.
        let early = SAMPLE_RATE_48K + SAMPLE_RATE_48K / 2;
        buf.push_pcm_i16le(&pcm(early));
        // Neither a short dictation nor a dropped connection may erase it.
        buf.arm_briefly();
        buf.clear_if_idle();
        buf.set_recording(true);
        assert_eq!(buf.drain_remaining_samples().len(), early);
        assert_eq!(buf.buffered(), 0);
    }

    #[test]
    fn the_next_dictation_can_be_asked_for_before_this_one_ends() {
        let buf = AudioRingBuffer::new();
        buf.set_recording(true);
        buf.arm();
        buf.set_recording(false);
        buf.push_pcm_i16le(&pcm(960));
        buf.set_recording(true);
        assert_eq!(buf.buffered(), 960);
    }

    #[test]
    fn leftovers_of_a_recording_that_never_began_are_dropped() {
        let buf = AudioRingBuffer::new();
        buf.arm();
        buf.push_pcm_i16le(&pcm(960));
        buf.lock().armed_until = Some(Instant::now());
        buf.set_recording(true);
        assert_eq!(buf.buffered(), 0);
    }
}
