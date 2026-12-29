//! Draws the panes, the status bar and everything that opens over them.
use crate::{Agent, App, Overlay, Phase, Question, command, engine::Wishes, layout::Area};
use hub_schema::AuthMode;
use memcage_core::PressureLevel;
use ratatui_core::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: Color = Color::Indexed(6);
const LINES: Color = Color::Indexed(8);
const BAR: Style = Style::new().fg(Color::Indexed(252)).bg(Color::Indexed(236));
const TAB: Style = Style::new()
    .fg(Color::Indexed(231))
    .bg(Color::Indexed(24))
    .add_modifier(Modifier::BOLD);
const WARN: Color = Color::Indexed(214);
const BAD: Color = Color::Indexed(203);

/// Writes text into an area and returns the column after it.
fn put(b: &mut Buffer, x: u16, y: u16, end: u16, text: &str, style: Style) -> u16 {
    if y >= b.area.height || x >= end.min(b.area.width) {
        return x;
    }
    b.set_stringn(x, y, text, (end - x).into(), style).0
}
fn fill(b: &mut Buffer, area: Area, style: Style) {
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = b.cell_mut((x, y)) {
                cell.reset();
                cell.set_style(style);
            }
        }
    }
}
/// Breaks text into lines of at most this many columns.
fn wrap(text: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut out = vec![];
    for line in text.lines() {
        let mut now = String::new();
        for word in line.split_inclusive(' ') {
            if !now.is_empty() && now.width() + word.trim_end().width() > width {
                out.push(std::mem::take(&mut now).trim_end().to_owned());
            }
            for c in word.chars() {
                if !now.is_empty() && now.width() + c.width().unwrap_or(0) > width {
                    out.push(std::mem::take(&mut now));
                }
                now.push(c);
            }
        }
        out.push(now.trim_end().to_owned());
    }
    out
}

pub(crate) fn draw(app: &App, b: &mut Buffer) -> Wishes {
    let (width, height) = (b.area.width, b.area.height);
    if width == 0 || height == 0 {
        return Wishes::default();
    }
    let panes = app.panes();
    let mut wishes = Wishes::default();
    for (id, area) in &panes {
        let Some(agent) = app.agent(*id) else {
            continue;
        };
        let own = pane(b, agent, *area);
        if *id == app.focus && agent.alive() {
            wishes = own;
        }
    }
    borders(app, b, &panes);
    if panes.is_empty() {
        welcome(app, b);
    }
    let bar = height - 1;
    match &app.overlay {
        Overlay::None => status(app, b, bar),
        overlay => {
            // Keys belong to the workspace now.
            wishes = Wishes::default();
            fill(
                b,
                Area {
                    x: 0,
                    y: bar,
                    width,
                    height: 1,
                },
                BAR,
            );
            match overlay {
                Overlay::None => {}
                Overlay::Menu => menu(app, b, bar),
                Overlay::Line(line) => {
                    wishes.cursor = Some((typing(app, b, bar, line), bar));
                    wishes.shape = 6;
                }
                Overlay::Text {
                    title,
                    lines,
                    top,
                    left,
                    back,
                } => {
                    popup(b, title, lines, *top, *left);
                    let esc = if back.is_some() {
                        "goes back"
                    } else {
                        "closes"
                    };
                    put(b, 1, bar, width, &format!("arrows scroll, Esc {esc}"), BAR);
                }
                Overlay::Ask(question) => ask(app, b, bar, question),
                Overlay::Limit(plan) => limit(app, b, bar, &plan.words[0]),
                Overlay::Export(id) => export(app, b, bar, *id),
            }
        }
    }
    if app.leaving {
        fill(
            b,
            Area {
                x: 0,
                y: bar,
                width,
                height: 1,
            },
            BAR,
        );
        put(b, 1, bar, width, "Ending all agents", BAR);
        wishes = Wishes::default();
    }
    wishes
}
fn pane(b: &mut Buffer, agent: &Agent, area: Area) -> Wishes {
    let wishes = match &agent.engine {
        Some(engine) => engine.draw(b, area),
        None => {
            if agent.alive() {
                let text = format!("Starting {}", agent.name);
                put(
                    b,
                    area.x + 1,
                    area.y,
                    area.x + area.width,
                    &text,
                    Style::new().fg(LINES),
                );
            }
            Wishes::default()
        }
    };
    if let Phase::Ended(text, failed) = &agent.phase {
        let mut lines = wrap(text, area.width.saturating_sub(2));
        lines.push("Enter closes this pane, r starts the agent again.".into());
        // The last screen of the agent stays above.
        let rows = (lines.len() as u16).min(area.height);
        let top = area.y + area.height - rows;
        let color = if *failed { BAD } else { ACCENT };
        fill(
            b,
            Area {
                y: top,
                height: rows,
                ..area
            },
            BAR,
        );
        for (n, line) in lines.iter().take(rows.into()).enumerate() {
            let style = if n + 1 == lines.len() {
                BAR
            } else {
                BAR.fg(color)
            };
            put(
                b,
                area.x + 1,
                top + n as u16,
                area.x + area.width,
                line,
                style,
            );
        }
    }
    wishes
}
fn borders(app: &App, b: &mut Buffer, panes: &[(u32, Area)]) {
    let set = |b: &mut Buffer, x: u16, y: u16, symbol: &str, color| {
        if let Some(cell) = b.cell_mut((x, y)) {
            cell.set_symbol(symbol).set_fg(color);
        }
    };
    for (_, a) in panes {
        if a.x > 0 {
            (a.y..a.y + a.height).for_each(|y| set(b, a.x - 1, y, "│", LINES));
        }
        if a.y > 0 {
            (a.x..a.x + a.width).for_each(|x| set(b, x, a.y - 1, "─", LINES));
        }
    }
    for (_, a) in panes.iter().filter(|(_, a)| a.x > 0 && a.y > 0) {
        let left = a.x > 1 && b[(a.x - 2, a.y - 1)].symbol() == "─";
        set(b, a.x - 1, a.y - 1, if left { "┬" } else { "├" }, LINES);
    }
    // Marks on the lines point to the pane that gets the keys.
    let Some((_, a)) = panes.iter().find(|(id, _)| *id == app.focus) else {
        return;
    };
    let (row, column) = (a.y + a.height / 2, a.x + a.width / 2);
    let (right, below) = (a.x + a.width, a.y + a.height);
    if a.x > 0 {
        set(b, a.x - 1, row, "▸", ACCENT);
    }
    if panes.iter().any(|(_, o)| o.x == right + 1) {
        set(b, right, row, "◂", ACCENT);
    }
    if a.y > 0 {
        set(b, column, a.y - 1, "▾", ACCENT);
    }
    if panes.iter().any(|(_, o)| o.y == below + 1) {
        set(b, column, below, "▴", ACCENT);
    }
}
fn welcome(app: &App, b: &mut Buffer) {
    let (width, height) = (b.area.width, b.area.height);
    let title = format!("agenthub {}", env!("CARGO_PKG_VERSION"));
    let project = app.host.project();
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let lines = [
        (title.as_str(), bold.fg(ACCENT)),
        (project.as_str(), Style::new()),
        ("", Style::new()),
        (
            "Choose an agent below, or type its name.",
            Style::new().fg(LINES),
        ),
    ];
    for (n, (text, style)) in lines.iter().enumerate() {
        let x = width.saturating_sub(text.width() as u16) / 2;
        let y = (height / 6).max(1) + n as u16;
        if y + 1 < height {
            put(b, x, y, width, text, *style);
        }
    }
}

struct Piece {
    text: String,
    style: Style,
    agent: Option<u32>,
}
fn size(mb: u64) -> String {
    match mb {
        0..1000 => format!("{mb} MB"),
        _ => format!("{:.1} GB", mb as f64 / 1024.0),
    }
}
/// What an agent has used up. Little space is left for what is not urgent.
fn left_over(a: &Agent, level: u8) -> Vec<(String, Color)> {
    let mut all = vec![];
    if !a.alive() {
        return all;
    }
    if a.stopped || a.reading.limited {
        return vec![(" limited".into(), BAD)];
    }
    let color = |used: f64| match used {
        90.0.. => BAD,
        80.0.. => WARN,
        _ => Color::Indexed(245),
    };
    let limits = a.reading.limits.unwrap_or_default();
    for (name, used, always) in [
        ("5h", limits.five, true),
        ("week", limits.week, false),
        ("context", a.reading.context, false),
    ] {
        let Some(used) = used else { continue };
        if used >= 80.0 && level < 5 || always && level < 2 {
            all.push((format!(" {name} {used:.0}%"), color(used)));
        }
    }
    all
}
/// The tabs and the rest of the status bar. A higher level is shorter.
fn pieces(app: &App, level: u8) -> (Vec<Piece>, Vec<Piece>) {
    let piece = |text: String, style| Piece {
        text,
        style,
        agent: None,
    };
    let mut left = vec![];
    if level < 5 {
        left.push(piece(format!(" {} ", app.host.project()), BAR.fg(ACCENT)));
    }
    for (n, a) in app.agents.iter().enumerate() {
        let focused = a.id == app.focus;
        if level > 7 && !focused {
            continue;
        }
        let base = if focused { TAB } else { BAR };
        let mut add = |text: String, style| {
            left.push(Piece {
                text,
                style,
                agent: Some(a.id),
            })
        };
        add(format!(" {} {}", n + 1, a.name), base);
        if level < 6 {
            let badge = match a.mode {
                AuthMode::Subscription => " sub",
                AuthMode::Api => " api",
            };
            add(badge.into(), base.remove_modifier(Modifier::BOLD));
        }
        for (text, color) in left_over(a, level) {
            add(text, base.fg(color).remove_modifier(Modifier::BOLD));
        }
        let (word, mark, color) = match &a.phase {
            Phase::Starting => ("starting", "…", LINES),
            Phase::Ended(..) => ("exited", "×", BAD),
            Phase::Running if a.working().is_some() => ("working", "●", WARN),
            Phase::Running => ("idle", "○", Color::Indexed(114)),
        };
        let word = if level < 3 { word } else { mark };
        add(format!(" {word}"), base.fg(color));
        let footprint = a.footprint();
        if footprint > 0 && (level < 2 || a.heavy()) {
            let style = if a.heavy() { base.fg(WARN) } else { base };
            add(format!(" {}", size(footprint)), style);
        }
        add(
            if a.bell { " !".into() } else { String::new() },
            base.fg(WARN),
        );
        add(" ".into(), base);
    }
    let mut right = vec![];
    if app.zoomed {
        right.push(piece("zoomed ".into(), BAR.fg(WARN)));
    }
    let alive = || app.agents.iter().filter(|a| a.alive());
    if level < 4 && alive().count() > 0 {
        let total: u64 = alive().map(Agent::footprint).sum();
        right.push(piece(format!("{} ", size(total)), BAR));
    }
    let worst = alive()
        .filter_map(|a| a.meter.as_ref())
        .map(|m| m.pressure())
        .max_by_key(|p| match p {
            PressureLevel::Normal => 0,
            PressureLevel::Warning => 1,
            _ => 2,
        });
    match worst {
        Some(PressureLevel::Normal) if level < 4 => {
            right.push(piece("pressure normal ".into(), BAR))
        }
        Some(PressureLevel::Warning) => right.push(piece("pressure high ".into(), BAR.fg(WARN))),
        Some(PressureLevel::Critical) => {
            right.push(piece("pressure critical ".into(), BAR.fg(BAD)))
        }
        _ => {}
    }
    if level < 1 {
        right.push(piece(
            format!("{} menu ", app.prefix()),
            BAR.fg(Color::Indexed(245)),
        ));
    }
    (left, right)
}
/// The longest version that fits.
fn fitting(app: &App) -> (Vec<Piece>, Vec<Piece>) {
    let width = usize::from(app.size.ws_col);
    let long = |all: &[Piece]| all.iter().map(|p| p.text.width()).sum::<usize>();
    (0..8)
        .map(|level| pieces(app, level))
        .find(|(left, right)| long(left) + long(right) < width)
        .unwrap_or_else(|| pieces(app, 8))
}
/// The agent whose tab covers a column of the status bar.
pub(crate) fn tab_at(app: &App, x: u16) -> Option<u32> {
    let mut at = 0;
    for piece in fitting(app).0 {
        at += piece.text.width() as u16;
        if x < at {
            return piece.agent;
        }
    }
    None
}
fn status(app: &App, b: &mut Buffer, y: u16) {
    let width = b.area.width;
    fill(
        b,
        Area {
            x: 0,
            y,
            width,
            height: 1,
        },
        BAR,
    );
    if let Some((text, _)) = &app.notice {
        let end = put(b, 1, y, width, text, BAR.fg(WARN));
        if end >= width {
            let more = " /notices shows all";
            let x = width.saturating_sub(more.len() as u16);
            put(b, x, y, width, more, BAR);
        }
        return;
    }
    let (left, right) = fitting(app);
    let mut x = 0;
    for p in left {
        x = put(b, x, y, width, &p.text, p.style);
    }
    let long: usize = right.iter().map(|p| p.text.width()).sum();
    x = x.max(width.saturating_sub(long as u16));
    for p in right {
        x = put(b, x, y, width, &p.text, p.style);
    }
}
fn menu(app: &App, b: &mut Buffer, y: u16) {
    let width = b.area.width;
    let key = BAR.fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut x = 1;
    for (name, about) in [
        ("/", "command"),
        ("1-9", "agent"),
        ("arrows", "pane"),
        ("v", "right"),
        ("s", "below"),
        ("z", "zoom"),
        ("h", "hand off"),
        ("r", "rotate"),
        ("x", "close"),
        ("PgUp", "scroll"),
        ("?", "help"),
        ("q", "quit"),
    ] {
        x = put(b, x, y, width, name, key);
        x = put(b, x, y, width, &format!(" {about}  "), BAR);
    }
    put(b, x, y, width, &format!("{} send it", app.prefix()), BAR);
}
fn export(app: &App, b: &mut Buffer, y: u16, id: u32) {
    let width = b.area.width;
    let name = app.agent(id).map_or("", |a| a.name.as_str());
    let title = format!("Handoff of {name}: ");
    // The keys matter more than the title.
    let mut x = 1;
    if width >= 100 {
        x = put(b, x, y, width, &title, BAR);
    }
    for (key, about) in [
        ("c", "copy"),
        ("f", "save file"),
        ("s", "summarize"),
        ("t", "send to pane"),
        ("p", "preview"),
        ("Esc", "cancel"),
    ] {
        let style = BAR.fg(ACCENT).add_modifier(Modifier::BOLD);
        x = put(b, x, y, width, &format!("[{key}]"), style);
        x = put(b, x, y, width, &format!(" {about}  "), BAR);
    }
}
/// Draws the command line with its choices, and returns the column of the cursor.
fn typing(app: &App, b: &mut Buffer, y: u16, line: &command::Line) -> u16 {
    let width = b.area.width;
    let all = command::choices(&line.text, &app.host.agents());
    let rows = (all.len() as u16).min(y.saturating_sub(1));
    // Keeps the chosen one in view.
    let skip = line
        .chosen
        .map_or(0, |n| (n + 1).saturating_sub(rows.into()));
    let list = Area {
        x: 0,
        y: y - rows,
        width: width.min(72),
        height: rows,
    };
    fill(b, list, BAR);
    for (n, c) in all.iter().enumerate().skip(skip).take(rows.into()) {
        let row = list.y + (n - skip) as u16;
        let base = if line.chosen == Some(n) { TAB } else { BAR };
        fill(
            b,
            Area {
                y: row,
                height: 1,
                ..list
            },
            base,
        );
        let quiet = base.fg(Color::Indexed(245));
        let name = if c.usable { base } else { quiet };
        let x = put(b, 1, row, list.width, &format!("/{} ", c.text), name);
        put(b, x, row, list.width, &c.arguments, quiet);
        put(
            b,
            26.max(x),
            row,
            list.width,
            &format!(" {}", c.about),
            quiet,
        );
    }
    if let Some((text, _)) = &app.notice {
        let above = list.y.saturating_sub(1);
        fill(
            b,
            Area {
                x: 0,
                y: above,
                width,
                height: 1,
            },
            BAR,
        );
        put(b, 1, above, width, text, BAR.fg(WARN));
    }
    // Long lines show the part around the cursor.
    let room = usize::from(width.saturating_sub(3));
    let mut start = 0;
    while line.text[start..line.at].width() > room {
        start += line.text[start..].chars().next().map_or(1, char::len_utf8);
    }
    let x = put(b, 0, y, width, " /", BAR.fg(ACCENT));
    let end = put(b, x, y, width, &line.text[start..], BAR);
    if line.text.is_empty() {
        put(
            b,
            end + 1,
            y,
            width,
            "type a command, Tab completes, Enter runs it",
            BAR.fg(Color::Indexed(245)),
        );
    }
    (x + line.text[start..line.at].width() as u16).min(width - 1)
}
fn popup(b: &mut Buffer, title: &str, lines: &[String], top: usize, left: usize) {
    let Rect { width, height, .. } = b.area;
    let longest = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16;
    let area = Area {
        width: (longest + 4).max(title.width() as u16 + 6).min(width),
        height: (lines.len() as u16 + 2).min(height.saturating_sub(1)),
        ..Default::default()
    };
    let area = Area {
        x: (width - area.width) / 2,
        y: (height.saturating_sub(1) - area.height) / 2,
        ..area
    };
    if area.height < 3 || area.width < 6 {
        return;
    }
    fill(b, area, BAR);
    let (right, below) = (area.x + area.width - 1, area.y + area.height - 1);
    let edge = BAR.fg(LINES);
    let bar = "─".repeat(usize::from(area.width) - 2);
    put(b, area.x, area.y, right + 1, &format!("┌{bar}┐"), edge);
    put(b, area.x, below, right + 1, &format!("└{bar}┘"), edge);
    let title = format!(" {title} ");
    put(
        b,
        area.x + 2,
        area.y,
        right,
        &title,
        BAR.add_modifier(Modifier::BOLD),
    );
    for y in area.y + 1..below {
        put(b, area.x, y, right, "│", edge);
        put(b, right, y, right + 1, "│", edge);
        if let Some(line) = lines.get(top + usize::from(y - area.y) - 1) {
            let line: String = line.chars().skip(left).collect();
            put(b, area.x + 2, y, right - 1, &line, BAR);
        }
    }
    let rows = usize::from(area.height) - 2;
    if lines.len() > rows {
        let text = format!(
            " {}-{} of {} ",
            top + 1,
            (top + rows).min(lines.len()),
            lines.len()
        );
        let x = right.saturating_sub(text.len() as u16 + 1);
        put(b, x.max(area.x + 1), below, right, &text, edge);
    }
}
fn ask(app: &App, b: &mut Buffer, y: u16, question: &Question) {
    let text = match question {
        Question::Quit => {
            let busy = app.agents.iter().filter(|a| a.working().is_some());
            let busy: Vec<_> = busy.map(|a| a.name.as_str()).collect();
            match busy.len() {
                0 => "End all agents and leave?".into(),
                1 => format!("{} is working. End all agents and leave?", busy[0]),
                _ => format!(
                    "{} are working. End all agents and leave?",
                    busy.join(" and ")
                ),
            }
        }
        Question::Close(id) => match app.agent(*id) {
            Some(a) => format!("End {}, which is working?", a.name),
            None => String::new(),
        },
    };
    let width = b.area.width;
    let x = put(b, 1, y, width, &text, BAR.fg(WARN));
    put(b, x, y, width, "  y ends, any other key goes back", BAR);
}
fn limit(app: &App, b: &mut Buffer, y: u16, name: &str) {
    let most = app.host.config().max_agents;
    let mut lines = vec![
        format!("{most} agents are running, which is the limit (max_agents in config.toml)."),
        format!("Choose what makes room for {name}:"),
        String::new(),
    ];
    for (n, a) in app.agents.iter().enumerate().filter(|(_, a)| a.alive()) {
        let state = if a.working().is_some() {
            "working"
        } else {
            "idle"
        };
        lines.push(format!(
            "  {}   end {}, {state}, {}",
            n + 1,
            a.name,
            size(a.footprint())
        ));
    }
    if let Some(a) = app.agent(app.focus).filter(|a| a.engine.is_some()) {
        lines.push(format!(
            "  h   hand the work of {} over to {name} and end it",
            a.name
        ));
    }
    popup(b, "Too many agents", &lines, 0, 0);
    put(b, 1, y, b.area.width, "Esc changes nothing", BAR);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_text_is_wrapped() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh\nx", 3), ["abc", "def", "gh", "x"]);
        assert_eq!(wrap("a 漢字漢字", 5), ["a", "漢字", "漢字"]);
    }
}
