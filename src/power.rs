//! macOS power source detection via IOKit Power Sources (`IOPSCopyPowerSourcesInfo`).

use std::ffi::{CStr, c_char, c_void};

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

/// CoreFoundation `Boolean` (`typedef unsigned char Boolean;` in `MacTypes.h`).
type Boolean = u8;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> *const c_void;
    fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> Boolean;
    fn CFRelease(cf: *const c_void);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSource {
    Ac,
    Battery,
    Unknown,
}

fn parse_power_source(raw: &str) -> PowerSource {
    match raw.trim() {
        "AC Power" => PowerSource::Ac,
        "Battery Power" | "UPS Power" => PowerSource::Battery,
        _ => PowerSource::Unknown,
    }
}

/// Returns the current macOS providing power source.
///
/// Desktop Macs always report [`PowerSource::Ac`].
pub fn current() -> PowerSource {
    unsafe {
        let snapshot = IOPSCopyPowerSourcesInfo();
        if snapshot.is_null() {
            return PowerSource::Unknown;
        }
        let source_type = IOPSGetProvidingPowerSourceType(snapshot);
        let result = if source_type.is_null() {
            PowerSource::Unknown
        } else {
            let mut buf = [0 as c_char; 64];
            if CFStringGetCString(
                source_type,
                buf.as_mut_ptr(),
                buf.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
            ) != 0
            {
                let s = CStr::from_ptr(buf.as_ptr()).to_string_lossy();
                parse_power_source(&s)
            } else {
                PowerSource::Unknown
            }
        };
        CFRelease(snapshot);
        result
    }
}

/// Updates `state` with `now`, ignoring transient [`PowerSource::Unknown`]
/// readings so a single failed powerd IPC poll cannot drop an `AC → Battery`
/// or `Battery → AC` transition.
pub fn advance(state: &mut PowerSource, now: PowerSource) -> Option<(PowerSource, PowerSource)> {
    if now == PowerSource::Unknown {
        return None;
    }
    let prev = *state;
    *state = now;
    (prev != now).then_some((prev, now))
}

/// Returns `true` on an AC → Battery transition (power adapter unplugged).
pub fn unplugged(prev: PowerSource, now: PowerSource) -> bool {
    prev == PowerSource::Ac && now == PowerSource::Battery
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_power_sources() {
        assert_eq!(parse_power_source("AC Power"), PowerSource::Ac);
        assert_eq!(parse_power_source("Battery Power"), PowerSource::Battery);
        assert_eq!(parse_power_source("UPS Power"), PowerSource::Battery);
        assert_eq!(parse_power_source("Other"), PowerSource::Unknown);
        assert_eq!(parse_power_source(""), PowerSource::Unknown);
    }

    #[test]
    fn unplugged_only_triggers_on_ac_to_battery_edge() {
        assert!(unplugged(PowerSource::Ac, PowerSource::Battery));
        assert!(!unplugged(PowerSource::Battery, PowerSource::Battery));
        assert!(!unplugged(PowerSource::Battery, PowerSource::Ac));
        assert!(!unplugged(PowerSource::Ac, PowerSource::Ac));
        assert!(!unplugged(PowerSource::Unknown, PowerSource::Battery));
        assert!(!unplugged(PowerSource::Ac, PowerSource::Unknown));
    }
}
