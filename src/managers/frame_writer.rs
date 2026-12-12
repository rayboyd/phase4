//! [`FrameWriter`] publishes every analysis snapshot into the frame region
//! the XPC service shares with its client.
//!
//! It reads the analyser's [`RawPayload`] watch channel directly, so each
//! snapshot reaches the region about every 10 ms, independent of the
//! mapper's 60 Hz display timer. The MIDI fields come from `AppState` values
//! that nothing clears, so a reader that skips frames loses no steps.

use crate::app::AppState;
use crate::dsp::RawPayload;
use crate::frames::{uptime_raw_ns, FrameMidi, FrameRegion, READ_ATTEMPTS};
use std::sync::{
    atomic::{fence, Ordering},
    Arc,
};
use std::thread::JoinHandle;
use tokio::sync::watch;

/// Copies each `RawPayload` snapshot and the MIDI state into a frame region.
pub struct FrameWriter;

impl FrameWriter {
    /// Spawns the frame writer on a dedicated thread through
    /// `spawn_async_worker`.
    ///
    /// # Panics
    ///
    /// Panics if the OS thread cannot be spawned or its runtime cannot be built.
    pub fn spawn(
        raw_rx: watch::Receiver<RawPayload>,
        region: Arc<FrameRegion>,
        state: Arc<AppState>,
        step_timestamps: bool,
    ) -> JoinHandle<()> {
        super::spawn_async_worker(
            "frame-writer",
            Self::run(raw_rx, region, state, step_timestamps),
        )
    }

    async fn run(
        mut raw_rx: watch::Receiver<RawPayload>,
        region: Arc<FrameRegion>,
        state: Arc<AppState>,
        step_timestamps: bool,
    ) {
        let mut rejection_logged = false;
        let mut midi = FrameMidi::default();

        while state.keep_running.load(Ordering::Acquire) {
            if raw_rx.changed().await.is_err() {
                log::info!("- Analyser channel closed, frame writer exiting");
                return;
            }

            let raw = raw_rx.borrow_and_update();
            if raw.channels.is_empty() {
                continue;
            }

            // Keep the previous coherent reading if MIDI changes during every
            // attempt. Audio publication must never wait for the MIDI thread.
            if let Some(snapshot) = midi_snapshot(&state, step_timestamps) {
                midi = snapshot;
            }
            let published = region.publish(&raw.channels, midi, uptime_raw_ns());
            drop(raw);

            if !published && !rejection_logged {
                log::warn!("A frame with a non-finite value was not published to the frame region");
                rejection_logged = true;
            }
        }
    }
}

/// The MIDI callback and test clock are mutually exclusive writers. The
/// outer frame lock protects the client, this one protects the source copy.
fn midi_snapshot(state: &AppState, step_timestamps: bool) -> Option<FrameMidi> {
    for _ in 0..READ_ATTEMPTS {
        let before = state.midi_sequence.load(Ordering::Acquire);
        if !before.is_multiple_of(2) {
            continue;
        }
        let midi = FrameMidi {
            steps: state.midi_steps.load(Ordering::Relaxed),
            step_ns: if step_timestamps {
                state.midi_step_ns.load(Ordering::Relaxed)
            } else {
                0
            },
            transport_count: state.midi_transport_count.load(Ordering::Relaxed),
            transport_last: u32::from(state.midi_transport_latest.load(Ordering::Relaxed)),
        };
        fence(Ordering::Acquire);
        if state.midi_sequence.load(Ordering::Relaxed) == before {
            return Some(midi);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_midi_update_is_never_published() {
        let state = AppState::new();
        state.midi_sequence.store(1, Ordering::Release);
        state.midi_step_ns.store(123, Ordering::Relaxed);
        assert_eq!(midi_snapshot(&state, true), None);
        state.midi_steps.store(1, Ordering::Relaxed);
        state.midi_sequence.store(2, Ordering::Release);
        let snapshot = midi_snapshot(&state, true).unwrap();
        assert_eq!((snapshot.steps, snapshot.step_ns), (1, 123));
        assert_eq!(midi_snapshot(&state, false).unwrap().step_ns, 0);
    }
}
