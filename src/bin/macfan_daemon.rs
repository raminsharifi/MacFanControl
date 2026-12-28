//! Zero-dependency headless fan-curve daemon for `macfan`.
//!
//! Designed to run unattended under `launchd` as a LaunchDaemon with no TUI
//! dependencies and clean `SIGTERM`/`SIGINT` restoration back to automatic
//! fan control.

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::{Duration, Instant};

use macfan::control::{self, Cmd, Controller, Note};
use macfan::curve::{Curve, Smoother};
use macfan::fan::{self, Fan, FanMode};
use macfan::power::{self, PowerSource};
use macfan::smc::{self, Smc};
use macfan::temps::{TempSource, Temps};

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);
const CURVE_RPM_DEADBAND: f32 = 25.0;
const MIN_INTERVAL_SECS: u64 = 1;
const MAX_INTERVAL_SECS: u64 = 60;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn on_signal(_sig: i32) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    SHUTDOWN.store(false, Ordering::SeqCst);
    unsafe {
        let _ = signal(SIGINT, on_signal);
        let _ = signal(SIGTERM, on_signal);
    }
}

fn sysctl(key: &str) -> Option<String> {
    std::process::Command::new("sysctl")
        .args(["-n", key])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn chip_name() -> Option<String> {
    sysctl("machdep.cpu.brand_string")
}

fn model_id() -> String {
    sysctl("hw.model").unwrap_or_else(|| "Mac".into())
}

fn model_name() -> String {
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
fn temps_for(smc: &Smc) -> Temps {
    let mut temps = Temps::discover(smc);
    if chip_name().is_some_and(|chip| chip_needs_setpoint_filter(&chip)) {
        temps.drop_zone_setpoints();
    }
    temps
}

fn print_help() {
    println!("macfan-daemon — headless macOS fan-curve daemon (zero third-party crates)");
    println!();
    println!("usage: macfan-daemon [OPTIONS]");
    println!();
    println!("  -c, --curve [SPEC]        piecewise-linear temperature fan curve");
    println!("                            SPEC is temp(°C):fan(%) pairs, e.g. 40:30,60:60,90:100");
    println!("                            (default: 40°C:30% → 60°C:60% → 90°C:100%)");
    println!("  --source <SRC>            curve temperature source: cpu-gpu (default), hottest, avg");
    println!("  --curve-yield             yield fans to macOS below the lowest curve point");
    println!("  --no-battery-restore      do not auto-restore fans when unplugging AC power");
    println!("  --interval <SECS>         polling interval in seconds (1–60, default: 1)");
    println!("  -v, --verbose             log each RPM target update");
    println!("  --list                    print fans, temperatures, and power source, then exit");
    println!("  --auto                    restore all fans to automatic control, then exit");
    println!("  -h, --help                show help");
    println!("  -V, --version             print version, then exit");
}

#[derive(Clone, Debug, PartialEq)]
struct DaemonConfig {
    curve: Curve,
    temp_source: TempSource,
    restore_on_battery: bool,
    yield_below_curve: bool,
    interval: Duration,
    verbose: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            curve: Curve::default(),
            temp_source: TempSource::default(),
            restore_on_battery: true,
            yield_below_curve: false,
            interval: Duration::from_secs(1),
            verbose: false,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Help,
    Version,
    List,
    Auto,
    Run(DaemonConfig),
}

fn parse_interval(val: &str) -> Result<Duration, String> {
    let secs: u64 = val.trim().parse().map_err(|_| {
        format!("invalid interval '{val}' (expected integer seconds {MIN_INTERVAL_SECS}–{MAX_INTERVAL_SECS})")
    })?;
    if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&secs) {
        return Err(format!(
            "interval {secs}s out of range (expected {MIN_INTERVAL_SECS}–{MAX_INTERVAL_SECS} seconds)"
        ));
    }
    Ok(Duration::from_secs(secs))
}

fn parse_args(args: &[String]) -> Result<Action, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Action::Help);
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return Ok(Action::Version);
    }
    let mut list = false;
    let mut auto = false;
    let mut curve: Option<Curve> = None;
    let mut temp_source: Option<TempSource> = None;
    let mut yield_below_curve = false;
    let mut no_battery_restore = false;
    let mut interval: Option<Duration> = None;
    let mut verbose = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--list" => list = true,
            "--auto" => auto = true,
            "--curve-yield" => yield_below_curve = true,
            "--no-battery-restore" => no_battery_restore = true,
            "-v" | "--verbose" => verbose = true,
            "--source" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--source requires a value (cpu-gpu, hottest, or avg)".into());
                };
                temp_source = Some(TempSource::parse(val)?);
            }
            s if s.starts_with("--source=") => {
                let (_, val) = s.split_once('=').unwrap();
                temp_source = Some(TempSource::parse(val)?);
            }
            "--interval" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!(
                        "--interval requires a value ({MIN_INTERVAL_SECS}–{MAX_INTERVAL_SECS})"
                    ));
                };
                interval = Some(parse_interval(val)?);
            }
            s if s.starts_with("--interval=") => {
                let (_, val) = s.split_once('=').unwrap();
                interval = Some(parse_interval(val)?);
            }
            "--curve" | "-c" => {
                let mut parts = Vec::new();
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    parts.push(args[i].as_str());
                }
                curve = Some(if parts.is_empty() {
                    Curve::default()
                } else {
                    Curve::parse(&parts.join(" "))?
                });
            }
            s if s.starts_with("--curve=") || s.starts_with("-c=") => {
                let (_, spec) = s.split_once('=').unwrap();
                curve = Some(Curve::parse(spec)?);
            }
            _ => return Err(format!("unknown argument '{arg}' (try --help)")),
        }
        i += 1;
    }

    let has_daemon_opts = curve.is_some()
        || temp_source.is_some()
        || yield_below_curve
        || no_battery_restore
        || interval.is_some()
        || verbose;
    if (list as u8 + auto as u8 + has_daemon_opts as u8) > 1 {
        return Err("--list, --auto, and daemon options cannot be used together".into());
    }

    if auto {
        Ok(Action::Auto)
    } else if list {
        Ok(Action::List)
    } else {
        Ok(Action::Run(DaemonConfig {
            curve: curve.unwrap_or_default(),
            temp_source: temp_source.unwrap_or_default(),
            restore_on_battery: !no_battery_restore,
            yield_below_curve,
            interval: interval.unwrap_or_else(|| Duration::from_secs(1)),
            verbose,
        }))
    }
}

/// Updates `state` with `now`, ignoring transient [`PowerSource::Unknown`]
/// readings so a single failed powerd IPC poll cannot drop an `AC → Battery`
/// or `Battery → AC` transition.
fn advance_power_source(
    state: &mut PowerSource,
    now: PowerSource,
) -> Option<(PowerSource, PowerSource)> {
    if now == PowerSource::Unknown {
        return None;
    }
    let prev = *state;
    *state = now;
    (prev != now).then_some((prev, now))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerAction {
    None,
    PauseOnBattery,
    ResumeOnAc,
}

fn evaluate_power_transition(
    restore_on_battery: bool,
    paused_on_battery: bool,
    state: &mut PowerSource,
    now: PowerSource,
) -> PowerAction {
    let Some((prev, next)) = advance_power_source(state, now) else {
        return PowerAction::None;
    };
    if restore_on_battery && power::unplugged(prev, next) {
        PowerAction::PauseOnBattery
    } else if paused_on_battery && prev == PowerSource::Battery && next == PowerSource::Ac {
        PowerAction::ResumeOnAc
    } else {
        PowerAction::None
    }
}

fn sync_smoother(smoother: &mut Smoother, reading: Option<f32>, dt: Duration) {
    match reading {
        Some(t) => {
            smoother.update(t, dt);
        }
        None => smoother.reset(),
    }
}

fn format_temp_reading(source: TempSource, raw: Option<f32>, smoothed: f32) -> String {
    match raw {
        Some(r) => format!("{source} {r:.1}°C (smoothed {smoothed:.1}°C)"),
        None => format!("{source} smoothed {smoothed:.1}°C"),
    }
}

/// Decides whether a curve evaluation should send a new `SetTarget` command.
///
/// Periodic ticks suppress sub-deadband jitter so idle temperatures do not cause
/// constant tiny RPM writes, while initial activation, clamped fan limits, and
/// hardware target drift always apply immediately.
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

struct Daemon {
    smc: Smc,
    fans: Vec<Fan>,
    desired: Vec<Option<f32>>,
    temps: Temps,
    smoother: Smoother,
    controller: Controller,
    config: DaemonConfig,
    power_source: PowerSource,
    paused_on_battery: bool,
    yielded: bool,
    sensor_dropout: bool,
    touched_hw: bool,
    last_error: Option<String>,
    last_tick: Instant,
}

impl Daemon {
    fn new(
        smc: Smc,
        fans: Vec<Fan>,
        temps: Temps,
        controller: Controller,
        config: DaemonConfig,
    ) -> Self {
        let mut smoother = Smoother::default();
        sync_smoother(
            &mut smoother,
            temps.reading(config.temp_source),
            Duration::ZERO,
        );
        let fan_count = fans.len();
        Self {
            smc,
            fans,
            desired: vec![None; fan_count],
            temps,
            smoother,
            controller,
            config,
            power_source: power::current(),
            paused_on_battery: false,
            yielded: false,
            sensor_dropout: false,
            touched_hw: false,
            last_error: None,
            last_tick: Instant::now(),
        }
    }

    fn drain_notes(&mut self) -> bool {
        loop {
            match self.controller.rx.try_recv() {
                Ok(Note::Info(text)) => {
                    println!("macfan-daemon: {text}");
                    let _ = std::io::stdout().flush();
                }
                Ok(Note::Error { index, text }) => {
                    match index {
                        Some(i) => self.desired[i] = None,
                        None => self.desired.iter_mut().for_each(|d| *d = None),
                    }
                    if self.last_error.as_deref() != Some(text.as_str()) {
                        eprintln!("macfan-daemon: {text}");
                        self.last_error = Some(text);
                    }
                }
                Ok(Note::Applied) => {
                    self.last_error = None;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    }

    fn restore_auto(&mut self) {
        let needs_auto = self.touched_hw
            || self.desired.iter().any(Option::is_some)
            || self.fans.iter().any(|f| f.mode == FanMode::Manual);
        self.desired.iter_mut().for_each(|d| *d = None);
        if needs_auto {
            self.touched_hw = false;
            self.controller.send(Cmd::AllAuto);
        }
    }

    fn tick(&mut self, immediate: bool) {
        let dt = self.last_tick.elapsed();
        self.last_tick = Instant::now();
        for fan in &mut self.fans {
            fan::refresh(&self.smc, fan);
        }
        self.temps.refresh(&self.smc);
        sync_smoother(&mut self.smoother, self.temps.reading(self.config.temp_source), dt);

        let now_power = power::current();
        let mut force_apply = immediate;
        match evaluate_power_transition(
            self.config.restore_on_battery,
            self.paused_on_battery,
            &mut self.power_source,
            now_power,
        ) {
            PowerAction::PauseOnBattery => {
                self.paused_on_battery = true;
                self.yielded = false;
                self.restore_auto();
                println!("macfan-daemon: unplugged (on battery) — paused fan curve and restored fans to automatic control");
                let _ = std::io::stdout().flush();
                return;
            }
            PowerAction::ResumeOnAc => {
                self.paused_on_battery = false;
                self.yielded = false;
                force_apply = true;
                println!("macfan-daemon: AC power restored — resuming fan curve");
                let _ = std::io::stdout().flush();
            }
            PowerAction::None => {}
        }

        if self.paused_on_battery {
            return;
        }

        self.apply_curve(force_apply);
    }

    fn apply_curve(&mut self, mut immediate: bool) {
        let Some(temp) = self.smoother.value() else {
            if !self.sensor_dropout {
                self.sensor_dropout = true;
                self.yielded = false;
                eprintln!(
                    "macfan-daemon: no readable temperature sensors — restoring fans to automatic control"
                );
                self.restore_auto();
            }
            return;
        };

        if self.sensor_dropout {
            self.sensor_dropout = false;
            immediate = true;
            println!("macfan-daemon: temperature sensors recovered — resuming fan curve");
            let _ = std::io::stdout().flush();
        }

        let raw = self.temps.reading(self.config.temp_source);
        if self
            .config
            .curve
            .should_yield(temp, self.yielded, self.config.yield_below_curve)
        {
            if !self.yielded {
                println!(
                    "macfan-daemon: {} — yielding fans to macOS automatic control",
                    format_temp_reading(self.config.temp_source, raw, temp)
                );
                let _ = std::io::stdout().flush();
                self.restore_auto();
                self.yielded = true;
            }
            return;
        }

        if self.yielded {
            self.yielded = false;
            immediate = true;
            println!(
                "macfan-daemon: {} — re-engaging fan curve",
                format_temp_reading(self.config.temp_source, raw, temp)
            );
            let _ = std::io::stdout().flush();
        }

        let at_clamp = self
            .config
            .curve
            .points()
            .first()
            .is_some_and(|p| temp <= p.temp)
            || self
                .config
                .curve
                .points()
                .last()
                .is_some_and(|p| temp >= p.temp);
        let pct = self.config.curve.eval(temp);
        for i in 0..self.fans.len() {
            let rpm = self.config.curve.rpm_for(&self.fans[i], temp).round();
            if !should_send_curve_target(
                &self.fans[i],
                self.desired[i],
                rpm,
                immediate || at_clamp,
            ) {
                continue;
            }
            self.touched_hw = true;
            self.desired[i] = Some(rpm);
            if self.config.verbose {
                println!(
                    "macfan-daemon: {} → {} {rpm:.0} RPM ({pct:.0}%)",
                    format_temp_reading(self.config.temp_source, raw, temp),
                    self.fans[i].name
                );
                let _ = std::io::stdout().flush();
            }
            self.controller.send(Cmd::SetTarget { index: i, rpm });
        }
    }

    fn run(mut self) -> Result<(), Box<dyn std::error::Error>> {
        install_signal_handlers();
        println!(
            "macfan-daemon {} started ({}, {} fan{}, curve: {}, source: {}, interval: {}s, yield-below-curve: {}, battery-restore: {})",
            env!("CARGO_PKG_VERSION"),
            model_name(),
            self.fans.len(),
            if self.fans.len() == 1 { "" } else { "s" },
            self.config.curve,
            self.config.temp_source,
            self.config.interval.as_secs(),
            if self.config.yield_below_curve { "on" } else { "off" },
            if self.config.restore_on_battery { "on" } else { "off" },
        );
        let _ = std::io::stdout().flush();

        self.apply_curve(true);
        self.last_tick = Instant::now();

        loop {
            if SHUTDOWN.load(Ordering::SeqCst) {
                println!("macfan-daemon: shutting down — restoring fans to automatic control");
                let _ = std::io::stdout().flush();
                self.controller.send(Cmd::QuitRestore);
                drop(self.controller);
                return Ok(());
            }
            if self.drain_notes() {
                return Err(
                    "fan control thread stopped unexpectedly; its safety guard restored \
                     automatic control — verify with `macfan-daemon --list`"
                        .into(),
                );
            }
            if self.last_tick.elapsed() >= self.config.interval {
                self.tick(false);
            }
            let remaining = self.config.interval.saturating_sub(self.last_tick.elapsed());
            thread::sleep(remaining.min(SHUTDOWN_POLL));
        }
    }
}

fn print_list(smc: &Smc, fans: &[Fan]) {
    println!("discovering sensors…");
    let temps = temps_for(smc);
    println!("{}", model_name());
    println!();
    for fan in fans {
        let mode = match fan.mode {
            FanMode::Manual => "MANUAL",
            FanMode::System => "SYSTEM",
            FanMode::Auto => "AUTO",
        };
        println!(
            "  {:<12} {:>5.0} RPM  target {:>5.0}  range {:.0}–{:.0}  [{mode}]",
            fan.name, fan.actual, fan.target, fan.min, fan.max,
        );
    }
    println!();
    match temps.hottest() {
        Some((key, t)) => {
            if let Some(cg) = temps.compute_temp() {
                println!(
                    "  temps: cpu/gpu {cg:.1}°C, avg {:.1}°C, hottest {t:.1}°C ({key}), {} sensors",
                    temps.avg(),
                    temps.sensor_count(),
                );
            } else {
                println!(
                    "  temps: avg {:.1}°C, hottest {t:.1}°C ({key}), {} sensors",
                    temps.avg(),
                    temps.sensor_count(),
                );
            }
        }
        None => println!("  temps: no readable sensors"),
    }
    let pwr = match power::current() {
        PowerSource::Ac => "AC Power",
        PowerSource::Battery => "Battery Power",
        PowerSource::Unknown => "Unknown",
    };
    println!("  power: {pwr}");
}

fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let action = parse_args(args)?;
    if action == Action::Help {
        print_help();
        return Ok(());
    }
    if action == Action::Version {
        println!("macfan-daemon {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let smc = Smc::open()?;
    let fans = fan::discover(&smc)?;
    if fans.is_empty() {
        return Err("no fans found (is this a fanless Mac?)".into());
    }

    match action {
        Action::Help | Action::Version => unreachable!(),
        Action::Auto => {
            if !smc::is_root() {
                return Err(
                    "restoring automatic fan control requires root — run: sudo macfan-daemon --auto"
                        .into(),
                );
            }
            let problems = control::force_auto(&smc, &fans);
            if problems.is_empty() {
                println!("all fans restored to automatic control");
                return Ok(());
            }
            Err(problems.join("; ").into())
        }
        Action::List => {
            print_list(&smc, &fans);
            Ok(())
        }
        Action::Run(config) => {
            if !smc::is_root() {
                return Err(
                    "running macfan-daemon requires root — run with sudo or install as a LaunchDaemon"
                        .into(),
                );
            }
            let temps = temps_for(&smc);
            let controller = control::Controller::spawn(fans.clone())?;
            Daemon::new(smc, fans, temps, controller, config).run()
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("macfan-daemon: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).into()).collect()
    }

    #[test]
    fn cli_args() {
        assert_eq!(parse_args(&s(&[])).unwrap(), Action::Run(DaemonConfig::default()));
        assert_eq!(parse_args(&s(&["--help"])).unwrap(), Action::Help);
        assert_eq!(parse_args(&s(&["-h"])).unwrap(), Action::Help);
        assert_eq!(parse_args(&s(&["--version"])).unwrap(), Action::Version);
        assert_eq!(parse_args(&s(&["-V"])).unwrap(), Action::Version);
        assert_eq!(parse_args(&s(&["--list"])).unwrap(), Action::List);
        assert_eq!(parse_args(&s(&["--auto"])).unwrap(), Action::Auto);

        assert_eq!(
            parse_args(&s(&["--curve"])).unwrap(),
            Action::Run(DaemonConfig::default())
        );
        assert_eq!(
            parse_args(&s(&["-c", "40:30,60:60,70:100"])).unwrap(),
            Action::Run(DaemonConfig {
                curve: Curve::parse("40:30,60:60,70:100").unwrap(),
                ..DaemonConfig::default()
            })
        );
        assert_eq!(
            parse_args(&s(&["--curve=40c:30%,60c:60%,90c:100%"])).unwrap(),
            Action::Run(DaemonConfig::default())
        );
        assert_eq!(
            parse_args(&s(&["-c=40:30,60:60,90:100"])).unwrap(),
            Action::Run(DaemonConfig::default())
        );
        assert_eq!(
            parse_args(&s(&["--curve", "40c:30%", "60c:60%", "90c:100%"])).unwrap(),
            Action::Run(DaemonConfig::default())
        );
        assert_eq!(
            parse_args(&s(&[
                "--curve",
                "60:0,90:100",
                "--source",
                "hottest",
                "--curve-yield",
                "--no-battery-restore",
                "--interval",
                "5",
                "-v"
            ]))
            .unwrap(),
            Action::Run(DaemonConfig {
                curve: Curve::parse("60:0,90:100").unwrap(),
                temp_source: TempSource::Hottest,
                restore_on_battery: false,
                yield_below_curve: true,
                interval: Duration::from_secs(5),
                verbose: true,
            })
        );
        assert_eq!(
            parse_args(&s(&["--source=avg", "--interval=60", "--verbose"])).unwrap(),
            Action::Run(DaemonConfig {
                temp_source: TempSource::Avg,
                interval: Duration::from_secs(60),
                verbose: true,
                ..DaemonConfig::default()
            })
        );

        for invalid in [
            vec!["--list", "--auto"],
            vec!["--list", "--curve"],
            vec!["--list", "--source", "avg"],
            vec!["--auto", "--interval", "2"],
            vec!["--auto", "--verbose"],
            vec!["--source"],
            vec!["--source=invalid"],
            vec!["--interval"],
            vec!["--interval", "0"],
            vec!["--interval", "61"],
            vec!["--interval=abc"],
            vec!["--bogus"],
        ] {
            assert!(parse_args(&s(&invalid)).is_err(), "expected error for {invalid:?}");
        }
    }

    #[test]
    fn m5_ultra_and_max_gate() {
        assert!(chip_needs_setpoint_filter("Apple M5 Ultra"));
        assert!(chip_needs_setpoint_filter("  apple m5 ultra\n"));
        assert!(chip_needs_setpoint_filter("Apple M5 Max"));
        assert!(chip_needs_setpoint_filter("  apple m5 max\n"));
        for other in [
            "Apple M1 Pro",
            "Apple M3 Pro",
            "Apple M4 Max",
            "Apple M5 Pro",
            "Intel Core i9",
            "",
        ] {
            assert!(
                !chip_needs_setpoint_filter(other),
                "{other} must keep the default sensor set"
            );
        }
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

        assert!(should_send_curve_target(&fan, None, 3000.0, false));
        assert!(!should_send_curve_target(&fan, Some(3000.0), 3024.0, false));
        assert!(!should_send_curve_target(&fan, Some(3000.0), 2976.0, false));
        assert!(should_send_curve_target(&fan, Some(3000.0), 3025.0, false));
        assert!(should_send_curve_target(&fan, Some(3000.0), 2975.0, false));
        assert!(should_send_curve_target(&fan, Some(3000.0), 3010.0, true));
        assert!(!should_send_curve_target(&fan, Some(3000.0), 3000.0, true));

        let mut near_max = fan.clone();
        near_max.target = 5335.0;
        assert!(should_send_curve_target(&near_max, Some(5335.0), 5349.0, false));
        near_max.target = 5349.0;
        assert!(!should_send_curve_target(&near_max, Some(5349.0), 5349.0, false));

        let mut drifted = fan;
        drifted.target = 2500.0;
        assert!(should_send_curve_target(&drifted, Some(3000.0), 3005.0, false));
    }

    #[test]
    fn power_transition_pauses_and_resumes_curve() {
        let mut p = PowerSource::Ac;
        assert_eq!(
            evaluate_power_transition(true, false, &mut p, PowerSource::Unknown),
            PowerAction::None
        );
        assert_eq!(p, PowerSource::Ac);

        // AC -> Battery pauses curve.
        assert_eq!(
            evaluate_power_transition(true, false, &mut p, PowerSource::Battery),
            PowerAction::PauseOnBattery
        );
        // Transient Unknown does not lose Battery state.
        assert_eq!(
            evaluate_power_transition(true, true, &mut p, PowerSource::Unknown),
            PowerAction::None
        );
        assert_eq!(p, PowerSource::Battery);

        // Battery -> AC resumes curve when previously paused.
        assert_eq!(
            evaluate_power_transition(true, true, &mut p, PowerSource::Ac),
            PowerAction::ResumeOnAc
        );

        // Battery -> AC does nothing when not paused.
        let mut p2 = PowerSource::Battery;
        assert_eq!(
            evaluate_power_transition(true, false, &mut p2, PowerSource::Ac),
            PowerAction::None
        );

        // --no-battery-restore ignores AC -> Battery.
        let mut p3 = PowerSource::Ac;
        assert_eq!(
            evaluate_power_transition(false, false, &mut p3, PowerSource::Battery),
            PowerAction::None
        );
    }

    #[test]
    fn format_temp_reading_shows_raw_and_smoothed() {
        assert_eq!(
            format_temp_reading(TempSource::Compute, Some(58.44), 51.21),
            "cpu/gpu 58.4°C (smoothed 51.2°C)"
        );
        assert_eq!(
            format_temp_reading(TempSource::Hottest, None, 62.0),
            "hottest smoothed 62.0°C"
        );
    }
}
