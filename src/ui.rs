use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::symbols::Marker;
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine};
use ratatui::widgets::{Block, BorderType, Clear, Gauge, Paragraph, Sparkline};

use crate::app::App;
use crate::curve::Curve;
use crate::fan::{Fan, FanMode};
use crate::plot::Geometry;
use crate::power::PowerSource;
use crate::temps::TempSource;

const ACCENT: Color = Color::Rgb(0, 215, 255);
const HOT: Color = Color::Rgb(255, 95, 95);
const WARM: Color = Color::Rgb(255, 215, 0);
const COOL: Color = Color::Rgb(0, 255, 135);
const DIM: Color = Color::Rgb(110, 110, 130);
const MANUAL: Color = Color::Rgb(255, 121, 198);

fn rpm_color(ratio: f64) -> Color {
    if ratio < 0.45 {
        COOL
    } else if ratio < 0.75 {
        WARM
    } else {
        HOT
    }
}

fn temp_color(t: f32) -> Color {
    if t < 60.0 {
        COOL
    } else if t < 85.0 {
        WARM
    } else {
        HOT
    }
}

pub fn draw(frame: &mut Frame, app: &App) {
    let show_curve_row = app.curve_active || app.curve_input.is_some();
    let mut constraints = vec![Constraint::Length(1)];
    constraints.extend(app.fans.iter().map(|_| Constraint::Length(4)));
    let thermals_height = if show_curve_row { 4 } else { 3 };
    constraints.push(Constraint::Length(thermals_height));
    constraints.push(Constraint::Min(9));
    // The RPM history only earns its space once the curve plot has room to be usable.
    let fixed = 1 + 4 * app.fans.len() as u16 + thermals_height + 2;
    let show_history = frame.area().height.saturating_sub(fixed) >= 17;
    if show_history {
        constraints.push(Constraint::Length(5));
    }
    constraints.push(Constraint::Length(1));
    constraints.push(Constraint::Length(1));
    let areas = Layout::vertical(constraints).split(frame.area());

    draw_title(frame, areas[0], app);
    for (i, fan) in app.fans.iter().enumerate() {
        draw_fan(
            frame,
            areas[1 + i],
            fan,
            app.desired[i],
            i == app.selected,
            app.linked,
            app.curve_active,
            app.curve_yielded,
        );
    }
    let base = 1 + app.fans.len();
    draw_temps(frame, areas[base], app);
    draw_curve_plot(frame, areas[base + 1], app);
    let mut next = base + 2;
    if show_history {
        draw_sparkline(frame, areas[next], app);
        next += 1;
    }
    draw_status(frame, areas[next], app);
    draw_footer(frame, areas[next + 1]);
    if app.show_help {
        draw_help_menu(frame, frame.area());
    }
}

fn draw_title(frame: &mut Frame, area: Rect, app: &App) {
    let access = if app.is_root {
        Span::styled(" CONTROL ", Style::new().fg(Color::Black).bg(COOL).bold())
    } else {
        Span::styled(" READ-ONLY ", Style::new().fg(Color::Black).bg(WARM).bold())
    };
    let mut spans = vec![
        Span::styled(" MACFAN ", Style::new().fg(Color::Black).bg(ACCENT).bold()),
        Span::raw(" "),
        Span::styled(&app.model, Style::new().fg(Color::White).bold()),
        Span::raw("  "),
        access,
    ];
    if app.power_source == PowerSource::Battery {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            " BATTERY ",
            Style::new().fg(Color::Black).bg(WARM).bold(),
        ));
    }
    if !app.restore_on_battery {
        spans.push(Span::styled("  bat-keep", Style::new().fg(DIM).italic()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn mode_badge(mode: FanMode, curve_active: bool, curve_yielded: bool) -> Span<'static> {
    match mode {
        FanMode::Manual if curve_active => {
            Span::styled(" CURVE ", Style::new().fg(Color::Black).bg(MANUAL).bold())
        }
        FanMode::Manual => {
            Span::styled(" MANUAL ", Style::new().fg(Color::Black).bg(MANUAL).bold())
        }
        FanMode::Auto | FanMode::System if curve_active && curve_yielded => Span::styled(
            " CURVE·AUTO ",
            Style::new().fg(Color::Black).bg(ACCENT).bold(),
        ),
        FanMode::System => Span::styled(
            " SYSTEM ",
            Style::new().fg(Color::Black).bg(Color::Rgb(150, 150, 255)).bold(),
        ),
        FanMode::Auto => Span::styled(" AUTO ", Style::new().fg(Color::Black).bg(ACCENT).bold()),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_fan(
    frame: &mut Frame,
    area: Rect,
    fan: &Fan,
    desired: Option<f32>,
    selected: bool,
    linked: bool,
    curve_active: bool,
    curve_yielded: bool,
) {
    let marker = if selected { "▶ " } else { "  " };
    let link = if selected && linked {
        Span::styled(" linked ", Style::new().fg(DIM).italic())
    } else {
        Span::raw("")
    };
    let border_style = if selected {
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(DIM)
    };
    let block = Block::bordered()
        .border_type(if selected {
            BorderType::Thick
        } else {
            BorderType::Rounded
        })
        .border_style(border_style)
        .title(Line::from(vec![
            Span::styled(
                format!("{marker}{} ", fan.name),
                if selected {
                    Style::new().fg(ACCENT).bold()
                } else {
                    Style::new().fg(Color::White)
                },
            ),
            mode_badge(fan.mode, curve_active, curve_yielded),
            link,
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(inner);

    let mut spans = vec![
        Span::styled(
            format!("{:>5.0}", fan.actual),
            Style::new().fg(Color::White).bold(),
        ),
        Span::styled(" RPM", Style::new().fg(DIM)),
    ];
    if fan.mode == FanMode::Manual {
        spans.push(Span::styled(
            format!("  target {:>5.0}", fan.target),
            Style::new().fg(MANUAL).bold(),
        ));
    } else {
        spans.push(Span::styled(
            format!("  target {:>5.0}", fan.target),
            Style::new().fg(DIM),
        ));
    }
    if let Some(d) = desired
        && (d - fan.target).abs() > 1.0 {
            spans.push(Span::styled(
                format!(" → {d:.0}"),
                Style::new().fg(WARM).bold(),
            ));
        }
    spans.push(Span::styled(
        format!("    min {:.0} · max {:.0}", fan.min, fan.max),
        Style::new().fg(DIM),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), rows[0]);

    let span = (fan.max - fan.min).max(1.0);
    let raw = ((fan.actual - fan.min) / span) as f64;
    let ratio = if raw.is_finite() {
        raw.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let gauge = Gauge::default()
        .ratio(ratio)
        .label(Span::styled(
            format!("{:>4.0} RPM", fan.actual),
            Style::new().fg(Color::White).bold(),
        ))
        .gauge_style(Style::new().fg(rpm_color(ratio)).bg(Color::Rgb(30, 30, 40)));
    frame.render_widget(gauge, rows[1]);
}

fn draw_temps(frame: &mut Frame, area: Rect, app: &App) {
    let mut title_spans = vec![Span::styled(
        " thermals ",
        Style::new().fg(Color::White).bold(),
    )];
    if app.curve_active {
        if app.curve_yielded {
            title_spans.push(Span::styled(
                " CURVE·AUTO ",
                Style::new().fg(Color::Black).bg(ACCENT).bold(),
            ));
        } else {
            title_spans.push(Span::styled(
                " CURVE ",
                Style::new().fg(Color::Black).bg(MANUAL).bold(),
            ));
        }
        title_spans.push(Span::raw(" "));
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(DIM))
        .title(Line::from(title_spans));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let show_curve_row = app.curve_active || app.curve_input.is_some();
    let rows = if show_curve_row {
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(inner)
    } else {
        Layout::vertical([Constraint::Length(1)]).split(inner)
    };

    let avg_value_span = || {
        let avg = app.temps.avg();
        Span::styled(
            format!("{:.1}°C", avg),
            Style::new().fg(temp_color(avg)).bold(),
        )
    };

    let temp_line = match app.temps.hottest() {
        Some((key, t)) => {
            let mut spans = Vec::new();
            if let Some(cg) = app.temps.compute_temp() {
                spans.push(Span::styled("cpu/gpu ", Style::new().fg(DIM)));
                spans.push(Span::styled(
                    format!("{cg:.1}°C"),
                    Style::new().fg(temp_color(cg)).bold(),
                ));
                spans.push(Span::styled("   avg ", Style::new().fg(DIM)));
            } else {
                spans.push(Span::styled("avg ", Style::new().fg(DIM)));
            }
            spans.push(avg_value_span());
            spans.push(Span::styled("   hottest ", Style::new().fg(DIM)));
            spans.push(Span::styled(
                format!("{t:.1}°C"),
                Style::new().fg(temp_color(*t)).bold(),
            ));
            spans.push(Span::styled(format!(" ({key})"), Style::new().fg(DIM)));
            spans.push(Span::styled(
                format!("   {} sensors", app.temps.sensor_count()),
                Style::new().fg(DIM),
            ));
            Line::from(spans)
        }
        None => Line::from(Span::styled(
            "no readable temperature sensors",
            Style::new().fg(DIM).italic(),
        )),
    };
    frame.render_widget(Paragraph::new(temp_line), rows[0]);

    if show_curve_row {
        let curve_line = if let Some(input) = &app.curve_input {
            Line::from(vec![
                Span::styled("curve ", Style::new().fg(ACCENT).bold()),
                Span::styled(input.as_str(), Style::new().fg(Color::White).bold()),
                Span::styled("█", Style::new().fg(ACCENT)),
                Span::styled(
                    "  (temp:pct, e.g. 60:0,70:15,90:100 · Enter apply · Esc cancel)",
                    Style::new().fg(DIM),
                ),
            ])
        } else {
            curve_row_line(
                &app.curve,
                app.curve_temp(),
                app.temp_source,
                app.curve_yielded,
            )
        };
        frame.render_widget(Paragraph::new(curve_line), rows[1]);
    }
}

fn curve_row_line(
    curve: &Curve,
    temp: Option<f32>,
    source: TempSource,
    yielded: bool,
) -> Line<'static> {
    let mut spans = vec![
        Span::styled("curve ", Style::new().fg(DIM)),
        Span::styled(curve.to_string(), Style::new().fg(Color::White)),
    ];
    if let Some(t) = temp {
        if yielded {
            spans.push(Span::styled(
                "   → auto (yielding)",
                Style::new().fg(ACCENT).bold(),
            ));
        } else {
            let pct = curve.eval(t);
            spans.push(Span::styled(
                format!("   → {pct:.0}%"),
                Style::new().fg(MANUAL).bold(),
            ));
        }
        spans.push(Span::styled(
            format!(" ({} {t:.1}°C)", source.label()),
            Style::new().fg(DIM),
        ));
    }
    Line::from(spans)
}

const GRID: Color = Color::Rgb(55, 55, 70);
const FILL: Color = Color::Rgb(24, 24, 36);
const FILL_ACTIVE: Color = Color::Rgb(44, 26, 46);
const Y_GUTTER: u16 = 5;

fn draw_curve_plot(frame: &mut Frame, area: Rect, app: &App) {
    let hint = if app.locked {
        " locked — press x to unlock · u undo · D reset "
    } else {
        " drag point · click add · right-click delete · scroll ±1% · u undo · D reset · x lock "
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if app.dragging { ACCENT } else { DIM }))
        .title(plot_title(app))
        .title_bottom(Line::from(Span::styled(hint, Style::new().fg(DIM))));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Published for the mouse handler, which hit-tests against exactly what was drawn.
    let (lo, hi) = (app.plot.get().lo, app.plot.get().hi);
    let geo = Geometry {
        area: Rect {
            x: inner.x + Y_GUTTER,
            y: inner.y,
            width: inner.width.saturating_sub(Y_GUTTER),
            height: inner.height.saturating_sub(1),
        },
        lo,
        hi,
    };
    app.plot.set(if geo.is_usable() { geo } else { Geometry { lo, hi, ..Geometry::default() } });
    if !geo.is_usable() {
        return;
    }

    draw_grid(frame, &geo, inner.x);
    draw_curve(frame, &geo, app);
    draw_markers(frame, &geo, app);
}

fn plot_title(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(" fan curve ", Style::new().fg(Color::White).bold())];
    if app.curve_active {
        if app.curve_yielded {
            spans.push(Span::styled(
                " CURVE·AUTO ",
                Style::new().fg(Color::Black).bg(ACCENT).bold(),
            ));
        } else {
            spans.push(Span::styled(" CURVE ", Style::new().fg(Color::Black).bg(MANUAL).bold()));
        }
    } else {
        spans.push(Span::styled(" inactive — press c to apply ", Style::new().fg(DIM).italic()));
    }
    spans.push(Span::styled(
        format!(" [{}]", app.temp_source.label()),
        Style::new().fg(DIM),
    ));
    if app.yield_below_curve {
        spans.push(Span::styled(" [yield]", Style::new().fg(ACCENT)));
    } else if app.curve.yield_threshold(false).is_some() {
        spans.push(Span::styled(" [0%→auto]", Style::new().fg(DIM)));
    }
    if app.locked {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(" LOCKED ", Style::new().fg(Color::Black).bg(WARM).bold()));
    }
    let focus = if app.dragging { app.selected_point } else { app.hover.or(app.selected_point) };
    if let Some(p) = focus.and_then(|i| app.curve.points().get(i)) {
        let rpm = app.curve.rpm_for(&app.fans[app.selected], p.temp);
        spans.push(Span::styled(
            format!(" {:.0}°C → {:.0}% ≈ {rpm:.0} RPM ", p.temp, p.pct),
            Style::new().fg(WARM).bold(),
        ));
    } else if let Some((t, pct)) = app.cursor {
        spans.push(Span::styled(format!(" {t:.0}°C · {pct:.0}% "), Style::new().fg(DIM)));
    }
    Line::from(spans)
}

fn draw_grid(frame: &mut Frame, geo: &Geometry, gutter_x: u16) {
    let area = geo.area;
    let grid = Style::new().fg(GRID);
    let label = Style::new().fg(DIM);
    let buf = frame.buffer_mut();
    for pct in [0.0, 25.0, 50.0, 75.0, 100.0] {
        let row = geo.row(pct);
        for col in area.left()..area.right() {
            buf[(col, row)].set_symbol("┄").set_style(grid);
        }
        buf.set_string(gutter_x, row, format!("{pct:>3.0}%"), label);
    }
    let step = if area.width >= 60 { 10.0 } else { 20.0 };
    let mut next_free = 0;
    let mut t = (geo.lo / step).ceil() * step;
    while t <= geo.hi {
        let col = geo.col(t);
        for row in area.top()..area.bottom() {
            let cell = &mut buf[(col, row)];
            if cell.symbol() == " " {
                cell.set_symbol("┆").set_style(grid);
            }
        }
        let text = format!("{t:.0}");
        let width = text.len() as u16;
        let start = col.saturating_sub(width / 2);
        if start >= next_free && start + width <= area.right() {
            buf.set_string(start, area.bottom(), &text, label);
            next_free = start + width + 1;
        }
        t += step;
    }
    buf.set_string(area.right().saturating_sub(2), area.bottom(), "°C", label);
}

fn draw_curve(frame: &mut Frame, geo: &Geometry, app: &App) {
    let area = geo.area;
    let points = app.curve.points();
    let line_color = if app.curve_active {
        MANUAL
    } else {
        Color::Rgb(170, 170, 190)
    };
    let hot = app.curve_temp();
    let ([x0, x1], [y0, y1]) = geo.canvas_bounds();
    let (lo, hi) = (f64::from(geo.lo), f64::from(geo.hi));
    let yield_drop = app
        .curve
        .yield_threshold(app.yield_below_curve)
        .filter(|_| points.first().is_some_and(|p| p.pct > 0.0));
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([x0, x1])
        .y_bounds([y0, y1])
        .paint(|ctx| {
            if let Some(t) = hot.map(f64::from) {
                ctx.draw(&CanvasLine {
                    x1: t,
                    y1: 0.0,
                    x2: t,
                    y2: 100.0,
                    color: Color::Rgb(0, 110, 130),
                });
            }
            let (Some(first), Some(last)) = (points.first(), points.last()) else {
                return;
            };
            // Extend to plot edges: drop to 0% below `first.temp` when yielding a non-zero curve.
            let mut path = Vec::with_capacity(points.len() + 3);
            if let Some(thresh) = yield_drop {
                path.push((lo, 0.0));
                path.push((f64::from(thresh), 0.0));
            } else {
                path.push((lo, f64::from(first.pct)));
            }
            path.extend(points.iter().map(|p| (f64::from(p.temp), f64::from(p.pct))));
            path.push((hi, f64::from(last.pct)));
            for w in path.windows(2) {
                ctx.draw(&CanvasLine { x1: w[0].0, y1: w[0].1, x2: w[1].0, y2: w[1].1, color: line_color });
            }
        });
    frame.render_widget(canvas, area);

    // Tint the region under the curve (after the canvas, which resets cell backgrounds).
    let fill = if app.curve_active { FILL_ACTIVE } else { FILL };
    let buf = frame.buffer_mut();
    for col in area.left()..area.right() {
        let (temp, _) = geo.data(col, area.y);
        if yield_drop.is_some_and(|thresh| temp < thresh) {
            continue;
        }
        for row in geo.row(app.curve.eval(temp)) + 1..area.bottom() {
            buf[(col, row)].set_bg(fill);
        }
    }
}

fn draw_markers(frame: &mut Frame, geo: &Geometry, app: &App) {
    let buf = frame.buffer_mut();
    if let Some(t) = app.curve_temp() {
        let yielded = if app.curve_active {
            app.curve_yielded
        } else {
            app.curve.should_yield(t, false, app.yield_below_curve)
        };
        let marker_pct = if yielded { 0.0 } else { app.curve.eval(t) };
        buf[(geo.col(t), geo.row(marker_pct))]
            .set_symbol("◆")
            .set_style(Style::new().fg(ACCENT).bold());
    }
    for (i, p) in app.curve.points().iter().enumerate() {
        let (symbol, color) = if app.selected_point == Some(i) {
            ("◉", WARM)
        } else if app.hover == Some(i) {
            ("◉", ACCENT)
        } else {
            ("●", Color::White)
        };
        buf[(geo.col(p.temp), geo.row(p.pct))]
            .set_symbol(symbol)
            .set_style(Style::new().fg(color).bold());
    }
}

fn draw_sparkline(frame: &mut Frame, area: Rect, app: &App) {
    let fan = &app.fans[app.selected];
    let history = &app.history[app.selected];
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(DIM))
        .title(Span::styled(
            format!(" {} — rpm history ", fan.name),
            Style::new().fg(Color::White).bold(),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let width = inner.width as usize;
    let skip = history.len().saturating_sub(width);
    let data: Vec<u64> = history.iter().copied().skip(skip).collect();
    let spark = Sparkline::default()
        .data(data)
        .max(fan.max.max(1.0) as u64)
        .style(Style::new().fg(ACCENT));
    frame.render_widget(spark, inner);
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let line = if let Some(status) = &app.status {
        if status.error {
            Line::from(Span::styled(
                format!(" ⚠ {}", status.text),
                Style::new().fg(HOT).bold(),
            ))
        } else {
            Line::from(Span::styled(
                format!(" ◌ {}", status.text),
                Style::new().fg(WARM),
            ))
        }
    } else if !app.is_root {
        Line::from(Span::styled(
            " read-only mode — run `sudo macfan` to control fans",
            Style::new().fg(WARM),
        ))
    } else {
        Line::from(Span::styled(
            " fans restore to auto on quit (q) — use Q to keep settings",
            Style::new().fg(DIM),
        ))
    };
    frame.render_widget(Paragraph::new(line), area);
}

struct KeyHint {
    key: &'static str,
    help: &'static str,
}

/// Compact key hints shown in the bottom footer (dropped at item boundaries on narrow terminals).
const FOOTER_KEYS: &[&str] = &[
    "↑↓ select",
    "←→ ±100",
    "⇧←→ ±500",
    "m manual/auto",
    "c curve",
    "C edit curve",
    "s source",
    "u undo",
    "D reset",
    "x lock",
    "a all auto",
    "f full blast",
    "space link",
    "r refresh",
    "q quit",
    "Q keep",
];

/// Full keybinding reference shown in the `?` help overlay (fits within an 80×24 terminal).
const KEYS: &[KeyHint] = &[
    KeyHint { key: "↑↓", help: "select fan" },
    KeyHint { key: "←→ / ⇧←→", help: "target ±100 / ±500 RPM" },
    KeyHint { key: "m", help: "manual / auto" },
    KeyHint { key: "c / C", help: "toggle / edit curve" },
    KeyHint { key: "s", help: "cycle temp source (cpu/gpu)" },
    KeyHint { key: "y", help: "yield below lowest curve pt" },
    KeyHint { key: "b", help: "restore auto on unplug" },
    KeyHint { key: "u / D", help: "undo / reset curve" },
    KeyHint { key: "x", help: "lock curve plot" },
    KeyHint { key: "a", help: "all fans auto" },
    KeyHint { key: "f", help: "full blast" },
    KeyHint { key: "space", help: "link fans" },
    KeyHint { key: "r", help: "refresh" },
    KeyHint { key: "q / Esc", help: "quit (fans restore)" },
    KeyHint { key: "Q", help: "quit, keep settings" },
    KeyHint { key: "?", help: "this menu" },
];

const MOUSE: &[(&str, &str)] = &[
    ("drag", "move curve point"),
    ("click", "add curve point"),
    ("right-click", "delete curve point"),
    ("scroll", "nudge point ±1%"),
];

const HELP_HINT: &str = " ? help ";

/// Joins `items` with `"   "` (prefixed with `" "`) within `width` columns, dropping trailing
/// items at item boundaries and appending `…` when any item is omitted.
fn fit_items<'a>(items: impl IntoIterator<Item = &'a str>, width: usize) -> String {
    let items: Vec<&str> = items.into_iter().collect();
    if width == 0 || items.is_empty() {
        return String::new();
    }
    let sep = "   ";
    let sep_w = sep.chars().count();
    let total = 1
        + items.iter().map(|s| s.chars().count()).sum::<usize>()
        + sep_w * items.len().saturating_sub(1);
    if total <= width {
        return format!(" {}", items.join(sep));
    }
    let mut out = String::new();
    let mut used = 0;
    for item in items {
        let item_w = item.chars().count();
        let (prefix, prefix_w) = if out.is_empty() { (" ", 1) } else { (sep, sep_w) };
        if used + prefix_w + item_w + 2 <= width {
            out.push_str(prefix);
            out.push_str(item);
            used += prefix_w + item_w;
        } else {
            break;
        }
    }
    if out.is_empty() {
        "…".into()
    } else {
        out.push_str(" …");
        out
    }
}

fn draw_footer(frame: &mut Frame, area: Rect) {
    let hint_width = HELP_HINT.chars().count() as u16;
    let [keys, hint] = Layout::horizontal([Constraint::Min(0), Constraint::Length(hint_width)])
        .spacing(1)
        .areas(area);
    let text = fit_items(FOOTER_KEYS.iter().copied(), keys.width as usize);
    frame.render_widget(Paragraph::new(Span::styled(text, Style::new().fg(DIM))), keys);
    frame.render_widget(
        Paragraph::new(Span::styled(HELP_HINT, Style::new().fg(Color::Black).bg(ACCENT).bold())),
        hint,
    );
}

/// Centered help overlay over the UI, drawn last so it covers the panels below it.
fn draw_help_menu(frame: &mut Frame, screen: Rect) {
    let mut lines: Vec<Line> = KEYS
        .iter()
        .map(|k| {
            Line::from(vec![
                Span::styled(format!(" {:<12}", k.key), Style::new().fg(ACCENT).bold()),
                Span::raw(k.help),
            ])
        })
        .collect();
    lines.push(Line::from(Span::styled(" ── curve plot (mouse) ──", Style::new().fg(DIM))));
    lines.extend(MOUSE.iter().map(|(action, desc)| {
        Line::from(vec![
            Span::styled(format!(" {action:<12}"), Style::new().fg(ACCENT).bold()),
            Span::raw(*desc),
        ])
    }));
    let width = 44.min(screen.width);
    let height = (lines.len() as u16 + 2).min(screen.height);
    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, area);
    let title = Line::from(vec![
        Span::styled(" help ", Style::new().fg(Color::White).bold()),
        Span::styled("· ? or Esc to close ", Style::new().fg(DIM)),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(title);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn row_text(term: &Terminal<TestBackend>, y: u16) -> String {
        let buf = term.backend().buffer();
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn fit_items_truncates_at_item_boundaries() {
        let items = ["↑↓ select", "←→ ±100", "m manual/auto", "q quit"];
        assert_eq!(fit_items(items, 0), "");
        assert_eq!(fit_items(items, 1), "…");
        assert_eq!(fit_items(items, 5), "…");

        // Exact fit for all items: no ellipsis.
        let full = " ↑↓ select   ←→ ±100   m manual/auto   q quit";
        assert_eq!(fit_items(items, full.chars().count()), full);

        // One column shorter drops the whole last item instead of cutting mid-word.
        let truncated = fit_items(items, full.chars().count() - 1);
        assert_eq!(truncated, " ↑↓ select   ←→ ±100   m manual/auto …");
        assert!(truncated.chars().count() < full.chars().count());

        // Narrow window stops cleanly after the first item.
        assert_eq!(fit_items(items, 20), " ↑↓ select …");
    }

    #[test]
    fn footer_pins_help_hint_with_gap_and_no_duplicate_question_mark() {
        let mut wide = Terminal::new(TestBackend::new(200, 1)).unwrap();
        wide.draw(|f| draw_footer(f, f.area())).unwrap();
        let line = row_text(&wide, 0);
        assert!(line.ends_with(HELP_HINT), "wide footer: {line:?}");
        assert!(line.contains("Q keep"), "wide footer missing Q keep: {line:?}");
        assert!(!line.contains('…'), "wide footer unexpectedly truncated: {line:?}");
        assert_eq!(line.matches('?').count(), 1, "duplicate ? in footer: {line:?}");

        let mut narrow = Terminal::new(TestBackend::new(80, 1)).unwrap();
        narrow.draw(|f| draw_footer(f, f.area())).unwrap();
        let line = row_text(&narrow, 0);
        assert!(line.ends_with("  ? help "), "expected gap before help hint: {line:?}");
        assert!(line.contains("c curve …"), "narrow footer should cut cleanly: {line:?}");

        // Tiny terminal does not panic.
        let mut tiny = Terminal::new(TestBackend::new(6, 1)).unwrap();
        tiny.draw(|f| draw_footer(f, f.area())).unwrap();
    }

    #[test]
    fn help_menu_lists_keys_and_mouse_actions() {
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| draw_help_menu(f, f.area())).unwrap();
        let screen: String = (0..24).map(|y| row_text(&term, y)).collect::<Vec<_>>().join("\n");
        assert!(screen.contains("help · ? or Esc to close"));
        assert!(screen.contains("q / Esc"));
        assert!(screen.contains("lock curve plot"));
        assert!(screen.contains("right-click"));
        assert!(screen.contains("nudge point ±1%"));

        // Tiny terminal does not panic.
        let mut tiny = Terminal::new(TestBackend::new(10, 5)).unwrap();
        tiny.draw(|f| draw_help_menu(f, f.area())).unwrap();
    }

    #[test]
    fn curve_row_renders_smoothed_temp_and_pct() {
        let curve = Curve::default(); // 40:30, 60:60, 90:100
        let mut term = Terminal::new(TestBackend::new(80, 1)).unwrap();
        term.draw(|f| {
            f.render_widget(
                Paragraph::new(curve_row_line(&curve, Some(62.4), TempSource::Compute, false)),
                f.area(),
            );
        })
        .unwrap();
        let line = row_text(&term, 0);
        assert!(line.contains("→ 63% (cpu/gpu 62.4°C)"), "unexpected curve row: {line:?}");

        let mut yielded = Terminal::new(TestBackend::new(80, 1)).unwrap();
        yielded
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(curve_row_line(&curve, Some(38.0), TempSource::Compute, true)),
                    f.area(),
                );
            })
            .unwrap();
        let line = row_text(&yielded, 0);
        assert!(
            line.contains("→ auto (yielding) (cpu/gpu 38.0°C)"),
            "unexpected yielded curve row: {line:?}"
        );

        let mut empty = Terminal::new(TestBackend::new(80, 1)).unwrap();
        empty
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(curve_row_line(&curve, None, TempSource::Hottest, false)),
                    f.area(),
                );
            })
            .unwrap();
        let line = row_text(&empty, 0);
        assert!(!line.contains("hottest"), "none temp should omit source readout: {line:?}");
    }
}
