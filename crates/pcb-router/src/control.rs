use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::session::Advance;

/// Shared pause/step state between the UI and a router (SPEC 9.3). Cloning
/// shares the same atomics.
#[derive(Debug, Clone)]
pub struct RouterControl {
    pub paused: Arc<AtomicBool>,
    pub step_nets_remaining: Arc<AtomicUsize>,
    pub step_wavefronts_remaining: Arc<AtomicUsize>,
    /// Emit a `SearchWavefront` every N expanded cells (0 = never).
    pub wavefront_interval: Arc<AtomicUsize>,
    /// Stop the run as soon as possible.
    pub cancelled: Arc<AtomicBool>,
}

impl Default for RouterControl {
    fn default() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            step_nets_remaining: Arc::new(AtomicUsize::new(0)),
            step_wavefronts_remaining: Arc::new(AtomicUsize::new(0)),
            wavefront_interval: Arc::new(AtomicUsize::new(250)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl RouterControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if !paused {
            self.step_nets_remaining.store(0, Ordering::Release);
            self.step_wavefronts_remaining.store(0, Ordering::Release);
        }
    }

    /// Pause, then run until the current net is finished.
    pub fn step_net(&self) {
        self.paused.store(true, Ordering::Release);
        self.step_nets_remaining.fetch_add(1, Ordering::AcqRel);
    }

    /// Pause, then run until the next wavefront (or the end of the net).
    pub fn step_wavefront(&self) {
        self.paused.store(true, Ordering::Release);
        self.step_wavefronts_remaining.fetch_add(1, Ordering::AcqRel);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn wavefront_interval(&self) -> usize {
        self.wavefront_interval.load(Ordering::Relaxed)
    }

    pub fn set_wavefront_interval(&self, n: usize) {
        self.wavefront_interval.store(n, Ordering::Relaxed);
    }

    /// Whether the router may take its next step: running, or paused with a
    /// step budget left.
    pub fn may_advance(&self) -> bool {
        !self.is_paused()
            || self.step_nets_remaining.load(Ordering::Acquire) > 0
            || self.step_wavefronts_remaining.load(Ordering::Acquire) > 0
    }

    /// Spend step budget for what one `advance` did. A finished net also
    /// ends a wavefront step, so stepping never runs on into the next net.
    pub fn consume(&self, adv: &Advance) {
        if !self.is_paused() {
            return;
        }
        if adv.net_finished {
            dec(&self.step_nets_remaining);
            dec(&self.step_wavefronts_remaining);
        } else if adv.wavefront {
            dec(&self.step_wavefronts_remaining);
        }
    }
}

fn dec(a: &AtomicUsize) {
    let mut v = a.load(Ordering::Acquire);
    while v > 0 {
        match a.compare_exchange_weak(v, v - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(now) => v = now,
        }
    }
}
