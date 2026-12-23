use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

use crate::control::{Cmd, Controller, Note};
use crate::curve::{Curve, Smoother};
use crate::fan::{self, Fan, FanMode};
use crate::persist;
use crate::plot::Geometry;
use crate::power::{self, PowerSource};
use crate::smc::{Smc, is_root};
use crate::temps::{TempSource, Temps};

pub const HISTORY_LEN: usize = 240;
const UNDO_LIMIT: usize = 100;
/// Minimum gap between fan updates while a curve point is being dragged.
const LIVE_APPLY_EVERY: Duration = Duration::from_millis(120);
/// Minimum RPM change before a periodic curve refresh writes a new target.
/// Interactive curve edits and fan min/max limits bypass this deadband.
const CURVE_RPM_DEADBAND: f32 = 25.0;

pub struct Status {
    pub error: bool,
    pub sticky: bool,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppConfig {
    pub curve: Option<Curve>,
    pub temp_source: TempSource,
    pub restore_on_battery: bool,
    pub yield_below_curve: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            curve: None,
            temp_source: TempSource::default(),
            restore_on_battery: true,
            yield_below_curve: false,
        }
    }
}

pub struct App {
    pub smc: Smc,
    pub fans: Vec<Fan>,
    pub desired: Vec<Option<f32>>,
    pub temps: Temps,
    pub model: String,
    pub selected: usize,
    pub linked: bool,
    pub is_root: bool,
    pub status: Option<Status>,
    pub history: Vec<VecDeque<u64>>,
    pub curve: Curve,
    pub curve_active: bool,
    /// True while the curve is active but currently yielding control back to macOS
    /// (allowing fans to drop to 0 RPM at idle).
    pub curve_yielded: bool,
    /// Temperature source feeding the fan curve (`cpu/gpu`, `hottest`, or `avg`).
    pub temp_source: TempSource,
    /// Current AC / Battery power state.
    pub power_source: PowerSource,
    /// When set, unplugging AC power automatically restores fans to macOS control.
    pub restore_on_battery: bool,
    /// When set, any curve yields to macOS below its lowest temperature point
    /// (curves starting at `0%` always auto-yield regardless of this flag).
    pub yield_below_curve: bool,
    pub curve_input: Option<String>,
    pub plot: Cell<Geometry>,
    pub selected_point: Option<usize>,
    pub dragging: bool,
    /// When set, mouse input on the curve plot is ignored (keyboard edits still work).
    pub locked: bool,
    /// The `?` key menu is open.
    pub show_help: bool,
    pub hover: Option<usize>,
    pub cursor: Option<(f32, f32)>,
    undo: Vec<Curve>,
    drag_origin: Option<Curve>,
    last_live_apply: Instant,
    smoother: Smoother,
    controller: Controller,
    /// True once `macfan` has issued a manual target write and has not yet
    /// restored all fans to automatic control (covers partial write errors too).
    touched_hw: bool,
    keep_on_exit: bool,
    needs_refresh: bool,
    last_refresh: Instant,
    last_history: Instant,
}

impl App {
    pub fn new(
        smc: Smc,
        fans: Vec<Fan>,
        temps: Temps,
        model: String,
        controller: Controller,
        config: AppConfig,
    ) -> App {
        let history = fans.iter().map(|_| VecDeque::new()).collect();
        let desired = vec![None; fans.len()];
        let curve_active = config.curve.is_some();
        let curve = config.curve.or_else(persist::load).unwrap_or_default();
        let mut smoother = Smoother::default();
        sync_smoother(
            &mut smoother,
            temps.reading(config.temp_source),
            Duration::ZERO,
        );
        let mut app = App {
            smc,
            fans,
            desired,
            temps,
            model,
            selected: 0,
            linked: true,
            is_root: is_root(),
            status: None,
            history,
            curve,
            curve_active,
            curve_yielded: false,
            temp_source: config.temp_source,
            power_source: power::current(),
            restore_on_battery: config.restore_on_battery,
            yield_below_curve: config.yield_below_curve,
            curve_input: None,
            plot: Cell::new(Geometry::default()),
            selected_point: None,
            dragging: false,
            locked: false,
            show_help: false,
            hover: None,
            cursor: None,
            undo: Vec::new(),
            drag_origin: None,
            last_live_apply: Instant::now(),
            smoother,
            controller,
            touched_hw: false,
            keep_on_exit: false,
            needs_refresh: false,
            last_refresh: Instant::now(),
            last_history: Instant::now(),
        };
        app.record_history();
        app.refit_plot();
        if app.curve_active {
            app.apply_curve(true);
        }
        app
    }

    pub fn keep_on_exit(&self) -> bool {
        self.keep_on_exit
    }

    /// Smoothed hotspot temperature currently feeding the fan curve, or `None`
    /// when no sensors are readable.
    pub fn curve_temp(&self) -> Option<f32> {
        self.smoother.value()
    }

    pub fn run(
        &mut self,
        terminal: &mut DefaultTerminal,
    ) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            if self.drain_notes() {
                return Err("fan control thread stopped unexpectedly; its safety guard restored \
                            automatic control — verify with `macfan --list`"
                    .into());
            }
            if self.last_refresh.elapsed() >= Duration::from_secs(1) {
                self.refresh();
                self.needs_refresh = false;
            } else if self.needs_refresh {
                self.refresh_fans();
                self.needs_refresh = false;
            }
            if self.last_history.elapsed() >= Duration::from_secs(1) {
                self.record_history();
                self.last_history = Instant::now();
            }
            terminal.draw(|frame| crate::ui::draw(frame, self))?;
            if event::poll(Duration::from_millis(100))? {
                // Drain everything queued (mouse motion floods) before redrawing.
                loop {
                    let quit = match event::read()? {
                        Event::Key(k) => k.kind == KeyEventKind::Press && self.on_key(k),
                        Event::Mouse(m) => {
                            self.on_mouse(m);
                            false
                        }
                        _ => false,
                    };
                    if quit {
                        self.finish();
                        return Ok(());
                    }
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
        }
    }

    fn finish(&mut self) {
        self.controller.send(if self.keep_on_exit {
            Cmd::QuitKeep
        } else {
            Cmd::QuitRestore
        });
    }

    fn drain_notes(&mut self) -> bool {
        loop {
            match self.controller.rx.try_recv() {
                Ok(Note::Info(text)) => {
                    self.status = Some(Status {
                        error: false,
                        sticky: false,
                        text,
                    });
                }
                Ok(Note::Error { index, text }) => {
                    match index {
                        Some(i) => self.desired[i] = None,
                        None => self.desired.iter_mut().for_each(|d| *d = None),
                    }
                    self.curve_active = false;
                    self.curve_yielded = false;
                    self.status = Some(Status {
                        error: true,
                        sticky: false,
                        text,
                    });
                }
                Ok(Note::Applied) => {
                    if self.status.as_ref().is_some_and(|s| !s.sticky) {
                        self.status = None;
                    }
                    self.needs_refresh = true;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    }

    fn refresh_fans(&mut self) {
        for fan in &mut self.fans {
            fan::refresh(&self.smc, fan);
        }
    }

    fn refresh(&mut self) {
        let dt = self.last_refresh.elapsed();
        self.refresh_fans();
        self.temps.refresh(&self.smc);
        sync_smoother(&mut self.smoother, self.temps.reading(self.temp_source), dt);
        self.last_refresh = Instant::now();

        let now_power = power::current();
        if let Some((prev_power, next_power)) =
            advance_power_source(&mut self.power_source, now_power)
        {
            if should_restore_on_power_change(
                self.restore_on_battery,
                prev_power,
                next_power,
                self.curve_active,
                &self.desired,
                self.touched_hw,
            ) {
                let had_manual = self.touched_hw || self.desired.iter().any(Option::is_some);
                self.curve_active = false;
                self.curve_yielded = false;
                self.desired.iter_mut().for_each(|d| *d = None);
                if had_manual {
                    self.touched_hw = false;
                    self.controller.send(Cmd::AllAuto);
                    self.status = Some(Status {
                        error: false,
                        sticky: true,
                        text: "unplugged (on battery) — restored fans to automatic control".into(),
                    });
                } else if self.is_root {
                    self.status = Some(Status {
                        error: false,
                        sticky: true,
                        text: "unplugged (on battery) — paused fan curve (fans on auto)".into(),
                    });
                }
                return;
            }
            if prev_power == PowerSource::Battery
                && next_power == PowerSource::Ac
                && self.status.as_ref().is_some_and(|s| s.sticky)
            {
                self.status = None;
            }
        }

        if self.curve_active {
            self.apply_curve(false);
        }
    }

    fn record_history(&mut self) {
        for (i, fan) in self.fans.iter().enumerate() {
            let h = &mut self.history[i];
            h.push_back(fan.actual.max(0.0) as u64);
            while h.len() > HISTORY_LEN {
                h.pop_front();
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return true;
        }
        if self.curve_input.is_some() {
            self.on_curve_input_key(key);
            return false;
        }
        if self.show_help {
            return handle_help_key(key.code, &mut self.show_help, &mut self.keep_on_exit);
        }
        if self.status.as_ref().is_some_and(|s| s.sticky) {
            self.status = None;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Char('Q') => {
                self.keep_on_exit = true;
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.fans.len().saturating_sub(1));
            }
            KeyCode::Right if shift => self.bump(500.0),
            KeyCode::Left if shift => self.bump(-500.0),
            KeyCode::Right | KeyCode::Char('l') => self.bump(100.0),
            KeyCode::Left | KeyCode::Char('h') => self.bump(-100.0),
            KeyCode::Char('L') => self.bump(500.0),
            KeyCode::Char('H') => self.bump(-500.0),
            KeyCode::Char('+') | KeyCode::Char('=') => self.bump(100.0),
            KeyCode::Char('-') => self.bump(-100.0),
            KeyCode::Char('m') => self.toggle_mode(),
            KeyCode::Char('c') => self.toggle_curve(),
            KeyCode::Char('C') => {
                self.curve_input = Some(self.curve.to_input_string());
                self.status = None;
            }
            KeyCode::Char('s') => self.cycle_temp_source(),
            KeyCode::Char('y') => self.toggle_curve_yield(),
            KeyCode::Char('b') => self.toggle_battery_restore(),
            KeyCode::Char('x') => self.toggle_lock(),
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('u') => self.undo(),
            KeyCode::Char('D') => self.reset_curve(),
            KeyCode::Char('a') => self.all_auto(),
            KeyCode::Char('f') => self.full_blast(),
            KeyCode::Char(' ') => self.linked = !self.linked,
            KeyCode::Char('r') => self.refresh(),
            _ => {}
        }
        false
    }

    fn point_at(&self, col: u16, row: u16) -> Option<usize> {
        let geo = self.plot.get();
        self.curve
            .points()
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let dc = geo.col(p.temp).abs_diff(col);
                let dr = geo.row(p.pct).abs_diff(row);
                (dc <= 2 && dr <= 1).then_some((i, dc + 2 * dr))
            })
            .min_by_key(|&(_, d)| d)
            .map(|(i, _)| i)
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let geo = self.plot.get();
        if self.curve_input.is_some() || self.show_help || !geo.is_usable() {
            self.hover = None;
            self.cursor = None;
            return;
        }
        let inside = geo.contains(m.column, m.row);
        self.cursor = inside.then(|| geo.data(m.column, m.row));
        self.hover = if inside { self.point_at(m.column, m.row) } else { None };
        if self.locked {
            return;
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if inside => {
                let origin = self.curve.clone();
                let hit = self.hover.or_else(|| {
                    let (temp, pct) = geo.data(m.column, m.row);
                    self.curve.insert(temp, pct)
                });
                self.selected_point = hit;
                self.dragging = hit.is_some();
                self.drag_origin = hit.map(|_| origin);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                if let Some(i) = self.selected_point {
                    let (temp, pct) = geo.data(m.column, m.row);
                    self.curve.move_point(i, temp, pct);
                    self.apply_live();
                }
            }
            // A release can be lost (pointer left the window); motion with no button means it was.
            MouseEventKind::Up(MouseButton::Left) | MouseEventKind::Moved if self.dragging => {
                self.end_drag();
            }
            MouseEventKind::Down(MouseButton::Right) if inside => {
                if let Some(i) = self.hover {
                    let before = self.curve.clone();
                    if self.curve.remove(i) {
                        self.record_undo(before);
                        self.selected_point = None;
                        self.hover = None;
                        self.curve_edited();
                    } else {
                        self.status = Some(Status {
                            error: true,
                            sticky: false,
                            text: "a fan curve needs at least two points".into(),
                        });
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if inside => {
                let delta = if m.kind == MouseEventKind::ScrollUp { 1.0 } else { -1.0 };
                if let Some(i) = self.hover.or(self.selected_point) {
                    let before = self.curve.clone();
                    self.selected_point = Some(i);
                    self.curve.nudge_pct(i, delta);
                    self.record_undo(before);
                    self.curve_edited();
                }
            }
            _ => {}
        }
    }

    /// Locks or unlocks mouse editing of the curve. Locking mid-drag ends the drag where
    /// the point currently sits.
    fn toggle_lock(&mut self) {
        if toggle_lock_step(&mut self.locked, &mut self.dragging) {
            self.end_drag();
        }
    }

    fn open_help(&mut self) {
        if open_help_step(&mut self.show_help, &mut self.dragging) {
            self.end_drag();
        }
    }

    fn end_drag(&mut self) {
        self.dragging = false;
        if let Some(origin) = self.drag_origin.take() {
            self.record_undo(origin);
        }
        self.curve_edited();
    }

    /// Pushes `before` onto the undo stack if the curve actually changed.
    fn record_undo(&mut self, before: Curve) {
        if before == self.curve {
            return;
        }
        self.undo.push(before);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
    }

    fn undo(&mut self) {
        if let Some(previous) = self.undo.pop() {
            self.curve = previous;
            self.selected_point = None;
            self.curve_edited();
        }
    }

    fn reset_curve(&mut self) {
        let before = std::mem::take(&mut self.curve);
        self.record_undo(before);
        self.selected_point = None;
        self.curve_edited();
    }

    /// Re-applies the curve while dragging, rate-limited so the SMC isn't flooded.
    fn apply_live(&mut self) {
        if self.curve_active && self.last_live_apply.elapsed() >= LIVE_APPLY_EVERY {
            self.last_live_apply = Instant::now();
            self.apply_curve(true);
        }
    }

    /// Called once an edit of the curve is finished (not on every drag step).
    fn curve_edited(&mut self) {
        if self.status.as_ref().is_some_and(|s| !s.sticky) {
            self.status = None;
        }
        self.refit_plot();
        persist::save(&self.curve);
        if self.curve_active {
            // Re-evaluate yield cleanly against the edited curve's threshold.
            self.curve_yielded = false;
            self.apply_curve(true);
        }
    }

    fn refit_plot(&mut self) {
        let mut geo = self.plot.get();
        (geo.lo, geo.hi) = self.curve.view_range();
        self.plot.set(geo);
    }

    fn on_curve_input_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.curve_input = None;
                self.status = None;
            }
            KeyCode::Enter => {
                let Some(input) = self.curve_input.as_deref() else {
                    return;
                };
                match Curve::parse(input) {
                    Ok(curve) => {
                        let before = std::mem::replace(&mut self.curve, curve);
                        self.record_undo(before);
                        self.selected_point = None;
                        self.refit_plot();
                        persist::save(&self.curve);
                        self.curve_input = None;
                        self.status = None;
                        self.curve_active = true;
                        self.curve_yielded = false;
                        self.apply_curve(true);
                    }
                    Err(text) => {
                        self.status = Some(Status {
                            error: true,
                            sticky: false,
                            text,
                        });
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(buf) = &mut self.curve_input {
                    buf.pop();
                }
                self.status = None;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(buf) = &mut self.curve_input {
                    buf.clear();
                }
                self.status = None;
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(buf) = &mut self.curve_input {
                    buf.push(ch);
                }
                self.status = None;
            }
            _ => {}
        }
    }

    fn target_indices(&self) -> Vec<usize> {
        if self.linked {
            (0..self.fans.len()).collect()
        } else {
            vec![self.selected]
        }
    }

    fn bump(&mut self, delta: f32) {
        self.curve_active = false;
        self.curve_yielded = false;
        if self.is_root {
            self.touched_hw = true;
        }
        for i in self.target_indices() {
            let fan = &self.fans[i];
            let base = self.desired[i].unwrap_or(if fan.mode == FanMode::Manual {
                fan.target
            } else {
                fan.actual
            });
            let rpm = (base + delta).clamp(fan.min.max(0.0), fan.max);
            self.desired[i] = Some(rpm);
            self.controller.send(Cmd::SetTarget { index: i, rpm });
        }
    }

    fn toggle_mode(&mut self) {
        self.curve_active = false;
        self.curve_yielded = false;
        let to_manual = self.fans[self.selected].mode != FanMode::Manual;
        for i in self.target_indices() {
            if to_manual {
                if self.is_root {
                    self.touched_hw = true;
                }
                let fan = &self.fans[i];
                let rpm = self.desired[i].unwrap_or(fan.actual.max(fan.min));
                self.desired[i] = Some(rpm);
                self.controller.send(Cmd::SetTarget { index: i, rpm });
            } else {
                self.desired[i] = None;
                self.controller.send(Cmd::SetAuto { index: i });
            }
        }
        if !to_manual && self.desired.iter().all(Option::is_none) {
            self.touched_hw = false;
        }
    }

    fn toggle_curve(&mut self) {
        if self.curve_active {
            self.all_auto();
        } else {
            self.curve_active = true;
            self.apply_curve(true);
        }
    }

    fn cycle_temp_source(&mut self) {
        self.temp_source = self.temp_source.next();
        self.smoother.reset();
        sync_smoother(
            &mut self.smoother,
            self.temps.reading(self.temp_source),
            Duration::ZERO,
        );
        if self.curve_active {
            self.curve_yielded = false;
            self.apply_curve(true);
        }
    }

    fn toggle_curve_yield(&mut self) {
        self.yield_below_curve = !self.yield_below_curve;
        if self.curve_active {
            self.curve_yielded = false;
            self.apply_curve(true);
        }
    }

    fn toggle_battery_restore(&mut self) {
        self.restore_on_battery = !self.restore_on_battery;
    }

    fn apply_curve(&mut self, immediate: bool) {
        let Some(temp) = self.curve_temp() else {
            self.status = Some(Status {
                error: true,
                sticky: false,
                text: "no readable temperature sensors for fan curve".into(),
            });
            self.curve_active = false;
            self.curve_yielded = false;
            return;
        };
        if self
            .curve
            .should_yield(temp, self.curve_yielded, self.yield_below_curve)
        {
            let needs_auto = self.touched_hw
                || self.desired.iter().any(Option::is_some)
                || (!self.curve_yielded && self.fans.iter().any(|f| f.mode == FanMode::Manual));
            self.desired.iter_mut().for_each(|d| *d = None);
            self.curve_yielded = true;
            if needs_auto {
                self.touched_hw = false;
                self.controller.send(Cmd::AllAuto);
            }
            return;
        }
        self.curve_yielded = false;
        let at_clamp = self.curve.points().first().is_some_and(|p| temp <= p.temp)
            || self.curve.points().last().is_some_and(|p| temp >= p.temp);
        for i in 0..self.fans.len() {
            let rpm = self.curve.rpm_for(&self.fans[i], temp).round();
            if !should_send_curve_target(
                &self.fans[i],
                self.desired[i],
                rpm,
                immediate || at_clamp,
            ) {
                continue;
            }
            if self.is_root {
                self.touched_hw = true;
            }
            self.desired[i] = Some(rpm);
            self.controller.send(Cmd::SetTarget { index: i, rpm });
        }
    }

    fn all_auto(&mut self) {
        self.curve_active = false;
        self.curve_yielded = false;
        self.touched_hw = false;
        self.desired.iter_mut().for_each(|d| *d = None);
        self.controller.send(Cmd::AllAuto);
    }

    fn full_blast(&mut self) {
        self.curve_active = false;
        self.curve_yielded = false;
        if self.is_root {
            self.touched_hw = true;
        }
        for i in self.target_indices() {
            let rpm = self.fans[i].max;
            self.desired[i] = Some(rpm);
            self.controller.send(Cmd::SetTarget { index: i, rpm });
        }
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

fn should_restore_on_power_change(
    restore_on_battery: bool,
    prev: PowerSource,
    now: PowerSource,
    curve_active: bool,
    desired: &[Option<f32>],
    touched_hw: bool,
) -> bool {
    restore_on_battery
        && power::unplugged(prev, now)
        && (curve_active || touched_hw || desired.iter().any(Option::is_some))
}

fn sync_smoother(smoother: &mut Smoother, reading: Option<f32>, dt: Duration) {
    match reading {
        Some(t) => {
            smoother.update(t, dt);
        }
        None => smoother.reset(),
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
    let threshold = if exact || at_limit { 1.0 } else { CURVE_RPM_DEADBAND };
    let within_deadband = (d - rpm).abs() < threshold;
    let hw_matches = fan.mode == FanMode::Manual && (fan.target - d).abs() < 1.0;
    !(within_deadband && (hw_matches || fan.mode != FanMode::Manual))
}

fn handle_help_key(code: KeyCode, show_help: &mut bool, keep_on_exit: &mut bool) -> bool {
    match code {
        KeyCode::Char('?') | KeyCode::Esc => *show_help = false,
        KeyCode::Char('q') => return true,
        KeyCode::Char('Q') => {
            *keep_on_exit = true;
            return true;
        }
        _ => {}
    }
    false
}

fn toggle_lock_step(locked: &mut bool, dragging: &mut bool) -> bool {
    *locked = !*locked;
    if *locked && *dragging {
        *dragging = false;
        return true;
    }
    false
}

fn open_help_step(show_help: &mut bool, dragging: &mut bool) -> bool {
    *show_help = true;
    std::mem::take(dragging)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_lock_ends_active_drag() {
        let (mut locked, mut dragging) = (false, true);
        assert!(toggle_lock_step(&mut locked, &mut dragging));
        assert!(locked);
        assert!(!dragging);

        // Unlocking never triggers drag termination.
        assert!(!toggle_lock_step(&mut locked, &mut dragging));
        assert!(!locked);

        // Locking when idle does not trigger drag termination.
        assert!(!toggle_lock_step(&mut locked, &mut dragging));
        assert!(locked);
    }

    #[test]
    fn open_help_ends_active_drag() {
        let (mut show_help, mut dragging) = (false, true);
        assert!(open_help_step(&mut show_help, &mut dragging));
        assert!(show_help);
        assert!(!dragging);

        show_help = false;
        assert!(!open_help_step(&mut show_help, &mut dragging));
        assert!(show_help);
    }

    #[test]
    fn help_modal_key_handling() {
        for close in [KeyCode::Char('?'), KeyCode::Esc] {
            let (mut show_help, mut keep) = (true, false);
            assert!(!handle_help_key(close, &mut show_help, &mut keep));
            assert!(!show_help);
            assert!(!keep);
        }

        let (mut show_help, mut keep) = (true, false);
        assert!(handle_help_key(KeyCode::Char('q'), &mut show_help, &mut keep));
        assert!(!keep);

        let (mut show_help, mut keep) = (true, false);
        assert!(handle_help_key(KeyCode::Char('Q'), &mut show_help, &mut keep));
        assert!(keep);

        for ignored in [KeyCode::Char('x'), KeyCode::Char('a'), KeyCode::Char('f'), KeyCode::Enter]
        {
            let (mut show_help, mut keep) = (true, false);
            assert!(!handle_help_key(ignored, &mut show_help, &mut keep));
            assert!(show_help);
            assert!(!keep);
        }
    }

    #[test]
    fn sync_smoother_resets_on_sensor_dropout_and_reseeds_on_recovery() {
        let mut s = Smoother::default();
        sync_smoother(&mut s, Some(50.0), Duration::ZERO);
        assert_eq!(s.value(), Some(50.0));

        // All sensors fail: smoother must not retain a stale reading.
        sync_smoother(&mut s, None, Duration::from_secs(1));
        assert_eq!(s.value(), None);

        // When sensors recover, the fresh reading seeds immediately.
        sync_smoother(&mut s, Some(78.0), Duration::from_secs(1));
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
        assert!(should_send_curve_target(&near_max, Some(5335.0), 5349.0, false));
        near_max.target = 5349.0;
        assert!(!should_send_curve_target(&near_max, Some(5349.0), 5349.0, false));

        // Hardware target drift in Manual mode forces a re-send even inside deadband.
        let mut drifted = fan.clone();
        drifted.target = 2500.0;
        assert!(should_send_curve_target(&drifted, Some(3000.0), 3005.0, false));

        // While unlocking (mode != Manual), stay quiet inside deadband to avoid flooding.
        let mut unlocking = fan;
        unlocking.mode = FanMode::System;
        unlocking.target = 0.0;
        assert!(!should_send_curve_target(&unlocking, Some(3000.0), 3015.0, false));
        assert!(should_send_curve_target(&unlocking, Some(3000.0), 3030.0, false));
    }

    #[test]
    fn battery_restore_triggers_only_on_unplug_when_controlling_fans() {
        let manual = [Some(3000.0), None];
        let untouched = [None, None];

        // AC -> Battery while controlling fans (manual, curve, or partial hw touch) triggers restore.
        assert!(should_restore_on_power_change(
            true,
            PowerSource::Ac,
            PowerSource::Battery,
            false,
            &manual,
            true,
        ));
        assert!(should_restore_on_power_change(
            true,
            PowerSource::Ac,
            PowerSource::Battery,
            true,
            &untouched,
            false,
        ));
        assert!(should_restore_on_power_change(
            true,
            PowerSource::Ac,
            PowerSource::Battery,
            false,
            &untouched,
            true,
        ));

        // Untouched fans (read-only / external state) are never disturbed.
        assert!(!should_restore_on_power_change(
            true,
            PowerSource::Ac,
            PowerSource::Battery,
            false,
            &untouched,
            false,
        ));

        // Disabled via --no-battery-restore / `b`: never triggers.
        assert!(!should_restore_on_power_change(
            false,
            PowerSource::Ac,
            PowerSource::Battery,
            true,
            &manual,
            true,
        ));

        // Staying on battery (user explicitly engaged fans on battery) does not fight them.
        assert!(!should_restore_on_power_change(
            true,
            PowerSource::Battery,
            PowerSource::Battery,
            true,
            &manual,
            true,
        ));

        // Transient PowerSource::Unknown preserves the prior state so AC -> Unknown -> Battery still fires.
        let mut p = PowerSource::Ac;
        assert_eq!(advance_power_source(&mut p, PowerSource::Unknown), None);
        assert_eq!(p, PowerSource::Ac);
        assert_eq!(
            advance_power_source(&mut p, PowerSource::Battery),
            Some((PowerSource::Ac, PowerSource::Battery))
        );
        assert_eq!(advance_power_source(&mut p, PowerSource::Unknown), None);
        assert_eq!(
            advance_power_source(&mut p, PowerSource::Ac),
            Some((PowerSource::Battery, PowerSource::Ac))
        );
    }
}
