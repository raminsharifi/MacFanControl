use std::process::ExitCode;

use ratatui::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;

mod app;
mod cli;
mod persist;
mod plot;
mod ui;

use macfan::{control, curve, fan, hardware, power, smc, temps};

fn print_help() {
    println!("macfan — control Mac fan speed from the terminal");
    println!();
    println!("usage: macfan [OPTIONS]");
    println!();
    println!("  (no args)                 launch the TUI (sudo required to change speeds)");
    println!("  -c, --curve [SPEC]        launch with a piecewise-linear temperature fan curve");
    println!("                            SPEC is temp(°C):fan(%) pairs, e.g. 40:30,60:60,90:100");
    println!("                            or 60:0,70:15,80:40,90:75,100:95 (0% yields to macOS)");
    println!(
        "  --source <SRC>            curve temperature source: cpu-gpu (default), hottest, avg"
    );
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

fn start(
    smc: smc::Smc,
    fans: Vec<fan::Fan>,
    config: cli::Options,
) -> Result<(), Box<dyn std::error::Error>> {
    let temps = hardware::discover_temps(&smc);
    let controller = control::Controller::spawn(fans.clone())?;
    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        hook(info);
    }));
    let mut app = app::App::new(smc, fans, temps, hardware::model_name(), controller, config);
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

fn main() -> ExitCode {
    cli::run(print_help, start)
}
