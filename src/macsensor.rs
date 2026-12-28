//! macOS-only readings and power management for Apple silicon.

use std::panic::{AssertUnwindSafe, catch_unwind};

use macmon::{Metrics, Sampler};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

/// How long the first reading measures for. Later ones cover the whole time
/// since the one before.
const FIRST_SAMPLE_MS: u32 = 500;

/// One round of readings. Temperatures in °C, power in watts.
#[derive(Clone, Copy, Default)]
pub struct Reading {
    pub cpu_temp: Option<f32>,
    pub cpu_power: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub gpu_power: Option<f32>,
}

/// GPU use above which a power reading of zero can't be right.
const BUSY: f32 = 0.05;

/// Sorts real power readings from the zeroes macmon gives when it has none.
#[derive(Default)]
struct PowerCheck {
    /// There has been a real reading, so the counter exists.
    seen: bool,
    /// The last reading was missing.
    missed: bool,
}

impl PowerCheck {
    fn accept(&mut self, watts: f32, busy: bool) -> Option<f32> {
        if watts > 0.0 {
            self.seen = true;
            // The counters can freeze and then catch up all at once, so the
            // first reading after a gap may be far too high.
            let catching_up = std::mem::take(&mut self.missed);
            (!catching_up).then_some(watts)
        } else {
            self.missed = busy;
            (self.seen && !busy).then_some(0.0)
        }
    }
}

/// The chip's own sensors and energy counters. These need no special rights,
/// but Apple doesn't document them and moves them around between chips and
/// macOS versions; macmon keeps track of that.
pub struct AppleChip {
    sampler: Option<Sampler>,
    cpu_check: PowerCheck,
    gpu_check: PowerCheck,
    pub latest: Reading,
}

impl AppleChip {
    pub fn open() -> Self {
        Self {
            sampler: catch_unwind(|| Sampler::new().ok()).ok().flatten(),
            cpu_check: PowerCheck::default(),
            gpu_check: PowerCheck::default(),
            latest: Reading::default(),
        }
    }

    /// Take new readings and put them in `latest`.
    pub fn refresh(&mut self) {
        self.latest = Reading::default();
        let Some(sampler) = &mut self.sampler else {
            return;
        };
        // macmon can panic on a chip it doesn't know. That must not take the
        // other readings down with it.
        let sample = catch_unwind(AssertUnwindSafe(|| {
            sampler.get_metrics(FIRST_SAMPLE_MS).ok()
        }));
        match sample {
            Ok(Some(metrics)) => self.latest = self.convert(&metrics),
            Ok(None) => {}
            Err(_) => self.sampler = None,
        }
    }

    fn convert(&mut self, metrics: &Metrics) -> Reading {
        Reading {
            cpu_temp: metrics.temp.cpu_temp_avg,
            // A running CPU never draws nothing, but an idle GPU does.
            cpu_power: self.cpu_check.accept(metrics.cpu_power, true),
            gpu_temp: metrics.temp.gpu_temp_avg,
            gpu_power: self
                .gpu_check
                .accept(metrics.gpu_power, metrics.gpu_active_ratio > BUSY),
        }
    }
}

/// Stop macOS from slowing the heater down while its window is hidden or
/// covered. The Mac itself may still go to sleep when left alone.
pub fn prevent_app_nap() {
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &NSString::from_str("Heating"),
    );
    // Lasts until the returned object is released, so keep it for good.
    std::mem::forget(activity);
}
