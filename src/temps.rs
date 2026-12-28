use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
#[cfg(any(windows, target_os = "linux"))]
use std::time::Instant;

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use sysinfo::Components;

use crate::shared::{GpuSlot, Shared, VENDOR_INTEL, VENDOR_NVIDIA};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Samples kept for the rolling average (5 minutes at one per second).
const WINDOW_SAMPLES: usize = 300;

/// Running statistics for one reading (°C or watts) since the program started.
#[derive(Default)]
pub struct Stats {
    pub current: Option<f32>,
    pub min: f32,
    pub max: f32,
    sum: f64,
    count: u64,
    window: VecDeque<f32>,
    window_sum: f64,
}

impl Stats {
    fn record(&mut self, value: Option<f32>) {
        self.current = value;
        let Some(value) = value else { return };
        if self.count == 0 {
            self.min = value;
            self.max = value;
        } else {
            self.min = self.min.min(value);
            self.max = self.max.max(value);
        }
        self.sum += f64::from(value);
        self.count += 1;

        self.window.push_back(value);
        self.window_sum += f64::from(value);
        if self.window.len() > WINDOW_SAMPLES {
            self.window_sum -= f64::from(self.window.pop_front().unwrap());
        }
    }

    pub fn has_data(&self) -> bool {
        self.count > 0
    }

    /// Average over the whole run.
    pub fn avg_total(&self) -> f32 {
        (self.sum / self.count.max(1) as f64) as f32
    }

    /// Average over the last five minutes (or the whole run if shorter).
    pub fn avg_recent(&self) -> f32 {
        (self.window_sum / self.window.len().max(1) as f64) as f32
    }
}

/// Readings for one graphics card.
#[derive(Default)]
pub struct GpuStats {
    pub temp: Stats,
    pub power: Stats,
}

pub struct Temps {
    pub cpu: Stats,
    pub cpu_power: Stats,
    /// One entry per card, in the same order as `Shared::gpus`.
    pub gpus: Vec<GpuStats>,
    /// What the user can do to get a CPU reading, when there is none.
    pub cpu_hint: Option<&'static str>,
    pub cpu_power_hint: Option<&'static str>,
}

impl Temps {
    pub fn new(gpu_count: usize) -> Self {
        Self {
            cpu: Stats::default(),
            cpu_power: Stats::default(),
            gpus: (0..gpu_count).map(|_| GpuStats::default()).collect(),
            cpu_hint: None,
            cpu_power_hint: None,
        }
    }
}

/// Turns a cumulative hardware energy counter into average watts between
/// successive readings.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Default)]
pub struct EnergyCounter {
    last: Option<(u64, Instant)>,
}

#[cfg(any(windows, target_os = "linux"))]
impl EnergyCounter {
    /// `raw` is the counter value, `wrap` the value at which it rolls over
    /// to zero, and `joules_per_unit` the size of one counter step.
    pub fn watts(&mut self, raw: u64, wrap: u64, joules_per_unit: f64) -> Option<f32> {
        let now = Instant::now();
        let previous = self.last.replace((raw, now));
        let (last_raw, last_time) = previous?;
        let seconds = now.duration_since(last_time).as_secs_f64();
        if seconds < 0.05 {
            return None;
        }
        let delta = if raw >= last_raw {
            raw - last_raw
        } else {
            raw.wrapping_add(wrap).wrapping_sub(last_raw)
        };
        let watts = (delta as f64 * joules_per_unit / seconds) as f32;
        // A wildly large value means the counter was reset, not real draw.
        (watts < 5000.0).then_some(watts)
    }
}

pub fn spawn(shared: Arc<Shared>) {
    thread::Builder::new()
        .name("temp-monitor".into())
        .spawn(move || {
            let mut sensors = Sensors::new(&shared.gpus);
            sensors.publish_hints(&shared);

            // Running as administrator without the driver: install it in the
            // background and pick it up as soon as that finishes.
            #[cfg(windows)]
            let mut installing = {
                use crate::winsensor::{driver_installed, install_driver, is_elevated};
                (is_elevated() && !driver_installed()).then(|| {
                    shared.temps.lock().unwrap().cpu_hint = Some("installing PawnIO driver…");
                    thread::spawn(install_driver)
                })
            };

            loop {
                #[cfg(windows)]
                if installing.as_ref().is_some_and(|job| job.is_finished()) {
                    installing = None;
                    sensors.driver_cpu = crate::winsensor::CpuSensor::open();
                    sensors.publish_hints(&shared);
                }

                let sample = sensors.read();
                {
                    let mut temps = shared.temps.lock().unwrap();
                    temps.cpu.record(sample.cpu_temp);
                    temps.cpu_power.record(sample.cpu_power);
                    for (stats, (temp, power)) in temps.gpus.iter_mut().zip(sample.gpus) {
                        stats.temp.record(temp);
                        stats.power.record(power);
                    }
                }
                thread::sleep(SAMPLE_INTERVAL);
            }
        })
        .expect("failed to spawn temperature monitor");
}

struct Sample {
    cpu_temp: Option<f32>,
    cpu_power: Option<f32>,
    /// Temperature and power per card.
    gpus: Vec<(Option<f32>, Option<f32>)>,
}

/// Where one card's readings come from.
enum GpuSensor {
    /// Index of the card in the NVIDIA driver's own list.
    Nvidia(u32),
    #[cfg(windows)]
    Amd(crate::winsensor::AmdGpu),
    #[cfg(target_os = "linux")]
    Hwmon(crate::linsensor::GpuHwmon),
    /// Read together with the CPU, into `Sensors::apple`.
    #[cfg(target_os = "macos")]
    Apple,
    None,
}

impl GpuSensor {
    /// Find the sensor belonging to `slots[index]` by PCI address. Without
    /// a matching address the pairing is only made when it cannot be wrong:
    /// one card of that vendor here and one on the sensor side. Lists from
    /// different sources are ordered differently, so position is no guide.
    fn find(nvml: Option<&Nvml>, slots: &[GpuSlot], index: usize) -> Self {
        let slot = &slots[index];
        let only_of_vendor = slots
            .iter()
            .filter(|other| other.vendor == slot.vendor)
            .count()
            == 1;

        if slot.vendor == VENDOR_NVIDIA
            && let Some(nvml) = nvml
        {
            let count = nvml.device_count().unwrap_or(0);
            let by_address = slot.address.and_then(|address| {
                (0..count).find(|&i| {
                    nvml.device_by_index(i)
                        .and_then(|device| device.pci_info())
                        .is_ok_and(|pci| pci.bus == address.bus && pci.device == address.device)
                })
            });
            if let Some(i) = by_address.or((only_of_vendor && count == 1).then_some(0)) {
                return Self::Nvidia(i);
            }
        }
        #[cfg(windows)]
        if slot.vendor == crate::shared::VENDOR_AMD {
            let address = slot.address.map(|address| (address.bus, address.device));
            if let Some(gpu) = crate::winsensor::AmdGpu::open(address, only_of_vendor) {
                return Self::Amd(gpu);
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(hwmon) = slot.address.and_then(crate::linsensor::GpuHwmon::open) {
            return Self::Hwmon(hwmon);
        }
        // An Apple chip has exactly one GPU.
        #[cfg(target_os = "macos")]
        if slots.len() == 1 {
            return Self::Apple;
        }
        Self::None
    }

    /// Temperature in °C and power in watts.
    fn read(&self, sensors: &Sensors) -> (Option<f32>, Option<f32>) {
        match self {
            Self::Nvidia(index) => {
                let nvml = sensors.nvml.as_ref();
                let Some(device) = nvml.and_then(|nvml| nvml.device_by_index(*index).ok()) else {
                    return (None, None);
                };
                let temp = device.temperature(TemperatureSensor::Gpu).ok();
                let power = device.power_usage().ok();
                (
                    temp.map(|celsius| celsius as f32),
                    power.map(|milliwatts| milliwatts as f32 / 1000.0),
                )
            }
            #[cfg(windows)]
            Self::Amd(gpu) => (gpu.read(), gpu.power()),
            #[cfg(target_os = "linux")]
            Self::Hwmon(hwmon) => (hwmon.temp(), hwmon.power()),
            #[cfg(target_os = "macos")]
            Self::Apple => {
                let reading = &sensors.apple.latest;
                (reading.gpu_temp, reading.gpu_power)
            }
            Self::None => (None, None),
        }
    }
}

struct Sensors {
    components: Option<Components>,
    nvml: Option<Nvml>,
    #[cfg(windows)]
    cpu_energy: EnergyCounter,
    #[cfg(target_os = "linux")]
    cpu_power: crate::linsensor::CpuPower,
    #[cfg(windows)]
    driver_cpu: Option<crate::winsensor::CpuSensor>,
    #[cfg(target_os = "macos")]
    apple: crate::macsensor::AppleChip,
    gpus: Vec<GpuSensor>,
    /// Which card, if any, is the Intel graphics built into the processor.
    /// Its power is part of the CPU package figure and gets split out.
    builtin_gpu: Option<usize>,
    /// Per card: whether it is built into the processor.
    integrated: Vec<bool>,
    #[cfg(windows)]
    graphics_energy: EnergyCounter,
}

impl Sensors {
    fn new(slots: &[GpuSlot]) -> Self {
        let nvml = Nvml::init().ok();
        let gpus = (0..slots.len())
            .map(|index| GpuSensor::find(nvml.as_ref(), slots, index))
            .collect();
        Self {
            // On Windows the CPU temperature only ever comes from the
            // driver; the system's generic thermal zones are never used.
            components: if cfg!(windows) {
                None
            } else {
                Components::new_with_refreshed_list().ok()
            },
            nvml,
            gpus,
            integrated: slots.iter().map(|slot| slot.integrated).collect(),
            builtin_gpu: slots
                .iter()
                .position(|slot| slot.integrated && slot.vendor == VENDOR_INTEL),
            #[cfg(windows)]
            graphics_energy: EnergyCounter::default(),
            #[cfg(windows)]
            cpu_energy: EnergyCounter::default(),
            #[cfg(target_os = "linux")]
            cpu_power: crate::linsensor::CpuPower::open(),
            #[cfg(windows)]
            driver_cpu: crate::winsensor::CpuSensor::open(),
            #[cfg(target_os = "macos")]
            apple: crate::macsensor::AppleChip::open(),
        }
    }

    fn publish_hints(&self, shared: &Shared) {
        let mut temps = shared.temps.lock().unwrap();
        temps.cpu_hint = self.cpu_hint();
        temps.cpu_power_hint = self.cpu_power_hint();
    }

    fn read(&mut self) -> Sample {
        #[cfg(target_os = "macos")]
        {
            self.apple.refresh();
            // The system's sensors measure something else (the hottest spot,
            // not the CPU average), so don't fill gaps with them once the
            // proper reading is known to work.
            if self.apple.latest.cpu_temp.is_some() {
                self.components = None;
            }
        }
        let cpu_temp = self.driver_cpu_temp().or_else(|| {
            // Only re-read the system's sensors when they are needed.
            if let Some(components) = &mut self.components {
                components.refresh(false);
            }
            self.component_temp(CPU_PACKAGE_LABELS, CPU_FALLBACK_LABELS)
        });
        let mut gpus: Vec<_> = self
            .gpus
            .iter()
            .map(|sensor| sensor.read(self))
            .collect();
        let mut cpu_power = self.cpu_power();
        // The package figure includes the built-in graphics. Where the chip
        // reports those separately, move that share to the graphics' own row.
        let mut split = None;
        if let Some(index) = self.builtin_gpu
            && let Some(graphics) = self.builtin_graphics_power()
        {
            gpus[index].1 = Some(graphics);
            cpu_power = cpu_power.map(|package| (package - graphics).max(0.0));
            split = Some(index);
        }
        // Any other power figure for built-in graphics (AMD's covers the
        // whole chip) overlaps the CPU figure, so it is dropped rather than
        // shown and counted twice.
        for (index, reading) in gpus.iter_mut().enumerate() {
            if self.integrated[index] && split != Some(index) {
                reading.1 = None;
            }
        }
        Sample {
            cpu_temp,
            cpu_power,
            gpus,
        }
    }

    #[cfg(windows)]
    fn builtin_graphics_power(&mut self) -> Option<f32> {
        let (raw, joules_per_unit) = self.driver_cpu.as_ref()?.graphics_energy()?;
        self.graphics_energy.watts(raw, 1 << 32, joules_per_unit)
    }

    #[cfg(target_os = "linux")]
    fn builtin_graphics_power(&mut self) -> Option<f32> {
        self.cpu_power.graphics_watts()
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn builtin_graphics_power(&mut self) -> Option<f32> {
        None
    }

    /// CPU package power in watts, from the processor's energy counter.
    #[cfg(windows)]
    fn cpu_power(&mut self) -> Option<f32> {
        let (raw, joules_per_unit) = self.driver_cpu.as_ref()?.energy()?;
        self.cpu_energy.watts(raw, 1 << 32, joules_per_unit)
    }

    #[cfg(target_os = "linux")]
    fn cpu_power(&mut self) -> Option<f32> {
        self.cpu_power.watts()
    }

    #[cfg(target_os = "macos")]
    fn cpu_power(&mut self) -> Option<f32> {
        self.apple.latest.cpu_power
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    fn cpu_power(&mut self) -> Option<f32> {
        None
    }

    #[cfg(windows)]
    fn cpu_power_hint(&self) -> Option<&'static str> {
        self.cpu_hint()
    }

    #[cfg(target_os = "linux")]
    fn cpu_power_hint(&self) -> Option<&'static str> {
        self.cpu_power
            .denied
            .then_some("needs read access to the energy counter, see README")
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn cpu_power_hint(&self) -> Option<&'static str> {
        None
    }

    /// What the user can do to get a CPU reading, when there is none.
    #[cfg(windows)]
    fn cpu_hint(&self) -> Option<&'static str> {
        use crate::winsensor::{driver_installed, is_elevated};
        if self.driver_cpu.is_some() {
            None
        } else if !is_elevated() {
            Some("needs administrator")
        } else if !driver_installed() {
            Some("PawnIO driver install failed")
        } else {
            Some("CPU not supported")
        }
    }

    #[cfg(not(windows))]
    fn cpu_hint(&self) -> Option<&'static str> {
        None
    }

    #[cfg(windows)]
    fn driver_cpu_temp(&self) -> Option<f32> {
        self.driver_cpu.as_ref()?.read()
    }

    #[cfg(target_os = "macos")]
    fn driver_cpu_temp(&self) -> Option<f32> {
        self.apple.latest.cpu_temp
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn driver_cpu_temp(&self) -> Option<f32> {
        None
    }

    /// Hottest sensor whose label matches `preferred`, falling back to the
    /// hottest one matching `fallback`.
    fn component_temp(&self, preferred: &[&str], fallback: &[&str]) -> Option<f32> {
        let components = self.components.as_ref()?;
        let hottest = |labels: &[&str]| {
            components
                .iter()
                .filter(|c| {
                    let label = c.label().to_lowercase();
                    labels.iter().any(|l| label.contains(l))
                })
                .filter_map(|c| c.temperature())
                .filter(|t| t.is_finite() && *t > 0.0)
                .reduce(f32::max)
        };
        hottest(preferred).or_else(|| hottest(fallback))
    }
}

/// Whole-package CPU sensors: Intel coretemp, AMD k10temp/zenpower. "tdie"
/// also matches the die sensors of Apple chips, used if macmon never gives a
/// CPU temperature.
const CPU_PACKAGE_LABELS: &[&str] = &["package", "tctl", "tdie"];
/// Per-core sensors. Generic ACPI thermal zones are deliberately left out:
/// on many desktop boards they report a fixed value unrelated to the CPU.
const CPU_FALLBACK_LABELS: &[&str] = &["coretemp", "k10temp", "zenpower", "cpu", "core"];
