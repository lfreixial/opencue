//! OpenCUE control app. Talks to the daemon over IPC; all previews use the daemon's own renderers.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use image::RgbaImage;
use opencue_core::config::{
    Action, ChannelCooling, Config, DISCORD_ACTIONS, Effect, FanMode, GameMetric, LcdMode, Lighting, NexusButton,
    NexusButtonScreen, NexusMode, NexusPage, NexusScreen, Preset, STRIMER_ATX, STRIMER_GPU, Sensor, format_color,
    media_dir, parse_color,
};
use opencue_core::cooling::curve;
use opencue_core::gamestats::{self, MangoHudStatus};
use opencue_core::ipc::{Client, Request, Response};
use opencue_core::lighting::{self, hsv};
use opencue_core::render::{self, fmt_temp, lcd::Frame};
use opencue_core::telemetry::{CoolingHistory, Telemetry};
use slint::{
    Color, ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel,
};

mod cooling_history;
mod screenshot;
mod tray;
mod update;

#[cfg(test)]
mod ambilight_tests;

slint::include_modules!();

const CHANNELS: [&str; 7] = ["pump", "fan1", "fan2", "fan3", "fan4", "fan5", "fan6"];
const ACTIONS: [&str; 10] = [
    "Do nothing",
    "Key combination",
    "Media key",
    "Run command",
    "Open website",
    "Type text",
    "Switch profile",
    "Change Nexus page",
    "Cycle LCD screen",
    "Discord call",
];
const MEDIA: [(&str, &str); 10] = [
    ("play_pause", "Play / Pause"),
    ("next", "Next track"),
    ("previous", "Previous track"),
    ("forward", "Forward 10 s"),
    ("rewind", "Rewind 10 s"),
    ("stop", "Stop"),
    ("switch_player", "Switch media player"),
    ("volume_up", "Volume up"),
    ("volume_down", "Volume down"),
    ("mute", "Mute"),
];

struct LcdAnim {
    key: String,
    frames: Vec<Frame>,
    index: usize,
}

struct App {
    cfg: Config,
    tel: Telemetry,
    connected: bool,
    seen_rev: Option<u64>,
    last_edit: Instant,
    /// The lighting preview's effect clock (the daemon's, while connected).
    clock: lighting::EffectClock,
    /// Width / height of the curve editor's graph area.
    curve_aspect: f32,
    cooling_history: Option<CoolingHistory>,
    cooling_history_visible: Arc<AtomicBool>,
    lcd_anim: Option<LcdAnim>,
    lcd_loading: Option<String>,
    curve_points: Rc<VecModel<CurvePoint>>,
    leds: Rc<VecModel<Color>>,
    ambilight_devices: Rc<VecModel<AmbilightDevice>>,
    ambilight_preview_visible: Arc<AtomicBool>,
    ambilight_image_sequence: Option<u64>,
    tx: mpsc::Sender<Request>,
    /// The newer release found by the last update check.
    release: Option<update::Release>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static GUI: RefCell<Option<Gui>> = const { RefCell::new(None) };
}

struct Gui {
    ui: AppWindow,
    _timers: [Timer; 3],
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> T {
    APP.with(|a| f(a.borrow_mut().as_mut().expect("app initialised")))
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn to_color(hex: &str) -> Color {
    let [r, g, b] = parse_color(hex);
    Color::from_rgb_u8(r, g, b)
}

fn from_color(c: Color) -> String {
    format_color([c.red(), c.green(), c.blue()])
}

fn strings(items: impl IntoIterator<Item = impl AsRef<str>>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(ss).collect::<Vec<_>>()))
}

fn to_image(img: &RgbaImage) -> slint::Image {
    slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

fn sensor_index(s: Sensor) -> i32 {
    match s {
        Sensor::Liquid => 0,
        Sensor::Cpu => 1,
        Sensor::Gpu => 2,
    }
}

fn sensor_from(i: i32) -> Sensor {
    match i {
        1 => Sensor::Cpu,
        2 => Sensor::Gpu,
        _ => Sensor::Liquid,
    }
}

fn temp_range(s: Sensor) -> (f32, f32) {
    match s {
        Sensor::Liquid => (20.0, 60.0),
        _ => (20.0, 100.0),
    }
}

fn color_count(e: Effect) -> i32 {
    match e {
        Effect::Off | Effect::Rainbow | Effect::RainbowWave | Effect::Ambilight => 0,
        e if e.strimer_only() => 0, // unless the zone picks its own (see sync_lighting)
        Effect::Static => 1,
        _ => 2,
    }
}

/// Replace a model's rows in place (keeps elements alive, so a drag in progress isn't interrupted).
fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

// ------------------------------------------------------------------------------- daemon link

/// Sends requests to the daemon on a background thread, coalescing bursts of config updates
/// (e.g. while dragging a slider) so only the latest one is sent.
fn spawn_sender() -> mpsc::Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    thread::spawn(move || {
        let mut client: Option<Client> = None;
        while let Ok(mut req) = rx.recv() {
            while let Ok(next) = rx.try_recv() {
                if matches!(req, Request::SetConfig(_)) && matches!(next, Request::SetConfig(_)) {
                    req = next;
                } else {
                    send(&mut client, &req);
                    req = next;
                }
            }
            send(&mut client, &req);
        }
    });
    tx
}

fn send(client: &mut Option<Client>, req: &Request) {
    for _ in 0..2 {
        if client.is_none() {
            *client = Client::connect().ok();
        }
        let Some(c) = client.as_mut() else { return };
        match c.request(req) {
            Ok(Response::Error(e)) => {
                log::warn!("daemon: {e}");
                return;
            }
            Ok(_) => return,
            Err(_) => *client = None,
        }
    }
}

/// Polls telemetry once a second (and the config when the daemon reports it changed).
fn spawn_poller(ui: slint::Weak<AppWindow>) {
    let (preview_visible, history_visible) =
        with_app(|app| (app.ambilight_preview_visible.clone(), app.cooling_history_visible.clone()));
    thread::spawn(move || {
        let mut client: Option<Client> = None;
        let mut last_rev: Option<u64> = None;
        let mut next_telemetry = Instant::now();
        let mut next_history = next_telemetry;
        let mut preview_sequence = u64::MAX;
        loop {
            if client.is_none() {
                client = Client::connect().ok();
                last_rev = None;
            }
            let started = Instant::now();
            if started >= next_telemetry {
                next_telemetry = started + Duration::from_secs(1);
                let mut tel = None;
                let mut cfg = None;
                if let Some(c) = client.as_mut() {
                    match c.request(&Request::Telemetry) {
                        Ok(Response::Telemetry(t)) => {
                            if last_rev != Some(t.config_rev)
                                && let Ok(Response::Config(c2)) = c.request(&Request::GetConfig)
                            {
                                cfg = Some(*c2);
                                last_rev = Some(t.config_rev);
                            }
                            tel = Some(*t);
                        }
                        _ => {
                            client = None;
                            preview_sequence = u64::MAX;
                        }
                    }
                }
                let connected = tel.is_some();
                let _ = ui.upgrade_in_event_loop(move |ui| on_poll(&ui, connected, tel, cfg));
                if !connected || !history_visible.load(Ordering::Relaxed) {
                    next_history = started;
                } else if started >= next_history
                    && let Some(c) = client.as_mut()
                {
                    next_history = started + Duration::from_secs(4);
                    let history = match c.request(&Request::CoolingHistory) {
                        Ok(Response::CoolingHistory(history)) => Ok(history),
                        Ok(Response::Error(_)) => Err("Cooling history requires a newer OpenCUE daemon."),
                        _ => {
                            client = None;
                            Err("Couldn’t load cooling history.")
                        }
                    };
                    let _ = ui.upgrade_in_event_loop(move |ui| match history {
                        Ok(history) => {
                            with_app(|app| app.cooling_history = Some(history));
                            sync_cooling_history(&ui);
                            ui.set_history_status("".into());
                        }
                        Err(message) => {
                            with_app(|app| app.cooling_history = None);
                            sync_cooling_history(&ui);
                            ui.set_history_status(ss(message));
                        }
                    });
                }
            }
            let preview = preview_visible.load(Ordering::Relaxed);
            if preview && let Some(c) = client.as_mut() {
                match c.request(&Request::AmbilightPreview(preview_sequence)) {
                    Ok(Response::AmbilightPreview(Some(state))) => {
                        preview_sequence = state.sequence;
                        let _ = ui.upgrade_in_event_loop(move |ui| {
                            with_app(|app| app.tel.ambilight = *state);
                            sync_ambilight(&ui);
                        });
                    }
                    Ok(_) => (),
                    Err(_) => {
                        client = None;
                        preview_sequence = u64::MAX;
                    }
                }
            }
            // Only the small preview feed runs at 15 Hz; sensors and the rest of the UI stay at 1 Hz.
            let interval = Duration::from_millis(if preview { 67 } else { 100 });
            thread::sleep(interval.saturating_sub(started.elapsed()));
        }
    });
}

fn on_poll(ui: &AppWindow, connected: bool, tel: Option<Telemetry>, cfg: Option<Config>) {
    let disconnected = ui.get_connected() && !connected;
    let reload = with_app(|app| {
        let was = app.connected;
        app.connected = connected;
        if was && !connected {
            app.cooling_history = None;
        }
        if let Some(mut t) = tel {
            if t.ambilight.active && t.ambilight.frame.is_none() && app.tel.ambilight.frame.is_some() {
                // This sequence describes the retained pixels, until the preview feed replaces them.
                t.ambilight.sequence = app.tel.ambilight.sequence;
                t.ambilight.frame = app.tel.ambilight.frame.take();
            }
            app.tel = t;
        }
        // Adopt the daemon's config unless the user is mid-edit (our own pending change wins).
        match cfg {
            Some(c) if app.last_edit.elapsed() > Duration::from_millis(1500) || !was => {
                let changed = c != app.cfg;
                app.cfg = c;
                app.seen_rev = Some(app.tel.config_rev);
                changed
            }
            _ => false,
        }
    });
    ui.set_connected(connected);
    if disconnected {
        sync_cooling_history(ui);
        ui.set_history_status(ss("Loading readings…"));
    }
    if reload {
        sync_all(ui);
    }
    sync_dashboard(ui);
    sync_cooling_live(ui);
}

/// Store a changed config: send it to the daemon, or save it directly if the daemon is down.
fn commit(app: &mut App) {
    app.last_edit = Instant::now();
    app.cfg = std::mem::take(&mut app.cfg).normalize();
    if app.connected {
        let _ = app.tx.send(Request::SetConfig(Box::new(app.cfg.clone())));
    } else if let Err(e) = app.cfg.save() {
        log::error!("cannot save config: {e}");
    }
}

// ------------------------------------------------------------------------------- sync to UI

fn sync_all(ui: &AppWindow) {
    sync_profiles(ui);
    sync_dashboard(ui);
    sync_cooling(ui);
    sync_lighting(ui);
    sync_lcd(ui);
    sync_nexus(ui);
    sync_settings(ui);
}

fn sync_profiles(ui: &AppWindow) {
    with_app(|app| {
        let names: Vec<&String> = app.cfg.profiles.keys().collect();
        let idx = names.iter().position(|n| **n == app.cfg.active_profile).unwrap_or(0);
        ui.set_profiles(strings(names));
        ui.set_profile_index(idx as i32);
    });
}

fn sync_dashboard(ui: &AppWindow) {
    with_app(|app| {
        let t = &app.tel;
        let f = app.cfg.settings.fahrenheit;
        ui.set_liquid_text(ss(fmt_temp(t.liquid_temp, f)));
        ui.set_cpu_text(ss(fmt_temp(t.system.cpu_temp, f)));
        ui.set_gpu_text(ss(fmt_temp(t.system.gpu_temp, f)));
        let load = |l: Option<f32>, name: &str| match l {
            Some(l) => format!("{l:.0}% · {name}"),
            None => name.to_string(),
        };
        ui.set_cpu_sub(ss(load(t.system.cpu_load, &t.system.cpu_name)));
        ui.set_gpu_sub(ss(load(t.system.gpu_load, &t.system.gpu_name)));
        ui.set_pump_text(ss(t.pump_rpm().map(|r| format!("Pump {r} RPM")).unwrap_or_else(|| "Pump —".into())));
        ui.set_emergency(t.emergency);
        let channels: Vec<ChannelInfo> = CHANNELS
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let st = t.channels.get(*id);
                ChannelInfo {
                    id: ss(id),
                    name: ss(if i == 0 { "Pump".to_string() } else { format!("Fan {i}") }),
                    rpm: ss(st.and_then(|s| s.rpm).map_or("—".into(), |r| r.to_string())),
                    duty: st.and_then(|s| s.duty).unwrap_or(0) as i32,
                    connected: st.is_some(),
                }
            })
            .collect();
        ui.set_channels(ModelRc::new(VecModel::from(channels)));
        let devices: Vec<DeviceRow> = t
            .devices
            .iter()
            .map(|d| DeviceRow {
                name: ss(&d.name),
                detail: ss(match d.firmware.as_str() {
                    "?" | "-" | "" => String::new(),
                    fw => format!("firmware {fw}"),
                }),
                status: ss(d.error.clone().unwrap_or_default()),
                ok: d.error.is_none(),
            })
            .collect();
        ui.set_devices(ModelRc::new(VecModel::from(devices)));
        let n = t.devices.iter().filter(|d| d.error.is_none()).count();
        ui.set_status_text(ss(if app.connected {
            format!("{n} device(s) active")
        } else {
            "systemctl --user start opencue".into()
        }));
        ui.set_lcd_present(t.devices.iter().any(|d| d.kind == opencue_core::devices::Kind::LcdCap));
        ui.set_nexus_present(t.devices.iter().any(|d| d.kind == opencue_core::devices::Kind::Nexus));
        let d = &t.discord;
        ui.set_discord_connected(d.connected);
        ui.set_discord_status(ss(match (d.connected, d.in_call) {
            (true, true) => format!("Connected · in {}", d.call_name),
            (true, false) => "Connected · not in a call".to_string(),
            (false, _) if !app.connected => "OpenCUE service is not running".to_string(),
            (false, _) => d.status.clone(),
        }));
        ui.set_discord_has_app(opencue_core::discord::load_credentials().is_some());
        ui.set_agents_status(ss(agents_summary(app.connected, &t.agents)));
    });
    sync_zones(ui);
    sync_ambilight(ui);
}

/// One line about the agents screen for the app: what herdr reported, or why nothing is shown.
fn agents_summary(connected: bool, a: &opencue_core::telemetry::AgentsState) -> String {
    use opencue_core::telemetry::AgentStatus;
    if !connected {
        return "OpenCUE service is not running".into();
    }
    if !a.status.is_empty() {
        return a.status.clone();
    }
    if a.agents.is_empty() {
        return if a.usage.is_empty() {
            "Updates while the NEXUS shows this screen".into()
        } else {
            "No agents running in herdr".into()
        };
    }
    let mut parts = vec![format!("{} agent{}", a.agents.len(), if a.agents.len() == 1 { "" } else { "s" })];
    for s in [AgentStatus::Blocked, AgentStatus::Done, AgentStatus::Working] {
        let n = a.agents.iter().filter(|x| x.status == s).count();
        if n > 0 {
            parts.push(format!("{n} {}", s.label().to_lowercase()));
        }
    }
    parts.join(" · ")
}

/// Lighting zones follow what the daemon discovered. Linked Strimer cables are one zone.
fn sync_zones(ui: &AppWindow) {
    with_app(|app| {
        let linked = app.cfg.profile().strimer_linked;
        let mut zones = vec![Zone { id: ss("*"), name: ss("All devices") }];
        zones.extend(app.tel.zones.iter().filter(|z| !(linked && z.id == STRIMER_GPU)).map(|z| Zone {
            id: ss(&z.id),
            name: ss(if linked && z.id == STRIMER_ATX { "Strimer (both cables)" } else { &z.name }),
        }));
        let current: Vec<Zone> = ui.get_zones().iter().collect();
        if current != zones {
            let selected = current.get(ui.get_selected_zone().max(0) as usize).map(|z| z.id.to_string());
            // Keep the same zone selected; a GPU cable that was just linked becomes the pair.
            let selected = selected.map(|id| if linked && id == STRIMER_GPU { STRIMER_ATX.to_string() } else { id });
            let index = selected.and_then(|id| zones.iter().position(|z| z.id == id.as_str())).unwrap_or(0);
            ui.set_zones(ModelRc::new(VecModel::from(zones)));
            ui.set_selected_zone(index as i32);
        }
    });
}

fn sync_ambilight(ui: &AppWindow) {
    with_app(|app| {
        let p = app.cfg.profile();
        let capture = &app.tel.ambilight;
        ui.set_ambilight_active(app.connected && capture.active);
        ui.set_ambilight_status(ss(&capture.status));
        ui.set_ambilight_has_frame(app.connected && capture.frame.is_some());
        if app.ambilight_image_sequence != Some(capture.sequence)
            && ui.get_page() == 2
            && ui.get_uses_ambilight()
            && let Some(frame) = capture
                .frame
                .as_ref()
                .filter(|f| f.pixels.len() == opencue_core::ambilight::WIDTH * opencue_core::ambilight::HEIGHT)
        {
            let rgba: Vec<u8> = frame.pixels.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
            if let Some(image) =
                RgbaImage::from_raw(opencue_core::ambilight::WIDTH as u32, opencue_core::ambilight::HEIGHT as u32, rgba)
            {
                ui.set_ambilight_image(to_image(&image));
                app.ambilight_image_sequence = Some(capture.sequence);
            }
        }
        ui.set_ambilight_size(p.ambilight.sample_size * 100.0);
        let devices = app
            .tel
            .zones
            .iter()
            .map(|z| {
                let position = p.ambilight.position(&z.id);
                let cfg = p.lighting_for(&z.id);
                let enabled = cfg.effect == Effect::Ambilight;
                let [r, g, b] =
                    capture.frame.as_ref().map_or([0, 200, 255], |f| f.sample(&p.ambilight, &z.id, cfg.brightness));
                let name = if z.id == "mm700" { "MM700" } else { z.name.split(" · ").next().unwrap_or(&z.name) };
                AmbilightDevice {
                    id: ss(&z.id),
                    name: ss(name),
                    px: position.x,
                    py: position.y,
                    tint: Color::from_rgb_u8(r, g, b),
                    enabled,
                }
            })
            .collect();
        update_model(&app.ambilight_devices, devices);
    });
}

fn selected_channel(ui: &AppWindow) -> &'static str {
    CHANNELS[(ui.get_selected_channel().max(0) as usize).min(CHANNELS.len() - 1)]
}

fn sync_cooling_history(ui: &AppWindow) {
    with_app(|app| {
        let empty = CoolingHistory::default();
        let history = app.cooling_history.as_ref().unwrap_or(&empty);
        cooling_history::sync(ui, history, selected_channel(ui), app.cfg.settings.fahrenheit);
    });
}

fn sync_cooling(ui: &AppWindow) {
    let ch = selected_channel(ui);
    with_app(|app| {
        let c = app.cfg.profile().cooling_for(ch);
        let pump = ch == "pump";
        ui.set_is_pump(pump);
        ui.set_channel_title(ss(if pump { "PUMP".into() } else { format!("FAN {}", &ch[3..]) }));
        ui.set_fan_mode(match (c.mode, c.preset) {
            (FanMode::Fixed, _) => 4,
            (FanMode::Custom, _) => 5,
            (_, Preset::Quiet) => 0,
            (_, Preset::Balanced) => 1,
            (_, Preset::Performance) => 2,
            (_, Preset::Max) => 3,
        });
        ui.set_fan_sensor(sensor_index(c.sensor));
        ui.set_fixed_duty(c.fixed as f32);
        let (lo, hi) = temp_range(c.sensor);
        ui.set_t_min(lo);
        ui.set_t_max(hi);
        let pts = display_points(&c, pump, lo, hi);
        // Path coordinates: x spans 0..1000*aspect, y spans 0..1000 (top = 100%).
        let w = 1000.0 * app.curve_aspect;
        let y = |d: f32| 1000.0 - d * 10.0;
        let mut line = format!("M 0 {:.1}", y(pts[0].1));
        for (t, d) in &pts {
            line += &format!(" L {:.1} {:.1}", (t - lo) / (hi - lo) * w, y(*d));
        }
        line += &format!(" L {w:.1} {:.1}", y(pts.last().unwrap().1));
        ui.set_curve_fill(ss(format!("{line} L {w:.1} 1000 L 0 1000 Z")));
        ui.set_curve_path(ss(line));
        let handles: Vec<CurvePoint> = if matches!(c.mode, FanMode::Fixed) {
            Vec::new()
        } else {
            pts.iter().map(|&(t, d)| CurvePoint { t, d }).collect()
        };
        update_model(&app.curve_points, handles);
    });
    sync_cooling_live(ui);
}

/// The curve as drawn: clamped into the visible temperature range.
fn display_points(c: &ChannelCooling, pump: bool, lo: f32, hi: f32) -> Vec<(f32, f32)> {
    let mut pts: Vec<(f32, f32)> =
        curve(c, pump).into_iter().map(|(t, d)| (t.clamp(lo, hi), d.clamp(0.0, 100.0))).collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|a, b| a.0 == b.0 && a.0 == lo);
    if pts.is_empty() {
        pts.push((lo, 100.0));
    }
    pts
}

fn sync_cooling_live(ui: &AppWindow) {
    let ch = selected_channel(ui);
    with_app(|app| {
        let c = app.cfg.profile().cooling_for(ch);
        let temp = match c.sensor {
            Sensor::Liquid => app.tel.liquid_temp,
            Sensor::Cpu => app.tel.system.cpu_temp,
            Sensor::Gpu => app.tel.system.gpu_temp,
        };
        ui.set_current_temp(if matches!(c.mode, FanMode::Fixed) { -100.0 } else { temp.unwrap_or(-100.0) });
    });
}

fn zone_id(ui: &AppWindow) -> String {
    ui.get_zones()
        .row_data(ui.get_selected_zone().max(0) as usize)
        .map(|z| z.id.to_string())
        .unwrap_or_else(|| "*".into())
}

fn sync_lighting(ui: &AppWindow) {
    let zone = zone_id(ui);
    with_app(|app| {
        let p = app.cfg.profile();
        let l = p.lighting_for(&zone);
        ui.set_zone_custom(p.lighting.contains_key(&zone));
        let effects = Effect::for_zone(&zone);
        ui.set_effect_names(strings(effects.iter().map(|e| e.label())));
        ui.set_effect_index(effects.iter().position(|e| *e == l.effect).unwrap_or(0) as i32);
        ui.set_strimer_effect(l.effect.strimer_only());
        ui.set_color1(to_color(l.colors.first().map_or("#ffffff", |s| s)));
        ui.set_color2(to_color(l.colors.get(1).map_or("#000000", |s| s)));
        let own = l.effect.strimer_only() && l.own_colors;
        ui.set_color_count(if own { 2 } else { color_count(l.effect) });
        ui.set_follow_colors(!l.own_colors);
        ui.set_is_strimer(zone.starts_with("strimer:"));
        ui.set_strimer_linked(p.strimer_linked);
        ui.set_uses_sensor(l.effect == Effect::Temperature);
        ui.set_uses_ambilight(l.effect == Effect::Ambilight);
        ui.set_speed(l.speed as f32);
        ui.set_brightness(l.brightness as f32);
        ui.set_reverse(l.reverse);
        ui.set_light_sensor(sensor_index(l.sensor));
    });
    sync_ambilight(ui);
}

fn sync_lcd(ui: &AppWindow) {
    with_app(|app| {
        let l = &app.cfg.profile().lcd;
        ui.set_lcd_modes(strings(LcdMode::ALL.iter().map(|m| m.label())));
        ui.set_lcd_mode(LcdMode::ALL.iter().position(|m| *m == l.mode).unwrap_or(0) as i32);
        ui.set_lcd_image_name(ss(std::path::Path::new(&l.image).file_name().and_then(|n| n.to_str()).unwrap_or("")));
        ui.set_lcd_brightness(l.brightness as f32);
        ui.set_lcd_rotation(match l.rotation {
            90 => 1,
            180 => 2,
            270 => 3,
            _ => 0,
        });
        ui.set_lcd_cover(l.cover);
        ui.set_lcd_accent(to_color(&l.accent));
        ui.set_lcd_text(ss(&l.text));
    });
    refresh_lcd_preview(ui);
}

fn action_index(a: &Action) -> i32 {
    match a {
        Action::None => 0,
        Action::Keys(_) => 1,
        Action::Media(_) => 2,
        Action::Command(_) => 3,
        Action::Url(_) => 4,
        Action::Text(_) => 5,
        Action::Profile(_) => 6,
        Action::Page(_) => 7,
        Action::CycleLcd => 8,
        Action::Discord(_) => 9,
    }
}

fn action_value(a: &Action) -> String {
    match a {
        Action::Keys(v)
        | Action::Media(v)
        | Action::Command(v)
        | Action::Url(v)
        | Action::Text(v)
        | Action::Profile(v)
        | Action::Page(v)
        | Action::Discord(v) => v.clone(),
        Action::None | Action::CycleLcd => String::new(),
    }
}

/// Actions whose value is picked from a list: the field's label and the (value, label) choices.
fn action_choices(i: i32) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
    match i {
        2 => Some(("Media key", &MEDIA)),
        9 => Some(("Control", &DISCORD_ACTIONS)),
        _ => None,
    }
}

fn action_hint(i: i32) -> &'static str {
    match i {
        1 => "e.g. ctrl+shift+t, super+e, f5",
        3 => "e.g. spotify, or any shell command",
        4 => "https://…",
        5 => "Text to type",
        6 => "Profile name",
        7 => "next, prev, or a page number",
        _ => "",
    }
}

fn sync_game_stats(ui: &AppWindow, chosen: &[GameMetric]) {
    let (a, b) = GameMetric::ALL.split_at(GameMetric::ALL.len().div_ceil(2));
    let on =
        |half: &[GameMetric]| ModelRc::new(VecModel::from(half.iter().map(|m| chosen.contains(m)).collect::<Vec<_>>()));
    ui.set_game_metrics_a(strings(a.iter().map(|m| m.description())));
    ui.set_game_metrics_b(strings(b.iter().map(|m| m.description())));
    ui.set_game_metrics_a_on(on(a));
    ui.set_game_metrics_b_on(on(b));
    ui.set_game_metrics_count(ss(format!("{} OF {}", chosen.len(), GameMetric::MAX_SHOWN)));
    let status = gamestats::mangohud_status();
    ui.set_mangohud_status(ss(match status {
        // environment.d is only read at login.
        MangoHudStatus::Ready if std::env::var_os("MANGOHUD").is_none() => {
            "MangoHud is set up. Log out and back in to turn it on for every game.".into()
        }
        MangoHudStatus::Ready => "MangoHud is on for every Vulkan game.".into(),
        MangoHudStatus::NotSetUp => format!(
            "MangoHud is installed but not set up for OpenCUE. This adds a few lines to {} and sets MANGOHUD=1 in {}.",
            gamestats::mangohud_config().display(),
            gamestats::env_file().display()
        ),
        MangoHudStatus::NotInstalled => "MangoHud is not installed (sudo pacman -S mangohud lib32-mangohud).".into(),
    }));
    ui.set_mangohud_can_setup(status == MangoHudStatus::NotSetUp);
    ui.set_mangohud_ready(status == MangoHudStatus::Ready);
    ui.set_mangohud_overlay(gamestats::overlay_visible());
    // The full path: shortcuts don't search ~/.local/bin.
    ui.set_overlay_command(ss(format!("{} overlay toggle", daemon_exe().display())));
}

fn set_nexus_preview_screen(ui: &AppWindow, screen: NexusScreen) {
    match screen {
        NexusScreen::Custom(screen) => {
            ui.set_nexus_screen(screen as i32);
            ui.set_nexus_page(0);
            ui.set_nexus_mode(0);
        }
        NexusScreen::BuiltIn(mode) => {
            let index = NexusMode::BUILT_IN_SCREENS.iter().position(|&m| m == mode).unwrap();
            ui.set_nexus_mode(index as i32 + 1);
        }
    }
    ui.set_nexus_button(0);
}

fn select_nexus_screen(ui: &AppWindow, screen: NexusScreen) {
    set_nexus_preview_screen(ui, screen);
    with_app(|app| {
        if app.cfg.nexus.is_visible(screen) {
            if app.cfg.nexus.mode != screen.mode() {
                app.cfg.nexus.mode = screen.mode();
                commit(app);
            }
            let _ = app.tx.send(Request::ShowNexusScreen(screen));
        }
    });
    sync_nexus(ui);
}

fn select_nexus_page(ui: &AppWindow, page: usize) {
    let screen = ui.get_nexus_screen() as usize;
    with_app(|app| {
        if app.cfg.nexus.page(screen, page).is_some() {
            ui.set_nexus_page(page as i32);
            ui.set_nexus_button(0);
            if app.cfg.nexus.is_visible(NexusScreen::Custom(screen)) {
                let _ = app.tx.send(Request::ShowNexusPage { screen, page });
            }
        }
    });
    sync_nexus(ui);
}

fn sync_nexus(ui: &AppWindow) {
    with_app(|app| {
        let nx = &app.cfg.nexus;
        let visible = nx.visible_screens().count();
        let screens: Vec<_> = nx
            .screens()
            .map(|screen| {
                let label = match screen {
                    NexusScreen::Custom(i) => match nx.button_screens[i].name.as_str() {
                        "" => "Custom screen",
                        name => name,
                    },
                    NexusScreen::BuiltIn(mode) => match mode {
                        NexusMode::Buttons => "Buttons",
                        NexusMode::Sysinfo => "System info",
                        NexusMode::Clock => "Clock",
                        NexusMode::Media => "Now playing",
                        NexusMode::Gaming => "Game stats",
                        NexusMode::Call => "Call",
                        NexusMode::Agents => "AI agents",
                    },
                };
                let shown = nx.is_visible(screen);
                NexusScreenRow { title: ss(label), shown, can_toggle: !shown || visible > 1 }
            })
            .collect();
        ui.set_nexus_screens(ModelRc::from(Rc::new(VecModel::from(screens))));
        ui.set_nexus_custom_screen_count(nx.button_screens.len() as i32);
        sync_game_stats(ui, &nx.game_metrics);
        ui.set_nexus_brightness(nx.brightness as f32);
        let screen = (ui.get_nexus_screen().max(0) as usize).min(nx.button_screens.len() - 1);
        ui.set_nexus_screen(screen as i32);
        let custom = &nx.button_screens[screen];
        ui.set_nexus_pages(strings(custom.pages.iter().map(|page| page.name.as_str())));
        ui.set_nexus_can_remove_screen(nx.button_screens.len() > 1 && (custom.hidden || visible > 1));
        let page = (ui.get_nexus_page().max(0) as usize).min(custom.pages.len() - 1);
        ui.set_nexus_page(page as i32);
        let buttons = &custom.pages[page].buttons;
        ui.set_nexus_buttons(strings(
            buttons.iter().map(|b| if b.label.is_empty() { "(no label)".to_string() } else { b.label.clone() }),
        ));
        let bi = (ui.get_nexus_button().max(0) as usize).min(buttons.len().saturating_sub(1));
        ui.set_nexus_button(bi as i32);
        let b = buttons.get(bi).cloned().unwrap_or_default();
        ui.set_btn_label(ss(&b.label));
        ui.set_btn_color(to_color(&b.color));
        ui.set_btn_text_color(to_color(&b.text_color));
        ui.set_action_names(strings(ACTIONS));
        let ai = action_index(&b.action);
        ui.set_btn_action(ai);
        ui.set_btn_value(ss(action_value(&b.action)));
        ui.set_btn_value_hint(ss(action_hint(ai)));
        let choices = action_choices(ai);
        ui.set_btn_value_is_choice(choices.is_some());
        ui.set_btn_value_is_keys(ai == 1);
        if let Some((label, list)) = choices {
            ui.set_btn_choice_label(ss(label));
            ui.set_choice_names(strings(list.iter().map(|m| m.1)));
            ui.set_btn_choice_index(list.iter().position(|m| m.0 == action_value(&b.action)).unwrap_or(0) as i32);
        }
    });
    refresh_nexus_preview(ui);
}

fn sync_settings(ui: &AppWindow) {
    with_app(|app| {
        let s = &app.cfg.settings;
        ui.set_fahrenheit(s.fahrenheit);
        ui.set_restore_hw(s.restore_hardware_on_exit);
        ui.set_min_fan(s.min_fan_duty as f32);
        ui.set_crit_liquid(s.critical_liquid_temp);
        ui.set_crit_cpu(s.critical_cpu_temp);
        ui.set_check_updates(s.check_updates);
    });
}

// ------------------------------------------------------------------------------- updates

/// Ask GitHub for the latest release in the background, and show what it found.
fn check_for_update(ui: slint::Weak<AppWindow>) {
    if let Some(ui) = ui.upgrade() {
        ui.set_update_status("Checking for updates…".into());
    }
    thread::spawn(move || {
        let result = update::latest();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui.upgrade() else { return };
            if ui.get_updating() {
                return;
            }
            let current = env!("CARGO_PKG_VERSION");
            let release = match result {
                Ok(r) if update::is_newer(&r.version, current) => r,
                Ok(_) => {
                    ui.set_update_version("".into());
                    ui.set_update_status(ss(format!("You have the latest version ({current}).")));
                    return;
                }
                Err(e) => {
                    ui.set_update_status(ss(format!("Couldn't check for updates: {e:#}")));
                    return;
                }
            };
            let kind = update::install_kind();
            ui.set_update_version(ss(&release.version));
            ui.set_update_can_install(kind == update::Install::User);
            ui.set_update_status(ss(match kind {
                update::Install::User => format!("OpenCUE {} is available (you have {current}).", release.version),
                update::Install::Package => format!(
                    "OpenCUE {} is available (you have {current}). Update it with your package manager, for example yay or paru.",
                    release.version
                ),
                update::Install::Other => format!(
                    "OpenCUE {} is available (you have {current}). This copy isn't installed, so update it with git pull and ./install.sh.",
                    release.version
                ),
            }));
            with_app(|app| app.release = Some(release));
        });
    });
}

/// Download and install the newer release, then restart the app on it.
fn install_update(ui: &AppWindow) {
    let Some(release) = with_app(|app| app.release.clone()) else { return };
    ui.set_updating(true);
    ui.set_update_status(ss(format!("Downloading and installing OpenCUE {}…", release.version)));
    let w = ui.as_weak();
    thread::spawn(move || {
        let result = update::install(&release.version);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match result {
                Ok(()) => {
                    ui.set_update_status("Updated. Restarting OpenCUE…".into());
                    update::relaunch();
                    let _ = slint::quit_event_loop();
                }
                Err(e) => {
                    ui.set_updating(false);
                    ui.set_update_status(ss(format!("The update failed: {e:#}")));
                }
            }
        });
    });
}

// ------------------------------------------------------------------------------- previews

fn refresh_nexus_preview(ui: &AppWindow) {
    with_app(|app| {
        let nx = &app.cfg.nexus;
        let screen = match ui.get_nexus_mode() {
            0 => NexusScreen::Custom(ui.get_nexus_screen() as usize),
            i => NexusScreen::BuiltIn(NexusMode::BUILT_IN_SCREENS[i as usize - 1]),
        };
        ui.set_nexus_preview_shown(nx.is_visible(screen));
        let sel = (screen.mode() == NexusMode::Buttons).then(|| ui.get_nexus_button().max(0) as usize);
        let img =
            render::nexus::render(nx, screen, ui.get_nexus_page() as usize, sel, &app.tel, app.cfg.settings.fahrenheit);
        ui.set_nexus_image(to_image(&img));
    });
}

fn refresh_lcd_preview(ui: &AppWindow) {
    let weak = ui.as_weak();
    with_app(|app| {
        let lcd = app.cfg.profile().lcd.clone();
        if lcd.mode == LcdMode::Image && !lcd.image.is_empty() {
            let key = format!("{}|{}|{}", lcd.image, lcd.cover, lcd.background);
            if let Some(anim) = app.lcd_anim.as_mut().filter(|a| a.key == key) {
                if !anim.frames.is_empty() {
                    let f = &anim.frames[anim.index % anim.frames.len()];
                    ui.set_lcd_image(to_image(&f.image));
                }
                return;
            }
            if app.lcd_loading.as_deref() != Some(&key) {
                app.lcd_loading = Some(key.clone());
                thread::spawn(move || {
                    let frames = render::lcd::load_media(lcd.image.as_ref(), lcd.cover, parse_color(&lcd.background))
                        .unwrap_or_else(|e| {
                            log::error!("cannot load {}: {e:#}", lcd.image);
                            Vec::new()
                        });
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        with_app(|app| {
                            app.lcd_loading = None;
                            app.lcd_anim = Some(LcdAnim { key, frames, index: 0 });
                        });
                        refresh_lcd_preview(&ui);
                    });
                });
            }
            return;
        }
        app.lcd_anim = None;
        let img = render::lcd::render(&lcd, &app.tel, app.cfg.settings.fahrenheit);
        ui.set_lcd_image(to_image(&img));
    });
}

/// Drives the GIF preview at the GIF's own frame rate.
fn schedule_gif(ui: slint::Weak<AppWindow>) {
    let delay = with_app(|app| {
        let anim = app.lcd_anim.as_mut()?;
        if anim.frames.len() < 2 {
            return None;
        }
        anim.index = (anim.index + 1) % anim.frames.len();
        Some(anim.frames[anim.index].delay)
    });
    if let Some(ui) = ui.upgrade()
        && ui.get_page() == 3
        && delay.is_some()
    {
        refresh_lcd_preview(&ui);
    }
    let next = delay.unwrap_or(Duration::from_millis(250));
    Timer::single_shot(next, move || schedule_gif(ui));
}

// ------------------------------------------------------------------------------- editing helpers

fn edit(ui: &AppWindow, f: impl FnOnce(&mut Config), resync: fn(&AppWindow)) {
    with_app(|app| {
        f(&mut app.cfg);
        commit(app);
    });
    resync(ui);
}

fn edit_channel(ui: &AppWindow, f: impl FnOnce(&mut ChannelCooling, bool)) {
    let ch = selected_channel(ui);
    edit(
        ui,
        |cfg| {
            let c = cfg.profile_mut().cooling.entry(ch.to_string()).or_default();
            f(c, ch == "pump");
        },
        sync_cooling,
    );
}

fn edit_button(ui: &AppWindow, f: impl FnOnce(&mut NexusButton)) {
    let screen = ui.get_nexus_screen() as usize;
    let page = ui.get_nexus_page().max(0) as usize;
    let bi = ui.get_nexus_button().max(0) as usize;
    edit(
        ui,
        |cfg| {
            if let Some(b) = cfg.nexus.page_mut(screen, page).and_then(|p| p.buttons.get_mut(bi)) {
                f(b);
            }
        },
        sync_nexus,
    );
}

/// Read the lighting controls back into a `Lighting`.
fn lighting_from_ui(ui: &AppWindow) -> Lighting {
    let effects = Effect::for_zone(&zone_id(ui));
    let effect = effects[(ui.get_effect_index().max(0) as usize).min(effects.len() - 1)];
    Lighting {
        effect,
        colors: vec![from_color(ui.get_color1()), from_color(ui.get_color2())],
        speed: ui.get_speed().round().clamp(1.0, 100.0) as u8,
        brightness: ui.get_brightness().round().clamp(0.0, 100.0) as u8,
        sensor: sensor_from(ui.get_light_sensor()),
        reverse: ui.get_reverse(),
        own_colors: !ui.get_follow_colors(),
    }
}

fn key_name(text: &str) -> Option<String> {
    use slint::platform::Key;
    let specials = [
        (Key::Return, "enter"),
        (Key::Escape, "esc"),
        (Key::Tab, "tab"),
        (Key::Backspace, "backspace"),
        (Key::Delete, "delete"),
        (Key::Insert, "insert"),
        (Key::Home, "home"),
        (Key::End, "end"),
        (Key::PageUp, "pageup"),
        (Key::PageDown, "pagedown"),
        (Key::UpArrow, "up"),
        (Key::DownArrow, "down"),
        (Key::LeftArrow, "left"),
        (Key::RightArrow, "right"),
        (Key::Space, "space"),
        (Key::SysReq, "print"),
        (Key::Pause, "pause"),
        (Key::Menu, "compose"),
        (Key::F1, "f1"),
        (Key::F2, "f2"),
        (Key::F3, "f3"),
        (Key::F4, "f4"),
        (Key::F5, "f5"),
        (Key::F6, "f6"),
        (Key::F7, "f7"),
        (Key::F8, "f8"),
        (Key::F9, "f9"),
        (Key::F10, "f10"),
        (Key::F11, "f11"),
        (Key::F12, "f12"),
    ];
    let c = text.chars().next()?;
    if let Some((_, name)) = specials.iter().find(|(k, _)| char::from(*k) == c) {
        return Some(name.to_string());
    }
    if c == ' ' {
        return Some("space".into());
    }
    // Shifted symbols are recorded as their unshifted key (shift is already a modifier).
    const SHIFTED: &str = "~!@#$%^&*()_+{}|:\"<>?";
    const PLAIN: &str = "`1234567890-=[]\\;',./";
    if let Some(i) = SHIFTED.find(c) {
        return Some(PLAIN[i..i + 1].to_string());
    }
    (c.is_ascii_graphic()).then(|| c.to_ascii_lowercase().to_string())
}

fn daemon_exe() -> std::path::PathBuf {
    std::env::current_exe().map(|p| p.with_file_name("opencue")).unwrap_or_else(|_| "opencue".into())
}

fn start_daemon() {
    let ok = std::process::Command::new("systemctl")
        .args(["--user", "start", "opencue.service"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        // Service not installed: run the daemon directly.
        let _ = std::process::Command::new(daemon_exe())
            .arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

fn autostart_enabled() -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", "opencue.service"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled")
}

/// The XDG autostart entry that opens the app at login (the daemon is a systemd service).
/// install.sh writes the same template.
const LOGIN_ENTRY: &str = include_str!("../../../data/opencue-autostart.desktop");

fn login_entry() -> std::path::PathBuf {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    config.join("autostart").join("opencue.desktop")
}

/// Whether the login entry starts in the tray (the default when there is no entry).
fn login_entry_starts_in_tray() -> bool {
    std::fs::read_to_string(login_entry()).map_or(true, |text| {
        text.lines().find_map(|l| l.strip_prefix("Exec=")).is_none_or(|exec| exec.split_whitespace().any(is_tray_flag))
    })
}

/// Write the login entry, or remove it with `None`. It runs the installed binary where there is
/// one, so starting a build from `target/` doesn't take over login.
fn set_login_entry(start_in_tray: Option<bool>) {
    let path = login_entry();
    let Some(start_in_tray) = start_in_tray else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let installed = home.join(".local/bin/opencue-gui");
    let exe = if installed.is_file() { installed } else { std::env::current_exe().unwrap_or(installed) };
    let exec = format!("Exec={}{}", exe.display(), if start_in_tray { " --tray" } else { "" });
    let entry = LOGIN_ENTRY.replace("Exec=opencue-gui --tray", &exec);
    if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&path, entry)) {
        log::warn!("cannot write {}: {e}", path.display());
    }
}

fn is_tray_flag(arg: &str) -> bool {
    // Existing login entries use --minimized.
    matches!(arg, "--tray" | "--minimized")
}

// ------------------------------------------------------------------------------- one window

const PAGES: [&str; 6] = ["dashboard", "cooling", "lighting", "lcd", "nexus", "settings"];

fn window_socket() -> std::path::PathBuf {
    opencue_core::ipc::socket_path().with_file_name("opencue-gui.sock")
}

/// The first copy owns the socket; a later launch asks it to show its window, then exits.
enum Launch {
    First(Option<UnixListener>),
    HandedOver,
}

/// `show` is the page to show the window on, or `None` to leave it as it is (a login launch).
fn claim_window(show: Option<&str>) -> Launch {
    let path = window_socket();
    for _ in 0..2 {
        match UnixListener::bind(&path) {
            Ok(listener) => return Launch::First(Some(listener)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if let Ok(mut stream) = UnixStream::connect(&path) {
                    if let Some(page) = show {
                        let _ = writeln!(stream, "show {page}");
                    }
                    return Launch::HandedOver;
                }
                // Left behind by a copy that crashed.
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => {
                log::warn!("cannot listen on {}: {e}", path.display());
                break;
            }
        }
    }
    Launch::First(None)
}

fn listen_for_launches(listener: UnixListener) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line);
            let Some(page) = line.trim().strip_prefix("show").map(|p| p.trim().to_string()) else { continue };
            request_window(page);
        }
    });
}

fn request_window(page: String) {
    let _ = slint::invoke_from_event_loop(move || {
        let result = GUI.with(|gui| -> anyhow::Result<()> {
            let mut gui = gui.borrow_mut();
            if gui.is_none() {
                *gui = Some(create_gui(&[], None, true)?);
            }
            let ui = &gui.as_ref().unwrap().ui;
            if let Some(i) = PAGES.iter().position(|n| *n == page) {
                ui.set_page(i as i32);
            }
            // Remap a visible window so it can be brought back after minimizing on Wayland.
            if ui.window().is_visible() {
                ui.hide()?;
            }
            Ok(ui.show()?)
        });
        if let Err(e) = result {
            log::warn!("cannot open the OpenCUE window: {e}");
        }
    });
}

// ------------------------------------------------------------------------------- main

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--screenshot <page> <file.png>` renders off-screen and exits.
    let screenshot = argument(&args, "--screenshot", 1)
        .map(|page| (page, argument(&args, "--screenshot", 2).unwrap_or_else(|| "opencue.png".into())));
    if screenshot.is_some() {
        create_gui(&args, screenshot, false)?;
        return Ok(());
    }

    let start_in_tray = args.iter().any(|a| is_tray_flag(a));
    let page = (!start_in_tray).then(|| argument(&args, "--page", 1).unwrap_or_default());
    let listener = match claim_window(page.as_deref()) {
        Launch::First(listener) => listener,
        Launch::HandedOver => return Ok(()),
    };

    slint::BackendSelector::new().select()?;
    // Matches opencue.desktop, so the compositor shows the right window icon.
    if let Err(e) = slint::set_xdg_app_id("opencue") {
        log::debug!("cannot set app id: {e}");
    }

    let tray = tray::OpenCueTray::start(start_in_tray).inspect_err(|e| log::info!("system tray unavailable: {e}")).ok();
    let owns_socket = listener.is_some();
    let result = run_gui(&args, start_in_tray, tray.is_some(), listener);
    if let Some(tray) = tray {
        tray.shutdown().wait();
    }
    if owns_socket {
        let _ = std::fs::remove_file(window_socket());
    }
    result
}

fn run_gui(args: &[String], start_in_tray: bool, has_tray: bool, listener: Option<UnixListener>) -> anyhow::Result<()> {
    // Slint creates a native window for the component. Delay creating it until the user opens it.
    if start_in_tray && has_tray {
        if let Some(listener) = listener {
            listen_for_launches(listener);
        }
    } else {
        let gui = create_gui(args, None, has_tray)?;
        gui.ui.show()?;
        if start_in_tray {
            // Without a tray host, keep the window accessible from the taskbar.
            let ui = gui.ui.as_weak();
            Timer::single_shot(Duration::from_millis(200), move || {
                if let Some(ui) = ui.upgrade() {
                    ui.window().set_minimized(true);
                }
                // Handle queued manual launches after the initial minimize.
                if let Some(listener) = listener {
                    listen_for_launches(listener);
                }
            });
        } else if let Some(listener) = listener {
            listen_for_launches(listener);
        }
        GUI.with(|current| current.replace(Some(gui)));
    }

    let result = slint::run_event_loop_until_quit();
    if let Some(gui) = GUI.with(|current| current.take()) {
        let _ = gui.ui.hide();
    }
    Ok(result?)
}

fn argument(args: &[String], flag: &str, offset: usize) -> Option<String> {
    args.iter().position(|arg| arg == flag).and_then(|i| args.get(i + offset)).cloned()
}

fn create_gui(args: &[String], screenshot: Option<(String, String)>, has_tray: bool) -> anyhow::Result<Gui> {
    let offscreen = screenshot.as_ref().map(|_| screenshot::install()).transpose()?;
    let arg = |flag, offset| argument(args, flag, offset);
    let ui = AppWindow::new()?;
    let curve_points = Rc::new(VecModel::<CurvePoint>::default());
    let leds = Rc::new(VecModel::<Color>::default());
    ui.set_curve_points(ModelRc::from(curve_points.clone()));
    ui.set_led_preview(ModelRc::from(leds.clone()));
    ui.set_version(ss(env!("CARGO_PKG_VERSION")));
    let autostart = autostart_enabled();
    ui.set_autostart(autostart);
    ui.set_start_in_tray(login_entry_starts_in_tray());
    if autostart && screenshot.is_none() && !login_entry().exists() {
        // Installs from before the entry existed.
        set_login_entry(Some(true));
    }

    APP.with(|a| {
        *a.borrow_mut() = Some(App {
            cfg: Config::load(),
            tel: Telemetry::default(),
            connected: false,
            seen_rev: None,
            last_edit: Instant::now() - Duration::from_secs(60),
            clock: lighting::EffectClock::default(),
            curve_aspect: 2.0,
            cooling_history: None,
            cooling_history_visible: Arc::new(AtomicBool::new(false)),
            lcd_anim: None,
            lcd_loading: None,
            curve_points,
            leds,
            ambilight_devices: Rc::new(VecModel::default()),
            ambilight_preview_visible: Arc::new(AtomicBool::new(false)),
            ambilight_image_sequence: None,
            tx: spawn_sender(),
            release: None,
        })
    });

    ui.set_ambilight_devices(with_app(|app| ModelRc::from(app.ambilight_devices.clone())));
    let initial_nexus_screen = with_app(|app| {
        let nx = &app.cfg.nexus;
        nx.visible_screens().find(|screen| screen.mode() == nx.mode).or_else(|| nx.visible_screens().next())
    });
    if let Some(screen) = initial_nexus_screen {
        set_nexus_preview_screen(&ui, screen);
    }

    // -- colour helpers used inside the .slint file
    let util = ui.global::<Util>();
    util.on_hue_color(|h| {
        let [r, g, b] = hsv(h, 1.0, 1.0);
        Color::from_rgb_u8(r, g, b)
    });
    util.on_parse_hex(|text, fallback| {
        let t = text.trim().trim_start_matches('#');
        if t.len() == 6 && u32::from_str_radix(t, 16).is_ok() { to_color(t) } else { fallback }
    });
    util.on_to_hex(|c| ss(from_color(c)));

    // -- profiles
    let w = ui.as_weak();
    ui.on_profile_selected(move |i| {
        let ui = w.unwrap();
        edit(
            &ui,
            |cfg| {
                if let Some(name) = cfg.profiles.keys().nth(i as usize).cloned() {
                    cfg.active_profile = name;
                }
            },
            sync_all,
        );
    });
    let w = ui.as_weak();
    ui.on_profile_new(move || {
        let ui = w.unwrap();
        edit(
            &ui,
            |cfg| {
                let mut n = cfg.profiles.len() + 1;
                while cfg.profiles.contains_key(&format!("Profile {n}")) {
                    n += 1;
                }
                let name = format!("Profile {n}");
                cfg.profiles.insert(name.clone(), cfg.profile().clone());
                cfg.active_profile = name;
            },
            sync_all,
        );
    });
    let w = ui.as_weak();
    ui.on_profile_delete(move || {
        let ui = w.unwrap();
        edit(
            &ui,
            |cfg| {
                if cfg.profiles.len() > 1 {
                    let name = cfg.active_profile.clone();
                    cfg.profiles.remove(&name);
                    cfg.active_profile = cfg.profiles.keys().next().unwrap().clone();
                }
            },
            sync_all,
        );
    });
    let w = ui.as_weak();
    ui.on_profile_rename(move |name| {
        let ui = w.unwrap();
        let name = name.trim().to_string();
        edit(
            &ui,
            |cfg| {
                if name.is_empty() || cfg.profiles.contains_key(&name) {
                    return;
                }
                let old = cfg.active_profile.clone();
                let p = cfg.profiles.remove(&old).unwrap();
                cfg.profiles.insert(name.clone(), p);
                cfg.active_profile = name;
            },
            sync_all,
        );
    });
    ui.on_start_daemon(start_daemon);

    // -- cooling
    let w = ui.as_weak();
    ui.on_history_options_changed(move || sync_cooling_history(&w.unwrap()));
    let w = ui.as_weak();
    ui.on_history_cursor_changed(move || {
        let ui = w.unwrap();
        with_app(|app| {
            if let Some(history) = &app.cooling_history {
                cooling_history::sync_readout(&ui, history, selected_channel(&ui), app.cfg.settings.fahrenheit);
            }
        });
    });
    let w = ui.as_weak();
    ui.on_channel_selected(move |_| {
        let ui = w.unwrap();
        sync_cooling(&ui);
        if ui.get_cooling_tab() == 1 {
            sync_cooling_history(&ui);
        }
    });
    let w = ui.as_weak();
    ui.on_fan_mode_changed(move |i| {
        let ui = w.unwrap();
        edit_channel(&ui, |c, pump| match i {
            4 => c.mode = FanMode::Fixed,
            5 => {
                // Start the custom curve from whatever the channel is doing now.
                let (lo, hi) = temp_range(c.sensor);
                let current = display_points(c, pump, lo, hi);
                if c.mode != FanMode::Custom && current.len() >= 2 {
                    c.points = current;
                }
                c.mode = FanMode::Custom;
            }
            _ => {
                c.mode = FanMode::Preset;
                c.preset = [Preset::Quiet, Preset::Balanced, Preset::Performance, Preset::Max][i.clamp(0, 3) as usize];
            }
        });
    });
    let w = ui.as_weak();
    ui.on_fan_sensor_changed(move |i| {
        let ui = w.unwrap();
        edit_channel(&ui, |c, _| {
            let new = sensor_from(i);
            if new != c.sensor && c.mode == FanMode::Custom {
                // Re-map the curve onto the new sensor's range so it stays sensible.
                let (lo0, hi0) = temp_range(c.sensor);
                let (lo1, hi1) = temp_range(new);
                for p in &mut c.points {
                    p.0 = lo1 + (p.0 - lo0) / (hi0 - lo0) * (hi1 - lo1);
                }
            }
            c.sensor = new;
        });
    });
    let w = ui.as_weak();
    ui.on_fixed_duty_changed(move |v| {
        let ui = w.unwrap();
        edit_channel(&ui, |c, pump| c.fixed = (v.round() as u8).clamp(if pump { 50 } else { 0 }, 100));
    });
    let w = ui.as_weak();
    ui.on_point_moved(move |i, t, d| {
        let ui = w.unwrap();
        let (lo, hi) = (ui.get_t_min(), ui.get_t_max());
        edit_channel(&ui, |c, _| {
            let i = i as usize;
            c.points.sort_by(|a, b| a.0.total_cmp(&b.0));
            if i >= c.points.len() {
                return;
            }
            let min_t = if i == 0 { lo } else { c.points[i - 1].0 + 1.0 };
            let max_t = if i + 1 == c.points.len() { hi } else { c.points[i + 1].0 - 1.0 };
            c.points[i] = (((t * 2.0).round() / 2.0).clamp(min_t, max_t.max(min_t)), d.round().clamp(0.0, 100.0));
        });
    });
    let w = ui.as_weak();
    ui.on_curve_resized(move |aspect| {
        if aspect.is_finite() && aspect > 0.1 {
            with_app(|app| app.curve_aspect = aspect);
            sync_cooling(&w.unwrap());
        }
    });
    let w = ui.as_weak();
    ui.on_point_add(move || {
        let ui = w.unwrap();
        edit_channel(&ui, |c, _| {
            c.points.sort_by(|a, b| a.0.total_cmp(&b.0));
            if c.points.len() >= 8 {
                return;
            }
            let gap =
                c.points.windows(2).enumerate().max_by(|a, b| (a.1[1].0 - a.1[0].0).total_cmp(&(b.1[1].0 - b.1[0].0)));
            if let Some((i, w)) = gap {
                c.points.insert(i + 1, ((w[0].0 + w[1].0) / 2.0, (w[0].1 + w[1].1) / 2.0));
            }
        });
    });
    let w = ui.as_weak();
    ui.on_point_remove(move || {
        let ui = w.unwrap();
        edit_channel(&ui, |c, _| {
            if c.points.len() > 2 {
                c.points.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mid = c.points.len() / 2;
                c.points.remove(mid);
            }
        });
    });
    let w = ui.as_weak();
    ui.on_apply_to_all_fans(move || {
        let ui = w.unwrap();
        let ch = selected_channel(&ui);
        edit(
            &ui,
            |cfg| {
                let p = cfg.profile_mut();
                let src = p.cooling_for(ch);
                for fan in &CHANNELS[1..] {
                    p.cooling.insert(fan.to_string(), src.clone());
                }
            },
            sync_cooling,
        );
    });

    // -- lighting
    let w = ui.as_weak();
    ui.on_zone_selected(move |_| sync_lighting(&w.unwrap()));
    let w = ui.as_weak();
    ui.on_zone_custom_toggled(move |on| {
        let ui = w.unwrap();
        let zone = zone_id(&ui);
        edit(
            &ui,
            |cfg| {
                let p = cfg.profile_mut();
                if on {
                    let all = p.lighting_for("*");
                    p.lighting.insert(zone, all);
                } else {
                    p.lighting.remove(&zone);
                }
            },
            sync_lighting,
        );
    });
    let w = ui.as_weak();
    ui.on_strimer_linked_toggled(move |on| {
        let ui = w.unwrap();
        edit(&ui, |cfg| cfg.profile_mut().strimer_linked = on, sync_zones);
        sync_lighting(&ui);
    });
    let w = ui.as_weak();
    ui.on_lighting_changed(move || {
        let ui = w.unwrap();
        let zone = zone_id(&ui);
        let l = lighting_from_ui(&ui);
        edit(
            &ui,
            |cfg| {
                cfg.profile_mut().lighting.insert(zone, l);
            },
            sync_lighting,
        );
    });

    let w = ui.as_weak();
    ui.on_ambilight_moved(move |id, x, y| {
        let ui = w.unwrap();
        edit(
            &ui,
            |cfg| {
                cfg.profile_mut()
                    .ambilight
                    .positions
                    .insert(id.to_string(), opencue_core::ambilight::Position { x, y }.clamped());
            },
            sync_ambilight,
        );
    });
    let w = ui.as_weak();
    ui.on_ambilight_size_changed(move || {
        let ui = w.unwrap();
        let size = ui.get_ambilight_size() / 100.0;
        edit(&ui, |cfg| cfg.profile_mut().ambilight.sample_size = size.clamp(0.05, 1.0), sync_ambilight);
    });
    let w = ui.as_weak();
    ui.on_ambilight_reset(move || {
        edit(&w.unwrap(), |cfg| cfg.profile_mut().ambilight.positions.clear(), sync_ambilight);
    });
    ui.on_ambilight_start(|| {
        with_app(|app| {
            let _ = app.tx.send(Request::AmbilightStart);
        });
    });
    ui.on_ambilight_stop(|| {
        with_app(|app| {
            let _ = app.tx.send(Request::AmbilightStop);
        });
    });

    // -- lcd
    let w = ui.as_weak();
    ui.on_lcd_changed(move || {
        let ui = w.unwrap();
        let mode = LcdMode::ALL[(ui.get_lcd_mode().max(0) as usize).min(LcdMode::ALL.len() - 1)];
        let (brightness, rotation, cover) = (ui.get_lcd_brightness(), ui.get_lcd_rotation(), ui.get_lcd_cover());
        let (accent, text) = (from_color(ui.get_lcd_accent()), ui.get_lcd_text().to_string());
        edit(
            &ui,
            |cfg| {
                let l = &mut cfg.profile_mut().lcd;
                l.mode = mode;
                l.brightness = brightness.round().clamp(0.0, 100.0) as u8;
                l.rotation = [0, 90, 180, 270][rotation.clamp(0, 3) as usize];
                l.cover = cover;
                l.accent = accent;
                l.text = text;
            },
            sync_lcd,
        );
    });
    let w = ui.as_weak();
    ui.on_lcd_pick_image(move || {
        let ui = w.unwrap();
        let Some(src) = rfd::FileDialog::new()
            .set_title("Choose an image or GIF for the pump LCD")
            .add_filter("Images", &["gif", "png", "jpg", "jpeg", "webp", "bmp"])
            .pick_file()
        else {
            return;
        };
        // Keep a private copy so the screen keeps working if the original moves.
        let dir = media_dir();
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join(src.file_name().unwrap_or_default());
        let path = match std::fs::copy(&src, &dest) {
            Ok(_) => dest,
            Err(e) => {
                log::warn!("cannot copy {} into {}: {e}; using it in place", src.display(), dir.display());
                src
            }
        };
        edit(
            &ui,
            |cfg| {
                let l = &mut cfg.profile_mut().lcd;
                l.image = path.display().to_string();
                l.mode = LcdMode::Image;
            },
            sync_lcd,
        );
    });

    // -- nexus
    let w = ui.as_weak();
    ui.on_nexus_brightness_changed(move || {
        let ui = w.unwrap();
        let brightness = ui.get_nexus_brightness().round().clamp(0.0, 100.0) as u8;
        edit(&ui, |cfg| cfg.nexus.brightness = brightness, sync_nexus);
    });
    let w = ui.as_weak();
    ui.on_game_metric_toggled(move |i, on| {
        let ui = w.unwrap();
        let Some(&metric) = GameMetric::ALL.get(i.max(0) as usize) else { return };
        edit(
            &ui,
            |cfg| {
                let chosen = &mut cfg.nexus.game_metrics;
                if !on {
                    chosen.retain(|m| *m != metric);
                } else if !chosen.contains(&metric) && chosen.len() < GameMetric::MAX_SHOWN {
                    chosen.push(metric);
                    // Cells follow the list order in the app.
                    chosen.sort_by_key(|m| GameMetric::ALL.iter().position(|a| a == m));
                }
            },
            // Re-sync either way, so a 7th tick is undone.
            sync_nexus,
        );
    });
    let w = ui.as_weak();
    ui.on_mangohud_overlay_toggled(move |visible| {
        if let Err(e) = gamestats::set_overlay_visible(visible) {
            log::error!("cannot change the MangoHud overlay: {e}");
        }
        sync_nexus(&w.unwrap());
    });
    let w = ui.as_weak();
    ui.on_mangohud_setup(move || {
        let ui = w.unwrap();
        match gamestats::setup_mangohud() {
            Ok(path) => log::info!("added OpenCUE's logging block to {}", path.display()),
            Err(e) => log::error!("cannot set up MangoHud: {e}"),
        }
        sync_nexus(&ui);
    });
    let w = ui.as_weak();
    ui.on_nexus_screen_selected(move |index| {
        if let Some(screen) = with_app(|app| app.cfg.nexus.screens().nth(index as usize)) {
            select_nexus_screen(&w.unwrap(), screen);
        }
    });
    let w = ui.as_weak();
    ui.on_nexus_screen_toggled(move |index, shown| {
        let screen = with_app(|app| app.cfg.nexus.screens().nth(index as usize));
        if let Some(screen) = screen {
            edit(&w.unwrap(), |cfg| cfg.nexus.set_visible(screen, shown), sync_nexus);
        }
    });
    let w = ui.as_weak();
    ui.on_nexus_screen_add(move || {
        let ui = w.unwrap();
        let index = with_app(|app| app.cfg.nexus.button_screens.len());
        edit(
            &ui,
            |cfg| {
                cfg.nexus.button_screens.push(NexusButtonScreen {
                    name: format!("Screen {}", index + 1),
                    hidden: false,
                    pages: vec![NexusPage::new("Page 1".into())],
                });
            },
            |_| {},
        );
        select_nexus_screen(&ui, NexusScreen::Custom(index));
    });
    let w = ui.as_weak();
    ui.on_nexus_screen_remove(move || {
        let ui = w.unwrap();
        let index = ui.get_nexus_screen() as usize;
        edit(
            &ui,
            |cfg| {
                let nx = &mut cfg.nexus;
                if nx.button_screens.len() > 1
                    && nx
                        .button_screens
                        .get(index)
                        .is_some_and(|screen| screen.hidden || nx.visible_screens().count() > 1)
                {
                    nx.button_screens.remove(index);
                }
            },
            sync_nexus,
        );
    });
    let w = ui.as_weak();
    ui.on_nexus_screen_rename(move |name| {
        let ui = w.unwrap();
        let index = ui.get_nexus_screen() as usize;
        edit(&ui, |cfg| cfg.nexus.button_screens[index].name = name.trim().into(), sync_nexus);
    });
    let w = ui.as_weak();
    ui.on_nexus_page_selected(move |page| select_nexus_page(&w.unwrap(), page as usize));
    let w = ui.as_weak();
    ui.on_nexus_page_add(move || {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let page = with_app(|app| app.cfg.nexus.button_screens[screen].pages.len());
        edit(
            &ui,
            |cfg| cfg.nexus.button_screens[screen].pages.push(NexusPage::new(format!("Page {}", page + 1))),
            |_| {},
        );
        select_nexus_page(&ui, page);
    });
    let w = ui.as_weak();
    ui.on_nexus_page_remove(move || {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let page = ui.get_nexus_page() as usize;
        edit(
            &ui,
            |cfg| {
                let pages = &mut cfg.nexus.button_screens[screen].pages;
                if pages.len() > 1 && page < pages.len() {
                    pages.remove(page);
                }
            },
            sync_nexus,
        );
    });
    let w = ui.as_weak();
    ui.on_nexus_page_rename(move |name| {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let page = ui.get_nexus_page() as usize;
        edit(
            &ui,
            |cfg| {
                if let Some(page) = cfg.nexus.page_mut(screen, page) {
                    let name = name.trim();
                    if !name.is_empty() {
                        page.name = name.into();
                    }
                }
            },
            sync_nexus,
        );
    });
    let w = ui.as_weak();
    ui.on_nexus_button_selected(move |_| sync_nexus(&w.unwrap()));
    let w = ui.as_weak();
    ui.on_nexus_button_add(move || {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let page = ui.get_nexus_page().max(0) as usize;
        let mut new_index = 0;
        edit(
            &ui,
            |cfg| {
                if let Some(p) = cfg.nexus.page_mut(screen, page) {
                    // Insert before a trailing "next page" button so navigation stays at the end.
                    let at = if p.buttons.last().is_some_and(|b| matches!(b.action, Action::Page(_))) {
                        p.buttons.len() - 1
                    } else {
                        p.buttons.len()
                    };
                    p.buttons.insert(at, NexusButton::default());
                    new_index = at;
                }
            },
            |_| {},
        );
        ui.set_nexus_button(new_index as i32);
        sync_nexus(&ui);
    });
    let w = ui.as_weak();
    ui.on_nexus_button_remove(move || {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let (page, bi) = (ui.get_nexus_page().max(0) as usize, ui.get_nexus_button().max(0) as usize);
        edit(
            &ui,
            |cfg| {
                if let Some(p) = cfg.nexus.page_mut(screen, page)
                    && p.buttons.len() > 1
                    && bi < p.buttons.len()
                {
                    p.buttons.remove(bi);
                }
            },
            sync_nexus,
        );
    });
    let w = ui.as_weak();
    ui.on_nexus_button_move(move |dir| {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let (page, bi) = (ui.get_nexus_page().max(0) as usize, ui.get_nexus_button().max(0) as usize);
        let target = bi as i32 + dir;
        let mut moved = false;
        edit(
            &ui,
            |cfg| {
                if let Some(p) = cfg.nexus.page_mut(screen, page)
                    && target >= 0
                    && (target as usize) < p.buttons.len()
                    && bi < p.buttons.len()
                {
                    p.buttons.swap(bi, target as usize);
                    moved = true;
                }
            },
            |_| {},
        );
        if moved {
            ui.set_nexus_button(target);
        }
        sync_nexus(&ui);
    });
    let w = ui.as_weak();
    ui.on_button_changed(move || {
        let ui = w.unwrap();
        let (label, color, text_color) =
            (ui.get_btn_label().to_string(), from_color(ui.get_btn_color()), from_color(ui.get_btn_text_color()));
        let ai = ui.get_btn_action();
        let value = match action_choices(ai) {
            Some((_, list)) => list[(ui.get_btn_choice_index().max(0) as usize).min(list.len() - 1)].0.to_string(),
            None => ui.get_btn_value().to_string(),
        };
        edit_button(&ui, |b| {
            b.label = label;
            b.color = color;
            b.text_color = text_color;
            b.action = make_action(ai, value);
        });
    });
    let w = ui.as_weak();
    ui.on_btn_action_changed(move |ai| {
        let ui = w.unwrap();
        let default = match ai {
            2 => "play_pause".to_string(),
            9 => "mute".to_string(),
            7 => "next".to_string(),
            6 => with_app(|a| a.cfg.active_profile.clone()),
            _ => String::new(),
        };
        edit_button(&ui, |b| b.action = make_action(ai, default));
    });
    ui.on_discord_save(move |id, secret| {
        let creds = opencue_core::discord::Credentials {
            client_id: id.trim().to_string(),
            client_secret: secret.trim().to_string(),
        };
        if creds.client_id.is_empty() || creds.client_secret.is_empty() {
            return;
        }
        match opencue_core::discord::save_credentials(&creds) {
            Ok(()) => with_app(|app| {
                let _ = app.tx.send(Request::DiscordConnect);
            }),
            Err(e) => log::error!("cannot save Discord credentials: {e}"),
        }
    });
    ui.on_discord_connect(|| {
        with_app(|app| {
            let _ = app.tx.send(Request::DiscordConnect);
        })
    });
    ui.on_discord_disconnect(|| {
        with_app(|app| {
            let _ = app.tx.send(Request::DiscordDisconnect);
        })
    });
    let w = ui.as_weak();
    ui.on_nexus_clicked(move |frac| {
        let ui = w.unwrap();
        let x = (frac.clamp(0.0, 1.0) * 639.0) as u16;
        if ui.get_nexus_mode() == 3 {
            // Same as touching the strip: control the player.
            let cmd = render::nexus::media_control_at(x).map_or("switch_player", |i| render::nexus::MEDIA_CONTROLS[i]);
            with_app(|app| {
                let _ = app.tx.send(Request::RunAction(Action::Media(cmd.into())));
            });
            return;
        }
        if ui.get_nexus_mode() == 5 {
            if let Some(i) = render::nexus::call_control_at(x) {
                with_app(|app| {
                    let _ = app.tx.send(Request::RunAction(Action::Discord(DISCORD_ACTIONS[i].0.into())));
                });
            }
            return;
        }
        if ui.get_nexus_mode() == 6 {
            // Same as touching the strip: show that agent in herdr.
            with_app(|app| {
                let tiles = render::nexus::agent_tiles(&app.tel.agents);
                if let Some(tile) = render::nexus::agent_control_at(x, &app.tel.agents).and_then(|i| tiles.get(i)) {
                    let _ = app.tx.send(Request::ShowAgent(tile.agent.map(|a| a.terminal.clone())));
                }
            });
            return;
        }
        if ui.get_nexus_mode() != 0 {
            return;
        }
        let n = ui.get_nexus_buttons().row_count();
        if let Some(i) = render::nexus::button_at(x, n) {
            ui.set_nexus_button(i as i32);
            sync_nexus(&ui);
        }
    });
    let w = ui.as_weak();
    ui.on_key_recorded(move |text, ctrl, alt, shift, meta| {
        let ui = w.unwrap();
        let Some(key) = key_name(&text) else { return };
        let mut parts = Vec::new();
        if ctrl {
            parts.push("ctrl".to_string());
        }
        if alt {
            parts.push("alt".to_string());
        }
        if shift {
            parts.push("shift".to_string());
        }
        if meta {
            parts.push("super".to_string());
        }
        parts.push(key);
        let combo = parts.join("+");
        edit_button(&ui, |b| b.action = Action::Keys(combo));
    });
    let w = ui.as_weak();
    ui.on_btn_test(move || {
        let ui = w.unwrap();
        let screen = ui.get_nexus_screen() as usize;
        let page = ui.get_nexus_page() as usize;
        let button = ui.get_nexus_button() as usize;
        let target = with_app(|app| {
            let button = app.cfg.nexus.page(screen, page)?.buttons.get(button)?;
            if let Action::Page(which) = &button.action {
                app.cfg.nexus.button_screens[screen].page_target(page, which)
            } else {
                let _ = app.tx.send(Request::RunAction(button.action.clone()));
                None
            }
        });
        if let Some(page) = target {
            select_nexus_page(&ui, page);
        }
    });

    // -- settings
    let w = ui.as_weak();
    ui.on_settings_changed(move || {
        let ui = w.unwrap();
        let (f, r, m, l, c) =
            (ui.get_fahrenheit(), ui.get_restore_hw(), ui.get_min_fan(), ui.get_crit_liquid(), ui.get_crit_cpu());
        let check = ui.get_check_updates();
        if check && !with_app(|app| app.cfg.settings.check_updates) {
            check_for_update(ui.as_weak());
        }
        edit(
            &ui,
            |cfg| {
                let s = &mut cfg.settings;
                s.fahrenheit = f;
                s.restore_hardware_on_exit = r;
                s.min_fan_duty = m.round().clamp(0.0, 100.0) as u8;
                s.critical_liquid_temp = l.round();
                s.critical_cpu_temp = c.round();
                s.check_updates = check;
            },
            sync_settings,
        );
    });
    let w = ui.as_weak();
    ui.on_autostart_toggled(move |on| {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", if on { "enable" } else { "disable" }, "opencue.service"])
            .status();
        let ui = w.unwrap();
        set_login_entry(on.then(|| ui.get_start_in_tray()));
    });
    let w = ui.as_weak();
    ui.on_start_in_tray_toggled(move |start_in_tray| {
        if w.unwrap().get_autostart() {
            set_login_entry(Some(start_in_tray));
        }
    });

    // -- timers: LED preview at 30 fps, screen previews once a second, GIF at its own pace
    let w = ui.as_weak();
    ui.on_update_check({
        let w = ui.as_weak();
        move || check_for_update(w.clone())
    });
    ui.on_update_install({
        let w = ui.as_weak();
        move || install_update(&w.unwrap())
    });
    ui.on_update_notes(|| {
        if let Some(url) = with_app(|app| app.release.as_ref().map(|r| r.url.clone())) {
            let _ = std::process::Command::new("xdg-open").arg(url).spawn();
        }
    });
    // Check a few seconds after launch, then once a day while the app runs.
    let update_timer = Timer::default();
    if screenshot.is_none() {
        let w = ui.as_weak();
        let check_if_enabled = move || {
            if with_app(|app| app.cfg.settings.check_updates) {
                check_for_update(w.clone());
            }
        };
        let first = check_if_enabled.clone();
        Timer::single_shot(Duration::from_secs(5), first);
        update_timer.start(TimerMode::Repeated, Duration::from_secs(24 * 60 * 60), check_if_enabled);
    }

    let led_timer = Timer::default();
    led_timer.start(TimerMode::Repeated, Duration::from_millis(33), move || {
        let Some(ui) = w.upgrade() else { return };
        let visible = ui.get_page() == 2 && ui.window().is_visible() && !ui.window().is_minimized();
        with_app(|app| app.ambilight_preview_visible.store(visible && ui.get_uses_ambilight(), Ordering::Relaxed));
        if !visible || ui.get_uses_ambilight() {
            return;
        }
        let zone = zone_id(&ui);
        with_app(|app| {
            let p = app.cfg.profile();
            let mut l = p.lighting_for(&zone);
            if l.effect.strimer_only() {
                let palette = opencue_core::devices::strimer::palette_for(&l, &p.lighting_for("*"));
                l.colors = palette.iter().map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}")).collect();
            }
            let n = app.tel.zones.iter().find(|z| z.id == zone).map_or(24, |z| z.leds).clamp(1, 34);
            let temp = match l.sensor {
                Sensor::Liquid => app.tel.liquid_temp,
                Sensor::Cpu => app.tel.system.cpu_temp,
                Sensor::Gpu => app.tel.system.gpu_temp,
            };
            // Follow the zone's clock and offset from the daemon, so the preview shows what the
            // devices do. Without the daemon, the preview keeps its own clock.
            let z = app.tel.zones.iter().find(|z| z.id == zone);
            let phase = z.map_or(0.0, |z| z.phase);
            if let Some(clock) = z.or(app.tel.zones.first()).map(|z| z.clock).filter(|c| c.at > 0.0) {
                app.clock = clock;
            }
            let pos = app.clock.follow(&l, lighting::unix_now());
            let frame = lighting::render(&l, pos, n, phase, temp);
            update_model(&app.leds, frame.into_iter().map(|[r, g, b]| Color::from_rgb_u8(r, g, b)).collect());
        });
    });
    let w = ui.as_weak();
    let screen_timer = Timer::default();
    screen_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(ui) = w.upgrade() else { return };
        let history_visible =
            ui.get_page() == 1 && ui.get_cooling_tab() == 1 && ui.window().is_visible() && !ui.window().is_minimized();
        with_app(|app| app.cooling_history_visible.store(history_visible, Ordering::Relaxed));
        match ui.get_page() {
            3 if with_app(|a| a.lcd_anim.is_none()) => refresh_lcd_preview(&ui),
            4 => refresh_nexus_preview(&ui),
            _ => {}
        }
    });
    schedule_gif(ui.as_weak());

    // `opencue-gui --page lighting` opens on a given page.
    let wanted = screenshot.as_ref().map(|s| s.0.clone()).or_else(|| arg("--page", 1));
    if let Some(i) = wanted.and_then(|p| PAGES.iter().position(|n| *n == p)) {
        ui.set_page(i as i32);
    }

    sync_all(&ui);
    sync_cooling_history(&ui);
    if let (Some((_, out)), Some(window)) = (screenshot, offscreen) {
        // Fill in live data synchronously, since there's no event loop off-screen.
        if let Ok(mut c) = Client::connect() {
            let mut tel = match c.request(&Request::Telemetry) {
                Ok(Response::Telemetry(t)) => Some(*t),
                _ => None,
            };
            if let Some(t) = tel.as_mut()
                && t.ambilight.active
                && let Ok(Response::AmbilightPreview(Some(state))) = c.request(&Request::AmbilightPreview(u64::MAX))
            {
                t.ambilight = *state;
            }
            let cfg = match c.request(&Request::GetConfig) {
                Ok(Response::Config(c)) => Some(*c),
                _ => None,
            };
            on_poll(&ui, tel.is_some(), tel, cfg);
            sync_all(&ui);
        }
        // `--zone <id>` shows that lighting zone, e.g. `--screenshot lighting out.png --zone strimer:gpu`.
        if let Some(i) = arg("--zone", 1).and_then(|id| ui.get_zones().iter().position(|z| z.id == id.as_str())) {
            ui.set_selected_zone(i as i32);
            sync_lighting(&ui);
            with_app(|app| {
                let p = app.cfg.profile();
                let zone = zone_id(&ui);
                let l = p.lighting_for(&zone);
                let n = app.tel.zones.iter().find(|z| z.id == zone).map_or(24, |z| z.leds).clamp(1, 34);
                let frame = lighting::render(&l, 0.0, n, 0.0, None);
                update_model(&app.leds, frame.into_iter().map(|[r, g, b]| Color::from_rgb_u8(r, g, b)).collect());
            });
        }
        screenshot::capture(&ui, &window, &out)?;
    } else {
        spawn_poller(ui.as_weak());
        ui.window().on_close_requested(move || {
            if !has_tray {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    Ok(Gui { ui, _timers: [update_timer, led_timer, screen_timer] })
}

fn make_action(index: i32, value: String) -> Action {
    match index {
        1 => Action::Keys(value),
        2 => Action::Media(value),
        3 => Action::Command(value),
        4 => Action::Url(value),
        5 => Action::Text(value),
        6 => Action::Profile(value),
        7 => Action::Page(value),
        8 => Action::CycleLcd,
        9 => Action::Discord(value),
        _ => Action::None,
    }
}
