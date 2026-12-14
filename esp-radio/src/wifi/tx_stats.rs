//! How long the driver holds the frames the stack transmits, and how long the
//! stack waits for a free transmit slot.
//!
//! A frame is held from its hand-off to `esp_wifi_internal_tx` until the
//! driver's `tx_done` callback, delivered or given up. The callback names no
//! frame, so hand-offs and completions are paired in order: the same one-to-one
//! the in-flight counter rests on.
//!
//! Atomics only, and no logging: the callback runs in the Wi-Fi task, and a
//! measurement that costs time on the path it measures misreports it. Xtensa
//! has no 64-bit atomics, so times are `u32` microseconds within one window.

use core::sync::atomic::{
    AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};

use esp_hal::time::{Duration, Instant};

/// What the transmit path did since the previous [`take_tx_stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TxStats {
    /// Frames the driver completed, delivered or not.
    pub frames: u32,
    /// Frames the driver gave up after its retries.
    pub failed: u32,
    /// Hand-off to completion, summed over [`Self::frames`].
    pub hold_total: Duration,
    /// The longest hand-off to completion.
    pub hold_max: Duration,
    /// The longest wait for a free transmit slot.
    pub slot_wait_max: Duration,
}

impl TxStats {
    /// The mean hand-off to completion, zero without frames.
    pub fn hold_mean(&self) -> Duration {
        match self.frames {
            0 => Duration::ZERO,
            n => Duration::from_micros(self.hold_total.as_micros() / u64::from(n)),
        }
    }
}

/// Hand-off times of the frames in flight, indexed by a running count. Larger
/// than any transmit queue the driver accepts.
const RING: usize = 16;
static HANDED: [AtomicU32; RING] = [const { AtomicU32::new(0) }; RING];
static HEAD: AtomicU32 = AtomicU32::new(0);
static TAIL: AtomicU32 = AtomicU32::new(0);

static FRAMES: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicU32 = AtomicU32::new(0);
static HOLD_TOTAL_US: AtomicU32 = AtomicU32::new(0);
static HOLD_MAX_US: AtomicU32 = AtomicU32::new(0);
static SLOT_WAIT_MAX_US: AtomicU32 = AtomicU32::new(0);
/// When the stack first found every slot taken, with bit 0 set so that zero
/// means "not waiting".
static WAITING_SINCE: AtomicU32 = AtomicU32::new(0);

fn now_us() -> u32 {
    // Wraps after 71 minutes; every difference below is taken wrapping.
    Instant::now().duration_since_epoch().as_micros() as u32
}

/// A frame goes to the driver now. Called before `esp_wifi_internal_tx`, since
/// its completion may run before that call returns.
pub(crate) fn handing_over() {
    let head = HEAD.load(Relaxed);
    HANDED[head as usize % RING].store(now_us(), Relaxed);
    HEAD.store(head.wrapping_add(1), Release);
}

/// The driver refused the frame [`handing_over`] announced: no completion follows.
pub(crate) fn refused() {
    HEAD.store(HEAD.load(Relaxed).wrapping_sub(1), Release);
}

/// The driver completed the oldest frame in flight.
pub(crate) fn completed(delivered: bool) {
    let tail = TAIL.load(Relaxed);
    if tail == HEAD.load(Acquire) {
        // A completion for a frame the stack did not hand over.
        return;
    }
    let held = now_us().wrapping_sub(HANDED[tail as usize % RING].load(Relaxed));
    TAIL.store(tail.wrapping_add(1), Relaxed);
    FRAMES.fetch_add(1, Relaxed);
    if !delivered {
        FAILED.fetch_add(1, Relaxed);
    }
    let _ = HOLD_TOTAL_US.try_update(Relaxed, Relaxed, |t| Some(t.saturating_add(held)));
    HOLD_MAX_US.fetch_max(held, Relaxed);
}

/// The stack asked for a transmit slot, and one was `free` or not.
pub(crate) fn slot_wanted(free: bool) {
    let since = WAITING_SINCE.load(Relaxed);
    if !free {
        if since == 0 {
            WAITING_SINCE.store(now_us() | 1, Relaxed);
        }
    } else if since != 0 {
        WAITING_SINCE.store(0, Relaxed);
        SLOT_WAIT_MAX_US.fetch_max(now_us().wrapping_sub(since), Relaxed);
    }
}

/// What the transmit path did since the previous call, and start a new window.
pub fn take_tx_stats() -> TxStats {
    let us = |a: &AtomicU32| Duration::from_micros(u64::from(a.swap(0, Relaxed)));
    TxStats {
        frames: FRAMES.swap(0, Relaxed),
        failed: FAILED.swap(0, Relaxed),
        hold_total: us(&HOLD_TOTAL_US),
        hold_max: us(&HOLD_MAX_US),
        slot_wait_max: us(&SLOT_WAIT_MAX_US),
    }
}
