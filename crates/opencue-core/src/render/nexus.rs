//! Screens for the 640x48 iCUE NEXUS strip.

use std::sync::Mutex;

use image::RgbaImage;
use image::imageops::FilterType;

use super::{Fonts, blend, fill_rect, fmt_temp, fonts, local_time, solid};
use crate::config::{Action, DISCORD_ACTIONS, GameMetric, NexusConfig, NexusMode, NexusScreen, parse_color};
use crate::devices::nexus::{HEIGHT, WIDTH};
use crate::telemetry::{Agent, AgentStatus, AgentsState, DiscordState, NowPlaying, Telemetry, UsageProvider, unix_ms};

const GAP: i32 = 4;
const PAGE_DOT_STEP: i32 = 11;
const PAGE_DOTS_Y: i32 = HEIGHT as i32 - 4;
const PAGE_DOT_DIM: [u8; 3] = [92, 98, 112];

/// Media mode transport buttons, left to right, as `Action::Media` names.
pub const MEDIA_CONTROLS: [&str; 5] = ["previous", "rewind", "play_pause", "forward", "next"];
const CONTROL_W: i32 = 44;
const CONTROLS_X0: i32 = WIDTH as i32 - GAP - MEDIA_CONTROLS.len() as i32 * (CONTROL_W + GAP) + GAP;
const ART: i32 = 40;
const INFO_X0: i32 = GAP + ART + 8;
const INFO_X1: i32 = CONTROLS_X0 - 10;

/// Horizontal extent [x0, x1) of button `i` of `n`.
pub fn button_span(i: usize, n: usize) -> (i32, i32) {
    let n = n.max(1) as i32;
    let w = (WIDTH as i32 - GAP * (n + 1)) / n;
    let x0 = GAP + i as i32 * (w + GAP);
    (x0, x0 + w)
}

/// Which button a touch at `x` (0..WIDTH) hits. Touches in the gaps go to the nearest button.
pub fn button_at(x: u16, n: usize) -> Option<usize> {
    if n == 0 {
        return None;
    }
    Some(((x as usize * n) / WIDTH as usize).min(n - 1))
}

fn rounded_rect(img: &mut RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, r: f32, c: [u8; 3]) {
    // A shape narrower than its corners (a nearly empty progress bar) is all corner.
    let r = r.min((x1 - x0) as f32 / 2.0).min((y1 - y0) as f32 / 2.0);
    if r < 0.0 {
        return;
    }
    for y in y0..y1 {
        for x in x0..x1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let cx = px.clamp(x0 as f32 + r, x1 as f32 - r);
            let cy = py.clamp(y0 as f32 + r, y1 as f32 - r);
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let a = (r - d + 0.5).clamp(0.0, 1.0);
            if a > 0.0 {
                blend(img, x, y, c, a);
            }
        }
    }
}

/// What a touch at `x` does in media mode: an index into [`MEDIA_CONTROLS`], or `None` for the
/// track info area (which switches between players).
pub fn media_control_at(x: u16) -> Option<usize> {
    let x = x as i32;
    if x < CONTROLS_X0 - GAP / 2 {
        return None;
    }
    Some((((x - CONTROLS_X0 + GAP / 2) / (CONTROL_W + GAP)) as usize).min(MEDIA_CONTROLS.len() - 1))
}

/// Render the strip. `pressed` highlights the button currently being touched.
pub fn render(
    cfg: &NexusConfig,
    screen: NexusScreen,
    page: usize,
    pressed: Option<usize>,
    t: &Telemetry,
    fahrenheit: bool,
) -> RgbaImage {
    let mut img = solid(WIDTH, HEIGHT, [0, 0, 0]);
    let f = fonts();
    let h = HEIGHT as f32;
    match screen {
        NexusScreen::Custom(index) => {
            let Some(group) = cfg.button_screens.get(index) else { return img };
            let Some(p) = group.pages.get(page) else { return img };
            let multi_page = group.pages.len() > 1;
            let footer = if multi_page { 4 } else { 0 };
            let n = p.buttons.len();
            for (i, b) in p.buttons.iter().enumerate() {
                let (x0, x1) = button_span(i, n);
                let mut bg = parse_color(&b.color);
                // Discord mute/deafen buttons show the current state.
                if let Action::Discord(cmd) = &b.action
                    && discord_active(&t.discord, cmd)
                {
                    bg = MUTED_RED;
                }
                if pressed == Some(i) {
                    bg = bg.map(|v| v.saturating_add(60));
                }
                rounded_rect(&mut img, x0, 3, x1, PAGE_DOTS_Y - footer, 8.0, bg);
                let size = f.fit_size(&b.label, 22.0, (x1 - x0 - 10) as f32);
                f.draw_centered(
                    &mut img,
                    &b.label,
                    size,
                    (x0 + x1) as f32 / 2.0,
                    (h - footer as f32) / 2.0,
                    parse_color(&b.text_color),
                );
            }
            if multi_page {
                let number = format!("{} / {}", page + 1, group.pages.len());
                f.draw(&mut img, &number, 8.0, GAP as f32, h - 1.0, DIM);
            }
        }
        NexusScreen::BuiltIn(NexusMode::Sysinfo) => {
            let cells = [
                ("CPU", fmt_temp(t.system.cpu_temp, fahrenheit), t.system.cpu_load),
                ("GPU", fmt_temp(t.system.gpu_temp, fahrenheit), t.system.gpu_load),
                ("LIQUID", fmt_temp(t.liquid_temp, fahrenheit), None),
            ];
            let w = WIDTH as f32 / 3.0;
            for (i, (label, temp, load)) in cells.iter().enumerate() {
                let cx = w * i as f32 + w / 2.0;
                f.draw_centered(&mut img, label, 13.0, cx, 11.0, [0, 200, 255]);
                let value = match load {
                    Some(l) => format!("{temp}  {l:.0}%"),
                    None => temp.clone(),
                };
                f.draw_centered(&mut img, &value, 22.0, cx, 31.0, [240, 240, 245]);
            }
        }
        NexusScreen::BuiltIn(NexusMode::Clock) => {
            let (hh, mm, ss, date) = local_time();
            let text = format!("{hh:02}:{mm:02}:{ss:02}    {date}");
            f.draw_centered(&mut img, &text, 28.0, WIDTH as f32 / 2.0, h / 2.0, [240, 240, 245]);
        }
        NexusScreen::BuiltIn(NexusMode::Media) => media(&mut img, f, t.now_playing.as_ref(), pressed),
        NexusScreen::BuiltIn(NexusMode::Gaming) => gaming(&mut img, f, &cfg.game_metrics, t, fahrenheit),
        NexusScreen::BuiltIn(NexusMode::Call) => call(&mut img, f, &t.discord, pressed),
        NexusScreen::BuiltIn(NexusMode::Agents) => agents(&mut img, f, &t.agents, pressed),
        NexusScreen::BuiltIn(NexusMode::Buttons) => {}
    }
    if let Some(index) = cfg.visible_screens().position(|visible| visible == screen) {
        draw_page_indicator(&mut img, f, index, cfg.visible_screens().count());
    }
    img
}

fn draw_page_indicator(img: &mut RgbaImage, f: &Fonts, current: usize, total: usize) {
    if total < 2 {
        return;
    }
    let center = WIDTH as i32 / 2;
    if total > ((WIDTH as i32 - 2 * GAP) / PAGE_DOT_STEP) as usize {
        let label = format!("{} / {total}", current + 1);
        let width = f.text_width(&label, 9.0).ceil() as i32 + 2 * GAP;
        fill_rect(img, center - width / 2, PAGE_DOTS_Y - 5, width, 9, [0, 0, 0]);
        f.draw_centered(img, &label, 9.0, center as f32, (PAGE_DOTS_Y - 1) as f32, ACCENT);
        return;
    }

    let first = center - (total as i32 - 1) * PAGE_DOT_STEP / 2;
    for index in 0..total {
        let x = first + index as i32 * PAGE_DOT_STEP;
        let (half_width, color) = if index == current { (4, ACCENT) } else { (2, PAGE_DOT_DIM) };
        rounded_rect(img, x - half_width, PAGE_DOTS_Y, x + half_width, HEIGHT as i32 - 1, 1.5, color);
    }
}

const TEXT: [u8; 3] = [240, 240, 245];
const DIM: [u8; 3] = [150, 150, 165];
const ACCENT: [u8; 3] = [0, 200, 255];
const BUTTON: [u8; 3] = [30, 30, 40];

fn media(img: &mut RgbaImage, f: &Fonts, np: Option<&NowPlaying>, pressed: Option<usize>) {
    let art_y = (HEIGHT as i32 - ART) / 2;
    match np.and_then(|np| np.art.as_deref()).and_then(cover) {
        Some(art) => draw_rounded_image(img, &art, GAP, art_y, 5.0),
        None => {
            rounded_rect(img, GAP, art_y, GAP + ART, art_y + ART, 5.0, BUTTON);
            f.draw_centered(img, "♪", 24.0, (GAP + ART / 2) as f32, (HEIGHT / 2) as f32, DIM);
        }
    }

    let width = (INFO_X1 - INFO_X0) as f32;
    match np {
        None => {
            f.draw(img, "Nothing playing", 15.0, INFO_X0 as f32, 22.0, DIM);
            f.draw(img, "Start music or a video in any app", 11.0, INFO_X0 as f32, 37.0, [90, 90, 105]);
        }
        Some(np) => {
            let title = if np.title.is_empty() { &np.player } else { &np.title };
            f.draw(img, &ellipsize(f, title, 15.0, width), 15.0, INFO_X0 as f32, 17.0, TEXT);
            let sub: Vec<&str> =
                [np.artist.as_str(), np.album.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
            let sub = match (sub.is_empty(), np.title.is_empty()) {
                (false, _) => sub.join(" — "),
                (true, false) => np.player.clone(),
                (true, true) if np.playing => "Playing".into(),
                (true, true) => "Not playing".into(),
            };
            f.draw(img, &ellipsize(f, &sub, 11.0, width), 11.0, INFO_X0 as f32, 30.0, DIM);

            let pos = np.position_now_us();
            let time = match np.length_us {
                Some(len) if len > 0 => format!("{} / {}", fmt_duration(pos), fmt_duration(len)),
                _ => fmt_duration(pos),
            };
            let time_w = f.text_width(&time, 10.0).ceil() as i32;
            f.draw(img, &time, 10.0, (INFO_X1 - time_w) as f32, 43.0, DIM);
            let (bx0, bx1) = (INFO_X0, INFO_X1 - time_w - 8);
            if let Some(len) = np.length_us.filter(|&l| l > 0)
                && bx1 > bx0
            {
                rounded_rect(img, bx0, 38, bx1, 41, 1.5, [55, 55, 70]);
                let fill = ((bx1 - bx0) as f64 * (pos as f64 / len as f64).clamp(0.0, 1.0)).round() as i32;
                if fill > 0 {
                    rounded_rect(img, bx0, 38, bx0 + fill, 41, 1.5, ACCENT);
                }
            }
        }
    }

    let playing = np.is_some_and(|np| np.playing);
    let icon = if np.is_some() { TEXT } else { [80, 80, 95] };
    for (i, name) in MEDIA_CONTROLS.iter().enumerate() {
        let x0 = CONTROLS_X0 + i as i32 * (CONTROL_W + GAP);
        let mut bg = if *name == "play_pause" && np.is_some() { [0, 90, 120] } else { BUTTON };
        if pressed == Some(i) {
            bg = bg.map(|v| v.saturating_add(60));
        }
        rounded_rect(img, x0, 4, x0 + CONTROL_W, HEIGHT as i32 - 4, 8.0, bg);
        let (cx, cy) = ((x0 + CONTROL_W / 2) as f32, HEIGHT as f32 / 2.0);
        match *name {
            "previous" => {
                fill_rect(img, cx as i32 - 7, cy as i32 - 6, 2, 12, icon);
                triangle(img, [(cx + 6.0, cy - 6.0), (cx + 6.0, cy + 6.0), (cx - 4.0, cy)], icon);
            }
            "next" => {
                triangle(img, [(cx - 6.0, cy - 6.0), (cx - 6.0, cy + 6.0), (cx + 4.0, cy)], icon);
                fill_rect(img, cx as i32 + 5, cy as i32 - 6, 2, 12, icon);
            }
            "rewind" => {
                for dx in [0.0, 8.0] {
                    triangle(img, [(cx + dx, cy - 6.0), (cx + dx, cy + 6.0), (cx + dx - 8.0, cy)], icon);
                }
            }
            "forward" => {
                for dx in [0.0, -8.0] {
                    triangle(img, [(cx + dx, cy - 6.0), (cx + dx, cy + 6.0), (cx + dx + 8.0, cy)], icon);
                }
            }
            _ if playing => {
                fill_rect(img, cx as i32 - 6, cy as i32 - 7, 4, 14, icon);
                fill_rect(img, cx as i32 + 2, cy as i32 - 7, 4, 14, icon);
            }
            _ => triangle(img, [(cx - 5.0, cy - 8.0), (cx - 5.0, cy + 8.0), (cx + 8.0, cy)], icon),
        }
    }
}

const AMBER: [u8; 3] = [255, 176, 0];
const RED: [u8; 3] = [255, 77, 94];

fn gaming(img: &mut RgbaImage, f: &Fonts, metrics: &[GameMetric], t: &Telemetry, fahrenheit: bool) {
    let metrics = &metrics[..metrics.len().min(GameMetric::MAX_SHOWN)];
    if metrics.is_empty() {
        f.draw_centered(img, "Pick stats to show in OpenCUE", 15.0, WIDTH as f32 / 2.0, HEIGHT as f32 / 2.0, DIM);
        return;
    }
    let w = WIDTH as f32 / metrics.len() as f32;
    for (i, &m) in metrics.iter().enumerate() {
        let cx = w * i as f32 + w / 2.0;
        if i > 0 {
            fill_rect(img, (w * i as f32) as i32, 8, 1, HEIGHT as i32 - 16, [40, 40, 52]);
        }
        let (value, color) = game_value(m, t, fahrenheit);
        f.draw_centered(img, m.label(), 11.0, cx, 11.0, ACCENT);
        let size = f.fit_size(&value, 22.0, w - 10.0);
        f.draw_centered(img, &value, size, cx, 31.0, color);
    }
}

/// The text for one cell, and its colour (dim when there is nothing to show).
fn game_value(m: GameMetric, t: &Telemetry, fahrenheit: bool) -> (String, [u8; 3]) {
    let s = &t.system;
    let temp = |v: Option<f32>, warn: f32, hot: f32| match v {
        None => ("--".to_string(), DIM),
        Some(c) => (
            fmt_temp(Some(c), fahrenheit),
            if c >= hot {
                RED
            } else if c >= warn {
                AMBER
            } else {
                TEXT
            },
        ),
    };
    let num = |v: Option<f32>, fmt: &dyn Fn(f32) -> String| v.map_or(("--".into(), DIM), |v| (fmt(v), TEXT));
    let game = t.game.as_ref();
    match m {
        GameMetric::Fps => num(game.map(|g| g.fps), &|v| format!("{v:.0}")),
        GameMetric::FrameTime => num(game.map(|g| g.frametime_ms), &|v| format!("{v:.1} ms")),
        GameMetric::Low1 => num(game.map(|g| g.low1), &|v| format!("{v:.0}")),
        GameMetric::Low01 => num(game.map(|g| g.low01), &|v| format!("{v:.0}")),
        GameMetric::P99FrameTime => num(game.map(|g| g.p99_ms), &|v| format!("{v:.1} ms")),
        GameMetric::Stutters => match game {
            None => ("--".into(), DIM),
            Some(g) => (g.stutters.to_string(), if g.stutters > 0 { AMBER } else { TEXT }),
        },
        GameMetric::GpuTemp => temp(s.gpu_temp, 85.0, 95.0),
        GameMetric::GpuHotspot => temp(s.gpu_hotspot, 95.0, 105.0),
        GameMetric::GpuMemTemp => temp(s.gpu_mem_temp, 90.0, 100.0),
        GameMetric::CpuTemp => temp(s.cpu_temp, 85.0, 95.0),
        GameMetric::LiquidTemp => temp(t.liquid_temp, 40.0, 50.0),
        GameMetric::GpuLoad => num(s.gpu_load, &|v| format!("{v:.0}%")),
        GameMetric::CpuLoad => num(s.cpu_load, &|v| format!("{v:.0}%")),
        GameMetric::GpuPower => num(s.gpu_power, &|v| format!("{v:.0} W")),
        GameMetric::GpuClock => num(s.gpu_clock, &|v| format!("{v:.0} MHz")),
        GameMetric::Vram => num(s.vram_used, &|v| format!("{v:.1} GB")),
    }
}

const MUTED_RED: [u8; 3] = [170, 30, 45];
const CALL_X0: i32 = 196;

fn discord_active(d: &DiscordState, cmd: &str) -> bool {
    d.connected && ((cmd == "mute" && d.mute) || (cmd == "deafen" && d.deaf))
}

/// What a touch at `x` does in call mode: an index into [`DISCORD_ACTIONS`].
pub fn call_control_at(x: u16) -> Option<usize> {
    let x = x as i32;
    if x < CALL_X0 {
        return None;
    }
    let n = DISCORD_ACTIONS.len() as i32;
    let w = (WIDTH as i32 - CALL_X0) / n;
    Some((((x - CALL_X0) / w).min(n - 1)) as usize)
}

fn call(img: &mut RgbaImage, f: &Fonts, d: &DiscordState, pressed: Option<usize>) {
    let info_w = (CALL_X0 - 2 * GAP) as f32;
    let (title, sub) = match (d.connected, d.in_call) {
        (false, _) => ("Discord", if d.status.is_empty() { "Not connected" } else { d.status.as_str() }),
        (true, false) => ("Not in a call", "Mute and deafen still work"),
        (true, true) => (if d.call_name.is_empty() { "In a call" } else { d.call_name.as_str() }, "Discord"),
    };
    f.draw(img, &ellipsize(f, title, 15.0, info_w), 15.0, GAP as f32 + 4.0, 21.0, if d.in_call { TEXT } else { DIM });
    f.draw(img, &ellipsize(f, sub, 11.0, info_w), 11.0, GAP as f32 + 4.0, 37.0, DIM);

    let n = DISCORD_ACTIONS.len() as i32;
    let w = (WIDTH as i32 - CALL_X0) / n;
    for (i, (cmd, _)) in DISCORD_ACTIONS.iter().enumerate() {
        let x0 = CALL_X0 + i as i32 * w;
        let usable = d.connected && (d.in_call || matches!(*cmd, "mute" | "deafen"));
        let active = discord_active(d, cmd);
        let label = match (*cmd, active) {
            ("mute", true) => "Muted",
            ("mute", false) => "Mic",
            ("deafen", true) => "Deafened",
            ("deafen", false) => "Sound",
            ("camera", _) => "Camera",
            ("screenshare", _) => "Share",
            _ => "Leave",
        };
        let mut bg = match (active, *cmd) {
            (true, _) => MUTED_RED,
            (false, "leave") if usable => [90, 25, 35],
            _ => BUTTON,
        };
        if pressed == Some(i) {
            bg = bg.map(|v| v.saturating_add(60));
        }
        rounded_rect(img, x0, 4, x0 + w - GAP, HEIGHT as i32 - 4, 8.0, bg);
        let size = f.fit_size(label, 15.0, (w - GAP - 8) as f32);
        let color = if usable { TEXT } else { [80, 80, 95] };
        f.draw_centered(img, label, size, (x0 + (w - GAP) / 2) as f32, HEIGHT as f32 / 2.0, color);
    }
}

const USAGE_W: i32 = 222;
const USAGE_X0: i32 = WIDTH as i32 - GAP - USAGE_W;
const AGENT_MIN_W: i32 = 96;
const AGENTS_Y0: i32 = 3;
const AGENTS_Y1: i32 = PAGE_DOTS_Y - 2;
const GREEN: [u8; 3] = [70, 210, 120];

/// One tile of the agents screen: an agent, or a "+N more" tile standing for the rest.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentTile<'a> {
    pub x0: i32,
    pub x1: i32,
    /// `None` for the "+N more" tile.
    pub agent: Option<&'a Agent>,
    /// The agents a "+N more" tile stands for.
    pub more: Vec<&'a Agent>,
}

/// The agents screen's tiles, left to right: those waiting for the person first (a question,
/// then a finished turn nobody has looked at), then working, then idle; herdr's order within
/// each. Those that don't fit go in a "+N more" tile at the end.
pub fn agent_tiles(state: &AgentsState) -> Vec<AgentTile<'_>> {
    let x1 = if state.usage.is_empty() { WIDTH as i32 - GAP } else { USAGE_X0 - 2 * GAP };
    let fits = (x1 / (AGENT_MIN_W + GAP)).max(1) as usize;
    let mut agents: Vec<&Agent> = state.agents.iter().collect();
    agents.sort_by_key(|a| a.status);
    let more = if agents.len() > fits { agents.split_off(fits - 1) } else { Vec::new() };
    let n = agents.len() + usize::from(!more.is_empty());
    let w = (x1 - GAP - GAP * (n as i32 - 1)) / n.max(1) as i32;
    let x = |i: usize| GAP + i as i32 * (w + GAP);
    let mut tiles: Vec<AgentTile> = agents
        .into_iter()
        .enumerate()
        .map(|(i, agent)| AgentTile { x0: x(i), x1: x(i) + w, agent: Some(agent), more: Vec::new() })
        .collect();
    if !more.is_empty() {
        tiles.push(AgentTile { x0: x(n - 1), x1: x(n - 1) + w, agent: None, more });
    }
    tiles
}

/// Which agents screen tile a touch at `x` hits.
pub fn agent_control_at(x: u16, state: &AgentsState) -> Option<usize> {
    let x = x as i32;
    let tiles = agent_tiles(state);
    if x >= tiles.last()?.x1 + GAP {
        return None;
    }
    tiles.iter().position(|t| x < t.x1 + GAP / 2).or(Some(tiles.len() - 1))
}

fn status_color(s: AgentStatus) -> [u8; 3] {
    match s {
        AgentStatus::Blocked => AMBER,
        AgentStatus::Done => GREEN,
        AgentStatus::Working => ACCENT,
        AgentStatus::Idle => DIM,
    }
}

fn status_background(s: AgentStatus) -> [u8; 3] {
    match s {
        AgentStatus::Blocked => [74, 46, 0],
        AgentStatus::Done => [12, 52, 30],
        AgentStatus::Working => [0, 38, 54],
        AgentStatus::Idle => BUTTON,
    }
}

/// "Claude" for "claude-code", and so on.
fn app_name(app: &str) -> String {
    match app {
        "claude-code" | "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "" => "Agent".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|first| first.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    }
}

fn dot(img: &mut RgbaImage, cx: i32, cy: i32, r: i32, c: [u8; 3]) {
    rounded_rect(img, cx - r, cy - r, cx + r, cy + r, r as f32, c);
}

fn agents(img: &mut RgbaImage, f: &Fonts, state: &AgentsState, pressed: Option<usize>) {
    if !state.usage.is_empty() {
        usage(img, f, &state.usage);
    }
    let tiles = agent_tiles(state);
    if tiles.is_empty() {
        let x1 = if state.usage.is_empty() { WIDTH as i32 - GAP } else { USAGE_X0 - 2 * GAP };
        let cx = (GAP + x1) as f32 / 2.0;
        let (title, hint) = if state.status.is_empty() {
            ("No agents running", "Start one in herdr")
        } else {
            (state.status.as_str(), "Agents from herdr show up here")
        };
        f.draw_centered(img, &ellipsize(f, title, 15.0, (x1 - GAP) as f32), 15.0, cx, 16.0, DIM);
        f.draw_centered(img, hint, 10.0, cx, 33.0, [90, 90, 105]);
        return;
    }
    // Working agents' dots pulse.
    let pulse = (unix_ms() / 500).is_multiple_of(2);
    for (i, tile) in tiles.iter().enumerate() {
        let w = (tile.x1 - tile.x0) as f32;
        let (title, status, detail) = match tile.agent {
            Some(a) => (a.name.clone(), a.status, String::new()),
            None => {
                let status = tile.more.iter().map(|a| a.status).min().unwrap_or_default();
                let count = tile.more.iter().filter(|a| a.status == status).count();
                let label = match status {
                    AgentStatus::Idle => "idle".into(),
                    s => s.label().to_lowercase(),
                };
                (format!("+{} more", tile.more.len()), status, format!("{count} {label}"))
            }
        };
        let mut bg = status_background(status);
        if pressed == Some(i) {
            bg = bg.map(|v| v.saturating_add(50));
        }
        rounded_rect(img, tile.x0, AGENTS_Y0, tile.x1, AGENTS_Y1, 7.0, bg);
        let color = status_color(status);
        let x = tile.x0 as f32 + 8.0;
        if tile.agent.is_some() {
            let lit = status != AgentStatus::Working || pulse;
            dot(img, tile.x0 + 11, 14, 4, if lit { color } else { color.map(|v| v / 3) });
            let tx = tile.x0 as f32 + 20.0;
            f.draw(img, &ellipsize(f, &title, 13.0, w - 26.0), 13.0, tx, 19.0, TEXT);
        } else {
            f.draw(img, &ellipsize(f, &title, 13.0, w - 14.0), 13.0, x, 19.0, TEXT);
        }
        let label = status.label();
        let label_w = f.text_width(label, 11.0);
        if let Some(a) = tile.agent {
            f.draw(img, label, 11.0, x, 35.0, color);
            // The app, machine and context window, or as much as fits whole: the machine matters
            // most, then the context.
            let app = app_name(&a.app);
            let details = match (&a.machine, a.context) {
                (Some(m), Some(c)) => {
                    let (c, used) = (c.label(), c.used_label());
                    vec![
                        format!("· {app} @ {m} · {c}"),
                        format!("@ {m} · {c}"),
                        format!("@ {m} · {used}"),
                        format!("@ {m}"),
                    ]
                }
                (Some(m), None) => vec![format!("· {app} @ {m}"), format!("@ {m}")],
                (None, Some(c)) => {
                    let (c, used) = (c.label(), c.used_label());
                    vec![format!("· {app} · {c}"), format!("· {c}"), format!("· {used}"), format!("· {app}")]
                }
                (None, None) => vec![format!("· {app}")],
            };
            let rest = w - 16.0 - label_w - 5.0;
            if let Some(d) = details.iter().find(|d| f.text_width(d, 10.0) <= rest) {
                f.draw(img, d, 10.0, x + label_w + 5.0, 35.0, DIM);
            }
        } else {
            f.draw(img, &ellipsize(f, &detail, 11.0, w - 14.0), 11.0, x, 35.0, color);
        }
    }
}

/// Plan limits, one row per provider: each window's share left, as a bar and a number.
fn usage(img: &mut RgbaImage, f: &Fonts, providers: &[UsageProvider]) {
    fill_rect(img, USAGE_X0 - GAP - 1, 8, 1, HEIGHT as i32 - 16, [40, 40, 52]);
    let providers = &providers[..providers.len().min(2)];
    let rows: &[f32] = if providers.len() == 1 { &[22.0] } else { &[13.0, 32.0] };
    const NAME_W: i32 = 48;
    let cell_w = (USAGE_W - NAME_W) / 2;
    for (p, &cy) in providers.iter().zip(rows) {
        let x0 = USAGE_X0 + 2;
        let baseline = cy + 4.0;
        f.draw(img, &ellipsize(f, &p.name, 11.0, (NAME_W - 4) as f32), 11.0, x0 as f32, baseline, ACCENT);
        if p.windows.is_empty() {
            let msg = p.error.as_deref().unwrap_or("No limits");
            let w = (USAGE_W - NAME_W - 2) as f32;
            f.draw(img, &ellipsize(f, msg, 10.0, w), 10.0, (x0 + NAME_W) as f32, baseline, DIM);
            continue;
        }
        for (j, win) in p.windows.iter().take(2).enumerate() {
            let cx0 = x0 + NAME_W + j as i32 * cell_w;
            f.draw(img, &win.label, 9.0, cx0 as f32, baseline - 1.0, DIM);
            let used = win.used_percent;
            let color = if p.stale {
                DIM
            } else if used >= 90.0 {
                RED
            } else if used >= 70.0 {
                AMBER
            } else {
                GREEN
            };
            let (bx0, bx1) = (cx0 + 17, cx0 + 47);
            let by = cy as i32 - 2;
            rounded_rect(img, bx0, by, bx1, by + 4, 2.0, [55, 55, 70]);
            let fill = ((bx1 - bx0) as f32 * win.left_percent() / 100.0).round() as i32;
            if fill > 0 {
                rounded_rect(img, bx0, by, bx0 + fill, by + 4, 2.0, color);
            }
            let text = format!("{:.0}%", win.left_percent());
            f.draw(img, &text, 11.0, (bx1 + 4) as f32, baseline, if p.stale { DIM } else { TEXT });
        }
    }
}

/// "3:07" or "1:02:45".
fn fmt_duration(us: u64) -> String {
    let s = us / 1_000_000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Cut `text` to fit `width`, ending in "…" when shortened.
fn ellipsize(f: &Fonts, text: &str, size: f32, width: f32) -> String {
    if f.text_width(text, size) <= width {
        return text.into();
    }
    let mut out: String = text.into();
    while !out.is_empty() && f.text_width(&format!("{out}…"), size) > width {
        out.pop();
    }
    format!("{}…", out.trim_end())
}

/// Antialiased filled triangle (4x4 supersampling).
fn triangle(img: &mut RgbaImage, p: [(f32, f32); 3], c: [u8; 3]) {
    let edge = |a: (f32, f32), b: (f32, f32), x: f32, y: f32| (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0);
    let area = edge(p[0], p[1], p[2].0, p[2].1);
    let (x0, x1) = (p.iter().map(|q| q.0).fold(f32::MAX, f32::min), p.iter().map(|q| q.0).fold(f32::MIN, f32::max));
    let (y0, y1) = (p.iter().map(|q| q.1).fold(f32::MAX, f32::min), p.iter().map(|q| q.1).fold(f32::MIN, f32::max));
    for y in y0.floor() as i32..y1.ceil() as i32 {
        for x in x0.floor() as i32..x1.ceil() as i32 {
            let mut hits = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let (px, py) = (x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0);
                    let w = [edge(p[0], p[1], px, py), edge(p[1], p[2], px, py), edge(p[2], p[0], px, py)];
                    if w.iter().all(|&v| v * area >= 0.0) {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                blend(img, x, y, c, hits as f32 / 16.0);
            }
        }
    }
}

fn draw_rounded_image(img: &mut RgbaImage, src: &RgbaImage, x0: i32, y0: i32, r: f32) {
    let (w, h) = (src.width() as f32, src.height() as f32);
    for (sx, sy, p) in src.enumerate_pixels() {
        let (px, py) = (sx as f32 + 0.5, sy as f32 + 0.5);
        let (cx, cy) = (px.clamp(r, w - r), py.clamp(r, h - r));
        let a = (r - ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() + 0.5).clamp(0.0, 1.0) * p.0[3] as f32 / 255.0;
        if a > 0.0 {
            blend(img, x0 + sx as i32, y0 + sy as i32, [p.0[0], p.0[1], p.0[2]], a);
        }
    }
}

/// Cover art scaled for the strip; the last image is cached so redraws don't decode it again.
fn cover(path: &str) -> Option<RgbaImage> {
    static CACHE: Mutex<Option<(String, Option<RgbaImage>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_none_or(|(p, _)| p != path) {
        let img = image::ImageReader::open(path)
            .ok()
            .and_then(|r| r.with_guessed_format().ok())
            .and_then(|r| r.decode().ok())
            .map(|i| i.resize_to_fill(ART as u32, ART as u32, FilterType::Triangle).to_rgba8());
        *cache = Some((path.into(), img));
    }
    cache.as_ref().and_then(|(_, img)| img.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::ContextWindow;

    #[test]
    fn every_screen_highlights_its_own_dot() {
        let mut cfg = NexusConfig::default();
        cfg.button_screens.push(cfg.button_screens[0].clone());
        let screens = [
            NexusScreen::Custom(0),
            NexusScreen::Custom(1),
            NexusScreen::BuiltIn(NexusMode::Sysinfo),
            NexusScreen::BuiltIn(NexusMode::Clock),
            NexusScreen::BuiltIn(NexusMode::Media),
            NexusScreen::BuiltIn(NexusMode::Gaming),
            NexusScreen::BuiltIn(NexusMode::Call),
            NexusScreen::BuiltIn(NexusMode::Agents),
        ];
        let first = WIDTH as i32 / 2 - (screens.len() as i32 - 1) * PAGE_DOT_STEP / 2;
        for (active, screen) in screens.into_iter().enumerate() {
            let img = render(&cfg, screen, 0, None, &Telemetry::default(), false);
            let row = HEIGHT - 3;
            for index in 0..screens.len() {
                let x = (first + index as i32 * PAGE_DOT_STEP) as u32;
                let expected = if index == active { ACCENT } else { PAGE_DOT_DIM };
                assert_eq!(img.get_pixel(x, row).0[..3], expected, "{screen:?}, dot {index}");
            }
        }
    }

    #[test]
    fn hidden_screens_are_omitted_from_the_dots() {
        let mut cfg = NexusConfig::default();
        cfg.button_screens.push(cfg.button_screens[0].clone());
        cfg.set_visible(NexusScreen::Custom(1), false);
        cfg.set_visible(NexusScreen::BuiltIn(NexusMode::Clock), false);
        let img = render(&cfg, NexusScreen::BuiltIn(NexusMode::Media), 0, None, &Telemetry::default(), false);
        let row = HEIGHT - 3;
        // Media is the third of six visible screens.
        let media = WIDTH as i32 / 2 - 5 * PAGE_DOT_STEP / 2 + 2 * PAGE_DOT_STEP;
        assert_eq!(img.get_pixel(media as u32, row).0[..3], ACCENT);
        assert_eq!(
            (1..WIDTH)
                .filter(|&x| {
                    let pixel = img.get_pixel(x, row).0;
                    pixel[..3] == PAGE_DOT_DIM && img.get_pixel(x - 1, row).0[..3] != PAGE_DOT_DIM
                })
                .count(),
            5
        );
    }

    #[test]
    fn touch_maps_to_buttons() {
        assert_eq!(button_at(0, 4), Some(0));
        assert_eq!(button_at(639, 4), Some(3));
        assert_eq!(button_at(320, 4), Some(2));
        assert_eq!(button_at(5000, 4), Some(3));
        assert_eq!(button_at(10, 0), None);
    }

    #[test]
    fn touch_maps_to_media_controls() {
        assert_eq!(media_control_at(0), None);
        assert_eq!(media_control_at(300), None);
        assert_eq!(media_control_at(CONTROLS_X0 as u16 + 5), Some(0));
        assert_eq!(media_control_at(639), Some(4));
        let middle = CONTROLS_X0 + 2 * (CONTROL_W + GAP) + CONTROL_W / 2;
        assert_eq!(media_control_at(middle as u16), Some(2));
    }

    #[test]
    fn tiny_shapes_do_not_panic() {
        let mut img = solid(WIDTH, HEIGHT, [0, 0, 0]);
        for w in 0..4 {
            rounded_rect(&mut img, 10, 38, 10 + w, 41, 1.5, [255, 255, 255]);
        }
        rounded_rect(&mut img, 10, 10, 5, 5, 3.0, [255, 255, 255]);
    }

    #[test]
    fn media_renders_at_every_position() {
        let cfg = NexusConfig::default();
        for pos in [0, 1, 300_000, 1_000_000, 199_000_000, 200_000_000, 250_000_000] {
            let np = NowPlaying {
                title: "t".into(),
                length_us: Some(200_000_000),
                position_us: pos,
                rate: 1.0,
                ..Default::default()
            };
            let t = Telemetry { now_playing: Some(np), ..Default::default() };
            render(&cfg, NexusScreen::BuiltIn(NexusMode::Media), 0, None, &t, false);
        }
    }

    #[test]
    fn game_stats_render_with_and_without_a_game() {
        let cfg = NexusConfig { game_metrics: GameMetric::ALL.to_vec(), ..Default::default() };
        let mut t = Telemetry::default();
        render(&cfg, NexusScreen::BuiltIn(NexusMode::Gaming), 0, None, &t, false);
        t.game = Some(crate::gamestats::GameStats { fps: 143.7, low1: 97.2, stutters: 3, ..Default::default() });
        t.system.gpu_hotspot = Some(101.0);
        render(&cfg, NexusScreen::BuiltIn(NexusMode::Gaming), 0, None, &t, true);
        assert_eq!(game_value(GameMetric::Fps, &t, false).0, "144");
        assert_eq!(game_value(GameMetric::GpuHotspot, &t, false).1, AMBER);
        assert_eq!(game_value(GameMetric::CpuTemp, &t, false), ("--".into(), DIM));
        let empty = NexusConfig { game_metrics: vec![], ..cfg };
        render(&empty, NexusScreen::BuiltIn(NexusMode::Gaming), 0, None, &t, false);
    }

    #[test]
    fn call_controls() {
        assert_eq!(call_control_at(0), None);
        assert_eq!(call_control_at(CALL_X0 as u16), Some(0));
        assert_eq!(call_control_at(639), Some(DISCORD_ACTIONS.len() - 1));
        let cfg = NexusConfig::default();
        let mut t = Telemetry::default();
        render(&cfg, NexusScreen::BuiltIn(NexusMode::Call), 0, None, &t, false);
        t.discord = DiscordState {
            connected: true,
            in_call: true,
            call_name: "General".into(),
            mute: true,
            ..Default::default()
        };
        render(&cfg, NexusScreen::BuiltIn(NexusMode::Call), 0, Some(0), &t, false);
        assert!(discord_active(&t.discord, "mute"));
        assert!(!discord_active(&t.discord, "deafen"));
    }

    fn agent(terminal: &str, status: AgentStatus) -> Agent {
        Agent { terminal: terminal.into(), name: terminal.into(), app: "codex".into(), status, ..Default::default() }
    }

    fn usage_provider() -> UsageProvider {
        UsageProvider {
            name: "Claude".into(),
            windows: vec![
                crate::telemetry::UsageWindow { label: "5h".into(), used_percent: 4.0, resets_at: None },
                crate::telemetry::UsageWindow { label: "Wk".into(), used_percent: 93.0, resets_at: None },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn agent_tiles_put_waiting_first_then_working_then_idle() {
        let mut state = AgentsState {
            agents: vec![
                agent("t1", AgentStatus::Idle),
                agent("t2", AgentStatus::Working),
                agent("t3", AgentStatus::Blocked),
            ],
            usage: vec![usage_provider()],
            ..Default::default()
        };
        let order = |state: &AgentsState| {
            agent_tiles(state).iter().filter_map(|t| t.agent).map(|a| a.terminal.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&state), ["t3", "t2", "t1"]);
        // herdr's order within a status; a finished turn waits for the person too.
        state.agents = vec![
            agent("t1", AgentStatus::Working),
            agent("t2", AgentStatus::Idle),
            agent("t3", AgentStatus::Done),
            agent("t4", AgentStatus::Working),
        ];
        assert_eq!(order(&state), ["t3", "t1", "t4", "t2"]);

        state.agents = vec![agent("t1", AgentStatus::Idle), agent("t2", AgentStatus::Blocked)];
        let tiles = agent_tiles(&state);
        assert!(tiles.last().unwrap().x1 < USAGE_X0);
        assert_eq!(agent_control_at(0, &state), Some(0));
        assert_eq!(agent_control_at(tiles[1].x0 as u16 + 5, &state), Some(1));
        assert_eq!(agent_control_at(630, &state), None);

        state.agents = (0..9)
            .map(|i| agent(&format!("t{i}"), if i == 7 { AgentStatus::Blocked } else { AgentStatus::Idle }))
            .collect();
        let tiles = agent_tiles(&state);
        assert_eq!(tiles.len(), 4);
        assert_eq!(tiles[0].agent.unwrap().terminal, "t7");
        assert!(tiles[3].agent.is_none());
        assert_eq!(tiles[3].more.len(), 6);

        state.usage.clear();
        assert!(agent_tiles(&state).len() > 4);
        assert_eq!(agent_control_at(639, &state), Some(agent_tiles(&state).len() - 1));
    }

    #[test]
    fn agents_screen_renders_every_state() {
        let cfg = NexusConfig::default();
        let screen = NexusScreen::BuiltIn(NexusMode::Agents);
        let mut t = Telemetry::default();
        render(&cfg, screen, 0, None, &t, false);
        t.agents.status = "herdr isn't running".into();
        t.agents.usage = vec![
            usage_provider(),
            UsageProvider { name: "Codex".into(), error: Some("Log in".into()), ..Default::default() },
        ];
        render(&cfg, screen, 0, None, &t, false);
        for n in [1, 3, 4, 12] {
            t.agents.agents = (0..n)
                .map(|i| Agent {
                    machine: (i == 1).then(|| "server".into()),
                    context: (i < 2).then_some(ContextWindow { used: 41_000, size: 1_000_000 }),
                    ..agent(&format!("a-very-long-agent-name-{i}"), [AgentStatus::Working, AgentStatus::Done][i % 2])
                })
                .collect();
            render(&cfg, screen, 0, Some(0), &t, false);
        }
        assert_eq!(app_name("claude-code"), "Claude");
        assert_eq!(app_name("pi"), "Pi");
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(187_000_000), "3:07");
        assert_eq!(fmt_duration(3_765_000_000), "1:02:45");
    }
}
