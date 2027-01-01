use std::fmt;
use std::time::Duration;

use crate::fan::{Fan, FanMode};

/// Minimum RPM change before a periodic curve refresh writes a new target.
/// Interactive curve edits and fan min/max limits bypass this deadband.
const CURVE_RPM_DEADBAND: f32 = 25.0;

const MAX_TEMP: f32 = 120.0;
/// Minimum spacing between neighbouring points, in °C.
const MIN_GAP: f32 = 1.0;

/// Default rise time constant for [`Smoother`]: damps 1–3 s thermal spikes
/// while still reaching ~63% of a sustained load step within 5 s.
pub const DEFAULT_RISE_TAU: Duration = Duration::from_secs(5);
/// Default fall time constant for [`Smoother`]: spins fans down more gradually
/// than they ramp up to clear residual heat and avoid burst-to-burst hunting.
pub const DEFAULT_FALL_TAU: Duration = Duration::from_secs(10);
/// Hysteresis (°C) above the yield threshold before re-engaging manual fan
/// control. Prevents rapid yield/unlock flapping around the threshold
/// (especially important on M3/M4 Macs where unlocking takes 3–6 s).
pub const YIELD_HYSTERESIS_C: f32 = 2.0;

/// Asymmetric exponential moving average for smoothing hotspot temperatures
/// before evaluating a [`Curve`].
///
/// Parameterised by continuous-time constants (`rise` and `fall`), so its
/// response is independent of the polling interval: short spikes are damped
/// instead of jerking fan speed up and down, sustained loads ramp fans up
/// promptly, and long gaps (such as sleep/wake) snap cleanly to the live
/// reading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Smoother {
    rise: Duration,
    fall: Duration,
    value: Option<f32>,
}

impl Default for Smoother {
    fn default() -> Self {
        Self::new(DEFAULT_RISE_TAU, DEFAULT_FALL_TAU)
    }
}

impl Smoother {
    /// Creates a smoother with the given `rise` (heating) and `fall` (cooling)
    /// time constants. A zero duration disables smoothing in that direction.
    pub fn new(rise: Duration, fall: Duration) -> Self {
        Self { rise, fall, value: None }
    }

    /// Feeds a new temperature reading taken `dt` after the previous sample and
    /// returns the updated smoothed temperature.
    ///
    /// The first finite sample seeds the filter immediately (no cold-start lag).
    /// Non-finite samples (`NaN`, `±inf`) are ignored without disturbing state.
    pub fn update(&mut self, sample: f32, dt: Duration) -> Option<f32> {
        if !sample.is_finite() {
            return self.value;
        }
        let next = match self.value {
            None => sample,
            Some(prev) => {
                let tau = if sample >= prev { self.rise } else { self.fall };
                let tau_s = tau.as_secs_f64();
                if tau_s <= 0.0 {
                    sample
                } else {
                    let alpha = (-(-dt.as_secs_f64() / tau_s).exp_m1()).clamp(0.0, 1.0) as f32;
                    prev + alpha * (sample - prev)
                }
            }
        };
        self.value = Some(next);
        self.value
    }

    /// Drop stale data when a reading is unavailable. The next sample seeds immediately.
    pub fn sync(&mut self, reading: Option<f32>, dt: Duration) -> Option<f32> {
        match reading {
            Some(t) => self.update(t, dt),
            None => {
                self.reset();
                None
            }
        }
    }

    /// Current smoothed temperature, or `None` if unseeded or after [`Self::reset`].
    pub fn value(&self) -> Option<f32> {
        self.value
    }

    /// Clears the smoother state so the next valid sample seeds it freshly.
    pub fn reset(&mut self) {
        self.value = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub temp: f32,
    pub pct: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Curve {
    points: Vec<Point>,
}

impl Default for Curve {
    fn default() -> Self {
        Self {
            points: vec![
                Point { temp: 40.0, pct: 30.0 },
                Point { temp: 60.0, pct: 60.0 },
                Point { temp: 90.0, pct: 100.0 },
            ],
        }
    }
}

impl Curve {
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut normalized = String::with_capacity(input.len());
        let mut in_parens = false;
        for ch in input.chars() {
            match ch {
                '(' => {
                    in_parens = true;
                    normalized.push(' ');
                }
                ')' => {
                    in_parens = false;
                    normalized.push(' ');
                }
                ',' if in_parens => normalized.push(':'),
                _ => normalized.push(ch),
            }
        }
        if in_parens {
            return Err("unclosed '(' in curve specification".into());
        }

        let normalized = normalized.replace("->", ",").replace(['→', ';'], ",");
        let cleaned = collapse_sep_spaces(&normalized);

        let mut points = Vec::new();
        for token in cleaned.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
            let Some((t_raw, p_raw)) = token.split_once(':') else {
                return Err(format!(
                    "invalid curve point '{token}' (expected temp:pct, e.g. 40:30,60:60,90:100)"
                ));
            };
            let temp = parse_temp(t_raw).ok_or_else(|| {
                format!("invalid temperature '{t_raw}' in '{token}' (expected 0–120°C)")
            })?;
            let pct = parse_pct(p_raw).ok_or_else(|| {
                format!("invalid fan percentage '{p_raw}' in '{token}' (expected 0–100%)")
            })?;
            points.push(Point { temp, pct });
        }

        if points.is_empty() {
            return Err("curve requires at least one temp:pct point (e.g. 40:30,60:60,90:100)".into());
        }

        points.sort_by(|a, b| a.temp.total_cmp(&b.temp));
        for w in points.windows(2) {
            if (w[0].temp - w[1].temp).abs() < 1e-4 && (w[0].pct - w[1].pct).abs() >= 1e-4 {
                return Err(format!(
                    "duplicate temperature {}°C with conflicting fan speeds",
                    fmt_num(w[0].temp)
                ));
            }
        }
        points.dedup_by(|a, b| (a.temp - b.temp).abs() < 1e-4);

        Ok(Self { points })
    }

    pub fn eval(&self, temp: f32) -> f32 {
        if !temp.is_finite() || self.points.is_empty() {
            return 100.0;
        }
        let first = self.points[0];
        if temp <= first.temp {
            return first.pct.clamp(0.0, 100.0);
        }
        let last = self.points[self.points.len() - 1];
        if temp >= last.temp {
            return last.pct.clamp(0.0, 100.0);
        }
        for w in self.points.windows(2) {
            if temp >= w[0].temp && temp <= w[1].temp {
                let span = w[1].temp - w[0].temp;
                let pct = if span.abs() < f32::EPSILON {
                    w[1].pct
                } else {
                    w[0].pct + (temp - w[0].temp) / span * (w[1].pct - w[0].pct)
                };
                return pct.clamp(0.0, 100.0);
            }
        }
        last.pct.clamp(0.0, 100.0)
    }

    pub fn points(&self) -> &[Point] {
        &self.points
    }

    /// Temperature range the plot should show: at least 20–110°C, widened to
    /// fit any points outside it.
    pub fn view_range(&self) -> (f32, f32) {
        let first = self.points.first().map_or(40.0, |p| p.temp);
        let last = self.points.last().map_or(90.0, |p| p.temp);
        let lo = ((first / 10.0).floor() * 10.0).clamp(0.0, 20.0);
        let hi = ((last / 10.0).ceil() * 10.0).clamp(110.0, MAX_TEMP);
        (lo, hi)
    }

    /// Moves point `i` to (temp, pct), keeping it between its neighbours.
    pub fn move_point(&mut self, i: usize, temp: f32, pct: f32) {
        let lo = if i > 0 { self.points[i - 1].temp + MIN_GAP } else { 0.0 };
        let hi = match self.points.get(i + 1) {
            Some(next) => next.temp - MIN_GAP,
            None => MAX_TEMP,
        };
        let temp = temp.round().min(hi).max(lo);
        self.points[i] = Point { temp, pct: pct.round().clamp(0.0, 100.0) };
    }

    /// Adds a point, returning its index, or `None` if one is already within `MIN_GAP`.
    pub fn insert(&mut self, temp: f32, pct: f32) -> Option<usize> {
        let temp = temp.round().clamp(0.0, MAX_TEMP);
        if self.points.iter().any(|p| (p.temp - temp).abs() < MIN_GAP) {
            return None;
        }
        let i = self.points.partition_point(|p| p.temp < temp);
        self.points.insert(i, Point { temp, pct: pct.round().clamp(0.0, 100.0) });
        Some(i)
    }

    /// Removes point `i`; a curve always keeps at least two points.
    pub fn remove(&mut self, i: usize) -> bool {
        if self.points.len() <= 2 || i >= self.points.len() {
            return false;
        }
        self.points.remove(i);
        true
    }

    pub fn nudge_pct(&mut self, i: usize, delta: f32) {
        if let Some(p) = self.points.get_mut(i) {
            p.pct = (p.pct + delta).round().clamp(0.0, 100.0);
        }
    }

    pub fn rpm_for(&self, fan: &Fan, temp: f32) -> f32 {
        let pct = self.eval(temp);
        let min = fan.min.max(0.0);
        let max = fan.max.max(min);
        (min + (max - min) * (pct / 100.0)).clamp(min, max)
    }

    /// A rounded target when the curve needs a hardware update. Snap to the
    /// endpoints even when the final step is smaller than the RPM deadband.
    pub fn target_update(
        &self,
        fan: &Fan,
        desired: Option<f32>,
        temp: f32,
        immediate: bool,
    ) -> Option<f32> {
        let rpm = self.rpm_for(fan, temp).round();
        let at_clamp = self.points.first().is_some_and(|p| temp <= p.temp)
            || self.points.last().is_some_and(|p| temp >= p.temp);
        should_send_curve_target(fan, desired, rpm, immediate || at_clamp).then_some(rpm)
    }

    /// Returns `(threshold_temp, inclusive, next_temp)` when automatic yield to
    /// macOS is active for this curve, or `None` when the curve should always
    /// hold manual control.
    ///
    /// Automatic yield is active whenever:
    /// - The curve starts with a `0%` region (e.g. `60:0, 70:15, ...`), where
    ///   `0%` yields at or below the end of the leading `0%` prefix; or
    /// - `yield_below_min` is enabled, yielding strictly below the lowest point.
    fn yield_spec(&self, yield_below_min: bool) -> Option<(f32, bool, Option<f32>)> {
        let first = self.points.first()?;
        if first.pct <= 0.0 {
            let zero_len = self.points.iter().take_while(|p| p.pct <= 0.0).count();
            let threshold = self.points[zero_len - 1].temp;
            let next = self.points.get(zero_len).map(|p| p.temp);
            Some((threshold, true, next))
        } else if yield_below_min {
            let next = self.points.get(1).map(|p| p.temp);
            Some((first.temp, false, next))
        } else {
            None
        }
    }

    /// Temperature threshold (°C) at which this curve yields control back to
    /// macOS, if yielding is enabled via a leading `0%` point or `yield_below_min`.
    pub fn yield_threshold(&self, yield_below_min: bool) -> Option<f32> {
        self.yield_spec(yield_below_min).map(|(t, _, _)| t)
    }

    /// Decides whether the curve should yield fan control to macOS (allowing
    /// fans to drop to 0 RPM at idle) with hysteresis to avoid flapping.
    pub fn should_yield(&self, temp: f32, currently_yielded: bool, yield_below_min: bool) -> bool {
        if !temp.is_finite() {
            return false;
        }
        let Some((threshold, inclusive, next)) = self.yield_spec(yield_below_min) else {
            return false;
        };
        // If every point on the curve is 0%, always yield.
        if inclusive && next.is_none() && self.points.last().is_some_and(|p| p.pct <= 0.0) {
            return true;
        }
        let hyst = match next {
            Some(n) => ((n - threshold) * 0.5).clamp(0.0, YIELD_HYSTERESIS_C),
            None => YIELD_HYSTERESIS_C,
        };
        if currently_yielded {
            temp < threshold + hyst
        } else if inclusive {
            temp <= threshold
        } else {
            temp < threshold
        }
    }

    pub fn to_input_string(&self) -> String {
        self.points
            .iter()
            .map(|p| format!("{}:{}", fmt_num(p.temp), fmt_num(p.pct)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Decides whether a curve evaluation should send a new `SetTarget` command.
///
/// Periodic ticks suppress sub-deadband jitter so idle temperatures do not cause
/// constant tiny RPM writes, while interactive curve edits, initial activation,
/// clamped curve/fan limits, and hardware target drift always apply immediately.
fn should_send_curve_target(fan: &Fan, desired: Option<f32>, rpm: f32, exact: bool) -> bool {
    let Some(d) = desired else {
        return true;
    };
    let min = fan.min.max(0.0).round();
    let max = fan.max.max(min).round();
    let at_limit = (rpm - min).abs() < 1.0 || (rpm - max).abs() < 1.0;
    let threshold = if exact || at_limit {
        1.0
    } else {
        CURVE_RPM_DEADBAND
    };
    let within_deadband = (d - rpm).abs() < threshold;
    let hw_matches = fan.mode == FanMode::Manual && (fan.target - d).abs() < 1.0;
    !(within_deadband && (hw_matches || fan.mode != FanMode::Manual))
}

impl fmt::Display for Curve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, p) in self.points.iter().enumerate() {
            if i > 0 {
                write!(f, " → ")?;
            }
            write!(f, "{}°C:{}%", fmt_num(p.temp), fmt_num(p.pct))?;
        }
        Ok(())
    }
}

fn fmt_num(v: f32) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{:.0}", v.round())
    } else {
        format!("{v:.1}")
    }
}

fn collapse_sep_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    let mut after_sep = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !after_sep {
                pending_space = true;
            }
        } else if ch == ':' || ch == '=' {
            pending_space = false;
            after_sep = true;
            out.push(':');
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            after_sep = false;
            out.push(ch);
        }
    }
    out
}

fn parse_temp(s: &str) -> Option<f32> {
    let s = s.trim();
    let s = s.strip_suffix('c').or_else(|| s.strip_suffix('C')).unwrap_or(s);
    let s = s.strip_suffix('°').unwrap_or(s).trim();
    let v: f32 = s.parse().ok()?;
    (v.is_finite() && (0.0..=120.0).contains(&v)).then_some(v)
}

fn parse_pct(s: &str) -> Option<f32> {
    let s = s.trim();
    let s = s.strip_suffix('%').unwrap_or(s).trim();
    let v: f32 = s.parse().ok()?;
    (v.is_finite() && (0.0..=100.0).contains(&v)).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_smoother_resets_on_sensor_dropout_and_reseeds_on_recovery() {
        let mut s = Smoother::default();
        s.sync(Some(50.0), Duration::ZERO);
        assert_eq!(s.value(), Some(50.0));

        // All sensors fail: smoother must not retain a stale reading.
        s.sync(None, Duration::from_secs(1));
        assert_eq!(s.value(), None);

        // When sensors recover, the fresh reading seeds immediately.
        s.sync(Some(78.0), Duration::from_secs(1));
        assert_eq!(s.value(), Some(78.0));
    }

    #[test]
    fn curve_target_deadband_and_overrides() {
        let fan = Fan {
            index: 0,
            name: "Left Fan".into(),
            min: 1350.0,
            max: 5349.0,
            actual: 3000.0,
            target: 3000.0,
            mode: FanMode::Manual,
            md_key: None,
        };

        // First activation always sends.
        assert!(should_send_curve_target(&fan, None, 3000.0, false));

        // Small periodic jitter inside deadband is suppressed when hardware matches desired.
        assert!(!should_send_curve_target(&fan, Some(3000.0), 3024.0, false));
        assert!(!should_send_curve_target(&fan, Some(3000.0), 2976.0, false));

        // Reaching or exceeding deadband triggers an update.
        assert!(should_send_curve_target(&fan, Some(3000.0), 3025.0, false));
        assert!(should_send_curve_target(&fan, Some(3000.0), 2975.0, false));

        // Interactive edits bypass the deadband down to 1 RPM.
        assert!(should_send_curve_target(&fan, Some(3000.0), 3010.0, true));
        assert!(!should_send_curve_target(&fan, Some(3000.0), 3000.0, true));

        // Fan min/max limits snap cleanly instead of stopping short.
        let mut near_max = fan.clone();
        near_max.target = 5335.0;
        assert!(should_send_curve_target(
            &near_max,
            Some(5335.0),
            5349.0,
            false
        ));
        near_max.target = 5349.0;
        assert!(!should_send_curve_target(
            &near_max,
            Some(5349.0),
            5349.0,
            false
        ));

        // A clamped endpoint can be away from either hardware RPM limit.
        let curve = Curve::parse("40:30,60:60").unwrap();
        let endpoint = curve.rpm_for(&fan, 60.0).round();
        let mut near_end = fan.clone();
        near_end.target = endpoint - 10.0;
        assert_eq!(
            curve.target_update(&near_end, Some(near_end.target), 61.0, false),
            Some(endpoint)
        );

        // Hardware target drift in Manual mode forces a re-send even inside deadband.
        let mut drifted = fan.clone();
        drifted.target = 2500.0;
        assert!(should_send_curve_target(
            &drifted,
            Some(3000.0),
            3005.0,
            false
        ));

        // While unlocking (mode != Manual), stay quiet inside deadband to avoid flooding.
        let mut unlocking = fan;
        unlocking.mode = FanMode::System;
        unlocking.target = 0.0;
        assert!(!should_send_curve_target(
            &unlocking,
            Some(3000.0),
            3015.0,
            false
        ));
        assert!(should_send_curve_target(
            &unlocking,
            Some(3000.0),
            3030.0,
            false
        ));
    }

    #[test]
    fn piecewise_linear_interpolation() {
        let c = Curve::default(); // (40, 30) -> (60, 60) -> (90, 100)
        assert!((c.eval(25.0) - 30.0).abs() < 1e-4);
        assert!((c.eval(40.0) - 30.0).abs() < 1e-4);
        assert!((c.eval(50.0) - 45.0).abs() < 1e-4);
        assert!((c.eval(60.0) - 60.0).abs() < 1e-4);
        assert!((c.eval(75.0) - 80.0).abs() < 1e-4);
        assert!((c.eval(90.0) - 100.0).abs() < 1e-4);
        assert!((c.eval(105.0) - 100.0).abs() < 1e-4);
    }

    #[test]
    fn parse_formats_and_sorting() {
        let expected = Curve::default();
        for input in [
            "40:30,60:60,90:100",
            "40c:30%,60c:60%,90c:100%",
            "40C:30%, 60C:60%, 90C:100%",
            "40°C:30% → 60°C:60% → 90°C:100%",
            "(40c, 30%) -> (60c, 60%) -> (90c, 100%)",
            "90c=100% 60c=60% 40c=30%",
            "90:100;60:60;40:30",
        ] {
            let parsed = Curve::parse(input).unwrap_or_else(|e| panic!("failed on '{input}': {e}"));
            assert_eq!(parsed, expected, "mismatch for '{input}'");
        }
    }

    #[test]
    fn rpm_mapping() {
        let c = Curve::default();
        let fan = Fan {
            index: 0,
            name: "Left Fan".into(),
            min: 1000.0,
            max: 5000.0,
            actual: 0.0,
            target: 0.0,
            mode: FanMode::Auto,
            md_key: None,
        };
        assert!((c.rpm_for(&fan, 40.0) - 2200.0).abs() < 1e-3); // 30%
        assert!((c.rpm_for(&fan, 60.0) - 3400.0).abs() < 1e-3); // 60%
        assert!((c.rpm_for(&fan, 90.0) - 5000.0).abs() < 1e-3); // 100%
    }

    #[test]
    fn editing_keeps_points_ordered() {
        let mut c = Curve::default();
        c.move_point(1, 95.0, 120.0); // clamped between 40 and 90, pct capped
        assert_eq!(c.points()[1], Point { temp: 89.0, pct: 100.0 });
        c.move_point(0, -5.0, 10.4);
        assert_eq!(c.points()[0], Point { temp: 0.0, pct: 10.0 });
        assert_eq!(c.insert(89.0, 50.0), None);
        assert_eq!(c.insert(70.0, 50.0), Some(1));
        assert_eq!(c.points().len(), 4);
        assert!(c.remove(2));
        assert!(c.remove(1));
        assert!(!c.remove(0)); // keeps two points
        c.nudge_pct(0, -50.0);
        assert_eq!(c.points()[0].pct, 0.0);
    }

    #[test]
    fn reject_invalid_curves() {
        assert!(Curve::parse("").is_err());
        assert!(Curve::parse("40:120").is_err());
        assert!(Curve::parse("200:50").is_err());
        assert!(Curve::parse("60:40,60:80").is_err());
        assert!(Curve::parse("(40, 30").is_err());
    }

    #[test]
    fn smoother_seeds_immediately_without_cold_start_lag() {
        let mut s = Smoother::default();
        assert_eq!(s.value(), None);
        assert_eq!(s.update(55.0, Duration::ZERO), Some(55.0));
        assert_eq!(s.value(), Some(55.0));
    }

    #[test]
    fn smoother_damps_short_spikes() {
        let mut s = Smoother::default();
        let tick = Duration::from_secs(1);
        s.update(50.0, Duration::ZERO);

        // A 1-second +40°C burst should move smoothed temp by <20% of the spike.
        let after_1s = s.update(90.0, tick).unwrap();
        assert!(
            after_1s > 56.0 && after_1s < 58.0,
            "1s spike should be strongly damped, got {after_1s}"
        );

        // A 2-second burst still stays well below the raw peak.
        let after_2s = s.update(90.0, tick).unwrap();
        assert!(
            after_2s > 62.0 && after_2s < 64.5,
            "2s spike should stay damped, got {after_2s}"
        );

        // Once the burst ends, the smoothed reading decays smoothly back down.
        let cool_1 = s.update(50.0, tick).unwrap();
        let cool_2 = s.update(50.0, tick).unwrap();
        assert!(cool_1 < after_2s && cool_2 < cool_1 && cool_2 > 50.0);
    }

    #[test]
    fn smoother_converges_on_sustained_load_and_rises_faster_than_it_falls() {
        let tick = Duration::from_secs(1);

        let mut up = Smoother::default();
        up.update(50.0, Duration::ZERO);
        for _ in 0..5 {
            up.update(90.0, tick);
        }
        let up_5s = up.value().unwrap();
        // After 1 time constant (5s), EMA reaches 1 - 1/e ≈ 63.2% of the +40°C step (~75.3°C).
        assert!((up_5s - 75.28).abs() < 0.2, "5s step response: {up_5s}");
        for _ in 0..10 {
            up.update(90.0, tick);
        }
        let up_15s = up.value().unwrap();
        // After 3 time constants (15s), EMA reaches ~95% of the step (~88.0°C).
        assert!((up_15s - 88.0).abs() < 0.2, "15s step response: {up_15s}");

        let mut down = Smoother::default();
        down.update(90.0, Duration::ZERO);
        for _ in 0..5 {
            down.update(50.0, tick);
        }
        let down_5s = down.value().unwrap();
        // Cooling uses tau_down = 10s, so 5s covers ~39.3% of the 40°C drop (~74.3°C).
        assert!((down_5s - 74.26).abs() < 0.2, "5s cool-down response: {down_5s}");
        assert!(
            (up_5s - 50.0) > (90.0 - down_5s),
            "heating must respond faster than cooling"
        );
    }

    #[test]
    fn smoother_is_invariant_to_poll_interval_and_handles_edge_cases() {
        // Ten 100ms steps at constant input equal one 1s step.
        let mut fast = Smoother::default();
        let mut slow = Smoother::default();
        fast.update(50.0, Duration::ZERO);
        slow.update(50.0, Duration::ZERO);
        for _ in 0..10 {
            fast.update(90.0, Duration::from_millis(100));
        }
        slow.update(90.0, Duration::from_secs(1));
        assert!((fast.value().unwrap() - slow.value().unwrap()).abs() < 1e-4);

        // Zero dt keeps the existing smoothed value intact.
        let before = slow.value().unwrap();
        assert_eq!(slow.update(100.0, Duration::ZERO), Some(before));

        // Non-finite samples are ignored without poisoning state.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(slow.update(bad, Duration::from_secs(1)), Some(before));
        }

        // Long gap (e.g. sleep/wake) snaps cleanly to the live reading.
        let woke = slow.update(42.0, Duration::from_secs(3600)).unwrap();
        assert!((woke - 42.0).abs() < 1e-4);

        // Reset clears state so the next reading seeds freshly.
        slow.reset();
        assert_eq!(slow.value(), None);
        assert_eq!(slow.update(f32::NAN, Duration::from_secs(1)), None);
        assert_eq!(slow.update(68.0, Duration::from_secs(1)), Some(68.0));

        // Zero time constants act as a direct pass-through.
        let mut passthrough = Smoother::new(Duration::ZERO, Duration::ZERO);
        assert_eq!(passthrough.update(40.0, Duration::ZERO), Some(40.0));
        assert_eq!(passthrough.update(85.0, Duration::from_secs(1)), Some(85.0));
        assert_eq!(passthrough.update(45.0, Duration::from_secs(1)), Some(45.0));
    }

    #[test]
    fn curve_yield_zero_pct_with_hysteresis() {
        let c = Curve::parse("60:0,70:15,80:40,90:75,100:95,105:100").unwrap();
        assert_eq!(c.yield_threshold(false), Some(60.0));

        // Idle at 45°C: yields immediately even without explicit --curve-yield.
        assert!(c.should_yield(45.0, false, false));
        assert!(c.should_yield(60.0, false, false));
        assert!(!c.should_yield(60.5, false, false));

        // While yielded, stays yielded until temp reaches 60 + 2 = 62°C.
        assert!(c.should_yield(60.5, true, false));
        assert!(c.should_yield(61.9, true, false));
        assert!(!c.should_yield(62.0, true, false));

        // Once re-engaged, stays engaged until cooling back to <= 60°C.
        assert!(!c.should_yield(61.0, false, false));
        assert!(c.should_yield(60.0, false, false));

        // Leading flat 0% segment uses the last leading 0% point (60°C).
        let flat_zero = Curve::parse("40:0,60:0,70:25").unwrap();
        assert_eq!(flat_zero.yield_threshold(false), Some(60.0));
        assert!(flat_zero.should_yield(58.0, false, false));
        assert!(flat_zero.should_yield(61.5, true, false));
        assert!(!flat_zero.should_yield(62.0, true, false));

        // Tight segment caps hysteresis to half the gap so it re-engages before the next point.
        let tight = Curve::parse("60:0,62:20,80:100").unwrap();
        assert!(tight.should_yield(60.9, true, false));
        assert!(!tight.should_yield(61.0, true, false));

        // Non-finite temps never trigger yield.
        assert!(!c.should_yield(f32::NAN, false, false));
        assert!(!c.should_yield(f32::INFINITY, true, false));
    }

    #[test]
    fn curve_yield_nonzero_lowest_point_requires_opt_in() {
        let c = Curve::default(); // 40:30, 60:60, 90:100
        assert_eq!(c.yield_threshold(false), None);
        assert!(!c.should_yield(30.0, false, false));
        assert!(!c.should_yield(30.0, true, false));

        // With yield_below_min enabled, yields strictly below 40°C and re-engages at 42°C.
        assert_eq!(c.yield_threshold(true), Some(40.0));
        assert!(c.should_yield(39.9, false, true));
        assert!(!c.should_yield(40.0, false, true));
        assert!(c.should_yield(41.9, true, true));
        assert!(!c.should_yield(42.0, true, true));
    }
}
