//! Zero-dependency headless fan-curve daemon for `macfan`.
//!
//! Designed to run unattended under `launchd` as a LaunchDaemon with no TUI
//! dependencies and clean `SIGTERM`/`SIGINT` restoration back to automatic
//! fan control.

#[path = "../cli.rs"]
mod cli;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::{Duration, Instant};

use macfan::control::{Cmd, Controller, Note};
use macfan::curve::{Curve, Smoother};
use macfan::fan::{self, Fan};
use macfan::hardware;
use macfan::power::{self, PowerSource};
use macfan::smc::{self, Smc};
use macfan::temps::TempSource;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);
const DISCOVERY_RETRY: Duration = Duration::from_secs(5);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn on_signal(_sig: i32) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() -> std::io::Result<()> {
    for sig in [SIGINT, SIGTERM] {
        // Darwin signal(3) returns SIG_ERR on failure. Never take manual control
        // unless both shutdown signals can trigger our normal cleanup path.
        if unsafe { signal(sig, on_signal) } == usize::MAX {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn print_help() {
    println!("macfan-daemon — headless macOS fan-curve daemon (zero third-party crates)");
    println!();
    println!("usage: macfan-daemon [OPTIONS]");
    println!();
    println!("  -c, --curve [SPEC]        piecewise-linear temperature fan curve");
    println!("                            SPEC is temp(°C):fan(%) pairs, e.g. 40:30,60:60,90:100");
    println!("                            (default: 40°C:30% → 60°C:60% → 90°C:100%)");
    println!(
        "  --source <SRC>            curve temperature source: cpu-gpu (default), hottest, avg"
    );
    println!("  --curve-yield             yield fans to macOS below the lowest curve point");
    println!("  --no-battery-restore      do not auto-restore fans when unplugging AC power");
    println!("  --interval <SECS>         polling interval in seconds (1–60, default: 1)");
    println!("  -v, --verbose             log each RPM target update");
    println!("  --check-config [OPTIONS]  validate service arguments without accessing hardware");
    println!("  --list                    print fans, temperatures, and power source, then exit");
    println!("  --auto                    restore all fans to automatic control, then exit");
    println!("  -h, --help                show help");
    println!("  -V, --version             print version, then exit");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Active,
    Yielded,
    OnBattery,
    NoSensors,
}

struct CurveState {
    power: PowerSource,
    mode: Option<Mode>,
    smoother: Smoother,
    // Power and sensor pauses must not erase the curve's hysteresis.
    yielded: bool,
}

impl CurveState {
    fn new(power: PowerSource) -> Self {
        Self {
            power,
            mode: None,
            smoother: Smoother::default(),
            yielded: false,
        }
    }

    fn update(
        &mut self,
        curve: &Curve,
        options: &cli::Options,
        power: PowerSource,
        raw: Option<f32>,
        dt: Duration,
    ) -> Mode {
        let temp = self.smoother.sync(raw, dt);
        let unplugged = power::advance(&mut self.power, power)
            .is_some_and(|(prev, next)| power::unplugged(prev, next));
        let mode = if !options.no_battery_restore
            && (unplugged
                || (self.mode == Some(Mode::OnBattery) && self.power == PowerSource::Battery))
        {
            Mode::OnBattery
        } else if let Some(temp) = temp {
            self.yielded = curve.should_yield(temp, self.yielded, options.yield_below_curve);
            if self.yielded {
                Mode::Yielded
            } else {
                Mode::Active
            }
        } else {
            Mode::NoSensors
        };
        self.mode = Some(mode);
        mode
    }
}

fn format_temp_reading(source: TempSource, raw: f32, smoothed: f32) -> String {
    format!("{source} {raw:.1}°C (smoothed {smoothed:.1}°C)")
}

fn drain_notes(
    controller: &Controller,
    desired: &mut [Option<f32>],
    last_error: &mut Option<String>,
) -> Result<(), &'static str> {
    loop {
        match controller.rx.try_recv() {
            Ok(Note::Info(text)) => println!("macfan-daemon: {text}"),
            Ok(Note::Error { index, text }) => {
                match index {
                    Some(i) => desired[i] = None,
                    None => desired.fill(None),
                }
                if last_error.as_ref() != Some(&text) {
                    eprintln!("macfan-daemon: {text}");
                    *last_error = Some(text);
                }
            }
            Ok(Note::Applied) => *last_error = None,
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => {
                return Err(
                    "fan control thread stopped unexpectedly — verify with `macfan-daemon --list`",
                );
            }
        }
    }
}

fn start(
    smc: Smc,
    mut fans: Vec<Fan>,
    mut options: cli::Options,
) -> Result<(), Box<dyn std::error::Error>> {
    if !smc::is_root() {
        return Err(
            "running macfan-daemon requires root — run with sudo or install as a LaunchDaemon"
                .into(),
        );
    }
    install_signal_handlers()?;
    let curve = options.curve.take().unwrap_or_default();
    let interval = options.interval.unwrap_or(Duration::from_secs(1));
    let mut temps = hardware::discover_temps(&smc);
    let mut next_scan = Instant::now() + DISCOVERY_RETRY;
    let controller = Controller::spawn(fans.clone())?;
    let mut desired = vec![None; fans.len()];
    let mut state = CurveState::new(power::current());
    let mut last_error = None;
    let mut last_tick = Instant::now();

    println!(
        "macfan-daemon {} started ({}, {} fan{}, curve: {curve}, source: {}, interval: {}s, yield-below-curve: {}, battery-restore: {})",
        env!("CARGO_PKG_VERSION"),
        hardware::model_name(),
        fans.len(),
        if fans.len() == 1 { "" } else { "s" },
        options.temp_source,
        interval.as_secs(),
        if options.yield_below_curve {
            "on"
        } else {
            "off"
        },
        if options.no_battery_restore {
            "off"
        } else {
            "on"
        },
    );

    while !SHUTDOWN.load(Ordering::SeqCst) {
        drain_notes(&controller, &mut desired, &mut last_error)?;
        let now = Instant::now();
        let dt = now.duration_since(last_tick);
        let previous = state.mode;
        if previous.is_some() {
            if dt < interval {
                thread::sleep((interval - dt).min(SHUTDOWN_POLL));
                continue;
            }
            for fan in &mut fans {
                fan::refresh(&smc, fan);
            }
            if temps.has_sensor_keys() {
                temps.refresh(&smc);
            } else if now >= next_scan {
                // A boot-time failure can leave no keys for refresh() to retry.
                temps = hardware::discover_temps(&smc);
                next_scan = Instant::now() + DISCOVERY_RETRY;
            }
        }
        last_tick = now;
        let raw = temps.reading(options.temp_source);
        let mode = state.update(&curve, &options, power::current(), raw, dt);
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        if previous != Some(mode) {
            if previous == Some(Mode::Active) {
                controller.release();
                desired.fill(None);
            }
            match mode {
                Mode::OnBattery => println!("macfan-daemon: unplugged — pausing fan control"),
                Mode::NoSensors => eprintln!(
                    "macfan-daemon: no readable temperature sensors — pausing fan control"
                ),
                Mode::Yielded | Mode::Active => {
                    if let (Some(raw), Some(temp)) = (raw, state.smoother.value()) {
                        let reading = format_temp_reading(options.temp_source, raw, temp);
                        if mode == Mode::Yielded {
                            println!("macfan-daemon: {reading} — yielding fan control to macOS");
                        } else if previous.is_some() {
                            println!("macfan-daemon: {reading} — resuming fan curve");
                        }
                    }
                }
            }
        }
        if let (Mode::Active, Some(raw), Some(temp)) = (mode, raw, state.smoother.value()) {
            for (i, fan) in fans.iter().enumerate() {
                let Some(rpm) = curve.target_update(fan, desired[i], temp, false) else {
                    continue;
                };
                desired[i] = Some(rpm);
                controller.send(Cmd::SetTarget { index: i, rpm });
                if options.verbose {
                    println!(
                        "macfan-daemon: {} → {} {rpm:.0} RPM ({:.0}%)",
                        format_temp_reading(options.temp_source, raw, temp),
                        fan.name,
                        curve.eval(temp)
                    );
                }
            }
        }
    }
    controller.send(Cmd::QuitRestore);
    println!("macfan-daemon: shutting down — returning fan control to macOS");
    Ok(())
}

fn main() -> ExitCode {
    cli::run(print_help, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_only_on_unplug_and_resume_on_ac() {
        use PowerSource::{Ac, Battery, Unknown};
        let mut state = CurveState::new(Battery);
        let mut options = cli::Options::default();
        let curve = Curve::default();
        for (power, expected) in [
            (Battery, Mode::Active),
            (Ac, Mode::Active),
            (Unknown, Mode::Active),
            (Battery, Mode::OnBattery),
            (Unknown, Mode::OnBattery),
            (Battery, Mode::OnBattery),
            (Ac, Mode::Active),
        ] {
            assert_eq!(
                state.update(&curve, &options, power, Some(70.0), Duration::ZERO),
                expected
            );
        }
        options.no_battery_restore = true;
        assert_eq!(
            state.update(&curve, &options, Battery, Some(70.0), Duration::ZERO),
            Mode::Active
        );
    }

    #[test]
    fn pauses_preserve_thermal_hysteresis() {
        use PowerSource::{Ac, Battery};
        let curve = Curve::parse("60:0,90:100").unwrap();
        let options = cli::Options::default();
        let mut state = CurveState::new(Ac);
        for (power, temp, expected) in [
            (Ac, Some(59.0), Mode::Yielded),
            (Ac, None, Mode::NoSensors),
            (Ac, Some(61.0), Mode::Yielded),
            (Battery, Some(61.0), Mode::OnBattery),
            (Ac, Some(61.0), Mode::Yielded),
            (Battery, None, Mode::OnBattery),
            (Ac, None, Mode::NoSensors),
            (Ac, Some(62.0), Mode::Active),
            (Ac, None, Mode::NoSensors),
            (Ac, Some(80.0), Mode::Active),
        ] {
            assert_eq!(
                state.update(&curve, &options, power, temp, Duration::from_secs(1)),
                expected
            );
        }
        assert_eq!(state.smoother.value(), Some(80.0));
    }

    #[test]
    fn format_temp_reading_shows_raw_and_smoothed() {
        assert_eq!(
            format_temp_reading(TempSource::Compute, 58.44, 51.21),
            "cpu/gpu 58.4°C (smoothed 51.2°C)"
        );
    }
}
