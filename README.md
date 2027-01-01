# macfan

**A fast, safe, dependency-light terminal UI for controlling your Mac's fans.**

macfan talks directly to the SMC (System Management Controller) through IOKit — no kernel extensions, no required background services, no Electron. One Rust binary that shows live fan RPM and temperatures, lets you pin fan speeds with a couple of keystrokes, and restores automatic fan control on normal quit, UI errors, and unwinding panics unless you explicitly choose to keep your settings.

Built and tested on an Apple Silicon MacBook Pro (M3 Pro, `Mac15,7`) running macOS 26, including the M3/M4-generation thermal-manager unlock that most older fan tools don't handle.

```
 MACFAN  Mac15,7 · Apple M3 Pro   CONTROL
┏━ ▶ Left Fan  MANUAL  linked ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┓
┃  3120 RPM  target  3500        min 1350 · max 5349                      ┃
┃ ████████████████████▌░░░░░░░░░░░░░░░ 3120 RPM ░░░░░░░░░░░░░░░░░░░░░░░░  ┃
┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛
╭─   Right Fan  MANUAL ───────────────────────────────────────────────────╮
│  3354 RPM  target  3500        min 1458 · max 5777                      │
│ █████████████████████░░░░░░░░░░░░░░░ 3354 RPM ░░░░░░░░░░░░░░░░░░░░░░░░  │
╰─────────────────────────────────────────────────────────────────────────╯
╭─ thermals ───────────────────────────────────────────────────────────────╮
│ cpu/gpu 52.4°C   avg 47.7°C   hottest 79.0°C (TCMz)   215 sensors        │
╰──────────────────────────────────────────────────────────────────────────╯
╭─ Left Fan — rpm history ─────────────────────────────────────────────────╮
│                                       ▂▄▆█████████████████████████       │
│ ▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▆███████████████████████████       │
╰──────────────────────────────────────────────────────────────────────────╯
 fans restore to auto on quit (q) — use Q to keep settings
 ↑↓ select   ←→ ±100   ⇧←→ ±500   m manual/auto   c curve   C edit curve   s source   u undo   D reset   x lock   a all auto   f full blast   space link   r refresh   q quit   Q keep   ? help
```

> A **fan curve** plot sits between the thermals panel and the RPM history — see [Fan curves](#fan-curves). It is omitted from the sketch above.

## Features

- **Live dashboard** — per-fan RPM gauge, target, hardware min/max, and mode badge (`AUTO` / `MANUAL` / `CURVE` / `CURVE·AUTO` / `SYSTEM`), refreshed every second
- **Temperature-response fan curves** — define piecewise-linear `(temp °C, fan %)` curves on the command line or interactively in the TUI, continuously evaluated every second with smoothed CPU/GPU tracking (switchable between `cpu/gpu`, `hottest`, and `avg`) and automatic yield back to macOS at `0%` (or below the lowest curve point) so fans can stop at idle
- **Battery-friendly unplug handoff** — unplugging AC power automatically restores fans to macOS automatic control so an active curve or manual speed doesn't silently drain your battery (disable with `--no-battery-restore` or `b` in the TUI)
- **Interactive curve plot** — see the curve and where your smoothed curve temperature sits on it, then edit it with the mouse: drag points, click to add, right-click to delete, scroll for ±1%. Changes apply live, can be undone (`u`), reset (`D`), locked against accidental clicks (`x`), and are saved between runs
- **Full thermal picture** — auto-discovers every readable temperature sensor on your machine (215 on an M3 Pro) and shows CPU/GPU, overall average, and hottest sensor, so you can see *why* the fans are spinning
- **RPM history sparkline** — a rolling 4-minute graph for the selected fan (shown when the terminal is tall enough)
- **Linked or independent control** — adjust both fans together (default, matches how MacBook thermals are designed) or each one separately
- **M3/M4 thermal-manager unlock** — handles the `Ftst` diagnostic unlock that newer Apple Silicon firmware requires before it accepts manual fan control (the same sequence used by [Stats](https://github.com/exelban/stats))
- **Sleep/wake resilient** — if macOS reclaims fan control (it does, after sleep/wake), macfan detects it within ~2 seconds and re-engages your setting
- **Automatic cleanup** — attempts to restore automatic control on normal quit, UI errors, unwinding panics, and `Ctrl-C`; `Q` explicitly keeps manual settings. Forced termination and hardware write failures can prevent cleanup (see [Safety design](#safety-design))
- **Read-only mode** — run without `sudo` to just watch fans and temperatures
- **Reusable Rust library** — use fan control, SMC access, curves, and individual temperature readings without the terminal UI by disabling default features
- **No required services** — one binary using macOS system frameworks; [ratatui](https://github.com/ratatui/ratatui) is the only direct Rust dependency and is optional for library consumers

## Compatibility

| Hardware | Status |
|----------|--------|
| MacBook Pro M3 Pro (`Mac15,7`), macOS 26 | ✅ developed & tested on this machine |
| Other M3 / M4 Macs with fans | ✅ expected to work (same `Ftst` unlock path) |
| M1 / M2 Macs with fans | ✅ expected to work (direct mode write, no unlock needed) |
| MacBook Pro M5 Max (`Mac17,11`), macOS 27 | ✅ verified on hardware (lowercase `F0md` key, no unlock needed; `Tf`-setpoint filtering and `--curve` validated) |
| Apple M5 Ultra (`Mac17,15`), macOS 27 | ✅ verified on hardware (lowercase `F0md` key, no `Ftst`; `Tf`-setpoint filtering validated) |
| Other M5 Macs with fans | ✅ expected to work (same lowercase `F0md` path, no unlock needed) |
| MacBook Pro 13" Intel (`MacBookPro16,3`, Core i5-8257U), macOS 15.7.5 | ✅ verified on hardware (`FS!` force bitmask, `fpe2` RPM encoding, Full Blast & Auto restore) |
| Other Intel Macs with fans | ✅ expected to work (same `FS!` / `fpe2` path) |
| Fanless Macs (MacBook Air) | ❌ nothing to control; `macfan` exits with a clear message (`macfan-menubar` stays read-only) |

Reading fan state and temperatures never requires privileges. **Writing** fan speeds requires root — that's enforced per-key by the SMC firmware itself, not by macfan.

## Install

### Prebuilt binary (Apple Silicon)

Download `macfan-macos-arm64` and `SHA256SUMS` from the [latest release](https://github.com/raminsharifi/MacFanControl/releases/latest) into the same directory, then:

```sh
shasum -a 256 -c SHA256SUMS
chmod +x macfan-macos-arm64
xattr -d com.apple.quarantine macfan-macos-arm64   # the binary is not notarized
sudo ./macfan-macos-arm64
```

### From source

You need a [Rust toolchain](https://rustup.rs) (1.88+, edition 2024).

```sh
git clone https://github.com/raminsharifi/MacFanControl.git
cd MacFanControl
cargo build --locked --release
sudo ./target/release/macfan
```

Optionally install it on your `PATH`:

```sh
sudo cp target/release/macfan /usr/local/bin/
```

### Menu bar & GUI app (optional)

An optional native macOS menu bar & GUI binary (`macfan-menubar`) is behind the
`menubar` Cargo feature — built directly on AppKit/Foundation via `libobjc` with
zero extra Rust dependencies:

```sh
cargo build --locked --release --features menubar --bin macfan-menubar
./target/release/macfan-menubar
```

Or package it as a standalone menu-bar-only `MacFan.app` (`LSUIElement = true`):

```sh
./scripts/build-app.sh
cp -R target/release/MacFan.app /Applications/
open /Applications/MacFan.app
```

It shows live fan RPM and key temperatures (hottest sensor, GPU, battery) in
compact 2-line, single-line, or minimal menu bar layouts, with **Auto**,
**Custom** (slider + `25%`/`50%`/`75%` presets), and **Full Blast** controls.
SMC writes invoke the native macOS administrator / Touch ID prompt via
`osascript` (and properly release `Ftst` on M3/M4 when restoring Auto). Use
**Quit & Restore Auto** (`⌘Q`) to hand fans back to macOS on exit, or **Quit
(Keep Settings)** to leave manual speeds active. Continuous fan curves and
sleep/wake re-assertion are available in the `sudo macfan` TUI and the optional
headless daemon.

### Headless daemon (optional)

The optional `macfan-daemon` runs a continuous fan curve without a TTY. Build
with only the `daemon` feature to use **zero third-party Rust crates**. Run it
in the foreground first to check the curve on your Mac.

```sh
cargo build --locked --release --no-default-features --features daemon --bin macfan-daemon
sudo ./target/release/macfan-daemon --curve 40:30,60:60,70:100 --source cpu-gpu --verbose
```

The daemon uses the same [fan curves](#fan-curves), temperature sources,
smoothing, 25 RPM deadband and yield threshold as the TUI. Without a curve
specification it uses the built-in default. `--interval` sets the polling
period in seconds (1–60, default 1). `--verbose` logs the raw and smoothed
temperatures with each requested target.

- On `SIGTERM` or `SIGINT`, the daemon interrupts pending writes and attempts
  to return the fans it controlled to macOS.
- If all readings disappear, it releases control and resumes on a fresh sample.
  If startup finds no sensors, it retries discovery at the first poll at least
  five seconds after the previous scan.
- Unplugging AC pauses control until AC returns. Use `--no-battery-restore`
  to keep controlling the fans on battery. Starting on battery still works.
  A curve that already yielded keeps its hysteresis across either pause.

To start at boot, run the installer as your normal user. Both preview and
installation build the binary, check the arguments without accessing the SMC
and validate the plist. Only installation and removal use `sudo`.

```sh
./scripts/install-daemon.sh --plist-only --curve 40:30,60:60,70:100 --source cpu-gpu
./scripts/install-daemon.sh --curve 40:30,60:60,70:100 --source cpu-gpu
```

The service runs `/Library/PrivilegedHelperTools/macfan-daemon` as root
using `/Library/LaunchDaemons/local.macfan.daemon.plist`. Output goes to
`/var/log/macfan-daemon.log`. Run `./scripts/install-daemon.sh --uninstall`
to stop and remove the service and binary before switching to another fan
controller.

Use `./target/release/macfan-daemon --check-config [OPTIONS]` to validate service arguments
separately. The one-shot commands `--list`, `--auto`, `--version` and `--help`
are for direct use only. Explicit `sudo ./target/release/macfan-daemon --auto` resets **all**
fans, including those set by other tools.

### Library use (macOS only)

The library exposes `control`, `curve`, `fan`, `hardware`, `power`, `smc`, and `temps`. The `tui`
feature is enabled by default and builds the terminal application. Library-only
consumers can omit the terminal dependencies:

```toml
[target.'cfg(target_os = "macos")'.dependencies]
macfan = { git = "https://github.com/raminsharifi/MacFanControl.git", tag = "v0.4.1", default-features = false }
```

This library requires macOS; cross-platform applications should use the
macOS-specific dependency section above and gate their macfan calls accordingly.
Dropping a `control::Controller` attempts to restore automatic fan control by default.
`Controller::release()` cancels pending targets and asks the worker to restore
only the fans it touched. The same controller can accept new targets afterward.
`smc::Smc::write` is a low-level SMC key write operation; writes require root
and callers are responsible for choosing appropriate keys and values.

For read-only temperature access on macOS:

```rust
use macfan::{smc::Smc, temps::Temps};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let smc = Smc::open()?;
    let mut temps = Temps::discover(&smc);
    temps.refresh(&smc);
    for (key, celsius) in &temps.temps {
        println!("{key}: {celsius:.1}°C");
    }
    if let Some((key, celsius)) = temps.hottest() {
        println!("Hottest: {key} at {celsius:.1}°C; average: {:.1}°C", temps.avg());
    }
    Ok(())
}
```

`Temps::temps` maps SMC keys to the current plausible readings in °C (15–115°C).
Each refresh excludes failed or invalid readings and retries previously discovered
sensors. `sensor_count()` counts current readings, `avg()` returns `0.0` when
empty, and `hottest()` returns `None`. The TUI and `--list` display aggregates;
individual readings are available through the library.

On Apple M5 Ultra (`Mac17,15`) and M5 Max (`Mac17,11`) the `Tf<digit>6` keys are per-zone thermal
*setpoints*, not measurements: they hold constant under load and would otherwise
dominate `hottest()` and drive a curve to maximum RPM. `Temps::drop_zone_setpoints()`
excludes them from `avg()`/`hottest()`. All three binaries use `hardware::discover_temps()` to
apply this filter on those models only. `Temps::discover()` preserves the full
sensor set for library callers.

For driving a `curve::Curve` without reacting to brief single-sample spikes,
`curve::Smoother` provides a continuous-time asymmetric exponential moving average
(`DEFAULT_RISE_TAU = 5 s`, `DEFAULT_FALL_TAU = 10 s`).

## Usage

```
macfan                         launch the TUI (sudo required to change speeds)
macfan --curve [SPEC]          launch the TUI with a temperature-response fan curve
macfan --source <SRC>          curve temperature source: cpu-gpu (default), hottest, avg
macfan --curve-yield           yield fans to macOS below the lowest curve point
macfan --no-battery-restore    keep fan settings when unplugging AC power
macfan --list                  print fans, temperatures, and power source, then exit
macfan --auto                  restore all fans to automatic control, then exit
macfan --help                  show help
macfan --version               print version, then exit
```

### Fan curves

Pass `-c` / `--curve` with coordinate pairs mapping temperature (°C) to fan speed (% of each fan's `min`–`max` RPM range). Between points, fan speed ramps piecewise-linearly; below the lowest point and above the highest point it clamps:

```sh
sudo macfan --curve 40:30,60:60,90:100
sudo macfan --curve 60:0,70:15,80:40,90:75,100:95,105:100   # 0% yields to macOS below 60°C
sudo macfan --curve "40c:30%, 60c:60%, 90c:100%"
sudo macfan --curve "(40c, 30%) -> (60c, 60%) -> (90c, 100%)"
sudo macfan --curve --source hottest                         # track single hottest sensor instead of cpu/gpu
sudo macfan --curve   # uses the default 40°C:30% → 60°C:60% → 90°C:100% curve
```

By default, curves track **`cpu/gpu`** — the hotter of the CPU cluster average (`Tp*`/`Te*`/`Tc*` on Apple Silicon, `TC<n>*`/`TCX*` on Intel) and GPU cluster average (`Tg*` on Apple Silicon, `TG*`/`TCGC` on Intel), so chronically hot non-compute sensors (VRMs, power delivery, thermal setpoints) don't spin up the fans at idle, while CPU-only or GPU-only workloads still get full thermal response. Press `s` in the TUI (or pass `--source hottest` / `--source avg`) to switch sources live.

When a curve starts at **`0%`** (e.g. `60:0,70:15,…`), macfan automatically **yields fan control back to macOS** (`CURVE·AUTO`) at or below that threshold — releasing `Ftst` on M3/M4 so fans can stop completely at idle — and re-engages manual control with a 2°C hysteresis band to prevent unlock flapping. Pass `--curve-yield` (or press `y` in the TUI) to enable yielding below the lowest point for non-zero curves as well.

When running on AC power, **unplugging the power adapter** automatically hands fans back to macOS so a forgotten manual speed or aggressive curve doesn't drain your battery (toggle with `b` or disable with `--no-battery-restore`). Engaging fans while already on battery works normally without interference.

Inside the TUI you can also press `c` to toggle the curve on/off, `C` to edit the curve points as text, or edit it graphically on the **fan curve** plot:

| Mouse action (on the plot) | Effect |
|----------------------------|--------|
| drag a point | move it (kept between its neighbours); the fans follow live if the curve is active |
| click empty space | add a point there |
| right-click a point | delete it (a curve keeps at least two points) |
| scroll over a point | adjust its fan speed by ±1% |
| hover | highlight a point and show its °C, % and the RPM it gives the selected fan |

The plot marks the smoothed temperature driving the curve with a ◆ on the curve (asymmetric exponential moving average — 5 s rise, 10 s fall — with a 25 RPM deadband on periodic updates so brief spikes and idle jitter don't jerk fan speed, while sustained loads still ramp up promptly). The `thermals` panel continues to show the live raw CPU/GPU, average, and hottest readings. Mouse precision is one terminal cell, so use scrolling for exact percentages. Edits only drive the fans while the curve is active (`c`); otherwise they just reshape the curve.

The curve is saved to `~/.config/macfan/curve` after every edit (under `sudo`, in the invoking user's home) and reloaded on the next start. `--curve` overrides the saved curve for that run. Press `u` to undo edits, `D` to reset to the default curve, and `x` to lock or unlock the plot against accidental mouse edits.

`macfan --list` works without sudo:

```
discovering sensors…
Mac15,7 · Apple M3 Pro

  Left Fan         0 RPM  target     0  range 1350–5349  [SYSTEM]
  Right Fan        0 RPM  target     0  range 1458–5777  [SYSTEM]

  temps: cpu/gpu 48.2°C, avg 46.7°C, hottest 77.4°C (Tf26), 215 sensors
  power: AC Power
```

(Yes, 0 RPM is real — on M3-class machines the thermal manager turns the fans completely off at idle.)

### Keys

| Key | Action |
|-----|--------|
| `↑` `↓` / `k` `j` | select fan |
| `←` `→` / `h` `l` | target −/+ 100 RPM |
| `⇧←` `⇧→` / `H` `L` | target −/+ 500 RPM |
| `+` `-` | target +/− 100 RPM |
| `m` | toggle manual / automatic for the selected fan |
| `c` | toggle temperature-response fan curve mode |
| `C` | edit the fan curve inline (`temp:pct` points, `Enter` to apply, `Esc` to cancel) |
| `s` | cycle curve temperature source (`cpu/gpu` → `hottest` → `avg`) |
| `y` | toggle auto-yield to macOS below the lowest curve point |
| `b` | toggle automatic restore-to-auto when unplugging AC power |
| mouse | edit the curve on the plot — see [Fan curves](#fan-curves) |
| `u` / `D` | undo the last curve edit / reset the curve to the default |
| `x` | lock/unlock the curve plot (ignores mouse edits; keyboard edits still work) |
| `a` | all fans back to automatic |
| `f` | full blast (pin at hardware max) |
| `space` | toggle linked mode (apply changes to all fans vs. just the selected one) |
| `r` | force an immediate refresh |
| `?` | toggle the help overlay (`?` or `Esc` to close) |
| `q` / `Esc` | quit **and restore automatic control** |
| `Q` | quit keeping your manual settings |

Adjusting the speed of a fan that's in automatic mode switches it to manual, starting from its current RPM. Targets are always clamped to the hardware-reported range (`F0Mn`–`F0Mx`).

> **Note:** the *first* time you engage manual control on an M3/M4 Mac, expect a 3–6 second delay while macfan unlocks fan control from the thermal manager (status line shows progress). Subsequent adjustments are instant. See [How it works](#how-it-works).

## How it works

### The SMC

Every Mac has an SMC that owns fans, temperature sensors, power rails, and hundreds of other keys, each addressed by a four-character code. macfan opens the `AppleSMC` IOKit service from userspace and speaks the same 80-byte struct protocol used by every fan tool since [smcFanControl](https://github.com/hholtmann/smcFanControl) — implemented here in ~300 lines of Rust FFI with no helper libraries.

The keys that matter for fans:

| Key | Type | Meaning |
|-----|------|---------|
| `FNum` | `ui8` | number of fans |
| `F0Ac` | `flt` | actual RPM (read-only) |
| `F0Tg` | `flt` | target RPM |
| `F0Mn` / `F0Mx` | `flt` | firmware-recommended min/max RPM |
| `F0Md` | `ui8` | fan mode: `0` auto · `1` manual · `3` system (thermal manager) |
| `Ftst` | `ui8` | thermal-manager unlock flag (M1–M4) |

On Apple Silicon all RPM values are little-endian IEEE-754 floats; on Intel they're big-endian 14.2 fixed-point (`fpe2`), and forcing manual mode uses the `FS!` bitmask instead of `F0Md`. macfan reads the type of each key at runtime and encodes accordingly, so both generations are handled by the same code.

### The M3/M4 unlock

On M1 Macs, writing `F0Md = 1` as root just works. From the M3 generation on, `thermalmonitord` holds the fans in mode `3` and the firmware rejects manual-mode writes with SMC error `0x82`. The working sequence — verified against the [Stats](https://github.com/exelban/stats) source and the [macos-smc-fan research](https://github.com/agoodkind/macos-smc-fan) — is:

1. Try `F0Md = 1` directly (works on M1, and on M3 when the system isn't actively asserting mode 3)
2. On rejection: write `Ftst = 1`, wait ~3 s for the thermal manager to yield, then retry the mode write (up to 300 × 100 ms)
3. Write the target RPM to `F0Tg`

macfan implements exactly this, then keeps watching: sleep/wake resets `Ftst` in firmware and the system reclaims the fans, so an idle loop in the control thread re-runs the sequence automatically whenever your desired state and the hardware state diverge.

### Architecture

```
main thread                      control thread
┌─────────────────────┐  Cmd →  ┌──────────────────────────────┐
│ ratatui UI loop     │ ────────│ owns its own SMC connection  │
│ read-only SMC conn  │ ← Note  │ unlock / retry / clamp       │
│ 1 Hz refresh        │ ────────│ re-assert after sleep/wake   │
│ key + mouse input   │         │ restore-to-auto on Drop      │
└─────────────────────┘         └──────────────────────────────┘
```

All SMC writes happen on a dedicated thread so the 3–6 s unlock never freezes the UI. The two threads each hold their own IOKit connection and communicate over channels.

### Safety design

Manual fan control overrides macOS thermal management, so the failure modes were designed first:

- **Restore on supported exit paths.** The control thread attempts to restore automatic mode from a `Drop` guard on normal quit, UI errors, and unwinding panics. An explicit `Q` ("quit keeping settings") skips it. Forced process termination and failed SMC writes can prevent restoration.
- **`Ftst` is released conservatively.** The unlock flag is cleared only after every fan is back under automatic control, and only if macfan set it in the first place — leaving it stuck at `1` would partially inhibit macOS thermal management.
- **Intent is tracked eagerly.** The moment a mode write lands on the hardware, the fan is marked dirty — so even if the very next write fails, the exit-restore still covers it. A fan can never be silently stranded in manual mode.
- **Current temperature readings only.** Failed or implausible samples are excluded rather than reused. If no readings remain, the TUI stops the curve and shows an error. Press `a` or quit with `q` to restore automatic control. The headless daemon requests automatic control immediately and resumes the curve when readings recover.
- **Targets are clamped** to the firmware-reported `F0Mn`–`F0Mx` range, and `F0Mx`/`F0Mn` themselves are never written.
- **Quit is interruptible.** Pressing `q` mid-unlock aborts the retry loops within ~50 ms instead of queueing behind them.
- **External state is respected.** Automatic handoffs and exit restore only fans macfan touched. An explicit all-auto command resets every fan.

If macfan is ever killed in a way nothing can survive (`kill -9`, power loss), run:

```sh
sudo macfan --auto
```

or just reboot — the SMC resets fan control on its own at startup.

## Troubleshooting

**"permission denied — restart with: sudo macfan"** — SMC writes require root. Reads don't, which is why the dashboard works without sudo.

**First manual adjustment takes several seconds** — that's the `Ftst` unlock on M3/M4 (see above). It only happens when the thermal manager holds the fans.

**Fans show `SYSTEM` and 0 RPM** — normal on M3+ at idle. The thermal manager turns fans fully off when the machine is cool.

**"could not enable manual mode: rejected by thermal manager (SMC 0x82)"** after the unlock retries are exhausted — the thermal manager refused to yield (heavy thermal load can cause this). Try again, or accept that macOS really wants those fans under its control right now.

**Settings revert after sleep** — expected; firmware resets the unlock on wake. macfan re-engages your target automatically within a couple of seconds while it's running.

**Mouse doesn't work on the curve plot** — your terminal must support mouse reporting (Terminal.app, iTerm2, Ghostty, Kitty and Alacritty do; some multiplexer configs don't). Keyboard editing with `C` always works.

**My Mac isn't in the compatibility table** — `macfan --list` is always safe to try (it's read-only). If it shows your fans correctly, control will likely work too. Issues and reports from other models are very welcome.

## Development

```sh
cargo build --locked
cargo test --locked                         # library + CLI/plot tests
cargo test --locked --all-features          # includes menu bar and daemon tests
cargo test --locked --no-default-features --features daemon
./scripts/test-install-daemon.sh             # uses a stand-in for sudo
cargo test --locked --no-default-features   # library only, including sensor failure/recovery
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-features --all-targets -- -D warnings
cargo clippy --locked --no-default-features --all-targets -- -D warnings
```

| Module | Purpose |
|--------|---------|
| `src/lib.rs` | public library modules; TUI internals stay in the binary |
| `src/main.rs` | terminal startup and cleanup |
| `src/cli.rs` | shared TUI and daemon CLI parsing, listing, configuration checks and explicit auto restore |
| `src/hardware.rs` | Mac model identification and hardware-specific sensor filtering |
| `src/bin/macfan_menubar.rs` | optional native AppKit menu bar & GUI app (`--features menubar`) |
| `scripts/build-app.sh` | packages `macfan-menubar` into a standalone `MacFan.app` bundle |
| `src/bin/macfan_daemon.rs` | optional zero-dependency headless fan-curve daemon (`--features daemon`) |
| `scripts/install-daemon.sh` | builds `macfan-daemon` and installs/uninstalls its macOS LaunchDaemon |
| `src/smc.rs` | IOKit FFI, 80-byte SMC protocol, typed key read/write, key enumeration |
| `src/fan.rs` | fan discovery, mode read/write, RPM encoding (`flt`/`fpe2`), Intel fallbacks |
| `src/power.rs` | macOS AC/battery power-source detection via IOKit Power Sources |
| `src/control.rs` | control thread: unlock sequence, retries, re-assertion, restore guarantees |
| `src/persist.rs` | saves the edited curve to `~/.config/macfan/curve` (owned by the invoking user under `sudo`) and reloads it on start |
| `src/plot.rs` | maps curve coordinates to terminal cells for the plot and mouse editing |
| `src/curve.rs` | piecewise-linear temperature-response fan curve parser, evaluator, auto-yield hysteresis, temperature smoother and RPM deadband |
| `src/temps.rs` | sensor discovery, CPU/GPU classification, current individual readings, live aggregates, and retries |
| `src/app.rs` | TUI state, key and mouse handling, curve undo, plot lock, curve smoothing, and battery unplug handoff |
| `src/ui.rs` | ratatui rendering, including the curve plot and `?` help overlay |

The SMC struct layout is locked by a compile-time size assertion and the byte codecs are unit-tested; everything hardware-facing was verified against a live probe of the SMC on real M3 hardware.

## Disclaimer

macfan deliberately overrides macOS thermal management. Pinning fans *below* what the system wants under load means more heat; modern Macs will throttle and ultimately power off before damaging themselves, but sustained high temperatures are still not what you want. Keep an eye on the thermals panel, prefer `q` (restore on quit) over `Q`, and use this software at your own risk — see [LICENSE](LICENSE).

## Credits

Thanks to:

- [Josh Hansen (@joshhansen)](https://github.com/joshhansen) for the library interface and individual temperature readings in v0.3.0
- [@hap911](https://github.com/hap911) for M5 Ultra (`Mac17,15`) zone-setpoint filtering in v0.4.0
- [@mechanical-dance](https://github.com/mechanical-dance) for the curve plot lock, `?` help overlay, narrow footer layout, and M5 Max (`Mac17,11`) verification & zone-setpoint filtering in v0.4.0–v0.4.1
- [@bayufrd](https://github.com/bayufrd) for the optional native macOS menu bar & GUI app (`macfan-menubar`) and Intel Mac (`MacBookPro16,3`) hardware verification
- [Morris Ming (@MorrisMing7)](https://github.com/MorrisMing7) for proposing battery unplug auto-restore, CPU/GPU curve temperature tracking, and idle auto-yield in #16
- [Nicolás Stuardo Díaz (@nstuardod)](https://github.com/nstuardod) for reporting and motivating the fan curve smoothing improvement in v0.4.0

macfan stands on prior work that mapped this territory:

- [exelban/stats](https://github.com/exelban/stats) — the reference implementation of the M3/M4 `Ftst` unlock sequence
- [agoodkind/macos-smc-fan](https://github.com/agoodkind/macos-smc-fan) — research documenting Apple Silicon fan-control behavior generation by generation
- [hholtmann/smcFanControl](https://github.com/hholtmann/smcFanControl) — the canonical open-source SMC protocol implementation
- [beltex/SMCKit](https://github.com/beltex/SMCKit) and [narugit/smctemp](https://github.com/narugit/smctemp) — additional protocol references
- [ratatui](https://github.com/ratatui/ratatui) — the TUI framework

## License

[MIT](LICENSE)
