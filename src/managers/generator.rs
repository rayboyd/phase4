//! [`Generator::spawn`] starts a background thread that produces a continuous
//! sine wave and pushes it to the same ringbuf producer that the hardware
//! audio stream would use, making the rest of the pipeline fully operational
//! without audio hardware attached.
//!
//! Two signal modes are supported, a fixed-frequency tone controlled by
//! [`TestSignal::FixedTone`] and a logarithmic sine sweep driven by a sine LFO at
//! [`TestSignal::Sweep`] Hz that scans from 20 Hz to just below the Nyquist frequency
//! (0.45 * sample rate), so the sweep ceiling stays clear of aliasing.
//! Output amplitude is fixed at `AMPLITUDE`.

use crate::app::AppState;
use crate::config::{TestSignal, CALIBRATION_FREQUENCY_CEILING_RATIO};
use crate::managers::audio::Specs;
use ringbuf::traits::Producer;
use std::f64::consts::TAU;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Produces a synthetic test signal in place of hardware audio input.
pub struct Generator;

/// Calibration signal peak, about -12 dBFS, leaving headroom below full scale.
const AMPLITUDE: f32 = 0.25;

/// Audio produced per loop iteration, matching the analyser's chunk size.
const CHUNK_MS: u32 = 10;

/// Fills `buffer` with a sine-wave signal and returns the updated oscillator
/// state as `(phase, lfo_phase)`.
///
/// This is the inner generation loop extracted as a pure function for
/// testability. No I/O, no timing, no threading.
fn fill_buffer(
    buffer: &mut [f32],
    mut phase: f32,
    mut lfo_phase: f64,
    signal: TestSignal,
    sample_rate: u32,
    channels: u16,
) -> (f32, f64) {
    let chunk_size = buffer.len();
    let sweep_ceiling = CALIBRATION_FREQUENCY_CEILING_RATIO * sample_rate as f32;

    for i in (0..chunk_size).step_by(channels as usize) {
        // Calculate the current frequency.
        let current_freq = match signal {
            TestSignal::Sweep(lfo_rate) => {
                // A sine wave LFO that oscillates between 0.0 and 1.0.
                let lfo_val = ((lfo_phase * TAU).sin() * 0.5 + 0.5) as f32;
                // Slow sweeps can advance by less than one f32 unit at half a cycle.
                lfo_phase = (lfo_phase + f64::from(lfo_rate) / f64::from(sample_rate)) % 1.0;

                // Logarithmic sweep from 20 Hz up to just below Nyquist.
                20.0 * (sweep_ceiling / 20.0f32).powf(lfo_val)
            }
            TestSignal::FixedTone(hz) => hz,
        };

        // Advance the primary audio sine wave.
        let phase_inc = std::f64::consts::TAU * f64::from(current_freq) / f64::from(sample_rate);
        let sample = phase.sin() * AMPLITUDE;
        phase = (f64::from(phase) + phase_inc).rem_euclid(std::f64::consts::TAU) as f32;

        // Write to all channels.
        for ch in 0..channels as usize {
            buffer[i + ch] = sample;
        }
    }

    (phase, lfo_phase)
}

impl Generator {
    /// Spawns the signal generator on a background thread.
    ///
    /// # Panics
    ///
    /// Panics if the OS thread cannot be spawned.
    pub fn spawn<P>(
        signal: TestSignal,
        specs: Specs,
        mut analyse_tx: P,
        state: Arc<AppState>,
    ) -> JoinHandle<()>
    where
        P: Producer<Item = f32> + Send + 'static,
    {
        thread::Builder::new()
            .name("generator".into())
            .spawn(move || {
                let mut phase = 0.0f32;
                let mut lfo_phase = 0.0f64;

                let chunk_duration = Duration::from_millis(u64::from(CHUNK_MS));
                let mut buffer = vec![0.0f32; specs.frame_aligned_samples_for_ms(CHUNK_MS)];
                let channels = specs.channels as usize;
                let mut deadline = Instant::now() + chunk_duration;

                while state.keep_running.load(Ordering::Acquire) {
                    (phase, lfo_phase) = fill_buffer(
                        &mut buffer,
                        phase,
                        lfo_phase,
                        signal,
                        specs.sample_rate,
                        specs.channels,
                    );

                    // Intentionally lossy, this is just a test signal, but only
                    // whole frames are committed. A torn frame in a full ring
                    // would rotate the analyser's channel alignment (see the
                    // audio module docs).
                    let writable = analyse_tx.vacant_len() / channels * channels;
                    let n = buffer.len().min(writable);
                    let _ = analyse_tx.push_slice(&buffer[..n]);

                    // Sleep only the remaining time until the next deadline to absorb
                    // scheduling jitter and keep the long-term sample rate accurate.
                    let now = Instant::now();
                    if let Some(remaining) = deadline.checked_duration_since(now) {
                        thread::sleep(remaining);
                    }
                    deadline += chunk_duration;
                }
            })
            .expect("failed to spawn generator thread")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_sweep_keeps_advancing_past_half_a_cycle() {
        let rate = 0.001_f32;
        let sample_rate = crate::config::CALIBRATION_SAMPLE_RATE_HZ;
        let mut samples = [0.0; 441];
        let (_, phase) = fill_buffer(
            &mut samples,
            0.0,
            0.5,
            TestSignal::Sweep(rate),
            sample_rate,
            1,
        );
        let expected = 0.5 + samples.len() as f64 * f64::from(rate) / f64::from(sample_rate);
        assert!((phase - expected).abs() < 1e-12);
    }

    #[test]
    fn largest_finite_tone_frequency_keeps_generator_state_finite() {
        let mut buffer = [0.0; 2];
        let (phase, lfo_phase) = fill_buffer(
            &mut buffer,
            0.0,
            0.0,
            TestSignal::FixedTone(f32::MAX),
            crate::config::CALIBRATION_SAMPLE_RATE_HZ,
            2,
        );

        assert!(phase.is_finite());
        assert!(lfo_phase.is_finite());
        assert!(buffer.iter().all(|sample| sample.is_finite()));
    }

    /// Generates several chunks of a 1000 Hz tone at 48 kHz and verifies the
    /// frequency by counting zero crossings. A sine wave at frequency f has
    /// 2*f zero crossings per second. We allow 0.5% tolerance.
    #[test]
    fn tone_frequency_accuracy() {
        let sample_rate: u32 = 48_000;
        let channels: u16 = 1;
        let test_hz = 1000.0f32;
        let chunk_size = (sample_rate as usize * channels as usize * 10) / 1000;
        let num_chunks = 100;

        let mut buffer = vec![0.0f32; chunk_size];
        let mut phase = 0.0f32;
        let lfo_phase = 0.0f64;

        let mut total_crossings: usize = 0;
        let mut total_samples: usize = 0;
        let mut prev_sample = 0.0f32;

        for chunk_idx in 0..num_chunks {
            let (new_phase, _) = fill_buffer(
                &mut buffer,
                phase,
                lfo_phase,
                TestSignal::FixedTone(test_hz),
                sample_rate,
                channels,
            );
            phase = new_phase;

            for (i, &sample) in buffer.iter().enumerate() {
                // Skip the very first sample of the very first chunk (no previous value).
                if chunk_idx == 0 && i == 0 {
                    prev_sample = sample;
                    continue;
                }
                if (prev_sample < 0.0 && sample >= 0.0) || (prev_sample >= 0.0 && sample < 0.0) {
                    total_crossings += 1;
                }
                prev_sample = sample;
            }

            total_samples += chunk_size;
        }

        // A sine at f Hz has 2*f crossings per second.
        let duration_secs = total_samples as f64 / f64::from(sample_rate);
        let measured_freq = total_crossings as f64 / (2.0 * duration_secs);
        let tolerance = 0.005 * f64::from(test_hz);

        assert!(
            (measured_freq - f64::from(test_hz)).abs() < tolerance,
            "expected {test_hz}Hz, measured {measured_freq:.2}Hz (tolerance {tolerance:.2}Hz)",
        );
    }

    /// Generates many chunks of a fixed-frequency tone and asserts that no
    /// sample exceeds `AMPLITUDE` in absolute value. A breach would indicate
    /// the generator is producing a signal that could clip downstream
    /// integer-format converters.
    #[test]
    fn amplitude_ceiling() {
        let sample_rate: u32 = 48_000;
        let channels: u16 = 2;
        let test_hz = 1000.0f32;
        let chunk_size = (sample_rate as usize * channels as usize * 10) / 1000;
        let num_chunks = 200;

        let mut buffer = vec![0.0f32; chunk_size];
        let mut phase = 0.0f32;
        let lfo_phase = 0.0f64;
        let mut peak = 0.0f32;

        for _ in 0..num_chunks {
            let (new_phase, _) = fill_buffer(
                &mut buffer,
                phase,
                lfo_phase,
                TestSignal::FixedTone(test_hz),
                sample_rate,
                channels,
            );
            phase = new_phase;

            for &sample in &buffer {
                let abs = sample.abs();
                if abs > peak {
                    peak = abs;
                }
            }
        }

        assert!(
            peak <= AMPLITUDE,
            "peak {peak} exceeds AMPLITUDE {AMPLITUDE}",
        );
    }

    /// Runs the sweep generator for one full LFO period, estimates
    /// instantaneous frequency from positive-going zero-crossing intervals,
    /// and asserts every measured frequency lies within [20 Hz, 0.45 * `sample_rate`].
    #[test]
    fn sweep_bounds() {
        let sample_rate: u32 = 48_000;
        let channels: u16 = 1;
        let lfo_rate = 0.5f32;
        let sweep_floor = 20.0f64;
        let sweep_ceiling = f64::from(sample_rate) * 0.45;

        // One full LFO period at 0.5 Hz is 2 seconds (200 chunks at 10 ms).
        let chunk_size = (sample_rate as usize * channels as usize * 10) / 1000;
        let num_chunks = 200;

        let mut buffer = vec![0.0f32; chunk_size];
        let mut phase = 0.0f32;
        let mut lfo_phase = 0.0f64;

        // Track positive-going zero crossings across all chunks.
        let mut prev_sample = 0.0f32;
        let mut prev_crossing_pos: Option<usize> = None;
        let mut min_freq = f64::MAX;
        let mut max_freq = 0.0f64;
        let mut global_sample_idx: usize = 0;
        let mut crossing_count: usize = 0;

        for chunk_idx in 0..num_chunks {
            let (new_phase, new_lfo) = fill_buffer(
                &mut buffer,
                phase,
                lfo_phase,
                TestSignal::Sweep(lfo_rate),
                sample_rate,
                channels,
            );
            phase = new_phase;
            lfo_phase = new_lfo;

            for (i, &sample) in buffer.iter().enumerate() {
                if chunk_idx == 0 && i == 0 {
                    prev_sample = sample;
                    global_sample_idx += 1;
                    continue;
                }

                // Detect positive-going zero crossing.
                if prev_sample < 0.0 && sample >= 0.0 {
                    if let Some(prev_pos) = prev_crossing_pos {
                        let period_samples = global_sample_idx - prev_pos;
                        let freq = f64::from(sample_rate) / period_samples as f64;
                        if freq < min_freq {
                            min_freq = freq;
                        }
                        if freq > max_freq {
                            max_freq = freq;
                        }
                        crossing_count += 1;
                    }
                    prev_crossing_pos = Some(global_sample_idx);
                }

                prev_sample = sample;
                global_sample_idx += 1;
            }
        }

        assert!(
            crossing_count > 0,
            "no zero-crossing intervals were measured",
        );

        // The zero-crossing method quantises the period to integer samples.
        // At the sweep ceiling the true period is sample_rate / sweep_ceiling
        // (~2.22 samples at 48 kHz), but the method rounds down to the nearest
        // integer, inflating the measured frequency. The tightest correct upper
        // bound is sample_rate / floor(true_period).
        let quantised_ceiling =
            f64::from(sample_rate) / (f64::from(sample_rate) / sweep_ceiling).floor();
        let floor_tolerance = sweep_floor * 0.05;

        assert!(
            min_freq >= sweep_floor - floor_tolerance,
            "minimum measured frequency {min_freq:.1}Hz is below the 20 Hz floor",
        );
        assert!(
            max_freq <= quantised_ceiling,
            "maximum measured frequency {max_freq:.1}Hz exceeds \
             the quantised ceiling {quantised_ceiling:.0}Hz",
        );
    }
}
