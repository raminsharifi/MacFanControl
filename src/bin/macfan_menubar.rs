//! Native macOS menu bar & GUI application for `macfan`.
//!
//! Uses AppKit/Foundation via `libobjc` FFI with zero extra crate dependencies.
//! Supports 3 modes (Auto, Custom slider/presets, Full Blast) and compact menu
//! bar layouts showing fan RPM and key temperatures across Intel and Apple
//! Silicon Macs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use macfan::control::{self, Cmd, Controller, Note};
use macfan::fan::{self, Fan, FanMode};
use macfan::smc::{self, Smc};
use macfan::temps::Temps;

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;

const NIL: Id = std::ptr::null_mut();
const APPLY_TIMEOUT: Duration = Duration::from_secs(45);

#[repr(C)]
#[derive(Copy, Clone)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect {
        origin: NSPoint { x, y },
        size: NSSize { width, height },
    }
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSFontAttributeName: Id;
    static NSParagraphStyleAttributeName: Id;
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> bool;
}

unsafe fn cls(name: &str) -> Class {
    let c = CString::new(name).unwrap();
    unsafe { objc_getClass(c.as_ptr()) }
}

unsafe fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    unsafe { sel_registerName(c.as_ptr()) }
}

unsafe fn msg0(obj: Id, s: Sel) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s)
    }
}

unsafe fn msg0_f64(obj: Id, s: Sel) -> f64 {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> f64 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s)
    }
}

unsafe fn msg1_id(obj: Id, s: Sel, a: Id) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_i64(obj: Id, s: Sel, a: i64) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, i64) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_bool(obj: Id, s: Sel, a: bool) {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, bool) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a);
    }
}

unsafe fn msg1_f64(obj: Id, s: Sel, a: f64) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, f64) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_f64_void(obj: Id, s: Sel, a: f64) {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, f64) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a);
    }
}

unsafe fn perform_on_main_thread(target: Id, s: Sel) {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel, Id, bool) =
            std::mem::transmute(objc_msgSend as *const ());
        f(
            target,
            sel("performSelectorOnMainThread:withObject:waitUntilDone:"),
            s,
            NIL,
            false,
        );
    }
}

unsafe fn nsstring(s: &str) -> Id {
    let c = CString::new(s).unwrap_or_else(|_| CString::new("?").unwrap());
    unsafe {
        let str_cls = cls("NSString");
        let f: unsafe extern "C" fn(Class, Sel, *const c_char) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        f(str_cls, sel("stringWithUTF8String:"), c.as_ptr())
    }
}

unsafe fn autorelease_pool_push() -> Id {
    unsafe {
        let pool_cls = cls("NSAutoreleasePool");
        let obj = msg0(pool_cls, sel("alloc"));
        msg0(obj, sel("init"))
    }
}

unsafe fn autorelease_pool_pop(pool: Id) {
    unsafe {
        msg0(pool, sel("drain"));
    }
}

fn sysctl_str(key: &str) -> Option<String> {
    Command::new("sysctl")
        .args(["-n", key])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn chip_needs_setpoint_filter(chip: &str) -> bool {
    let chip = chip.trim();
    ["Apple M5 Ultra", "Apple M5 Max"]
        .iter()
        .any(|c| chip.eq_ignore_ascii_case(c))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ApplyMode {
    Auto,
    Full,
    Rpm(f32),
    Pct(f32),
}

fn parse_apply_arg(arg: &str) -> Result<ApplyMode, String> {
    if arg == "auto" {
        return Ok(ApplyMode::Auto);
    }
    if arg == "full" {
        return Ok(ApplyMode::Full);
    }
    if let Some(rpm_str) = arg.strip_prefix("rpm:") {
        let rpm: f32 = rpm_str
            .parse()
            .map_err(|_| format!("invalid rpm '{rpm_str}'"))?;
        if !rpm.is_finite() || rpm < 0.0 {
            return Err(format!("invalid rpm '{rpm_str}'"));
        }
        return Ok(ApplyMode::Rpm(rpm));
    }
    if let Some(pct_str) = arg.strip_prefix("pct:") {
        let pct: f32 = pct_str
            .parse()
            .map_err(|_| format!("invalid percentage '{pct_str}'"))?;
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return Err(format!("percentage out of range 0..=100: '{pct_str}'"));
        }
        return Ok(ApplyMode::Pct(pct));
    }
    Err(format!("unknown apply mode '{arg}'"))
}

fn build_osascript_command(exe: &str, arg: &str) -> Result<String, String> {
    if exe.contains(['\n', '\r', '\0']) || arg.contains(['\n', '\r', '\0']) {
        return Err("invalid control character in command path or argument".into());
    }
    parse_apply_arg(arg)?;
    let exe_q = exe.replace('\'', "'\\''");
    let arg_q = arg.replace('\'', "'\\''");
    let shell_cmd = format!("'{exe_q}' --apply '{arg_q}'");
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!(
        "do shell script \"{escaped}\" with administrator privileges"
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePreset {
    Auto,
    Custom,
    FullBlast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavbarStyle {
    TwoLine,    // Line 1: 7.2K H79° / Line 2: G61° B34°
    SingleLine, // 7.2K · H79° G61° B34°
    Minimal,    // 7.2K · 79°
}

#[derive(Clone, Copy)]
struct UiHandles {
    status_item: Id,
    header_item: Id,
    hotspot_item: Id,
    gpu_item: Id,
    battery_item: Id,
    avg_item: Id,
    mode_auto_item: Id,
    mode_custom_item: Id,
    mode_full_item: Id,
    nav_two_item: Id,
    nav_single_item: Id,
    nav_min_item: Id,
    window: Id,
    win_fan_label: Id,
    win_hotspot_label: Id,
    win_gpu_label: Id,
    win_bat_label: Id,
    win_avg_label: Id,
    win_slider: Id,
    win_slider_label: Id,
    win_feedback_label: Id,
    delegate: Id,
}

struct AppState {
    smc: Smc,
    fans: Vec<Fan>,
    temps: Temps,
    model: String,
    /// Target RPM on single-fan Macs, or percentage (0..=100) on multi-fan Macs.
    custom_value: f32,
    navbar_style: NavbarStyle,
    ui: UiHandles,
}

struct ApplyOutcome {
    result: Result<String, String>,
    quit_on_success: bool,
}

static APPLY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static APPLY_RESULT: Mutex<Option<ApplyOutcome>> = Mutex::new(None);

thread_local! {
    static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn mode_label(mode: FanMode) -> &'static str {
    match mode {
        FanMode::Auto => "AUTO",
        FanMode::Manual => "MANUAL",
        FanMode::System => "SYSTEM",
    }
}

fn any_manual(fans: &[Fan]) -> bool {
    fans.iter().any(|f| f.mode == FanMode::Manual)
}

fn current_preset(fans: &[Fan]) -> ActivePreset {
    if fans.is_empty() {
        return ActivePreset::Auto;
    }
    let any_man = fans.iter().any(|f| f.mode == FanMode::Manual);
    if !any_man {
        return ActivePreset::Auto;
    }
    let all_full = fans
        .iter()
        .all(|f| f.mode == FanMode::Manual && f.target >= f.max - 50.0);
    if all_full {
        ActivePreset::FullBlast
    } else {
        ActivePreset::Custom
    }
}

fn battery_temp_from(temps: &HashMap<String, f32>) -> Option<f32> {
    ["TB0T", "TB1T", "TB2T"]
        .iter()
        .filter_map(|k| temps.get(*k).copied())
        .reduce(f32::max)
}

fn gpu_temp_from(temps: &HashMap<String, f32>) -> Option<(&str, f32)> {
    temps
        .iter()
        .filter(|(k, _)| {
            matches!(k.as_str(), "TCGC" | "TG0P" | "TG0D" | "TGDD")
                || k.starts_with("Tg")
                || k.starts_with("TG")
        })
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(k, &v)| (k.as_str(), v))
}

fn format_rpm_short(rpm: f32) -> String {
    if rpm >= 1000.0 {
        format!("{:.1}K", rpm / 1000.0)
    } else {
        format!("{:.0}", rpm.max(0.0))
    }
}

fn rpm_pct(rpm: f32, min: f32, max: f32) -> f32 {
    if max <= min {
        return 0.0;
    }
    ((rpm - min) / (max - min) * 100.0).clamp(0.0, 100.0)
}

fn pct_to_rpm(pct: f32, min: f32, max: f32) -> f32 {
    if max <= min {
        return min.max(0.0);
    }
    let clamped = pct.clamp(0.0, 100.0);
    (min + (max - min) * (clamped / 100.0)).clamp(min, max)
}

fn temp_badge(t: f32, warn: f32, hot: f32) -> &'static str {
    if t >= hot {
        "Hot"
    } else if t >= warn {
        "Warm"
    } else {
        "Normal"
    }
}

fn full_blast_label(fans: &[Fan]) -> String {
    if fans.is_empty() {
        return "Mode: Full Blast".into();
    }
    let maxes: Vec<String> = fans.iter().map(|f| format_rpm_short(f.max)).collect();
    format!("Mode: Full Blast (max {} RPM)", maxes.join(" / "))
}

fn custom_target_label(fans: &[Fan], custom_value: f32) -> String {
    if fans.is_empty() {
        return "Custom Target: N/A (no fans detected)".into();
    }
    if fans.len() == 1 {
        let f = &fans[0];
        let rpm = custom_value.clamp(f.min, f.max);
        let pct = rpm_pct(rpm, f.min, f.max);
        return format!(
            "Custom Target: {rpm:.0} RPM ({} · {pct:.0}%)",
            format_rpm_short(rpm)
        );
    }
    let pct = custom_value.clamp(0.0, 100.0);
    let per_fan: Vec<String> = fans
        .iter()
        .map(|f| {
            let rpm = pct_to_rpm(pct, f.min, f.max);
            format!("{} {:.0}", f.name, rpm)
        })
        .collect();
    format!("Custom Target: {pct:.0}% ({} RPM)", per_fan.join(" · "))
}

fn format_navbar_title(
    fans: &[Fan],
    hotspot: Option<f32>,
    gpu: Option<f32>,
    bat: Option<f32>,
    style: NavbarStyle,
) -> String {
    let rpm_short = fans
        .iter()
        .map(|f| f.actual)
        .reduce(f32::max)
        .map(format_rpm_short)
        .unwrap_or_else(|| "--".to_string());

    match style {
        NavbarStyle::TwoLine => {
            let h = hotspot
                .map(|v| format!("H{v:.0}°"))
                .unwrap_or_else(|| "H--".into());
            let mut l2 = Vec::with_capacity(2);
            if let Some(g) = gpu {
                l2.push(format!("G{g:.0}°"));
            }
            if let Some(b) = bat {
                l2.push(format!("B{b:.0}°"));
            }
            if l2.is_empty() {
                format!("{rpm_short}\n{h}")
            } else {
                format!("{rpm_short} {h}\n{}", l2.join(" "))
            }
        }
        NavbarStyle::Minimal => match hotspot {
            Some(h) => format!("{rpm_short} · {h:.0}°"),
            None => rpm_short,
        },
        NavbarStyle::SingleLine => {
            let mut parts = Vec::with_capacity(3);
            if let Some(h) = hotspot {
                parts.push(format!("H{h:.0}°"));
            }
            if let Some(g) = gpu {
                parts.push(format!("G{g:.0}°"));
            }
            if let Some(b) = bat {
                parts.push(format!("B{b:.0}°"));
            }
            if parts.is_empty() {
                rpm_short
            } else {
                format!("{rpm_short} · {}", parts.join(" "))
            }
        }
    }
}

unsafe fn set_navbar_attributed_title(button: Id, text: &str, two_line: bool) {
    unsafe {
        let style = msg0(
            msg0(cls("NSMutableParagraphStyle"), sel("alloc")),
            sel("init"),
        );
        if two_line {
            msg1_i64(style, sel("setAlignment:"), 1); // NSTextAlignmentCenter
            msg1_f64_void(style, sel("setMaximumLineHeight:"), 9.5);
            msg1_f64_void(style, sel("setMinimumLineHeight:"), 9.5);
            msg1_f64_void(style, sel("setLineSpacing:"), 0.0);
            msg1_f64_void(style, sel("setParagraphSpacing:"), 0.0);
        }

        let font_size = if two_line { 8.5 } else { 11.5 };
        let font_weight = if two_line { 0.2 } else { 0.0 };
        let font_f: unsafe extern "C" fn(Class, Sel, f64, f64) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let font = font_f(
            cls("NSFont"),
            sel("monospacedDigitSystemFontOfSize:weight:"),
            font_size,
            font_weight,
        );

        let objs = [font, style];
        let keys = [NSFontAttributeName, NSParagraphStyleAttributeName];
        let dict_f: unsafe extern "C" fn(Class, Sel, *const Id, *const Id, usize) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let attrs = dict_f(
            cls("NSDictionary"),
            sel("dictionaryWithObjects:forKeys:count:"),
            objs.as_ptr(),
            keys.as_ptr(),
            2,
        );
        msg0(style, sel("release"));

        let attr_alloc = msg0(cls("NSAttributedString"), sel("alloc"));
        let attr_init: unsafe extern "C" fn(Id, Sel, Id, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let attr_str = attr_init(
            attr_alloc,
            sel("initWithString:attributes:"),
            nsstring(text),
            attrs,
        );
        msg1_id(button, sel("setAttributedTitle:"), attr_str);
        msg0(attr_str, sel("release"));
    }
}

struct UiSnapshot {
    ui: UiHandles,
    bar_title: String,
    navbar_style: NavbarStyle,
    preset: ActivePreset,
    header_text: String,
    hotspot_text: String,
    gpu_text: String,
    batt_text: String,
    avg_text: String,
    win_fan_text: String,
    win_hotspot_text: String,
    win_gpu_text: String,
    win_bat_text: String,
    win_avg_text: String,
}

fn refresh_ui() {
    let snapshot = STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let st = borrow.as_mut()?;

        for f in &mut st.fans {
            fan::refresh(&st.smc, f);
        }
        st.temps.refresh(&st.smc);

        let hottest = st.temps.hottest().map(|(k, &t)| (k.clone(), t));
        let hotspot_val = hottest.as_ref().map(|(_, t)| *t);
        let gpu = gpu_temp_from(&st.temps.temps).map(|(k, t)| (k.to_string(), t));
        let gpu_val = gpu.as_ref().map(|(_, t)| *t);
        let bat_val = battery_temp_from(&st.temps.temps);

        let preset = current_preset(&st.fans);
        let preset_tag = match preset {
            ActivePreset::Auto => "Auto",
            ActivePreset::Custom => "Custom",
            ActivePreset::FullBlast => "Full Blast",
        };

        let bar_title =
            format_navbar_title(&st.fans, hotspot_val, gpu_val, bat_val, st.navbar_style);

        let header_text = if st.fans.is_empty() {
            format!("{} · No fans detected", st.model)
        } else if st.fans.len() == 1 {
            let f = &st.fans[0];
            format!(
                "{} · {}: {:.0} / {:.0} RPM [{}]",
                st.model,
                f.name,
                f.actual,
                f.target,
                mode_label(f.mode)
            )
        } else {
            let summary: Vec<String> = st
                .fans
                .iter()
                .map(|f| {
                    format!(
                        "{}: {:.0} [{}]",
                        f.name,
                        f.actual,
                        mode_label(f.mode)
                    )
                })
                .collect();
            format!("{} · {}", st.model, summary.join(" | "))
        };

        let hotspot_text = match &hottest {
            Some((k, t)) => format!("Hottest: {t:.1}°C ({k})"),
            None => "Hottest: --".to_string(),
        };
        let gpu_text = match &gpu {
            Some((k, t)) => format!("GPU ({k}): {t:.1}°C"),
            None => "GPU: N/A".to_string(),
        };
        let batt_text = match bat_val {
            Some(t) => format!("Battery (Max): {t:.1}°C"),
            None => "Battery: N/A".to_string(),
        };
        let avg_text = format!(
            "Avg ({} sensors): {:.1}°C",
            st.temps.sensor_count(),
            st.temps.avg()
        );

        let win_fan_text = if st.fans.is_empty() {
            "No fans detected".to_string()
        } else if st.fans.len() == 1 {
            let f = &st.fans[0];
            format!(
                "{}: {:.0} RPM ({}) · Target {:.0} RPM · [{preset_tag}]",
                f.name,
                f.actual,
                format_rpm_short(f.actual),
                f.target
            )
        } else {
            let parts: Vec<String> = st
                .fans
                .iter()
                .map(|f| format!("{}: {:.0} RPM", f.name, f.actual))
                .collect();
            format!("{} · [{preset_tag}]", parts.join(" · "))
        };
        let win_hotspot_text = match &hottest {
            Some((k, t)) => format!("Hottest ({k}): {t:.1}°C — {}", temp_badge(*t, 75.0, 92.0)),
            None => "Hottest: --".to_string(),
        };
        let win_gpu_text = match &gpu {
            Some((k, t)) => format!("GPU ({k}): {t:.1}°C — {}", temp_badge(*t, 70.0, 88.0)),
            None => "GPU: N/A".to_string(),
        };
        let win_bat_text = match bat_val {
            Some(t) => format!("Battery: {t:.1}°C — {}", temp_badge(t, 38.0, 44.0)),
            None => "Battery: N/A".to_string(),
        };
        let win_avg_text = format!(
            "All Sensors Avg ({}): {:.1}°C",
            st.temps.sensor_count(),
            st.temps.avg()
        );

        Some(UiSnapshot {
            ui: st.ui,
            bar_title,
            navbar_style: st.navbar_style,
            preset,
            header_text,
            hotspot_text,
            gpu_text,
            batt_text,
            avg_text,
            win_fan_text,
            win_hotspot_text,
            win_gpu_text,
            win_bat_text,
            win_avg_text,
        })
    });

    let Some(s) = snapshot else { return };

    unsafe {
        let pool = autorelease_pool_push();
        let button = msg0(s.ui.status_item, sel("button"));
        if !button.is_null() {
            set_navbar_attributed_title(
                button,
                &s.bar_title,
                s.navbar_style == NavbarStyle::TwoLine,
            );
        }
        msg1_id(s.ui.header_item, sel("setTitle:"), nsstring(&s.header_text));
        msg1_id(
            s.ui.hotspot_item,
            sel("setTitle:"),
            nsstring(&s.hotspot_text),
        );
        msg1_id(s.ui.gpu_item, sel("setTitle:"), nsstring(&s.gpu_text));
        msg1_id(s.ui.battery_item, sel("setTitle:"), nsstring(&s.batt_text));
        msg1_id(s.ui.avg_item, sel("setTitle:"), nsstring(&s.avg_text));

        msg1_i64(
            s.ui.mode_auto_item,
            sel("setState:"),
            i64::from(s.preset == ActivePreset::Auto),
        );
        msg1_i64(
            s.ui.mode_custom_item,
            sel("setState:"),
            i64::from(s.preset == ActivePreset::Custom),
        );
        msg1_i64(
            s.ui.mode_full_item,
            sel("setState:"),
            i64::from(s.preset == ActivePreset::FullBlast),
        );
        msg1_i64(
            s.ui.nav_two_item,
            sel("setState:"),
            i64::from(s.navbar_style == NavbarStyle::TwoLine),
        );
        msg1_i64(
            s.ui.nav_single_item,
            sel("setState:"),
            i64::from(s.navbar_style == NavbarStyle::SingleLine),
        );
        msg1_i64(
            s.ui.nav_min_item,
            sel("setState:"),
            i64::from(s.navbar_style == NavbarStyle::Minimal),
        );

        msg1_id(
            s.ui.win_fan_label,
            sel("setStringValue:"),
            nsstring(&s.win_fan_text),
        );
        msg1_id(
            s.ui.win_hotspot_label,
            sel("setStringValue:"),
            nsstring(&s.win_hotspot_text),
        );
        msg1_id(
            s.ui.win_gpu_label,
            sel("setStringValue:"),
            nsstring(&s.win_gpu_text),
        );
        msg1_id(
            s.ui.win_bat_label,
            sel("setStringValue:"),
            nsstring(&s.win_bat_text),
        );
        msg1_id(
            s.ui.win_avg_label,
            sel("setStringValue:"),
            nsstring(&s.win_avg_text),
        );
        autorelease_pool_pop(pool);
    }
}

fn apply_smc_command(arg: &str) -> Result<(), String> {
    let mode = parse_apply_arg(arg)?;
    if !smc::is_root() {
        return Err("permission denied — administrator privileges required".into());
    }
    let smc = Smc::open().map_err(|e| format!("open SMC: {e}"))?;
    let fans = fan::discover(&smc).map_err(|e| format!("discover fans: {e}"))?;
    if fans.is_empty() {
        return Err("no fans detected".into());
    }

    // Use `control::force_auto` directly so `Ftst` is properly cleared on
    // M3/M4 Macs even though this helper is a short-lived process.
    if mode == ApplyMode::Auto {
        let problems = control::force_auto(&smc, &fans);
        return if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        };
    }

    let ctrl = Controller::spawn(fans.clone()).map_err(|e| format!("spawn controller: {e}"))?;
    for (i, f) in fans.iter().enumerate() {
        let rpm = match mode {
            ApplyMode::Full => f.max,
            ApplyMode::Rpm(v) => v.clamp(f.min, f.max),
            ApplyMode::Pct(pct) => pct_to_rpm(pct, f.min, f.max),
            ApplyMode::Auto => unreachable!(),
        };
        ctrl.send(Cmd::SetTarget { index: i, rpm });
    }

    let mut applied = 0usize;
    let mut err_msg = None;
    while applied < fans.len() {
        match ctrl.rx.recv_timeout(APPLY_TIMEOUT) {
            Ok(Note::Applied) => applied += 1,
            Ok(Note::Error { text, .. }) => {
                err_msg = Some(text);
                break;
            }
            Ok(Note::Info(_)) => {}
            Err(_) => {
                err_msg = Some("timed out waiting for SMC write".into());
                break;
            }
        }
    }

    if err_msg.is_some() {
        ctrl.send(Cmd::QuitRestore);
    } else {
        ctrl.send(Cmd::QuitKeep);
    }
    drop(ctrl);

    match err_msg {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn run_privileged_apply(arg: &str) -> Result<(), String> {
    if smc::is_root() {
        return apply_smc_command(arg);
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| "executable path is not valid UTF-8".to_string())?;
    let script = build_osascript_command(exe_str, arg)?;
    let out = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| format!("osascript failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.contains("User canceled") || msg.contains("-128") {
            Err("Canceled by user".into())
        } else if msg.is_empty() {
            Err("Failed to apply fan settings".into())
        } else {
            Err(msg)
        }
    }
}

fn set_feedback(msg: &str) {
    let label = STATE.with(|cell| cell.borrow().as_ref().map(|st| st.ui.win_feedback_label));
    if let Some(lbl) = label {
        unsafe {
            let pool = autorelease_pool_push();
            msg1_id(lbl, sel("setStringValue:"), nsstring(msg));
            autorelease_pool_pop(pool);
        }
    }
}

fn apply_async(arg: String, pending_label: &str, ok_label: String, quit_on_success: bool) {
    let delegate = STATE.with(|cell| cell.borrow().as_ref().map(|st| st.ui.delegate));
    let Some(delegate) = delegate else { return };

    if APPLY_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        set_feedback("Busy — another fan update is in progress…");
        return;
    }

    set_feedback(pending_label);
    let delegate_addr = delegate as usize;
    std::thread::spawn(move || {
        let result = run_privileged_apply(&arg).map(|()| ok_label);
        if let Ok(mut guard) = APPLY_RESULT.lock() {
            *guard = Some(ApplyOutcome {
                result,
                quit_on_success,
            });
        }
        unsafe {
            let pool = autorelease_pool_push();
            perform_on_main_thread(delegate_addr as Id, sel("onApplyDone:"));
            autorelease_pool_pop(pool);
        }
    });
}

fn update_slider_ui(value: f32) {
    let update = STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let st = borrow.as_mut()?;
        if st.fans.is_empty() {
            return None;
        }
        let clamped = if st.fans.len() == 1 {
            let f = &st.fans[0];
            value.clamp(f.min, f.max)
        } else {
            value.clamp(0.0, 100.0)
        };
        st.custom_value = clamped;
        let text = custom_target_label(&st.fans, clamped);
        Some((st.ui.win_slider, st.ui.win_slider_label, clamped, text))
    });

    if let Some((slider, label, val, text)) = update {
        unsafe {
            let pool = autorelease_pool_push();
            msg1_f64_void(slider, sel("setDoubleValue:"), val as f64);
            msg1_id(label, sel("setStringValue:"), nsstring(&text));
            autorelease_pool_pop(pool);
        }
    }
}

fn apply_pct_preset(pct: f32) {
    let plan = STATE.with(|cell| {
        let borrow = cell.borrow();
        let st = borrow.as_ref()?;
        if st.fans.is_empty() {
            return None;
        }
        if st.fans.len() == 1 {
            let f = &st.fans[0];
            let raw = pct_to_rpm(pct, f.min, f.max);
            let target = ((raw / 50.0).round() * 50.0).clamp(f.min, f.max);
            Some((
                target,
                format!("rpm:{target:.0}"),
                format!("Mode: Custom {pct:.0}% ({target:.0} RPM)"),
            ))
        } else {
            let pct = pct.clamp(0.0, 100.0);
            Some((
                pct,
                format!("pct:{pct:.0}"),
                format!("Mode: Custom {pct:.0}%"),
            ))
        }
    });

    let Some((slider_val, arg, ok_label)) = plan else {
        return;
    };
    update_slider_ui(slider_val);
    apply_async(arg, "Applying custom speed…", ok_label, false);
}

fn show_control_window() {
    refresh_ui();
    let window = STATE.with(|cell| cell.borrow().as_ref().map(|st| st.ui.window));
    if let Some(window) = window {
        unsafe {
            let app = msg0(cls("NSApplication"), sel("sharedApplication"));
            let activate_f: unsafe extern "C" fn(Id, Sel, bool) =
                std::mem::transmute(objc_msgSend as *const ());
            activate_f(app, sel("activateIgnoringOtherApps:"), true);
            msg1_id(window, sel("makeKeyAndOrderFront:"), NIL);
        }
    }
}

fn terminate_app() {
    unsafe {
        let app = msg0(cls("NSApplication"), sel("sharedApplication"));
        msg1_id(app, sel("terminate:"), NIL);
    }
}

fn guard_cb(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

unsafe extern "C" fn on_tick(_this: Id, _cmd: Sel, _timer: Id) {
    guard_cb(refresh_ui);
}

unsafe extern "C" fn on_apply_done(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        APPLY_IN_FLIGHT.store(false, Ordering::Release);
        let outcome = APPLY_RESULT.lock().ok().and_then(|mut g| g.take());
        let Some(outcome) = outcome else { return };
        match outcome.result {
            Ok(ok_label) => {
                set_feedback(&format!("✓ {ok_label}"));
                refresh_ui();
                if outcome.quit_on_success {
                    terminate_app();
                }
            }
            Err(e) => {
                if outcome.quit_on_success {
                    set_feedback(&format!("⚠ Quit canceled: {e}"));
                } else {
                    set_feedback(&format!("⚠ {e}"));
                }
                refresh_ui();
            }
        }
    });
}

unsafe extern "C" fn on_mode_auto(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        apply_async(
            "auto".into(),
            "Restoring Auto mode…",
            "Mode: Auto (macOS controlled)".into(),
            false,
        );
    });
}

unsafe extern "C" fn on_mode_full(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        let ok_label = STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|st| full_blast_label(&st.fans))
                .unwrap_or_else(|| "Mode: Full Blast".into())
        });
        apply_async("full".into(), "Applying Full Blast…", ok_label, false);
    });
}

unsafe extern "C" fn on_open_gui(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(show_control_window);
}

unsafe extern "C" fn on_slider_changed(_this: Id, _cmd: Sel, sender: Id) {
    guard_cb(|| {
        let val = unsafe { msg0_f64(sender, sel("doubleValue")) } as f32;
        let single_fan = STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|st| st.fans.len() == 1)
        });
        let snapped = if single_fan {
            (val / 50.0).round() * 50.0
        } else {
            val.round()
        };
        update_slider_ui(snapped);
    });
}

unsafe extern "C" fn on_apply_custom(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        let plan = STATE.with(|cell| {
            let borrow = cell.borrow();
            let st = borrow.as_ref()?;
            if st.fans.is_empty() {
                return None;
            }
            if st.fans.len() == 1 {
                let rpm = st.custom_value;
                Some((
                    format!("rpm:{rpm:.0}"),
                    format!("Mode: Custom ({rpm:.0} RPM / {})", format_rpm_short(rpm)),
                ))
            } else {
                let pct = st.custom_value.clamp(0.0, 100.0);
                Some((format!("pct:{pct:.0}"), format!("Mode: Custom ({pct:.0}%)")))
            }
        });
        if let Some((arg, ok_label)) = plan {
            apply_async(arg, "Applying custom speed…", ok_label, false);
        }
    });
}

unsafe extern "C" fn on_preset_25(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| apply_pct_preset(25.0));
}

unsafe extern "C" fn on_preset_50(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| apply_pct_preset(50.0));
}

unsafe extern "C" fn on_preset_75(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| apply_pct_preset(75.0));
}

unsafe extern "C" fn on_nav_two(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.navbar_style = NavbarStyle::TwoLine;
            }
        });
        refresh_ui();
    });
}

unsafe extern "C" fn on_nav_single(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.navbar_style = NavbarStyle::SingleLine;
            }
        });
        refresh_ui();
    });
}

unsafe extern "C" fn on_nav_minimal(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.navbar_style = NavbarStyle::Minimal;
            }
        });
        refresh_ui();
    });
}

unsafe extern "C" fn on_quit_restore(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(|| {
        let manual = STATE.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(st) = borrow.as_mut() else {
                return false;
            };
            for f in &mut st.fans {
                fan::refresh(&st.smc, f);
            }
            any_manual(&st.fans)
        });
        if !manual {
            terminate_app();
            return;
        }
        apply_async(
            "auto".into(),
            "Restoring Auto before quitting…",
            "Restored Auto".into(),
            true,
        );
    });
}

unsafe extern "C" fn on_quit_keep(_this: Id, _cmd: Sel, _sender: Id) {
    guard_cb(terminate_app);
}

unsafe fn make_menu_item(title: &str, action: Option<Sel>, target: Id, key: &str) -> Id {
    unsafe {
        let item = msg0(cls("NSMenuItem"), sel("alloc"));
        let f: unsafe extern "C" fn(Id, Sel, Id, Sel, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let act = action.unwrap_or(std::ptr::null_mut());
        let item = f(
            item,
            sel("initWithTitle:action:keyEquivalent:"),
            nsstring(title),
            act,
            nsstring(key),
        );
        if !target.is_null() && action.is_some() {
            msg1_id(item, sel("setTarget:"), target);
        }
        if action.is_none() {
            msg1_bool(item, sel("setEnabled:"), false);
        }
        msg0(item, sel("autorelease"))
    }
}

unsafe fn make_label(text: &str, frame: NSRect, bold: bool, size: f64) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Class, Sel, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let lbl = f(cls("NSTextField"), sel("labelWithString:"), nsstring(text));
        let set_frame: unsafe extern "C" fn(Id, Sel, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(lbl, sel("setFrame:"), frame);

        let font_f: unsafe extern "C" fn(Class, Sel, f64, f64) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let weight = if bold { 0.3 } else { 0.0 };
        let font = font_f(
            cls("NSFont"),
            sel("monospacedDigitSystemFontOfSize:weight:"),
            size,
            weight,
        );
        msg1_id(lbl, sel("setFont:"), font);
        lbl
    }
}

unsafe fn make_button(title: &str, frame: NSRect, target: Id, action: Sel) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Class, Sel, Id, Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let btn = f(
            cls("NSButton"),
            sel("buttonWithTitle:target:action:"),
            nsstring(title),
            target,
            action,
        );
        let set_frame: unsafe extern "C" fn(Id, Sel, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(btn, sel("setFrame:"), frame);
        btn
    }
}

unsafe fn make_slider(min: f64, max: f64, val: f64, frame: NSRect, target: Id, action: Sel) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Class, Sel, f64, f64, f64, Id, Sel) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let sld = f(
            cls("NSSlider"),
            sel("sliderWithValue:minValue:maxValue:target:action:"),
            val,
            min,
            max,
            target,
            action,
        );
        let set_frame: unsafe extern "C" fn(Id, Sel, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(sld, sel("setFrame:"), frame);
        msg1_bool(sld, sel("setContinuous:"), true);
        sld
    }
}

unsafe fn register_delegate() -> Id {
    unsafe {
        let superclass = cls("NSObject");
        let name = CString::new("MacFanMenuDelegate").unwrap();
        let delegate_cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
        let sig = c"v@:@";

        let methods: [(&str, unsafe extern "C" fn(Id, Sel, Id)); 15] = [
            ("onTick:", on_tick),
            ("onApplyDone:", on_apply_done),
            ("onModeAuto:", on_mode_auto),
            ("onModeFull:", on_mode_full),
            ("onOpenGui:", on_open_gui),
            ("onSliderChanged:", on_slider_changed),
            ("onApplyCustom:", on_apply_custom),
            ("onPreset25:", on_preset_25),
            ("onPreset50:", on_preset_50),
            ("onPreset75:", on_preset_75),
            ("onNavTwo:", on_nav_two),
            ("onNavSingle:", on_nav_single),
            ("onNavMinimal:", on_nav_minimal),
            ("onQuitRestore:", on_quit_restore),
            ("onQuitKeep:", on_quit_keep),
        ];
        for (m_name, m_fn) in methods {
            class_addMethod(
                delegate_cls,
                sel(m_name),
                m_fn as *const c_void,
                sig.as_ptr(),
            );
        }
        objc_registerClassPair(delegate_cls);

        let inst = msg0(delegate_cls, sel("alloc"));
        msg0(inst, sel("init"))
    }
}

fn initial_slider_range(fans: &[Fan]) -> (f64, f64, f32) {
    if fans.len() == 1 {
        let f = &fans[0];
        let mid = ((f.min + f.max) * 0.5 / 50.0).round() * 50.0;
        let init = if f.mode == FanMode::Manual {
            f.target
        } else {
            mid
        };
        (f.min as f64, f.max as f64, init.clamp(f.min, f.max))
    } else if fans.len() > 1 {
        let init_pct = if fans.iter().any(|f| f.mode == FanMode::Manual) {
            let sum: f32 = fans.iter().map(|f| rpm_pct(f.target, f.min, f.max)).sum();
            (sum / fans.len() as f32).round().clamp(0.0, 100.0)
        } else {
            50.0
        };
        (0.0, 100.0, init_pct)
    } else {
        (0.0, 100.0, 0.0)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--apply" {
        if let Err(e) = apply_smc_command(&args[2]) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }

    let smc = match Smc::open() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("macfan-menubar: failed to open SMC: {e}");
            std::process::exit(1);
        }
    };
    let fans = fan::discover(&smc).unwrap_or_default();
    let mut temps = Temps::discover(&smc);
    if sysctl_str("machdep.cpu.brand_string").is_some_and(|c| chip_needs_setpoint_filter(&c)) {
        temps.drop_zone_setpoints();
    }
    let model = sysctl_str("hw.model").unwrap_or_else(|| "Mac".into());

    let has_fans = !fans.is_empty();
    let (slider_min, slider_max, init_val) = initial_slider_range(&fans);

    unsafe {
        let pool = autorelease_pool_push();

        let app = msg0(cls("NSApplication"), sel("sharedApplication"));
        msg1_i64(app, sel("setActivationPolicy:"), 1); // NSApplicationActivationPolicyAccessory

        let delegate = register_delegate();

        let status_bar = msg0(cls("NSStatusBar"), sel("systemStatusBar"));
        let status_item = msg1_f64(status_bar, sel("statusItemWithLength:"), -1.0);
        msg0(status_item, sel("retain"));

        let button = msg0(status_item, sel("button"));
        if !button.is_null() {
            let font_f: unsafe extern "C" fn(Class, Sel, f64, f64) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let font = font_f(
                cls("NSFont"),
                sel("monospacedDigitSystemFontOfSize:weight:"),
                11.5,
                0.0,
            );
            msg1_id(button, sel("setFont:"), font);
        }

        // Menu Bar Dropdown
        let menu = msg0(msg0(cls("NSMenu"), sel("alloc")), sel("init"));
        msg1_bool(menu, sel("setAutoenablesItems:"), false);

        let header_item = make_menu_item("Loading…", None, NIL, "");
        let hotspot_item = make_menu_item("Hottest: --", None, NIL, "");
        let gpu_item = make_menu_item("GPU: --", None, NIL, "");
        let battery_item = make_menu_item("Battery: --", None, NIL, "");
        let avg_item = make_menu_item("Avg: --", None, NIL, "");

        let mode_auto_item = make_menu_item(
            "Auto",
            has_fans.then(|| sel("onModeAuto:")),
            delegate,
            "",
        );
        let mode_custom_item = make_menu_item(
            "Custom…",
            has_fans.then(|| sel("onOpenGui:")),
            delegate,
            "",
        );
        let mode_full_item = make_menu_item(
            "Full Blast",
            has_fans.then(|| sel("onModeFull:")),
            delegate,
            "",
        );

        let nav_two_item = make_menu_item(
            "Menu Bar: Compact 2-Line",
            Some(sel("onNavTwo:")),
            delegate,
            "",
        );
        let nav_single_item = make_menu_item(
            "Menu Bar: Single Line (All Temps)",
            Some(sel("onNavSingle:")),
            delegate,
            "",
        );
        let nav_min_item = make_menu_item(
            "Menu Bar: Minimal (RPM + Hottest)",
            Some(sel("onNavMinimal:")),
            delegate,
            "",
        );
        let open_gui_item = make_menu_item("Fan Controls…", Some(sel("onOpenGui:")), delegate, ",");
        let quit_restore_item = make_menu_item(
            if has_fans {
                "Quit & Restore Auto"
            } else {
                "Quit MacFan"
            },
            Some(sel("onQuitRestore:")),
            delegate,
            "q",
        );
        let quit_keep_item = make_menu_item(
            "Quit (Keep Settings)",
            Some(sel("onQuitKeep:")),
            delegate,
            "",
        );

        let add = |item: Id| {
            msg1_id(menu, sel("addItem:"), item);
        };
        add(header_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(hotspot_item);
        add(gpu_item);
        add(battery_item);
        add(avg_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(mode_auto_item);
        add(mode_custom_item);
        add(mode_full_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(nav_two_item);
        add(nav_single_item);
        add(nav_min_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(open_gui_item);
        add(quit_restore_item);
        if has_fans {
            add(quit_keep_item);
        }

        msg1_id(status_item, sel("setMenu:"), menu);
        msg0(menu, sel("release"));

        // Native Control Window (460 x 320)
        let win_alloc = msg0(cls("NSWindow"), sel("alloc"));
        let win_init: unsafe extern "C" fn(Id, Sel, NSRect, u64, u64, bool) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        let window = win_init(
            win_alloc,
            sel("initWithContentRect:styleMask:backing:defer:"),
            rect(200.0, 200.0, 460.0, 320.0),
            7, // Titled | Closable | Miniaturizable
            2, // NSBackingStoreBuffered
            false,
        );
        msg1_id(
            window,
            sel("setTitle:"),
            nsstring(&format!("MacFan Control — {model}")),
        );
        msg1_bool(window, sel("setReleasedWhenClosed:"), false);
        msg0(window, sel("center"));

        let content = msg0(window, sel("contentView"));

        let win_fan_label = make_label("Fan: --", rect(20.0, 276.0, 420.0, 22.0), true, 13.0);
        let win_hotspot_label =
            make_label("Hottest: --", rect(20.0, 248.0, 205.0, 18.0), false, 12.0);
        let win_gpu_label = make_label("GPU: --", rect(235.0, 248.0, 205.0, 18.0), false, 12.0);
        let win_bat_label = make_label("Battery: --", rect(20.0, 226.0, 205.0, 18.0), false, 12.0);
        let win_avg_label = make_label("Avg: --", rect(235.0, 226.0, 205.0, 18.0), false, 12.0);

        let btn_auto = make_button(
            "Auto",
            rect(20.0, 178.0, 132.0, 32.0),
            delegate,
            sel("onModeAuto:"),
        );
        let btn_custom = make_button(
            "Custom (Apply)",
            rect(164.0, 178.0, 132.0, 32.0),
            delegate,
            sel("onApplyCustom:"),
        );
        let btn_full = make_button(
            "Full Blast",
            rect(308.0, 178.0, 132.0, 32.0),
            delegate,
            sel("onModeFull:"),
        );

        let win_slider_label = make_label(
            &custom_target_label(&fans, init_val),
            rect(20.0, 142.0, 420.0, 20.0),
            false,
            12.0,
        );
        let win_slider = make_slider(
            slider_min,
            slider_max,
            init_val as f64,
            rect(20.0, 112.0, 420.0, 24.0),
            delegate,
            sel("onSliderChanged:"),
        );

        let btn_p25 = make_button(
            "25%",
            rect(20.0, 70.0, 132.0, 28.0),
            delegate,
            sel("onPreset25:"),
        );
        let btn_p50 = make_button(
            "50%",
            rect(164.0, 70.0, 132.0, 28.0),
            delegate,
            sel("onPreset50:"),
        );
        let btn_p75 = make_button(
            "75%",
            rect(308.0, 70.0, 132.0, 28.0),
            delegate,
            sel("onPreset75:"),
        );

        if !has_fans {
            for ctrl in [
                btn_auto, btn_custom, btn_full, win_slider, btn_p25, btn_p50, btn_p75,
            ] {
                msg1_bool(ctrl, sel("setEnabled:"), false);
            }
        }

        let initial_feedback = if has_fans {
            "Select Auto, Custom (slider / 25%–75%), or Full Blast."
        } else {
            "No fans detected — read-only temperature monitoring."
        };
        let win_feedback_label =
            make_label(initial_feedback, rect(20.0, 24.0, 420.0, 22.0), false, 11.0);

        for v in [
            win_fan_label,
            win_hotspot_label,
            win_gpu_label,
            win_bat_label,
            win_avg_label,
            btn_auto,
            btn_custom,
            btn_full,
            win_slider_label,
            win_slider,
            btn_p25,
            btn_p50,
            btn_p75,
            win_feedback_label,
        ] {
            msg1_id(content, sel("addSubview:"), v);
        }

        let ui = UiHandles {
            status_item,
            header_item,
            hotspot_item,
            gpu_item,
            battery_item,
            avg_item,
            mode_auto_item,
            mode_custom_item,
            mode_full_item,
            nav_two_item,
            nav_single_item,
            nav_min_item,
            window,
            win_fan_label,
            win_hotspot_label,
            win_gpu_label,
            win_bat_label,
            win_avg_label,
            win_slider,
            win_slider_label,
            win_feedback_label,
            delegate,
        };

        STATE.with(|cell| {
            *cell.borrow_mut() = Some(AppState {
                smc,
                fans,
                temps,
                model,
                custom_value: init_val,
                navbar_style: NavbarStyle::TwoLine,
                ui,
            });
        });

        refresh_ui();

        let timer_f: unsafe extern "C" fn(Class, Sel, f64, Id, Sel, Id, bool) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        timer_f(
            cls("NSTimer"),
            sel("scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:"),
            2.0,
            delegate,
            sel("onTick:"),
            NIL,
            true,
        );

        autorelease_pool_pop(pool);
        msg0(app, sel("run"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_fan(index: u32, name: &str, min: f32, max: f32, actual: f32, target: f32, mode: FanMode) -> Fan {
        Fan {
            index,
            name: name.into(),
            min,
            max,
            actual,
            target,
            mode,
            md_key: None,
        }
    }

    #[test]
    fn parse_apply_modes() {
        assert_eq!(parse_apply_arg("auto").unwrap(), ApplyMode::Auto);
        assert_eq!(parse_apply_arg("full").unwrap(), ApplyMode::Full);
        assert_eq!(parse_apply_arg("rpm:4200").unwrap(), ApplyMode::Rpm(4200.0));
        assert_eq!(parse_apply_arg("pct:50").unwrap(), ApplyMode::Pct(50.0));
        assert_eq!(parse_apply_arg("pct:0").unwrap(), ApplyMode::Pct(0.0));
        assert_eq!(parse_apply_arg("pct:100").unwrap(), ApplyMode::Pct(100.0));

        for bad in [
            "",
            "bogus",
            "rpm:",
            "rpm:abc",
            "rpm:-10",
            "rpm:NaN",
            "rpm:inf",
            "pct:-1",
            "pct:101",
            "pct:NaN",
        ] {
            assert!(parse_apply_arg(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn osascript_escaping_and_validation() {
        let s = build_osascript_command("/Applications/MacFan.app/Contents/MacOS/macfan-menubar", "auto")
            .unwrap();
        assert_eq!(
            s,
            "do shell script \"'/Applications/MacFan.app/Contents/MacOS/macfan-menubar' --apply 'auto'\" with administrator privileges"
        );

        let quoted = build_osascript_command("/tmp/my 'app' \"dir\"\\bin", "rpm:3000").unwrap();
        // `'\''` in shell becomes `'\\''` inside an AppleScript double-quoted string.
        assert!(quoted.contains(r"'\\''"));
        assert!(quoted.contains("\\\""));
        assert!(quoted.contains("\\\\"));

        assert!(build_osascript_command("/tmp/bad\npath", "auto").is_err());
        assert!(build_osascript_command("/tmp/ok", "bogus").is_err());
    }

    #[test]
    fn rpm_and_percentage_math() {
        assert_eq!(format_rpm_short(0.0), "0");
        assert_eq!(format_rpm_short(850.0), "850");
        assert_eq!(format_rpm_short(1200.0), "1.2K");
        assert_eq!(format_rpm_short(7200.0), "7.2K");

        assert_eq!(rpm_pct(1200.0, 1200.0, 7200.0), 0.0);
        assert_eq!(rpm_pct(4200.0, 1200.0, 7200.0), 50.0);
        assert_eq!(rpm_pct(7200.0, 1200.0, 7200.0), 100.0);
        assert_eq!(rpm_pct(500.0, 1200.0, 1200.0), 0.0);

        assert_eq!(pct_to_rpm(0.0, 1200.0, 7200.0), 1200.0);
        assert_eq!(pct_to_rpm(50.0, 1200.0, 7200.0), 4200.0);
        assert_eq!(pct_to_rpm(100.0, 1200.0, 7200.0), 7200.0);
    }

    #[test]
    fn preset_detection_single_and_multi_fan() {
        assert_eq!(current_preset(&[]), ActivePreset::Auto);

        let f1_auto = mk_fan(0, "Left Fan", 1350.0, 5349.0, 0.0, 0.0, FanMode::System);
        let f2_auto = mk_fan(1, "Right Fan", 1458.0, 5777.0, 0.0, 0.0, FanMode::Auto);
        assert_eq!(current_preset(&[f1_auto.clone(), f2_auto.clone()]), ActivePreset::Auto);

        let f1_full = mk_fan(0, "Left Fan", 1350.0, 5349.0, 5340.0, 5349.0, FanMode::Manual);
        let f2_full = mk_fan(1, "Right Fan", 1458.0, 5777.0, 5760.0, 5777.0, FanMode::Manual);
        assert_eq!(
            current_preset(&[f1_full.clone(), f2_full.clone()]),
            ActivePreset::FullBlast
        );

        let f2_mid = mk_fan(1, "Right Fan", 1458.0, 5777.0, 3500.0, 3500.0, FanMode::Manual);
        assert_eq!(current_preset(&[f1_full.clone(), f2_mid]), ActivePreset::Custom);
        assert_eq!(current_preset(&[f1_full, f2_auto]), ActivePreset::Custom);
    }

    #[test]
    fn gpu_and_battery_sensors_cross_platform() {
        let intel = HashMap::from([
            ("TCGC".into(), 68.5),
            ("TB0T".into(), 31.0),
            ("TB2T".into(), 34.5),
        ]);
        assert_eq!(gpu_temp_from(&intel), Some(("TCGC", 68.5)));
        assert_eq!(battery_temp_from(&intel), Some(34.5));

        let apple_silicon = HashMap::from([
            ("Tg0f".into(), 52.0),
            ("Tg0j".into(), 58.2),
            ("TB1T".into(), 29.0),
        ]);
        assert_eq!(gpu_temp_from(&apple_silicon), Some(("Tg0j", 58.2)));
        assert_eq!(battery_temp_from(&apple_silicon), Some(29.0));

        let empty = HashMap::new();
        assert_eq!(gpu_temp_from(&empty), None);
        assert_eq!(battery_temp_from(&empty), None);
    }

    #[test]
    fn navbar_and_labels_formatting() {
        let f1 = mk_fan(0, "Left Fan", 1350.0, 5349.0, 3100.0, 3500.0, FanMode::Manual);
        let f2 = mk_fan(1, "Right Fan", 1458.0, 5777.0, 3400.0, 3600.0, FanMode::Manual);
        let fans = [f1, f2];

        assert_eq!(
            format_navbar_title(&fans, Some(79.2), Some(61.0), Some(34.0), NavbarStyle::TwoLine),
            "3.4K H79°\nG61° B34°"
        );
        assert_eq!(
            format_navbar_title(&fans, Some(79.2), Some(61.0), Some(34.0), NavbarStyle::SingleLine),
            "3.4K · H79° G61° B34°"
        );
        assert_eq!(
            format_navbar_title(&fans, Some(79.2), Some(61.0), Some(34.0), NavbarStyle::Minimal),
            "3.4K · 79°"
        );
        assert_eq!(
            format_navbar_title(&[], Some(55.0), None, None, NavbarStyle::TwoLine),
            "--\nH55°"
        );

        assert_eq!(full_blast_label(&fans), "Mode: Full Blast (max 5.3K / 5.8K RPM)");
        assert!(custom_target_label(&fans, 50.0).starts_with("Custom Target: 50%"));
        assert_eq!(
            custom_target_label(&fans[..1], 3350.0),
            "Custom Target: 3350 RPM (3.3K · 50%)"
        );
    }

    #[test]
    fn m5_setpoint_filter_gate() {
        assert!(chip_needs_setpoint_filter("Apple M5 Ultra"));
        assert!(chip_needs_setpoint_filter("Apple M5 Max"));
        assert!(!chip_needs_setpoint_filter("Apple M3 Pro"));
        assert!(!chip_needs_setpoint_filter("Intel(R) Core(TM) i5-8257U CPU @ 1.40GHz"));
    }
}
