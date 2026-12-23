use std::process::ExitCode;

use ratatui::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;

mod app;
mod persist;
mod plot;
mod ui;

use macfan::{control, curve, fan, power, smc, temps};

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
fn temps_for(smc: &smc::Smc) -> temps::Temps {
    let mut temps = temps::Temps::discover(smc);
    if chip_name().is_some_and(|chip| chip_needs_setpoint_filter(&chip)) {
        temps.drop_zone_setpoints();
    }
    temps
}

fn print_help() {
    println!("macfan — control Mac fan speed from the terminal");
    println!();
    println!("usage: macfan [OPTIONS]");
    println!();
    println!("  (no args)                 launch the TUI (sudo required to change speeds)");
    println!("  -c, --curve [SPEC]        launch with a piecewise-linear temperature fan curve");
    println!("                            SPEC is temp(°C):fan(%) pairs, e.g. 40:30,60:60,90:100");
    println!("                            or 60:0,70:15,80:40,90:75,100:95 (0% yields to macOS)");
    println!("  --source <SRC>            curve temperature source: cpu-gpu (default), hottest, avg");
    println!("  --curve-yield             yield fans to macOS below the lowest curve point");
    println!("  --no-battery-restore      do not auto-restore fans when unplugging AC power");
    println!("  --list                    print fans, temperatures, and power source, then exit");
    println!("  --auto                    restore all fans to automatic control, then exit");
    println!("  -V, --version             print version, then exit");
    println!();
    println!("TUI keys: ↑↓ select fan, ←→ ±100 RPM, shift←→ ±500, m manual/auto,");
    println!("          c toggle curve, C edit curve (mouse on plot; u undo, D reset, x lock),");
    println!("          s temp source, y curve auto-yield, b battery auto-restore,");
    println!("          a all auto, f full blast, space toggle linked fans, ? help,");
    println!("          q quit (restores auto), Q quit keeping settings");
}

#[derive(Debug, PartialEq)]
enum Action {
    Help,
    Version,
    List,
    Auto,
    Tui(app::AppConfig),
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
    let mut curve: Option<curve::Curve> = None;
    let mut temp_source: Option<temps::TempSource> = None;
    let mut yield_below_curve = false;
    let mut no_battery_restore = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--list" => list = true,
            "--auto" => auto = true,
            "--curve-yield" => yield_below_curve = true,
            "--no-battery-restore" => no_battery_restore = true,
            "--source" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--source requires a value (cpu-gpu, hottest, or avg)".into());
                };
                temp_source = Some(temps::TempSource::parse(val)?);
            }
            s if s.starts_with("--source=") => {
                let (_, val) = s.split_once('=').unwrap();
                temp_source = Some(temps::TempSource::parse(val)?);
            }
            "--curve" | "-c" => {
                let mut parts = Vec::new();
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    parts.push(args[i].as_str());
                }
                curve = Some(if parts.is_empty() {
                    curve::Curve::default()
                } else {
                    curve::Curve::parse(&parts.join(" "))?
                });
            }
            s if s.starts_with("--curve=") || s.starts_with("-c=") => {
                let (_, spec) = s.split_once('=').unwrap();
                curve = Some(curve::Curve::parse(spec)?);
            }
            _ => return Err(format!("unknown argument '{arg}' (try --help)")),
        }
        i += 1;
    }
    let has_tui_opts =
        curve.is_some() || temp_source.is_some() || yield_below_curve || no_battery_restore;
    if (list as u8 + auto as u8 + has_tui_opts as u8) > 1 {
        return Err("--list, --auto, and TUI/curve options cannot be used together".into());
    }
    if auto {
        Ok(Action::Auto)
    } else if list {
        Ok(Action::List)
    } else {
        Ok(Action::Tui(app::AppConfig {
            curve,
            temp_source: temp_source.unwrap_or_default(),
            restore_on_battery: !no_battery_restore,
            yield_below_curve,
        }))
    }
}

fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let action = parse_args(args)?;
    if action == Action::Help {
        print_help();
        return Ok(());
    }
    if action == Action::Version {
        println!("macfan {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let smc = smc::Smc::open()?;
    let fans = fan::discover(&smc)?;
    if fans.is_empty() {
        return Err("no fans found (is this a fanless Mac?)".into());
    }

    match action {
        Action::Help | Action::Version => unreachable!(),
        Action::Auto => {
            if !smc::is_root() {
                return Err(
                    "restoring automatic fan control requires root — run: sudo macfan --auto"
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
            println!("discovering sensors…");
            let temps = temps_for(&smc);
            println!("{}", model_name());
            println!();
            for fan in &fans {
                let mode = match fan.mode {
                    fan::FanMode::Manual => "MANUAL",
                    fan::FanMode::System => "SYSTEM",
                    fan::FanMode::Auto => "AUTO",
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
                power::PowerSource::Ac => "AC Power",
                power::PowerSource::Battery => "Battery Power",
                power::PowerSource::Unknown => "Unknown",
            };
            println!("  power: {pwr}");
            Ok(())
        }
        Action::Tui(config) => {
            let temps = temps_for(&smc);
            let controller = control::Controller::spawn(fans.clone())?;
            let mut terminal = ratatui::init();
            let _ = execute!(std::io::stdout(), EnableMouseCapture);
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let _ = execute!(std::io::stdout(), DisableMouseCapture);
                hook(info);
            }));
            let mut app = app::App::new(smc, fans, temps, model_name(), controller, config);
            let result = app.run(&mut terminal);
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
            ratatui::restore();
            if app.keep_on_exit() {
                println!("keeping manual fan settings — run `sudo macfan --auto` to restore");
            } else {
                println!("restoring fans to automatic control…");
            }
            use std::io::Write;
            let _ = std::io::stdout().flush();
            drop(app);
            result
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("macfan: {e}");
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
        assert_eq!(
            parse_args(&s(&[])).unwrap(),
            Action::Tui(app::AppConfig::default())
        );
        assert_eq!(parse_args(&s(&["--list"])).unwrap(), Action::List);
        assert_eq!(parse_args(&s(&["--auto"])).unwrap(), Action::Auto);
        assert_eq!(
            parse_args(&s(&["--curve"])).unwrap(),
            Action::Tui(app::AppConfig {
                curve: Some(curve::Curve::default()),
                ..app::AppConfig::default()
            })
        );
        assert_eq!(
            parse_args(&s(&["-c", "40:30,60:60,90:100"])).unwrap(),
            Action::Tui(app::AppConfig {
                curve: Some(curve::Curve::default()),
                ..app::AppConfig::default()
            })
        );
        assert_eq!(
            parse_args(&s(&["--curve=40c:30%,60c:60%,90c:100%"])).unwrap(),
            Action::Tui(app::AppConfig {
                curve: Some(curve::Curve::default()),
                ..app::AppConfig::default()
            })
        );
        assert_eq!(
            parse_args(&s(&["--curve", "40c:30%", "60c:60%", "90c:100%"])).unwrap(),
            Action::Tui(app::AppConfig {
                curve: Some(curve::Curve::default()),
                ..app::AppConfig::default()
            })
        );
        assert_eq!(
            parse_args(&s(&[
                "--curve",
                "60:0,90:100",
                "--source",
                "hottest",
                "--curve-yield",
                "--no-battery-restore"
            ]))
            .unwrap(),
            Action::Tui(app::AppConfig {
                curve: Some(curve::Curve::parse("60:0,90:100").unwrap()),
                temp_source: temps::TempSource::Hottest,
                restore_on_battery: false,
                yield_below_curve: true,
            })
        );
        assert_eq!(
            parse_args(&s(&["--source=avg"])).unwrap(),
            Action::Tui(app::AppConfig {
                temp_source: temps::TempSource::Avg,
                ..app::AppConfig::default()
            })
        );
        assert_eq!(parse_args(&s(&["--version"])).unwrap(), Action::Version);
        assert_eq!(parse_args(&s(&["-V"])).unwrap(), Action::Version);
        assert!(parse_args(&s(&["--list", "--auto"])).is_err());
        assert!(parse_args(&s(&["--list", "--curve"])).is_err());
        assert!(parse_args(&s(&["--list", "--source", "avg"])).is_err());
        assert!(parse_args(&s(&["--source"])).is_err());
        assert!(parse_args(&s(&["--source=invalid"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
    }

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
