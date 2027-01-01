//! Shared CLI for the terminal and daemon binaries. Library users do not
//! need a command-line parser or any of the terminal dependencies.

use std::process::ExitCode;
use std::time::Duration;

use macfan::control;
use macfan::curve::Curve;
use macfan::fan::{self, Fan, FanMode};
use macfan::hardware::{discover_temps, model_name};
use macfan::power::{self, PowerSource};
use macfan::smc::{self, Smc};
use macfan::temps::TempSource;

const BIN: &str = env!("CARGO_BIN_NAME");
const MIN_INTERVAL_SECS: u64 = 1;
const MAX_INTERVAL_SECS: u64 = 60;

type CliResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default, PartialEq)]
pub struct Options {
    pub curve: Option<Curve>,
    pub temp_source: TempSource,
    pub no_battery_restore: bool,
    pub yield_below_curve: bool,
    pub interval: Option<Duration>,
    pub verbose: bool,
}

#[derive(Debug, PartialEq)]
enum Action {
    Help,
    Version,
    List,
    Auto,
    CheckConfig,
    Run(Options),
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

fn parse_args(args: &[String], daemon: bool) -> Result<Action, String> {
    // Validate exactly the argv that launchd will receive, without opening the SMC.
    if daemon && args.first().is_some_and(|arg| arg == "--check-config") {
        return match parse_options(&args[1..], daemon)? {
            Action::Run(_) => Ok(Action::CheckConfig),
            _ => Err("a service requires continuous fan-curve options".into()),
        };
    }
    parse_options(args, daemon)
}

fn parse_options(args: &[String], daemon: bool) -> Result<Action, String> {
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
            "-v" | "--verbose" if daemon => verbose = true,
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
            "--interval" if daemon => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!(
                        "--interval requires a value ({MIN_INTERVAL_SECS}–{MAX_INTERVAL_SECS})"
                    ));
                };
                interval = Some(parse_interval(val)?);
            }
            s if daemon && s.starts_with("--interval=") => {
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

    let has_options = curve.is_some()
        || temp_source.is_some()
        || yield_below_curve
        || no_battery_restore
        || interval.is_some()
        || verbose;
    if (list as u8 + auto as u8 + has_options as u8) > 1 {
        return Err("--list, --auto, and curve options cannot be used together".into());
    }

    if auto {
        Ok(Action::Auto)
    } else if list {
        Ok(Action::List)
    } else {
        Ok(Action::Run(Options {
            curve,
            temp_source: temp_source.unwrap_or_default(),
            no_battery_restore,
            yield_below_curve,
            interval,
            verbose,
        }))
    }
}

fn print_list(smc: &Smc, fans: &[Fan]) {
    println!("discovering sensors…");
    let temps = discover_temps(smc);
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

fn dispatch(
    action: Action,
    print_help: fn(),
    start: fn(Smc, Vec<Fan>, Options) -> CliResult<()>,
) -> CliResult<()> {
    match action {
        Action::Help => {
            print_help();
            return Ok(());
        }
        Action::Version => {
            println!("{BIN} {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Action::CheckConfig => return Ok(()),
        _ => {}
    }
    let smc = Smc::open()?;
    let fans = fan::discover(&smc)?;
    if fans.is_empty() {
        return Err("no fans found (is this a fanless Mac?)".into());
    }

    match action {
        Action::Help | Action::Version | Action::CheckConfig => unreachable!(),
        Action::Auto => {
            if !smc::is_root() {
                return Err(format!(
                    "restoring automatic fan control requires root — run: sudo {BIN} --auto"
                )
                .into());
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
        Action::Run(options) => start(smc, fans, options),
    }
}

pub fn run(print_help: fn(), start: fn(Smc, Vec<Fan>, Options) -> CliResult<()>) -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = parse_args(&args, BIN == "macfan-daemon")
        .map_err(Into::into)
        .and_then(|action| dispatch(action, print_help, start));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{BIN}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], daemon: bool) -> Result<Action, String> {
        parse_args(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            daemon,
        )
    }

    #[test]
    fn shared_options() {
        for daemon in [false, true] {
            assert_eq!(parse(&[], daemon).unwrap(), Action::Run(Options::default()));
            for (flag, expected) in [
                ("-h", Action::Help),
                ("--help", Action::Help),
                ("-V", Action::Version),
                ("--version", Action::Version),
                ("--auto", Action::Auto),
                ("--list", Action::List),
            ] {
                assert_eq!(parse(&[flag], daemon).unwrap(), expected);
            }
            for args in [
                &["--curve"][..],
                &["-c", "40:30,60:60,90:100"],
                &["--curve=40c:30%,60c:60%,90c:100%"],
                &["-c=40:30,60:60,90:100"],
                &["--curve", "40c:30%", "60c:60%", "90c:100%"],
            ] {
                assert_eq!(
                    parse(args, daemon).unwrap(),
                    Action::Run(Options {
                        curve: Some(Curve::default()),
                        ..Options::default()
                    })
                );
            }
            assert_eq!(
                parse(
                    &[
                        "--curve",
                        "60:0,90:100",
                        "--source",
                        "hottest",
                        "--curve-yield",
                        "--no-battery-restore"
                    ],
                    daemon
                )
                .unwrap(),
                Action::Run(Options {
                    curve: Some(Curve::parse("60:0,90:100").unwrap()),
                    temp_source: TempSource::Hottest,
                    no_battery_restore: true,
                    yield_below_curve: true,
                    ..Options::default()
                })
            );
            for invalid in [
                &["--list", "--auto"][..],
                &["--list", "--curve"],
                &["--list", "--source", "avg"],
                &["--source"],
                &["--source=invalid"],
                &["--bogus"],
            ] {
                assert!(parse(invalid, daemon).is_err(), "{invalid:?}");
            }
        }
    }

    #[test]
    fn daemon_options() {
        assert_eq!(
            parse(&["--source=avg", "--interval=60", "--verbose"], true).unwrap(),
            Action::Run(Options {
                temp_source: TempSource::Avg,
                interval: Some(Duration::from_secs(60)),
                verbose: true,
                ..Options::default()
            })
        );
        for invalid in [
            &["--auto", "--interval", "2"][..],
            &["--auto", "--verbose"],
            &["--interval"],
            &["--interval", "0"],
            &["--interval", "61"],
            &["--interval=abc"],
        ] {
            assert!(parse(invalid, true).is_err(), "{invalid:?}");
        }
        for args in [
            &["--interval", "1"][..],
            &["--interval=1"],
            &["-v"],
            &["--verbose"],
            &["--check-config"],
        ] {
            assert!(parse(args, false).is_err());
            assert!(parse(args, true).is_ok());
        }
    }

    #[test]
    fn service_requires_valid_continuous_options() {
        assert_eq!(
            parse(
                &[
                    "--check-config",
                    "--curve",
                    "40:30,70:100",
                    "-v",
                    "--interval",
                    "5"
                ],
                true
            )
            .unwrap(),
            Action::CheckConfig
        );
        for flag in [
            "--list",
            "--auto",
            "-V",
            "--version",
            "-h",
            "--help",
            "--interval=0",
            "--curve=bad",
            "--source=bad",
            "--check-config",
        ] {
            assert!(parse(&["--check-config", flag], true).is_err(), "{flag}");
        }
    }
}
