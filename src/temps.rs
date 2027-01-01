use std::collections::HashMap;
use std::fmt;

use crate::smc::Smc;

/// Temperature source used to drive a [`crate::curve::Curve`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TempSource {
    /// Hotter of the CPU cluster average and GPU cluster average (falls back to
    /// [`Self::Hottest`] if no CPU/GPU sensors are recognized on the machine).
    #[default]
    Compute,
    /// Single hottest readable SMC temperature sensor across the whole machine.
    Hottest,
    /// Mean across all readable SMC temperature sensors.
    Avg,
}

impl TempSource {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cpu-gpu" | "cpu/gpu" | "cpugpu" | "compute" => Ok(Self::Compute),
            "hottest" | "hot" | "max" => Ok(Self::Hottest),
            "avg" | "average" => Ok(Self::Avg),
            other => Err(format!(
                "unknown temperature source '{other}' (expected cpu-gpu, hottest, or avg)"
            )),
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Compute => Self::Hottest,
            Self::Hottest => Self::Avg,
            Self::Avg => Self::Compute,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compute => "cpu/gpu",
            Self::Hottest => "hottest",
            Self::Avg => "avg",
        }
    }
}

impl fmt::Display for TempSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

pub struct Temps {
    keys: Vec<String>,
    /// Current plausible readings only; unavailable sensors are retried on refresh.
    pub temps: HashMap<String, f32>,
}

fn plausible(t: f32) -> bool {
    (15.0..=115.0).contains(&t)
}

/// Intel CPU core/package temperature sensors (`TC<digit>*`, `TCX*`), excluding
/// GPU (`TCGC`) and Apple Silicon memory/board (`TCM*`) keys.
fn is_intel_cpu_sensor(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() == 4 && b[0] == b'T' && b[1] == b'C' && (b[2].is_ascii_digit() || b[2] == b'X')
}

/// CPU die/core temperature sensors across Apple Silicon (`Tp*`, `Te*`, `Tc*`)
/// and Intel (`TC<digit>*`, `TCX*`), excluding GPU (`TCGC`) and memory/board
/// (`TCM*`) keys.
///
/// Note: on Intel Macs, `Tp*` keys (e.g. `Tp0P`) are power-supply sensors rather
/// than CPU P-cores; [`Temps::cpu_avg`] automatically excludes `Tp*`/`Te*` when
/// Intel CPU keys (`TC<digit>*`/`TCX*`) are present on the machine.
pub fn is_cpu_sensor(key: &str) -> bool {
    let b = key.as_bytes();
    if b.len() != 4 || b[0] != b'T' {
        return false;
    }
    matches!(b[1], b'p' | b'e' | b'c') || is_intel_cpu_sensor(key)
}

/// GPU temperature sensors across Apple Silicon (`Tg*`) and Intel (`TG*`, `TCGC`).
pub fn is_gpu_sensor(key: &str) -> bool {
    let b = key.as_bytes();
    if b.len() != 4 || b[0] != b'T' {
        return false;
    }
    matches!(b[1], b'g' | b'G') || key == "TCGC"
}

/// Apple Silicon exposes per-zone thermal *setpoints* as `Tf<digit>6` (e.g. `Tf16`
/// for the CPU zone, `Tf26` for the GPU zone). On Apple M5 Ultra (`Mac17,15`) and
/// Apple M5 Max (`Mac17,11`) these are firmware targets, not measured die temperatures:
/// they stay constant under load and would otherwise dominate `hottest()` and drive a
/// temperature curve to max. Other Mac generations may report live readings under these
/// keys, so exclusion is opt-in via [`Temps::drop_zone_setpoints`] and gated on verified
/// hardware.
fn is_zone_setpoint(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() == 4 && b[0] == b'T' && b[1] == b'f' && b[2].is_ascii_digit() && b[3] == b'6'
}

impl Temps {
    pub fn discover(smc: &Smc) -> Temps {
        let mut temps: HashMap<String, f32> = Default::default();
        if let Ok(count) = smc.key_count() {
            for i in 0..count {
                let Ok(k) = smc.key_at(i) else { continue };
                if !k.starts_with('T') {
                    continue;
                }
                let Ok(v) = smc.read(&k) else { continue };
                if matches!(v.type_str().as_str(), "flt " | "sp78")
                    && let Some(t) = v.as_f32().filter(|t| plausible(*t))
                {
                    temps.insert(k, t);
                }
            }
        }
        let keys = temps.keys().cloned().collect();
        Temps { keys, temps }
    }

    /// Drop per-zone thermal setpoints (`Tf<digit>6`) from the sensor set.
    ///
    /// Only safe where these keys are firmware targets rather than measurements.
    /// Verified on Apple M5 Ultra (`Mac17,15`) and Apple M5 Max (`Mac17,11`); callers
    /// must gate this by hardware and leave other models on the default `discover`
    /// behaviour.
    pub fn drop_zone_setpoints(&mut self) {
        self.keys.retain(|k| !is_zone_setpoint(k));
        self.temps.retain(|k, _| !is_zone_setpoint(k));
    }

    pub fn avg(&self) -> f32 {
        if self.temps.is_empty() {
            return 0.0;
        }
        let sum: f32 = self.temps.values().copied().sum();
        sum / self.temps.len() as f32
    }

    pub fn hottest(&self) -> Option<(&String, &f32)> {
        self.temps.iter().max_by(|a, b| a.1.total_cmp(b.1))
    }

    /// Mean temperature across all readable CPU sensors, or `None` if none are present.
    ///
    /// On Intel Macs (detected by the presence of `TC<digit>*`/`TCX*` keys), `Tp*`
    /// and `Te*` keys are excluded because Intel uses `Tp*` (e.g. `Tp0P`) for
    /// power-supply / powerboard proximity sensors rather than CPU P-cores.
    pub fn cpu_avg(&self) -> Option<f32> {
        let has_intel_cpu = self.keys.iter().any(|k| is_intel_cpu_sensor(k))
            || self.temps.keys().any(|k| is_intel_cpu_sensor(k));
        if has_intel_cpu {
            mean_matching(&self.temps, |k| {
                is_intel_cpu_sensor(k) || k.starts_with("Tc")
            })
        } else {
            mean_matching(&self.temps, is_cpu_sensor)
        }
    }

    /// Mean temperature across all readable GPU sensors, or `None` if none are present.
    pub fn gpu_avg(&self) -> Option<f32> {
        mean_matching(&self.temps, is_gpu_sensor)
    }

    /// Compute temperature: the hotter of [`Self::cpu_avg`] and [`Self::gpu_avg`].
    ///
    /// Averaging within CPU and GPU clusters filters out single-sensor noise and
    /// ignores chronically hot non-compute sensors (VRMs, power delivery, thermal
    /// setpoints), while taking the hotter cluster ensures neither CPU-only nor
    /// GPU-only workloads are diluted.
    pub fn compute_temp(&self) -> Option<f32> {
        match (self.cpu_avg(), self.gpu_avg()) {
            (Some(c), Some(g)) => Some(c.max(g)),
            (Some(c), None) => Some(c),
            (None, Some(g)) => Some(g),
            (None, None) => None,
        }
    }

    /// Temperature reading for the requested [`TempSource`].
    ///
    /// [`TempSource::Compute`] falls back to [`Self::hottest`] only when the
    /// machine exposes no recognized CPU or GPU sensor keys.
    pub fn reading(&self, source: TempSource) -> Option<f32> {
        match source {
            TempSource::Compute => self
                .compute_temp()
                .or_else(|| self.hottest().map(|(_, &t)| t)),
            TempSource::Hottest => self.hottest().map(|(_, &t)| t),
            TempSource::Avg => (!self.temps.is_empty()).then(|| self.avg()),
        }
    }

    /// Whether refresh can retry known keys, even if every current sample failed.
    pub fn has_sensor_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    pub fn sensor_count(&self) -> usize {
        self.temps.len()
    }

    pub fn refresh(&mut self, smc: &Smc) {
        self.refresh_with(|key| smc.read(key).ok().and_then(|v| v.as_f32()));
    }

    fn refresh_with(&mut self, mut read: impl FnMut(&str) -> Option<f32>) {
        self.temps.clear();
        for key in &self.keys {
            if let Some(t) = read(key).filter(|t| plausible(*t)) {
                self.temps.insert(key.clone(), t);
            }
        }
    }
}

fn mean_matching(temps: &HashMap<String, f32>, pred: fn(&str) -> bool) -> Option<f32> {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for (k, &v) in temps {
        if pred(k) {
            sum += v;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum / count as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temperatures() -> Temps {
        Temps {
            keys: vec!["TC0P".into(), "TG0P".into()],
            temps: HashMap::from([("TC0P".into(), 40.0), ("TG0P".into(), 80.0)]),
        }
    }

    #[test]
    fn zone_setpoints_are_not_sensors() {
        for k in ["Tf06", "Tf16", "Tf26", "Tf36", "Tf96"] {
            assert!(is_zone_setpoint(k), "{k} should be excluded");
        }
        for k in ["Tf04", "Tf14", "Tf34", "Tf68", "TfC8", "TfCB", "TC0P"] {
            assert!(!is_zone_setpoint(k), "{k} is a live sensor and must be kept");
        }
    }

    #[test]
    fn drop_zone_setpoints_is_opt_in() {
        let mut t = Temps {
            keys: vec!["Tf16".into(), "Tf14".into(), "TCMb".into()],
            temps: HashMap::from([
                ("Tf16".into(), 80.28),
                ("Tf14".into(), 69.0),
                ("TCMb".into(), 61.0),
            ]),
        };
        // Default discover behaviour keeps every plausible sensor.
        assert_eq!(t.sensor_count(), 3);
        t.drop_zone_setpoints();
        assert_eq!(t.sensor_count(), 2);
        assert!(!t.temps.contains_key("Tf16"));
        assert!(!t.keys.contains(&"Tf16".to_string()));
        assert!(t.temps.contains_key("Tf14"));
        assert!(t.temps.contains_key("TCMb"));
    }

    #[test]
    fn aggregates_use_only_current_readings() {
        let mut temps = temperatures();
        assert_eq!(temps.avg(), 60.0);
        assert_eq!(
            temps.hottest().map(|(k, t)| (k.as_str(), *t)),
            Some(("TG0P", 80.0))
        );
        temps.refresh_with(|key| (key == "TC0P").then_some(50.0));
        assert_eq!(temps.sensor_count(), 1);
        assert_eq!(temps.avg(), 50.0);
        assert_eq!(temps.hottest().map(|(_, t)| *t), Some(50.0));
        assert!(!temps.temps.contains_key("TG0P"));
    }

    #[test]
    fn failed_sensors_are_removed_and_retried() {
        let mut temps = temperatures();
        temps.refresh_with(|_| None);
        assert_eq!(temps.sensor_count(), 0);
        assert!(
            temps.has_sensor_keys(),
            "refresh can still retry known sensors"
        );
        assert_eq!(temps.avg(), 0.0);
        assert!(temps.hottest().is_none());
        temps.refresh_with(|_| Some(65.0));
        assert_eq!(temps.sensor_count(), 2);
        assert_eq!(temps.avg(), 65.0);
    }

    #[test]
    fn invalid_readings_are_excluded_and_can_recover() {
        let mut temps = temperatures();
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 14.0, 116.0] {
            temps.refresh_with(|_| Some(invalid));
            assert!(temps.temps.is_empty());
            assert!(temps.hottest().is_none());
            assert_eq!(temps.avg(), 0.0);
        }
        temps.refresh_with(|key| Some(if key == "TC0P" { 15.0 } else { 115.0 }));
        assert_eq!(temps.sensor_count(), 2);
        assert_eq!(temps.avg(), 65.0);
        assert_eq!(temps.hottest().map(|(_, t)| *t), Some(115.0));
    }

    #[test]
    fn cpu_and_gpu_sensor_classification() {
        for cpu in [
            "Tp01", "Tp0f", "Te05", "Te0S", "Tc0a", "TC0P", "TC0D", "TC1C", "TCXC",
        ] {
            assert!(is_cpu_sensor(cpu), "{cpu} should be classified as CPU");
            assert!(!is_gpu_sensor(cpu), "{cpu} must not be classified as GPU");
        }
        for gpu in ["Tg05", "Tg0f", "Tg0j", "TG0P", "TGDD", "TCGC"] {
            assert!(is_gpu_sensor(gpu), "{gpu} should be classified as GPU");
            assert!(!is_cpu_sensor(gpu), "{gpu} must not be classified as CPU");
        }
        for other in ["TB0T", "Tf16", "TCMz", "TCMb", "TVmS", "TH0A", "TPCD", "F0Ac"] {
            assert!(!is_cpu_sensor(other), "{other} must not be classified as CPU");
            assert!(!is_gpu_sensor(other), "{other} must not be classified as GPU");
        }
    }

    #[test]
    fn compute_temp_ignores_hot_non_compute_sensors_and_tracks_hotter_cluster() {
        let t = Temps {
            keys: vec![],
            temps: HashMap::from([
                ("Tp01".into(), 42.0),
                ("Tp05".into(), 46.0),
                ("Tg0f".into(), 40.0),
                ("Tg0j".into(), 44.0),
                ("TVmS".into(), 82.0), // hot VRM / non-compute sensor
                ("Tf16".into(), 78.0), // thermal zone setpoint
            ]),
        };
        assert_eq!(t.cpu_avg(), Some(44.0));
        assert_eq!(t.gpu_avg(), Some(42.0));
        assert_eq!(t.compute_temp(), Some(44.0));
        assert_eq!(t.reading(TempSource::Compute), Some(44.0));
        assert_eq!(t.reading(TempSource::Hottest), Some(82.0));

        // GPU-heavy workload must not be diluted by a cool CPU.
        let gpu_load = Temps {
            keys: vec![],
            temps: HashMap::from([
                ("Tp01".into(), 45.0),
                ("Tp05".into(), 47.0),
                ("Tg0f".into(), 86.0),
                ("Tg0j".into(), 90.0),
            ]),
        };
        assert_eq!(gpu_load.cpu_avg(), Some(46.0));
        assert_eq!(gpu_load.gpu_avg(), Some(88.0));
        assert_eq!(gpu_load.compute_temp(), Some(88.0));

        // Fallback when no CPU/GPU keys are recognized.
        let unknown_only = Temps {
            keys: vec![],
            temps: HashMap::from([("Txyz".into(), 55.0)]),
        };
        assert_eq!(unknown_only.compute_temp(), None);
        assert_eq!(unknown_only.reading(TempSource::Compute), Some(55.0));

        // Empty sensors return None for all sources.
        let empty = Temps {
            keys: vec![],
            temps: HashMap::new(),
        };
        assert_eq!(empty.reading(TempSource::Compute), None);
        assert_eq!(empty.reading(TempSource::Hottest), None);
        assert_eq!(empty.reading(TempSource::Avg), None);

        // Intel Mac: `Tp0P` is a power-supply sensor and must be excluded from `cpu_avg`
        // when Intel `TC<digit>*`/`TCX*` keys are present, while M1 Apple Silicon keeps `Tp0P`.
        let intel = Temps {
            keys: vec!["TC0P".into(), "TC1C".into(), "Tp0P".into(), "TCGC".into()],
            temps: HashMap::from([
                ("TC0P".into(), 45.0),
                ("TC1C".into(), 55.0),
                ("Tp0P".into(), 84.0), // Intel power supply proximity
                ("TCGC".into(), 48.0), // Intel iGPU
            ]),
        };
        assert_eq!(intel.cpu_avg(), Some(50.0));
        assert_eq!(intel.gpu_avg(), Some(48.0));
        assert_eq!(intel.compute_temp(), Some(50.0));

        let m1 = Temps {
            keys: vec!["Tp0P".into(), "Tp01".into(), "Tg05".into()],
            temps: HashMap::from([
                ("Tp0P".into(), 46.0), // Apple Silicon P-core
                ("Tp01".into(), 44.0),
                ("Tg05".into(), 40.0),
            ]),
        };
        assert_eq!(m1.cpu_avg(), Some(45.0));
    }

    #[test]
    fn temp_source_parsing_and_cycle() {
        assert_eq!(TempSource::parse("cpu-gpu").unwrap(), TempSource::Compute);
        assert_eq!(TempSource::parse("CPU/GPU").unwrap(), TempSource::Compute);
        assert_eq!(TempSource::parse("compute").unwrap(), TempSource::Compute);
        assert_eq!(TempSource::parse("hottest").unwrap(), TempSource::Hottest);
        assert_eq!(TempSource::parse("avg").unwrap(), TempSource::Avg);
        assert!(TempSource::parse("bogus").is_err());

        assert_eq!(TempSource::Compute.next(), TempSource::Hottest);
        assert_eq!(TempSource::Hottest.next(), TempSource::Avg);
        assert_eq!(TempSource::Avg.next(), TempSource::Compute);
    }
}
