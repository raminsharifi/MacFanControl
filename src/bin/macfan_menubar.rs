//! Native macOS menu bar & GUI application for `macfan`.
//!
//! Uses AppKit/Foundation via `libobjc` FFI with zero extra crate dependencies.
//! Supports 3 modes (Auto, Custom slider/presets, Full Blast) and compact
//! menu bar display showing RPM (e.g. 7.2K) + 3 temps (CPU, iGPU, Battery).

#![allow(non_camel_case_types)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::process::Command;

use macfan::control::{Cmd, Controller, Note};
use macfan::fan::{self, Fan, FanMode};
use macfan::smc::Smc;
use macfan::temps::Temps;

type id = *mut c_void;
type SEL = *mut c_void;
type Class = *mut c_void;

const NIL: id = std::ptr::null_mut();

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
    static NSFontAttributeName: id;
    static NSParagraphStyleAttributeName: id;
}

#[link(name = "objc", kind = "dylib")]
#[link(name = "AppKit", kind = "framework")]
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> SEL;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addMethod(
        cls: Class,
        name: SEL,
        imp: *const c_void,
        types: *const c_char,
    ) -> bool;
    fn geteuid() -> u32;
}

unsafe fn cls(name: &str) -> Class {
    let c = CString::new(name).unwrap();
    unsafe { objc_getClass(c.as_ptr()) }
}

unsafe fn sel(name: &str) -> SEL {
    let c = CString::new(name).unwrap();
    unsafe { sel_registerName(c.as_ptr()) }
}

unsafe fn msg0(obj: id, s: SEL) -> id {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL) -> id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s)
    }
}

unsafe fn msg0_f64(obj: id, s: SEL) -> f64 {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL) -> f64 = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s)
    }
}

unsafe fn msg1_id(obj: id, s: SEL, a: id) -> id {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL, id) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_i64(obj: id, s: SEL, a: i64) -> id {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL, i64) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_bool(obj: id, s: SEL, a: bool) {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL, bool) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a);
    }
}

unsafe fn msg1_f64(obj: id, s: SEL, a: f64) -> id {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL, f64) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a)
    }
}

unsafe fn msg1_f64_void(obj: id, s: SEL, a: f64) {
    unsafe {
        let f: unsafe extern "C" fn(id, SEL, f64) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, s, a);
    }
}

unsafe fn nsstring(s: &str) -> id {
    let c = CString::new(s).unwrap_or_else(|_| CString::new("?").unwrap());
    unsafe {
        let str_cls = cls("NSString");
        let f: unsafe extern "C" fn(Class, SEL, *const c_char) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        f(str_cls, sel("stringWithUTF8String:"), c.as_ptr())
    }
}

unsafe fn autorelease_pool_push() -> id {
    unsafe {
        let pool_cls = cls("NSAutoreleasePool");
        let obj = msg0(pool_cls, sel("alloc"));
        msg0(obj, sel("init"))
    }
}

unsafe fn autorelease_pool_pop(pool: id) {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivePreset {
    Auto,
    Custom,
    FullBlast,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavbarStyle {
    TwoLine,      // Line 1: 7.2K C99° / Line 2: G81° B40°
    CompactThree, // 🌀7.2K · C99° G81° B40°
    Minimal,      // 🌀7.2K · 99°
}

struct AppState {
    smc: Smc,
    fans: Vec<Fan>,
    temps: Temps,
    model: String,
    custom_rpm: f32,
    navbar_style: NavbarStyle,
    status_item: id,
    header_item: id,
    cpu_item: id,
    igpu_item: id,
    battery_item: id,
    avg_item: id,
    mode_auto_item: id,
    mode_custom_item: id,
    mode_full_item: id,
    nav_two_item: id,
    nav_three_item: id,
    nav_min_item: id,
    // Native GUI window & controls
    window: id,
    win_fan_label: id,
    win_cpu_label: id,
    win_gpu_label: id,
    win_bat_label: id,
    win_avg_label: id,
    win_slider: id,
    win_slider_label: id,
    win_feedback_label: id,
}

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

fn current_preset(fans: &[Fan]) -> ActivePreset {
    let Some(f) = fans.first() else {
        return ActivePreset::Auto;
    };
    match f.mode {
        FanMode::Manual => {
            if f.target >= f.max - 50.0 {
                ActivePreset::FullBlast
            } else {
                ActivePreset::Custom
            }
        }
        FanMode::Auto | FanMode::System => ActivePreset::Auto,
    }
}

fn battery_temp(temps: &Temps) -> Option<f32> {
    let vals: Vec<f32> = ["TB0T", "TB1T", "TB2T"]
        .iter()
        .filter_map(|k| temps.temps.get(*k).copied())
        .collect();
    if vals.is_empty() {
        None
    } else {
        Some(vals.iter().copied().fold(f32::NEG_INFINITY, f32::max))
    }
}

fn format_rpm_short(rpm: f32) -> String {
    if rpm >= 1000.0 {
        format!("{:.1}K", rpm / 1000.0)
    } else {
        format!("{:.0}", rpm)
    }
}

fn rpm_pct(rpm: f32, min: f32, max: f32) -> f32 {
    if max <= min {
        return 0.0;
    }
    ((rpm - min) / (max - min) * 100.0).clamp(0.0, 100.0)
}

fn temp_badge(t: f32, warn: f32, hot: f32) -> &'static str {
    if t >= hot {
        "Panas"
    } else if t >= warn {
        "Hangat"
    } else {
        "Normal"
    }
}

fn format_navbar_title(
    fans: &[Fan],
    cpu: Option<f32>,
    gpu: Option<f32>,
    bat: Option<f32>,
    style: NavbarStyle,
) -> String {
    let rpm_short = fans
        .first()
        .map(|f| format_rpm_short(f.actual))
        .unwrap_or_else(|| "--".to_string());

    match style {
        NavbarStyle::TwoLine => {
            let c = cpu.map(|v| format!("C{v:.0}°")).unwrap_or_else(|| "C--".into());
            let mut l2 = Vec::with_capacity(2);
            if let Some(g) = gpu {
                l2.push(format!("G{g:.0}°"));
            }
            if let Some(b) = bat {
                l2.push(format!("B{b:.0}°"));
            }
            if l2.is_empty() {
                format!("{rpm_short}\n{c}")
            } else {
                format!("{rpm_short} {c}\n{}", l2.join(" "))
            }
        }
        NavbarStyle::Minimal => match cpu {
            Some(c) => format!("🌀{rpm_short} · {c:.0}°"),
            None => format!("🌀{rpm_short}"),
        },
        NavbarStyle::CompactThree => {
            let mut parts = Vec::with_capacity(3);
            if let Some(c) = cpu {
                parts.push(format!("C{c:.0}°"));
            }
            if let Some(g) = gpu {
                parts.push(format!("G{g:.0}°"));
            }
            if let Some(b) = bat {
                parts.push(format!("B{b:.0}°"));
            }
            if parts.is_empty() {
                format!("🌀{rpm_short}")
            } else {
                format!("🌀{rpm_short} · {}", parts.join(" "))
            }
        }
    }
}

unsafe fn set_navbar_attributed_title(button: id, text: &str, two_line: bool) {
    unsafe {
        let style = msg0(msg0(cls("NSMutableParagraphStyle"), sel("alloc")), sel("init"));
        if two_line {
            msg1_i64(style, sel("setAlignment:"), 1); // Center
            msg1_f64_void(style, sel("setMaximumLineHeight:"), 9.5);
            msg1_f64_void(style, sel("setMinimumLineHeight:"), 9.5);
            msg1_f64_void(style, sel("setLineSpacing:"), 0.0);
            msg1_f64_void(style, sel("setParagraphSpacing:"), 0.0);
        }

        let font_size = if two_line { 8.5 } else { 11.5 };
        let font_weight = if two_line { 0.2 } else { 0.0 };
        let font_f: unsafe extern "C" fn(Class, SEL, f64, f64) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let font = font_f(
            cls("NSFont"),
            sel("monospacedDigitSystemFontOfSize:weight:"),
            font_size,
            font_weight,
        );

        let objs = [font, style];
        let keys = [NSFontAttributeName, NSParagraphStyleAttributeName];
        let dict_f: unsafe extern "C" fn(Class, SEL, *const id, *const id, usize) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let attrs = dict_f(
            cls("NSDictionary"),
            sel("dictionaryWithObjects:forKeys:count:"),
            objs.as_ptr(),
            keys.as_ptr(),
            2,
        );

        let attr_alloc = msg0(cls("NSAttributedString"), sel("alloc"));
        let attr_init: unsafe extern "C" fn(id, SEL, id, id) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let attr_str = attr_init(
            attr_alloc,
            sel("initWithString:attributes:"),
            nsstring(text),
            attrs,
        );
        msg1_id(button, sel("setAttributedTitle:"), attr_str);
    }
}

fn refresh_ui() {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(st) = borrow.as_mut() else { return };

        for f in &mut st.fans {
            fan::refresh(&st.smc, f);
        }
        st.temps.refresh(&st.smc);

        let hottest = st.temps.hottest();
        let cpu_val = hottest.map(|(_, &t)| t);
        let gpu_val = st.temps.temps.get("TCGC").copied();
        let bat_val = battery_temp(&st.temps);

        let preset = current_preset(&st.fans);
        let preset_tag = match preset {
            ActivePreset::Auto => "Auto",
            ActivePreset::Custom => "Custom",
            ActivePreset::FullBlast => "Full Blast",
        };

        let bar_title =
            format_navbar_title(&st.fans, cpu_val, gpu_val, bat_val, st.navbar_style);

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
                        "{}: {} [{}]",
                        f.name,
                        format_rpm_short(f.actual),
                        mode_label(f.mode)
                    )
                })
                .collect();
            format!("{} · {}", st.model, summary.join(" | "))
        };

        let cpu_text = match hottest {
            Some((k, &t)) => format!("CPU (Hottest): {t:.1}°C ({k})"),
            None => "CPU (Hottest): --".to_string(),
        };
        let igpu_text = match gpu_val {
            Some(t) => format!("iGPU (TCGC): {t:.1}°C"),
            None => "iGPU (TCGC): N/A".to_string(),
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

        let win_fan_text = match st.fans.first() {
            Some(f) => format!(
                "{}: {:.0} RPM ({}) · Target {:.0} RPM · [{preset_tag}]",
                f.name,
                f.actual,
                format_rpm_short(f.actual),
                f.target
            ),
            None => "No fans detected".to_string(),
        };
        let win_cpu_text = match hottest {
            Some((k, &t)) => format!("CPU ({k}): {t:.1}°C — {}", temp_badge(t, 75.0, 92.0)),
            None => "CPU: --".to_string(),
        };
        let win_gpu_text = match gpu_val {
            Some(t) => format!("iGPU (TCGC): {t:.1}°C — {}", temp_badge(t, 70.0, 88.0)),
            None => "iGPU: N/A".to_string(),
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

        unsafe {
            let pool = autorelease_pool_push();
            let button = msg0(st.status_item, sel("button"));
            if !button.is_null() {
                set_navbar_attributed_title(
                    button,
                    &bar_title,
                    st.navbar_style == NavbarStyle::TwoLine,
                );
            }
            msg1_id(st.header_item, sel("setTitle:"), nsstring(&header_text));
            msg1_id(st.cpu_item, sel("setTitle:"), nsstring(&cpu_text));
            msg1_id(st.igpu_item, sel("setTitle:"), nsstring(&igpu_text));
            msg1_id(st.battery_item, sel("setTitle:"), nsstring(&batt_text));
            msg1_id(st.avg_item, sel("setTitle:"), nsstring(&avg_text));

            msg1_i64(
                st.mode_auto_item,
                sel("setState:"),
                if preset == ActivePreset::Auto { 1 } else { 0 },
            );
            msg1_i64(
                st.mode_custom_item,
                sel("setState:"),
                if preset == ActivePreset::Custom { 1 } else { 0 },
            );
            msg1_i64(
                st.mode_full_item,
                sel("setState:"),
                if preset == ActivePreset::FullBlast { 1 } else { 0 },
            );
            msg1_i64(
                st.nav_two_item,
                sel("setState:"),
                if st.navbar_style == NavbarStyle::TwoLine { 1 } else { 0 },
            );
            msg1_i64(
                st.nav_three_item,
                sel("setState:"),
                if st.navbar_style == NavbarStyle::CompactThree { 1 } else { 0 },
            );
            msg1_i64(
                st.nav_min_item,
                sel("setState:"),
                if st.navbar_style == NavbarStyle::Minimal { 1 } else { 0 },
            );

            msg1_id(st.win_fan_label, sel("setStringValue:"), nsstring(&win_fan_text));
            msg1_id(st.win_cpu_label, sel("setStringValue:"), nsstring(&win_cpu_text));
            msg1_id(st.win_gpu_label, sel("setStringValue:"), nsstring(&win_gpu_text));
            msg1_id(st.win_bat_label, sel("setStringValue:"), nsstring(&win_bat_text));
            msg1_id(st.win_avg_label, sel("setStringValue:"), nsstring(&win_avg_text));
            autorelease_pool_pop(pool);
        }
    });
}

fn apply_smc_command(arg: &str) -> Result<(), String> {
    let smc = Smc::open().map_err(|e| format!("open SMC: {e}"))?;
    let fans = fan::discover(&smc).map_err(|e| format!("discover fans: {e}"))?;
    if fans.is_empty() {
        return Err("no fans detected".into());
    }
    let ctrl = Controller::spawn(fans.clone()).map_err(|e| format!("spawn controller: {e}"))?;

    if arg == "auto" {
        ctrl.send(Cmd::AllAuto);
    } else if arg == "full" {
        for (i, f) in fans.iter().enumerate() {
            ctrl.send(Cmd::SetTarget {
                index: i,
                rpm: f.max,
            });
        }
    } else if let Some(rpm_str) = arg.strip_prefix("rpm:") {
        let rpm: f32 = rpm_str
            .parse()
            .map_err(|_| format!("invalid rpm '{rpm_str}'"))?;
        for (i, f) in fans.iter().enumerate() {
            ctrl.send(Cmd::SetTarget {
                index: i,
                rpm: rpm.clamp(f.min, f.max),
            });
        }
    } else {
        return Err(format!("unknown apply mode '{arg}'"));
    }

    let expected = if arg == "auto" { 1 } else { fans.len() };
    let mut applied = 0usize;
    let mut err_msg = None;
    while applied < expected {
        match ctrl.rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Note::Applied) => applied += 1,
            Ok(Note::Error { text, .. }) => {
                err_msg = Some(text);
                break;
            }
            Ok(Note::Info(_)) => {}
            Err(_) => {
                err_msg = Some("timeout waiting for SMC write".into());
                break;
            }
        }
    }

    ctrl.send(Cmd::QuitKeep);
    drop(ctrl);

    match err_msg {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn run_privileged_apply(arg: &str) -> Result<(), String> {
    let is_root = unsafe { geteuid() == 0 };
    if is_root {
        return apply_smc_command(arg);
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let shell_cmd = format!("'{}' --apply '{}'", exe_str.replace('\'', "'\\''"), arg);
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| format!("osascript failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if msg.contains("User canceled") || msg.contains("-128") {
            Err("Dibatalkan oleh pengguna".into())
        } else {
            Err(if msg.is_empty() {
                "Gagal menerapkan pengaturan".into()
            } else {
                msg
            })
        }
    }
}

fn set_feedback(msg: &str) {
    STATE.with(|cell| {
        if let Some(st) = cell.borrow().as_ref() {
            unsafe {
                let pool = autorelease_pool_push();
                msg1_id(st.win_feedback_label, sel("setStringValue:"), nsstring(msg));
                autorelease_pool_pop(pool);
            }
        }
    });
}

fn apply_and_notify(arg: &str, ok_label: &str) {
    match run_privileged_apply(arg) {
        Ok(()) => {
            set_feedback(&format!("✓ {ok_label}"));
            refresh_ui();
        }
        Err(e) => {
            set_feedback(&format!("⚠ {e}"));
        }
    }
}

fn update_slider_ui(rpm: f32) {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(st) = borrow.as_mut() else { return };
        let (min, max) = st
            .fans
            .first()
            .map(|f| (f.min, f.max))
            .unwrap_or((1200.0, 7200.0));
        let clamped = rpm.clamp(min, max);
        st.custom_rpm = clamped;
        let pct = rpm_pct(clamped, min, max);
        let text = format!(
            "Custom Target: {clamped:.0} RPM ({} · {pct:.0}%)",
            format_rpm_short(clamped)
        );
        unsafe {
            let pool = autorelease_pool_push();
            msg1_f64_void(st.win_slider, sel("setDoubleValue:"), clamped as f64);
            msg1_id(st.win_slider_label, sel("setStringValue:"), nsstring(&text));
            autorelease_pool_pop(pool);
        }
    });
}

fn apply_pct_preset(pct: f32) {
    let target = STATE.with(|cell| {
        let borrow = cell.borrow();
        let (min, max) = borrow
            .as_ref()
            .and_then(|s| s.fans.first())
            .map(|f| (f.min, f.max))
            .unwrap_or((1200.0, 7200.0));
        let raw = min + (max - min) * (pct / 100.0);
        ((raw / 50.0).round() * 50.0).clamp(min, max)
    });
    update_slider_ui(target);
    apply_and_notify(
        &format!("rpm:{target:.0}"),
        &format!("Mode: Custom {pct:.0}% ({target:.0} RPM)"),
    );
}

fn show_control_window() {
    refresh_ui();
    STATE.with(|cell| {
        if let Some(st) = cell.borrow().as_ref() {
            unsafe {
                let app = msg0(cls("NSApplication"), sel("sharedApplication"));
                let activate_f: unsafe extern "C" fn(id, SEL, bool) =
                    std::mem::transmute(objc_msgSend as *const ());
                activate_f(app, sel("activateIgnoringOtherApps:"), true);
                msg1_id(st.window, sel("makeKeyAndOrderFront:"), NIL);
            }
        }
    });
}

unsafe extern "C" fn on_tick(_this: id, _cmd: SEL, _timer: id) {
    refresh_ui();
}

unsafe extern "C" fn on_mode_auto(_this: id, _cmd: SEL, _sender: id) {
    apply_and_notify("auto", "Mode: Auto (dikontrol macOS)");
}

unsafe extern "C" fn on_mode_full(_this: id, _cmd: SEL, _sender: id) {
    apply_and_notify("full", "Mode: Full Blast (7.2K / maksimum)");
}

unsafe extern "C" fn on_open_gui(_this: id, _cmd: SEL, _sender: id) {
    show_control_window();
}

unsafe extern "C" fn on_slider_changed(_this: id, _cmd: SEL, sender: id) {
    let val = unsafe { msg0_f64(sender, sel("doubleValue")) } as f32;
    let rounded = (val / 50.0).round() * 50.0;
    update_slider_ui(rounded);
}

unsafe extern "C" fn on_apply_custom(_this: id, _cmd: SEL, _sender: id) {
    let rpm = STATE.with(|cell| cell.borrow().as_ref().map(|s| s.custom_rpm).unwrap_or(4200.0));
    apply_and_notify(
        &format!("rpm:{rpm:.0}"),
        &format!("Mode: Custom ({rpm:.0} RPM / {})", format_rpm_short(rpm)),
    );
}

unsafe extern "C" fn on_preset_25(_this: id, _cmd: SEL, _sender: id) {
    apply_pct_preset(25.0);
}

unsafe extern "C" fn on_preset_50(_this: id, _cmd: SEL, _sender: id) {
    apply_pct_preset(50.0);
}

unsafe extern "C" fn on_preset_75(_this: id, _cmd: SEL, _sender: id) {
    apply_pct_preset(75.0);
}

unsafe extern "C" fn on_nav_two(_this: id, _cmd: SEL, _sender: id) {
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.navbar_style = NavbarStyle::TwoLine;
        }
    });
    refresh_ui();
}

unsafe extern "C" fn on_nav_three(_this: id, _cmd: SEL, _sender: id) {
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.navbar_style = NavbarStyle::CompactThree;
        }
    });
    refresh_ui();
}

unsafe extern "C" fn on_nav_minimal(_this: id, _cmd: SEL, _sender: id) {
    STATE.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.navbar_style = NavbarStyle::Minimal;
        }
    });
    refresh_ui();
}

unsafe extern "C" fn on_quit(_this: id, _cmd: SEL, _sender: id) {
    unsafe {
        let app = msg0(cls("NSApplication"), sel("sharedApplication"));
        msg1_id(app, sel("terminate:"), NIL);
    }
}

unsafe fn make_menu_item(title: &str, action: Option<SEL>, target: id, key: &str) -> id {
    unsafe {
        let item = msg0(cls("NSMenuItem"), sel("alloc"));
        let f: unsafe extern "C" fn(id, SEL, id, SEL, id) -> id =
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
        item
    }
}

unsafe fn make_label(text: &str, frame: NSRect, bold: bool, size: f64) -> id {
    unsafe {
        let f: unsafe extern "C" fn(Class, SEL, id) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let lbl = f(cls("NSTextField"), sel("labelWithString:"), nsstring(text));
        let set_frame: unsafe extern "C" fn(id, SEL, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(lbl, sel("setFrame:"), frame);

        let font_f: unsafe extern "C" fn(Class, SEL, f64, f64) -> id =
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

unsafe fn make_button(title: &str, frame: NSRect, target: id, action: SEL) -> id {
    unsafe {
        let f: unsafe extern "C" fn(Class, SEL, id, id, SEL) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let btn = f(
            cls("NSButton"),
            sel("buttonWithTitle:target:action:"),
            nsstring(title),
            target,
            action,
        );
        let set_frame: unsafe extern "C" fn(id, SEL, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(btn, sel("setFrame:"), frame);
        btn
    }
}

unsafe fn make_slider(min: f64, max: f64, val: f64, frame: NSRect, target: id, action: SEL) -> id {
    unsafe {
        let f: unsafe extern "C" fn(Class, SEL, f64, f64, f64, id, SEL) -> id =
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
        let set_frame: unsafe extern "C" fn(id, SEL, NSRect) =
            std::mem::transmute(objc_msgSend as *const ());
        set_frame(sld, sel("setFrame:"), frame);
        msg1_bool(sld, sel("setContinuous:"), true);
        sld
    }
}

unsafe fn register_delegate() -> id {
    unsafe {
        let superclass = cls("NSObject");
        let name = CString::new("MacFanMenuDelegate").unwrap();
        let delegate_cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
        let sig = CStr::from_bytes_with_nul(b"v@:@\0").unwrap();

        let methods: [(&str, unsafe extern "C" fn(id, SEL, id)); 12] = [
            ("onTick:", on_tick),
            ("onModeAuto:", on_mode_auto),
            ("onModeFull:", on_mode_full),
            ("onOpenGui:", on_open_gui),
            ("onSliderChanged:", on_slider_changed),
            ("onApplyCustom:", on_apply_custom),
            ("onPreset25:", on_preset_25),
            ("onPreset50:", on_preset_50),
            ("onPreset75:", on_preset_75),
            ("onNavTwo:", on_nav_two),
            ("onNavThree:", on_nav_three),
            ("onNavMinimal:", on_nav_minimal),
        ];
        for (m_name, m_fn) in methods {
            class_addMethod(delegate_cls, sel(m_name), m_fn as *const c_void, sig.as_ptr());
        }
        class_addMethod(delegate_cls, sel("onQuit:"), on_quit as *const c_void, sig.as_ptr());
        objc_registerClassPair(delegate_cls);

        let inst = msg0(delegate_cls, sel("alloc"));
        msg0(inst, sel("init"))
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

    let (min_rpm, max_rpm, init_rpm) = fans
        .first()
        .map(|f| {
            let mid = ((f.min + f.max) * 0.5 / 50.0).round() * 50.0;
            let init = if f.mode == FanMode::Manual {
                f.target
            } else {
                mid
            };
            (f.min, f.max, init.clamp(f.min, f.max))
        })
        .unwrap_or((1200.0, 7200.0, 4200.0));

    unsafe {
        let pool = autorelease_pool_push();

        let app = msg0(cls("NSApplication"), sel("sharedApplication"));
        msg1_i64(app, sel("setActivationPolicy:"), 1);

        let delegate = register_delegate();

        let status_bar = msg0(cls("NSStatusBar"), sel("systemStatusBar"));
        let status_item = msg1_f64(status_bar, sel("statusItemWithLength:"), -1.0);
        msg0(status_item, sel("retain"));

        let button = msg0(status_item, sel("button"));
        if !button.is_null() {
            let font_f: unsafe extern "C" fn(Class, SEL, f64, f64) -> id =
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
        let cpu_item = make_menu_item("CPU: --", None, NIL, "");
        let igpu_item = make_menu_item("iGPU: --", None, NIL, "");
        let battery_item = make_menu_item("Battery: --", None, NIL, "");
        let avg_item = make_menu_item("Avg: --", None, NIL, "");

        let mode_auto_item = make_menu_item("Auto", Some(sel("onModeAuto:")), delegate, "");
        let mode_custom_item =
            make_menu_item("Custom…", Some(sel("onOpenGui:")), delegate, "");
        let mode_full_item = make_menu_item("Full Blast", Some(sel("onModeFull:")), delegate, "");

        let nav_two_item = make_menu_item(
            "Navbar: 2 Baris Ringkas (7.2K C / G B)",
            Some(sel("onNavTwo:")),
            delegate,
            "",
        );
        let nav_three_item = make_menu_item(
            "Navbar: 1 Baris + 3 Suhu (C/G/B)",
            Some(sel("onNavThree:")),
            delegate,
            "",
        );
        let nav_min_item = make_menu_item(
            "Navbar: Super Minimal (RPM + CPU)",
            Some(sel("onNavMinimal:")),
            delegate,
            "",
        );
        let open_gui_item = make_menu_item(
            "Pengaturan Kipas (GUI)…",
            Some(sel("onOpenGui:")),
            delegate,
            ",",
        );
        let quit_item = make_menu_item("Quit MacFan", Some(sel("onQuit:")), delegate, "q");

        let add = |item: id| {
            msg1_id(menu, sel("addItem:"), item);
        };
        add(header_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(cpu_item);
        add(igpu_item);
        add(battery_item);
        add(avg_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(mode_auto_item);
        add(mode_custom_item);
        add(mode_full_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(nav_two_item);
        add(nav_three_item);
        add(nav_min_item);
        add(msg0(cls("NSMenuItem"), sel("separatorItem")));
        add(open_gui_item);
        add(quit_item);

        msg1_id(status_item, sel("setMenu:"), menu);

        // Native Control Window (460 x 320)
        let win_alloc = msg0(cls("NSWindow"), sel("alloc"));
        let win_init: unsafe extern "C" fn(id, SEL, NSRect, u64, u64, bool) -> id =
            std::mem::transmute(objc_msgSend as *const ());
        let window = win_init(
            win_alloc,
            sel("initWithContentRect:styleMask:backing:defer:"),
            rect(200.0, 200.0, 460.0, 320.0),
            7,
            2,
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
        let win_cpu_label = make_label("CPU: --", rect(20.0, 248.0, 205.0, 18.0), false, 12.0);
        let win_gpu_label = make_label("iGPU: --", rect(235.0, 248.0, 205.0, 18.0), false, 12.0);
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

        let init_pct = rpm_pct(init_rpm, min_rpm, max_rpm);
        let win_slider_label = make_label(
            &format!(
                "Custom Target: {init_rpm:.0} RPM ({} · {init_pct:.0}%)",
                format_rpm_short(init_rpm)
            ),
            rect(20.0, 142.0, 420.0, 20.0),
            false,
            12.0,
        );
        let win_slider = make_slider(
            min_rpm as f64,
            max_rpm as f64,
            init_rpm as f64,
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

        let win_feedback_label = make_label(
            "Mode: Auto, Custom (slider / 25%–75%), atau Full Blast.",
            rect(20.0, 24.0, 420.0, 22.0),
            false,
            11.0,
        );

        for v in [
            win_fan_label,
            win_cpu_label,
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

        STATE.with(|cell| {
            *cell.borrow_mut() = Some(AppState {
                smc,
                fans,
                temps,
                model,
                custom_rpm: init_rpm,
                navbar_style: NavbarStyle::TwoLine,
                status_item,
                header_item,
                cpu_item,
                igpu_item,
                battery_item,
                avg_item,
                mode_auto_item,
                mode_custom_item,
                mode_full_item,
                nav_two_item,
                nav_three_item,
                nav_min_item,
                window,
                win_fan_label,
                win_cpu_label,
                win_gpu_label,
                win_bat_label,
                win_avg_label,
                win_slider,
                win_slider_label,
                win_feedback_label,
            });
        });

        refresh_ui();

        let timer_f: unsafe extern "C" fn(Class, SEL, f64, id, SEL, id, bool) -> id =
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
