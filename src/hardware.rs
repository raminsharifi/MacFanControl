//! Model information and hardware-specific temperature sensor selection.

use crate::smc::Smc;
use crate::temps::Temps;

fn sysctl(key: &str) -> Option<String> {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", key])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn chip_name() -> Option<String> {
    sysctl("machdep.cpu.brand_string")
}

pub fn model_id() -> String {
    sysctl("hw.model").unwrap_or_else(|| "Mac".into())
}

pub fn model_name() -> String {
    match chip_name() {
        Some(chip) => format!("{} · {chip}", model_id()),
        None => model_id(),
    }
}

/// Hardware gate for the `Tf<digit>6` zone-setpoint exclusion. Verified on Apple M5 Ultra
/// (`Mac17,15`) and Apple M5 Max (`Mac17,11`); all other Macs keep the default sensor set.
fn chip_needs_setpoint_filter(chip: &str) -> bool {
    let chip = chip.trim();
    ["Apple M5 Ultra", "Apple M5 Max"]
        .iter()
        .any(|c| chip.eq_ignore_ascii_case(c))
}

/// Discover temperature sensors, applying the setpoint exclusion only on verified hardware.
pub fn discover_temps(smc: &Smc) -> Temps {
    let mut temps = Temps::discover(smc);
    if chip_name().is_some_and(|chip| chip_needs_setpoint_filter(&chip)) {
        temps.drop_zone_setpoints();
    }
    temps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m5_ultra_and_max_gate() {
        assert!(chip_needs_setpoint_filter("Apple M5 Ultra"));
        assert!(chip_needs_setpoint_filter("  apple m5 ultra\n"));
        assert!(chip_needs_setpoint_filter("Apple M5 Max"));
        assert!(chip_needs_setpoint_filter("  apple m5 max\n"));
        for other in [
            "Apple M3 Pro",
            "Apple M4 Max",
            "Apple M5 Pro",
            "Apple M1",
            "Intel Core i9",
            "",
        ] {
            assert!(
                !chip_needs_setpoint_filter(other),
                "{other} must keep the default sensor set"
            );
        }
    }
}
