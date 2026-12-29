//! [`Processor`] spawns a background thread that drains the analyse ringbuf in
//! chunks of up to `CHUNK_SIZE_MS` milliseconds, runs per-channel peak
//! measurement and vocoder envelope analysis, then publishes the resulting
//! [`crate::dsp::RawPayload`] via a [`tokio::sync::watch`] channel.
//!
//! The thread asks for `ANALYSER_THREAD_PRIORITY` so the OS does not starve
//! it. If the OS refuses, it runs at default priority. [`no_denormals()`]
//! flushes subnormal values, which on x86 otherwise trigger a microcode
//! assist per operation once the filters decay into silence. The `x86_64`
//! compiler-contract risk of that guard is accepted and covered by
//! `tests/denormals.rs`. See `docs/denormals.md`.

use super::audio::Specs;
use crate::app::AppState;
use crate::config::VocoderConfig;
use crate::dsp::{RawPayload, VocoderAnalyser};
use no_denormals::no_denormals;
use ringbuf::traits::Consumer;
use std::sync::{atomic::Ordering, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use thread_priority::{set_current_thread_priority, ThreadPriority, ThreadPriorityValue};
use tokio::sync::watch;

/// The maximum chunk of audio processed in a single loop iteration.
const CHUNK_SIZE_MS: u32 = 10;

/// Thread sleep duration (ms) when the ringbuf is empty, avoids busy-waiting.
const IDLE_SLEEP_MS: u64 = 1;

/// The least time a peak stays in the published payload. Longer than one 60 Hz
/// frame, so a reader at that rate cannot miss a peak between two reads.
const PEAK_HOLD: Duration = Duration::from_millis(20);

/// Processor thread priority in the crate's cross-platform 0-99 scale.
const ANALYSER_THREAD_PRIORITY: u8 = 40;

/// Returns the peak absolute sample value for a single channel within an
/// interleaved audio buffer.
///
/// `channel` is the zero-based channel index and `channels` is the total
/// number of interleaved channels. The function strides through the buffer
/// at `channels` intervals starting from `channel`.
fn interleaved_peak(buffer: &[f32], channel: usize, channels: usize) -> f32 {
    let mut peak = 0.0f32;
    let mut i = channel;
    while i < buffer.len() {
        let abs_s = buffer[i].abs();
        if abs_s > peak && abs_s.is_finite() {
            peak = abs_s;
        }
        i += channels;
    }
    peak
}

/// Holds one channel's highest peak for at least [`PEAK_HOLD`], and under twice
/// that while chunks keep arriving.
///
/// Readers only see the latest payload, and a chunk can be a few samples long
/// when the hardware buffer is not a multiple of [`CHUNK_SIZE_MS`]. Time is
/// measured on the clock rather than in samples, because a large hardware
/// buffer delivers many milliseconds of audio at once.
struct PeakHold {
    /// When the current period began.
    started: Instant,

    /// The highest peak in the current period.
    current: f32,

    /// The highest peak in the period before it.
    previous: f32,
}

impl PeakHold {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            current: 0.0,
            previous: 0.0,
        }
    }

    /// Takes in a chunk's peak and returns the highest one still held.
    fn update(&mut self, peak: f32, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= PEAK_HOLD {
            // Everything in a period that ended this long ago has been held.
            self.previous = if elapsed >= PEAK_HOLD * 2 {
                0.0
            } else {
                self.current
            };
            self.current = 0.0;
            self.started = now;
        }
        self.current = self.current.max(peak);
        self.current.max(self.previous)
    }
}

/// Internal state for the analyser thread, owns the transfer buffer and DSP state.
struct State {
    /// Number of interleaved audio channels being analysed.
    channels: usize,

    /// Scratch buffer the analyser thread pops ringbuf samples into each iteration.
    /// Sized to a whole frame multiple so a full pop stays frame-aligned.
    transfer_buffer: Vec<f32>,

    /// Number of samples of a trailing partial frame carried over at the front
    /// of `transfer_buffer` from the previous chunk. Always less than
    /// `channels`. Selected-channel capture pushes samples one at a time, so
    /// a pop can end mid-frame. Carrying the remainder keeps every chunk
    /// frame-aligned.
    pending: usize,

    /// Pre-allocated payload buffer, reused every frame to avoid per-call heap allocation.
    /// Published via swap into the watch channel gives us no clones or allocations.
    frame_data: RawPayload,

    /// Publishes each frame's `RawPayload` to the mapper.
    raw_tx: watch::Sender<RawPayload>,

    /// One vocoder analyser per channel, same order as `channels`.
    analysers: Vec<VocoderAnalyser>,

    /// One peak hold per channel, same order as `channels`.
    peak_holds: Vec<PeakHold>,

    /// Whether the dropped-mapper warning has been logged. A watch receiver
    /// never comes back once dropped, so this latches, producing one line
    /// instead of one per analysis frame (~100 Hz) and matching the
    /// once-per-streak logging discipline used by the output workers.
    mapper_gone_logged: bool,
}

impl State {
    fn new(
        specs: Specs,
        raw_tx: watch::Sender<RawPayload>,
        vocoder_config: &VocoderConfig,
    ) -> Self {
        let channels = specs.channels as usize;
        let analysers: Vec<VocoderAnalyser> = (0..channels)
            .map(|_| VocoderAnalyser::new(specs.sample_rate, vocoder_config))
            .collect();
        let frame_data = RawPayload::new(channels);
        let now = Instant::now();
        let peak_holds = (0..channels).map(|_| PeakHold::new(now)).collect();

        Self {
            channels,
            transfer_buffer: vec![0.0f32; specs.frame_aligned_samples_for_ms(CHUNK_SIZE_MS)],
            pending: 0,
            frame_data,
            raw_tx,
            analysers,
            peak_holds,
            mapper_gone_logged: false,
        }
    }

    /// Absorbs `popped` new samples (appended after any carried partial
    /// frame), analyses the whole-frame prefix, and carries any trailing
    /// partial frame to the front of the buffer for the next chunk.
    fn process(&mut self, popped: usize) {
        let total = self.pending + popped;
        let aligned = total - (total % self.channels);

        if aligned > 0 {
            self.analyse(aligned);
        }

        self.transfer_buffer.copy_within(aligned..total, 0);
        self.pending = total - aligned;
    }

    /// Runs per-channel peak and vocoder analysis over the first `count`
    /// samples of the transfer buffer. `count` must be a frame multiple.
    fn analyse(&mut self, count: usize) {
        let active_buffer = &self.transfer_buffer[..count];
        let now = Instant::now();

        for ch in 0..self.channels {
            let peak = interleaved_peak(active_buffer, ch, self.channels);

            // Run the vocoder analysis for this channel.
            self.analysers[ch].process_interleaved(active_buffer, ch, self.channels);

            // Write directly into the pre-allocated payload.
            let out = &mut self.frame_data.channels[ch];
            out.peak = self.peak_holds[ch].update(peak, now);
            out.bins.copy_from_slice(self.analysers[ch].current_bins());
        }

        if self.raw_tx.is_closed() {
            if !self.mapper_gone_logged {
                log::warn!(
                    "Mapper receiver has dropped, analysis frames will be discarded from here on"
                );
                self.mapper_gone_logged = true;
            }
            return;
        }

        // Swap the frame into the watch channel in-place. Keep std::mem::take
        // and send_replace adjacent, adding an early return between them would
        // drop the reusable buffer and force a fresh allocation next frame.
        // frame_data retains the previous frame's buffer. This preserves Vec
        // capacity for reuse on the next iteration.
        self.frame_data = self
            .raw_tx
            .send_replace(std::mem::take(&mut self.frame_data));
    }
}

/// Owns the analyser thread, spawning a loop that drains audio samples and
/// publishing DSP results over the watch channel.
pub struct Processor {
    /// Vocoder configuration used to construct each channel's analyser.
    vocoder_config: VocoderConfig,
}

impl Processor {
    /// Creates a new `Processor`. Use [`spawn`] to start the background thread.
    ///
    /// [`spawn`]: Processor::spawn
    #[must_use]
    pub fn new(vocoder_config: VocoderConfig) -> Self {
        Self { vocoder_config }
    }

    /// Spawns the analyser background thread.
    ///
    /// The thread drains `consumer`, runs per-channel peak and vocoder envelope
    /// analysis on each available whole-frame chunk, and publishes the result
    /// to `raw_tx`. The thread exits when `keep_running` is cleared and the
    /// ringbuf is empty.
    ///
    /// # Panics
    ///
    /// Panics if the OS thread cannot be spawned.
    pub fn spawn<C>(
        self,
        mut consumer: C,
        raw_tx: watch::Sender<RawPayload>,
        specs: Specs,
        state: Arc<AppState>,
    ) -> JoinHandle<()>
    where
        C: Consumer<Item = f32> + Send + 'static,
    {
        thread::Builder::new()
            .name("analyser".into())
            .spawn(move || {
                // Priority mapping is policy-dependent on Unix. Failures are logged,
                // but analysis continues to run at the OS default priority.
                super::log_priority_result(set_current_thread_priority(
                    ThreadPriority::Crossplatform(
                        ThreadPriorityValue::try_from(ANALYSER_THREAD_PRIORITY)
                            .expect("valid priority"),
                    ),
                ));

                let mut dsp_state = State::new(specs, raw_tx, &self.vocoder_config);

                // Flush subnormals for the whole DSP loop. Near-silent input
                // drives the filter state subnormal and x86 handles each such
                // multiply with a slow assist. Nothing else on this thread relies on
                // subnormal behaviour. See docs/denormals.md for the accepted
                // compiler-contract risk.
                unsafe {
                    no_denormals(|| {
                        while state.keep_running.load(Ordering::Acquire) || !consumer.is_empty() {
                            // Drain the ringbuf, or sleep briefly when empty to avoid  spinning the CPU
                            // with nothing to process. New samples land after any carried
                            // partial frame so processing stays frame-aligned.
                            let samples = consumer
                                .pop_slice(&mut dsp_state.transfer_buffer[dsp_state.pending..]);
                            if samples > 0 {
                                dsp_state.process(samples);
                            } else if state.keep_running.load(Ordering::Acquire) {
                                // A short wait limits idle latency without adding a signal,
                                // lock or allocation to the realtime audio callback.
                                thread::sleep(Duration::from_millis(IDLE_SLEEP_MS));
                            }
                        }
                    });
                }
            })
            .expect("failed to spawn analyser thread")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::audio::Input;
    use ringbuf::traits::{Observer, Producer};

    const UPDATE_TIMEOUT: Duration = Duration::from_secs(1);
    const IDLE_SETTLE: Duration = Duration::from_millis(5);

    #[tokio::test]
    #[allow(clippy::float_cmp)]
    async fn incomplete_frame_is_completed_after_the_analyser_is_idle() {
        let specs = Specs {
            sample_rate: 48_000,
            channels: 2,
        };
        let (mut producer, consumer) = Input::create_audio_buffer_pair(specs, CHUNK_SIZE_MS);
        let (raw_tx, mut raw_rx) = watch::channel(RawPayload::new(2));
        let state = Arc::new(AppState::new());
        let handle = Processor::new(VocoderConfig::default()).spawn(
            consumer,
            raw_tx,
            specs,
            Arc::clone(&state),
        );

        producer
            .try_push(0.25)
            .expect("buffer must accept the first sample");
        let first_sample_consumed = tokio::time::timeout(UPDATE_TIMEOUT, async {
            while !producer.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        tokio::time::sleep(IDLE_SETTLE).await;
        let premature_update = raw_rx.has_changed();
        producer
            .try_push(0.75)
            .expect("buffer must accept the second sample");

        let update = tokio::time::timeout(UPDATE_TIMEOUT, raw_rx.changed()).await;
        state.keep_running.store(false, Ordering::Release);
        handle.join().expect("analyser must shut down");
        first_sample_consumed.expect("analyser must consume the first sample");
        assert!(!premature_update.expect("analyser must stay connected"));
        update
            .expect("analyser must publish the completed frame")
            .expect("analyser must stay connected");
        let payload = raw_rx.borrow_and_update();
        assert_eq!(payload.channels[0].peak, 0.25);
        assert_eq!(payload.channels[1].peak, 0.75);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn shutdown_drains_audio_already_in_the_ring() {
        let specs = Specs {
            sample_rate: 48_000,
            channels: 2,
        };
        let (mut producer, consumer) = Input::create_audio_buffer_pair(specs, CHUNK_SIZE_MS);
        let (raw_tx, raw_rx) = watch::channel(RawPayload::new(2));
        let state = Arc::new(AppState::new());
        assert_eq!(producer.push_slice(&[0.375, 0.875]), 2);
        state.keep_running.store(false, Ordering::Release);
        // The analyser may not be scheduled until after shutdown is requested.
        let handle = Processor::new(VocoderConfig::default()).spawn(
            consumer,
            raw_tx,
            specs,
            Arc::clone(&state),
        );
        handle.join().expect("analyser must drain and shut down");
        let payload = raw_rx.borrow();
        assert_eq!(payload.channels[0].peak, 0.375);
        assert_eq!(payload.channels[1].peak, 0.875);
    }

    fn make_state(channels: u16) -> (State, watch::Receiver<RawPayload>) {
        let specs = Specs {
            sample_rate: 48_000,
            channels,
        };
        let (tx, rx) = watch::channel(RawPayload::new(channels as usize));
        let state = State::new(specs, tx, &VocoderConfig::default());
        (state, rx)
    }

    // A chunk ending mid-frame must not rotate channel alignment. The partial
    // frame is carried, and the next chunk's samples continue from it.
    #[test]
    #[allow(clippy::float_cmp)]
    fn process_carries_partial_frames_across_chunks() {
        let (mut state, rx) = make_state(2);

        // Stereo stream with constant per-channel levels, L=0.25 and R=0.75.
        // The first chunk delivers 3 samples, one whole frame plus a dangling L.
        state.transfer_buffer[..3].copy_from_slice(&[0.25, 0.75, 0.25]);
        state.process(3);
        assert_eq!(state.pending, 1);
        assert_eq!(state.transfer_buffer[0], 0.25);

        // Second chunk delivers the matching R plus one more frame, appended
        // after the carried sample as the analyser loop does.
        state.transfer_buffer[1..4].copy_from_slice(&[0.75, 0.25, 0.75]);
        state.process(3);
        assert_eq!(state.pending, 0);

        // Without the carry, the second chunk would be read R-first and the
        // channels would swap, making the L peak report 0.75.
        let payload = rx.borrow();
        assert_eq!(payload.channels[0].peak, 0.25);
        assert_eq!(payload.channels[1].peak, 0.75);
    }

    // A chunk smaller than one frame is carried in full and analysed only
    // once enough samples arrive to complete a frame.
    #[test]
    #[allow(clippy::float_cmp)]
    fn process_holds_back_sub_frame_chunks() {
        let (mut state, rx) = make_state(2);

        state.transfer_buffer[0] = 0.5;
        state.process(1);
        assert_eq!(state.pending, 1);
        // Nothing has been analysed yet, so the published payload is still the zeroed seed.
        assert_eq!(rx.borrow().channels[0].peak, 0.0);

        state.transfer_buffer[1] = 0.9;
        state.process(1);
        assert_eq!(state.pending, 0);
        assert_eq!(rx.borrow().channels[0].peak, 0.5);
        assert_eq!(rx.borrow().channels[1].peak, 0.9);
    }

    // A 512-sample hardware buffer at 48 kHz splits into 480 and 32 samples.
    // Readers only see what the second one publishes.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_peak_survives_the_short_chunk_that_follows_it() {
        let (mut state, rx) = make_state(2);
        state.transfer_buffer[..4].copy_from_slice(&[0.9, 0.1, 0.0, 0.0]);
        state.process(4);
        state.transfer_buffer[..2].copy_from_slice(&[0.2, 0.3]);
        state.process(2);
        let payload = rx.borrow();
        assert_eq!(payload.channels[0].peak, 0.9);
        assert_eq!(payload.channels[1].peak, 0.3);
    }

    // The worst case is a peak that lands as a period ends.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_peak_is_held_for_a_whole_60_hz_frame_wherever_it_lands() {
        const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 60);
        let start = Instant::now();
        for landed_ms in 0..60 {
            let mut hold = PeakHold::new(start);
            for elapsed_ms in 0..200 {
                let now = start + Duration::from_millis(elapsed_ms);
                let reading = hold.update(if elapsed_ms == landed_ms { 1.0 } else { 0.1 }, now);
                if elapsed_ms < landed_ms {
                    continue;
                }
                let age = Duration::from_millis(elapsed_ms - landed_ms);
                if age <= FRAME {
                    assert_eq!(reading, 1.0, "lost {age:?} after landing at {landed_ms} ms");
                } else if age >= PEAK_HOLD * 2 {
                    assert_eq!(
                        reading, 0.1,
                        "still held {age:?} after landing at {landed_ms} ms"
                    );
                }
            }
        }
    }

    // Hardware buffers longer than the hold arrive in bursts. A peak from the
    // last one has been published since, so it must not linger into the next.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_peak_does_not_outlive_a_long_hardware_buffer() {
        let start = Instant::now();
        let mut hold = PeakHold::new(start);
        assert_eq!(hold.update(1.0, start), 1.0);
        assert_eq!(hold.update(0.2, start), 1.0);
        assert_eq!(hold.update(0.2, start + PEAK_HOLD * 2), 0.2);
    }

    // The transfer buffer is frame-aligned even at rates where a 10 ms chunk
    // is not. 22050 Hz stereo yields 441 samples, which must round up to 442.
    #[test]
    fn transfer_buffer_is_a_whole_frame_multiple() {
        let specs = Specs {
            sample_rate: 22_050,
            channels: 2,
        };
        let (tx, _rx) = watch::channel(RawPayload::new(2));
        let state = State::new(specs, tx, &VocoderConfig::default());
        assert_eq!(state.transfer_buffer.len() % 2, 0);
        assert_eq!(state.transfer_buffer.len(), 442);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_ignores_non_finite_samples_and_preserves_other_channels() {
        let buffer = [f32::INFINITY, 0.5, 0.25, f32::NAN, f32::NEG_INFINITY, 0.125];
        assert_eq!(interleaved_peak(&buffer, 0, 2), 0.25);
        assert_eq!(interleaved_peak(&buffer, 1, 2), 0.5);
        assert_eq!(interleaved_peak(&buffer[..1], 0, 1), 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_mono() {
        let buffer = [0.1, -0.5, 0.3, -0.2];
        assert_eq!(interleaved_peak(&buffer, 0, 1), 0.5);
    }

    // In a stereo buffer the channels are interleaved [L, R, L, R, ...].
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_stereo_channel_isolation() {
        //          L     R     L     R     L     R
        let buf = [0.1, -0.9, 0.5, -0.2, 0.3, 0.8];
        assert_eq!(interleaved_peak(&buf, 0, 2), 0.5); // L peak
        assert_eq!(interleaved_peak(&buf, 1, 2), 0.9); // R peak
    }

    // Negative values are measured by absolute value.
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_negative_values() {
        let buffer = [-0.7, 0.1, -0.3, 0.6];
        assert_eq!(interleaved_peak(&buffer, 0, 2), 0.7);
        assert_eq!(interleaved_peak(&buffer, 1, 2), 0.6);
    }

    // All-zero buffer returns zero peak.
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_silence() {
        let buffer = [0.0; 8];
        assert_eq!(interleaved_peak(&buffer, 0, 2), 0.0);
        assert_eq!(interleaved_peak(&buffer, 1, 2), 0.0);
    }

    // Empty buffer returns zero peak.
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_empty_buffer() {
        let buffer: [f32; 0] = [];
        assert_eq!(interleaved_peak(&buffer, 0, 1), 0.0);
    }

    // With three channels, a stride of 3 reaches only the correct samples.
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_three_channels() {
        //          0     1     2     0     1     2
        let buf = [0.1, 0.2, 0.9, 0.8, 0.3, 0.4];
        assert_eq!(interleaved_peak(&buf, 0, 3), 0.8);
        assert_eq!(interleaved_peak(&buf, 1, 3), 0.3);
        assert_eq!(interleaved_peak(&buf, 2, 3), 0.9);
    }

    // Single sample per channel (one frame, two channels).
    #[test]
    #[allow(clippy::float_cmp)]
    fn peak_single_frame() {
        let buf = [0.42, -0.73];
        assert_eq!(interleaved_peak(&buf, 0, 2), 0.42);
        assert_eq!(interleaved_peak(&buf, 1, 2), 0.73);
    }
}
