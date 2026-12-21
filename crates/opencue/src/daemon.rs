//! The OpenCUE daemon: owns the hardware, runs fan curves, lighting, the LCD and the Nexus.
//!
//! Every device gets its own worker thread. A worker that hits an error (unplugged device,
//! resume from suspend, protocol hiccup) exits and the manager reopens the device a few
//! seconds later, so one misbehaving device never takes the others down.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use opencue_core::config::{
    Action, Config, LcdMode, Lighting, NexusConfig, NexusMode, NexusScreen, Profile, STRIMER_ATX, STRIMER_GPU, Sensor,
};
use opencue_core::cooling::{DutyController, curve};
use opencue_core::devices::commander_core::{self, CommanderCore, channel_name, led_device_name};
use opencue_core::devices::lcd_cap::LcdCap;
use opencue_core::devices::mm700::{self, Mm700};
use opencue_core::devices::nexus::{Nexus, Touch};
use opencue_core::devices::strimer::{Builtin, Cable, Show, Strimer};
use opencue_core::devices::{Found, Kind, discover};
use opencue_core::gamestats::{self, LogTracker};
use opencue_core::ipc::{Request, Response, socket_path};
use opencue_core::lighting::{self, EffectClock};
use opencue_core::render;
use opencue_core::sensors::{SensorReader, SystemSensors};
use opencue_core::telemetry::{
    COOLING_SAMPLE_MS, ChannelState, CoolingEvent, CoolingEventKind, CoolingHistory, CoolingHistoryBuffer,
    CoolingSample, DeviceState, LightingZone, Telemetry, unix_ms,
};

use crate::{actions, agents, discord, media};

#[path = "capture.rs"]
mod capture;
#[path = "nexus_input.rs"]
mod nexus_input;
use nexus_input::{Contact, Gesture, Screen, Swipe};

/// A gap this long between loop iterations means the machine was suspended.
const RESUME_GAP: Duration = Duration::from_secs(5);
const FRAME: Duration = Duration::from_millis(33);

pub struct Shared {
    config: RwLock<Config>,
    rev: AtomicU64,
    telemetry: Mutex<Telemetry>,
    cooling_history: Mutex<CoolingHistoryBuffer>,
    stop: Arc<AtomicBool>,
    rescan: AtomicBool,
    nexus_screen: Mutex<Screen>,
    /// Media commands for the MPRIS thread.
    media: mpsc::Sender<String>,
    discord: mpsc::Sender<discord::Request>,
    ambilight: mpsc::Sender<bool>,
    epoch: Instant,
}

impl Shared {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    fn set_ambilight(&self, mut state: opencue_core::ambilight::CaptureState) {
        self.telemetry(|t| {
            state.sequence = t.ambilight.sequence.wrapping_add(1);
            t.ambilight = state;
        });
    }

    fn set_ambilight_frame(&self, frame: opencue_core::ambilight::ScreenFrame) {
        self.telemetry(|t| {
            if t.ambilight.active && t.ambilight.frame.as_ref() == Some(&frame) {
                return;
            }
            t.ambilight = opencue_core::ambilight::CaptureState {
                sequence: t.ambilight.sequence.wrapping_add(1),
                active: true,
                status: "Sharing monitor · Ambilight is live".into(),
                frame: Some(frame),
            };
        });
    }

    fn telemetry_snapshot(&self) -> Telemetry {
        // No screen pixels are needed for sensors, the CLI or hidden previews.
        let mut snapshot = self.telemetry(|t| {
            let frame = t.ambilight.frame.take();
            let snapshot = t.clone();
            t.ambilight.frame = frame;
            snapshot
        });
        snapshot.nexus_page = self.nexus_screen().page;
        snapshot.config_rev = self.rev();
        snapshot
    }

    fn sample_cooling(&self) {
        let valid_load = |load: &f32| (0.0..=100.0).contains(load);
        let mut sample = self.telemetry(|t| CoolingSample {
            at_ms: 0,
            liquid_temp: t.liquid_temp.filter(|v| v.is_finite()),
            cpu_temp: t.system.cpu_temp.filter(|v| v.is_finite()),
            gpu_temp: t.system.gpu_temp.filter(|v| v.is_finite()),
            cpu_load: t.system.cpu_load.filter(valid_load),
            gpu_load: t.system.gpu_load.filter(valid_load),
            rpm: t.channels.iter().filter_map(|(id, c)| c.rpm.map(|rpm| (id.clone(), rpm))).collect(),
        });
        let mut history = self.cooling_history.lock().unwrap();
        sample.at_ms = unix_ms();
        history.push_sample(sample);
    }

    fn cooling_history(&self) -> CoolingHistory {
        let mut history = self.cooling_history.lock().unwrap();
        history.snapshot(unix_ms())
    }

    fn record_cooling_event(&self, kind: CoolingEventKind) {
        let mut history = self.cooling_history.lock().unwrap();
        history.push_event(CoolingEvent { at_ms: unix_ms(), kind });
    }

    fn update_cooling_override(&self, t: &mut Telemetry, cpu_temp: Option<f32>, liquid_temp: Option<f32>) {
        let emergency = cpu_temp.is_some() || liquid_temp.is_some();
        if t.emergency != emergency {
            self.record_cooling_event(if emergency {
                CoolingEventKind::FullSpeedStarted { cpu_temp, liquid_temp }
            } else {
                CoolingEventKind::FullSpeedEnded
            });
            t.emergency = emergency;
        }
    }

    fn ambilight_preview(&self, after: u64) -> Option<Box<opencue_core::ambilight::CaptureState>> {
        self.telemetry(|t| (t.ambilight.sequence != after).then(|| Box::new(t.ambilight.clone())))
    }

    fn rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }

    fn set_config(&self, cfg: Config) {
        let cfg = cfg.normalize();
        if let Err(e) = cfg.save() {
            log::error!("cannot save config: {e}");
        }
        self.apply_config(cfg);
    }

    fn apply_config(&self, cfg: Config) {
        let mut previous = self.config.write().unwrap();
        let mut screen = self.nexus_screen.lock().unwrap();
        if previous.nexus.mode != cfg.nexus.mode {
            screen.mode = cfg.nexus.mode;
        }
        screen.reconcile(&cfg.nexus);
        if previous.active_profile != cfg.active_profile {
            self.record_cooling_event(CoolingEventKind::ActiveProfileChanged {
                from: previous.active_profile.clone(),
                to: cfg.active_profile.clone(),
            });
        }
        *previous = cfg;
        self.rev.fetch_add(1, Ordering::Release);
    }

    fn nexus_screen(&self) -> Screen {
        *self.nexus_screen.lock().unwrap()
    }

    fn swipe_nexus(&self, direction: Swipe) {
        let cfg = self.config.read().unwrap();
        self.nexus_screen.lock().unwrap().swipe(&cfg.nexus, direction);
    }

    fn show_nexus_screen(&self, screen: NexusScreen, page: usize) -> Result<()> {
        let cfg = self.config.read().unwrap();
        if !cfg.nexus.is_visible(screen) {
            bail!("that NEXUS screen is hidden or no longer exists");
        }
        if let NexusScreen::Custom(index) = screen
            && cfg.nexus.page(index, page).is_none()
        {
            bail!("that NEXUS page no longer exists");
        }
        let mut selected = self.nexus_screen.lock().unwrap();
        selected.select(screen);
        selected.page = page;
        Ok(())
    }

    fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let mut cfg = self.config();
        f(&mut cfg);
        self.set_config(cfg);
    }

    fn telemetry<T>(&self, f: impl FnOnce(&mut Telemetry) -> T) -> T {
        f(&mut self.telemetry.lock().unwrap())
    }

    fn set_device(&self, state: DeviceState) {
        self.telemetry(|t| {
            t.devices.retain(|d| d.key != state.key);
            t.devices.push(state);
            t.devices.sort_by(|a, b| a.key.cmp(&b.key));
        });
    }

    fn device_error(&self, found: &Found, error: Option<String>) {
        let key = device_key(found);
        self.telemetry(|t| {
            if let Some(d) = t.devices.iter_mut().find(|d| d.key == key) {
                d.error = error;
            } else {
                t.devices.push(DeviceState {
                    key,
                    kind: found.kind,
                    name: found.info.name.clone(),
                    firmware: "?".into(),
                    serial: found.info.serial.clone(),
                    error,
                });
            }
        });
    }

    fn remove_device(&self, key: &str) {
        self.telemetry(|t| t.devices.retain(|d| d.key != key));
    }

    /// Advance `zone`'s effect clock (kept in telemetry, so the app's preview can follow it).
    fn effect_pos(&self, zone: &str, cfg: &Lighting) -> f64 {
        let now = lighting::unix_now();
        self.telemetry(|t| t.zones.iter_mut().find(|z| z.id == zone).map(|z| z.clock.follow(cfg, now)))
            .unwrap_or_else(|| self.epoch.elapsed().as_secs_f64() * lighting::rate(cfg))
    }
}

fn device_key(found: &Found) -> String {
    let id = if found.info.serial.is_empty() { &found.info.usb_path } else { &found.info.serial };
    format!("{:?}:{id}", found.kind).to_lowercase()
}

fn sensor_value(sensor: Sensor, liquid: Option<f32>, sys: &SystemSensors) -> Option<f32> {
    match sensor {
        Sensor::Liquid => liquid,
        Sensor::Cpu => sys.cpu_temp,
        Sensor::Gpu => sys.gpu_temp,
    }
}

/// Sleep in short steps so a stop request is noticed quickly.
fn nap(shared: &Shared, d: Duration) {
    let end = Instant::now() + d;
    while !shared.stopping() {
        let Some(left) = end.checked_duration_since(Instant::now()) else { break };
        thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Each Commander Core channel is a step further along, so waves ripple from fan to fan.
fn cc_phase(i: usize, n: usize) -> f32 {
    i as f32 / n.max(1) as f32
}

const MM700_PHASE: f32 = 0.5;

/// Strimer cables: zone id, name, and the offset waves get on it.
const STRIMER_ZONES: [(Cable, &str, &str, f32); 2] =
    [(Cable::Atx, STRIMER_ATX, "Strimer 24-pin", 0.25), (Cable::Gpu, STRIMER_GPU, "Strimer GPU", 0.75)];

/// The clock for a zone being (re)connected: its own if it had one, otherwise another zone's, so
/// a device that turns up later shows the same moment of an effect as the rest.
fn zone_clock(t: &Telemetry, id: &str) -> EffectClock {
    let started = |z: &&LightingZone| z.clock.at > 0.0;
    t.zones
        .iter()
        .filter(started)
        .find(|z| z.id == id)
        .or(t.zones.iter().find(started))
        .map_or_else(|| EffectClock { at: lighting::unix_now(), ..Default::default() }, |z| z.clock)
}

/// Lighting frame for one zone.
fn zone_frame(
    sh: &Shared,
    profile: &Profile,
    zone: &str,
    leds: usize,
    phase: f32,
    liquid: Option<f32>,
    sys: &SystemSensors,
) -> Vec<[u8; 3]> {
    let cfg = profile.lighting_for(zone);
    if cfg.effect == opencue_core::config::Effect::Ambilight {
        return sh.telemetry(|t| {
            opencue_core::ambilight::render(t.ambilight.frame.as_ref(), &profile.ambilight, zone, cfg.brightness, leds)
        });
    }
    let pos = sh.effect_pos(zone, &cfg);
    lighting::render(&cfg, pos, leds, phase, sensor_value(cfg.sensor, liquid, sys))
}

fn zones_animated(profile: &Profile, zones: &[&str]) -> bool {
    zones.iter().any(|z| profile.lighting_for(z).effect.is_animated())
}

fn lighting_interval(profile: &Profile, zones: &[&str]) -> Duration {
    if zones.iter().any(|z| profile.lighting_for(z).effect == opencue_core::config::Effect::Ambilight) {
        Duration::from_nanos(1_000_000_000 / opencue_core::ambilight::FPS as u64)
    } else if zones_animated(profile, zones) {
        FRAME
    } else {
        Duration::from_millis(200)
    }
}

// ---------------------------------------------------------------------------------------------
// Commander Core: fans, pump, liquid temperature and RGB

fn run_commander_core(sh: &Shared, found: &Found, has_lcd: bool) -> Result<()> {
    let cc = CommanderCore::open(&found.info, has_lcd)?;
    let key = device_key(found);
    sh.set_device(DeviceState {
        key: key.clone(),
        kind: Kind::CommanderCore,
        name: cc.model.clone(),
        firmware: cc.firmware.clone(),
        serial: found.info.serial.clone(),
        error: None,
    });
    let zones: Vec<(u8, String)> = cc.led_counts.keys().map(|&ch| (ch, format!("cc:{}", channel_name(ch)))).collect();
    sh.telemetry(|t| {
        let clocks: Vec<EffectClock> = zones.iter().map(|(_, id)| zone_clock(t, id)).collect();
        t.zones.retain(|z| !z.id.starts_with("cc:"));
        for (i, (ch, id)) in zones.iter().enumerate() {
            let count = cc.led_counts[ch];
            let name = if *ch == 0 { "Pump".to_string() } else { format!("Fan {ch} · {}", led_device_name(count)) };
            let phase = cc_phase(i, zones.len());
            t.zones.push(LightingZone { id: id.clone(), name, leds: count as usize, phase, clock: clocks[i] });
        }
    });

    let result = commander_core_loop(sh, &cc, &zones);

    if sh.stopping() && sh.config().settings.restore_hardware_on_exit {
        cc.restore_hardware_mode();
    }
    sh.telemetry(|t| {
        t.zones.retain(|z| !z.id.starts_with("cc:"));
        t.channels.clear();
        t.liquid_temp = None;
    });
    result
}

fn commander_core_loop(sh: &Shared, cc: &CommanderCore, zones: &[(u8, String)]) -> Result<()> {
    let zone_ids: Vec<&str> = zones.iter().map(|(_, id)| id.as_str()).collect();
    let mut controllers: BTreeMap<u8, DutyController> = BTreeMap::new();
    let mut last_duties: BTreeMap<u8, u8> = BTreeMap::new();
    let mut last_duty_write = Instant::now();
    // Right after a USB reset (waking from sleep) the Commander Core may not have found its fans
    // yet, so pick up any that turn up later. Once found, a fan stays under control.
    let mut fans: BTreeSet<u8> = cc.fan_channels.iter().copied().collect();
    let mut next_status = Instant::now();
    let mut last_colors: Option<BTreeMap<u8, Vec<[u8; 3]>>> = None;
    let mut last_color_write = Instant::now();
    let mut seen_rev = u64::MAX;
    let mut liquid = None;
    let mut last_iter = Instant::now();

    while !sh.stopping() {
        let now = Instant::now();
        if now - last_iter > RESUME_GAP {
            bail!("resumed from suspend; reinitialising");
        }
        last_iter = now;
        let cfg = sh.config();
        let rev = sh.rev();
        let profile = cfg.profile();
        let sys = sh.telemetry(|t| t.system.clone());

        // Cooling, once a second (immediately after a config change).
        if now >= next_status || rev != seen_rev {
            next_status = now + Duration::from_secs(1);
            let st = cc.status()?;
            for (&ch, _) in st.connected.iter().filter(|(_, ok)| **ok) {
                if fans.insert(ch) {
                    log::info!("Commander Core: {} connected", channel_name(ch));
                }
            }
            liquid = st.liquid_temp;
            let critical_liquid = liquid.filter(|&t| t >= cfg.settings.critical_liquid_temp);
            let critical_cpu = sys.cpu_temp.filter(|&t| t >= cfg.settings.critical_cpu_temp);
            let emergency = critical_liquid.is_some() || critical_cpu.is_some();
            let mut duties = BTreeMap::new();
            for &ch in &fans {
                let pump = ch == 0;
                let ccfg = profile.cooling_for(&channel_name(ch));
                let min = if pump { commander_core::PUMP_MIN_DUTY as f32 } else { cfg.settings.min_fan_duty as f32 };
                let ctrl = controllers.entry(ch).or_default();
                let temp = sensor_value(ccfg.sensor, liquid, &sys);
                let duty = ctrl.update(&curve(&ccfg, pump), temp, min, rev != seen_rev);
                duties.insert(ch, if emergency { 100 } else { duty });
            }
            if duties != last_duties || now - last_duty_write > Duration::from_secs(10) {
                cc.set_duties(&duties)?;
                last_duties = duties.clone();
                last_duty_write = now;
            }
            sh.telemetry(|t| {
                t.liquid_temp = liquid;
                sh.update_cooling_override(t, critical_cpu, critical_liquid);
                t.channels = fans
                    .iter()
                    .map(|&ch| {
                        let name = if ch == 0 { "Pump".into() } else { format!("Fan {ch}") };
                        (
                            channel_name(ch),
                            ChannelState { name, rpm: st.rpm.get(&ch).copied(), duty: duties.get(&ch).copied() },
                        )
                    })
                    .collect();
            });
            if emergency && rev == seen_rev {
                log::warn!("critical temperature (liquid {liquid:?}, cpu {:?}): all fans at 100%", sys.cpu_temp);
            }
        }
        seen_rev = rev;

        // Lighting
        let colors: BTreeMap<u8, Vec<[u8; 3]>> = zones
            .iter()
            .enumerate()
            .map(|(i, (ch, id))| {
                let phase = cc_phase(i, zones.len());
                (*ch, zone_frame(sh, profile, id, cc.led_counts[ch] as usize, phase, liquid, &sys))
            })
            .collect();
        if last_colors.as_ref() != Some(&colors) || now - last_color_write > Duration::from_secs(5) {
            cc.write_colors(&colors)?;
            last_colors = Some(colors);
            last_color_write = now;
        }

        let pause = lighting_interval(profile, &zone_ids);
        thread::sleep(pause.saturating_sub(now.elapsed()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Pump LCD

struct Media {
    key: String,
    frames: Vec<(Vec<u8>, Duration)>,
}

fn run_lcd(sh: &Shared, found: &Found) -> Result<()> {
    let lcd = LcdCap::open(&found.info)?;
    sh.set_device(DeviceState {
        key: device_key(found),
        kind: Kind::LcdCap,
        name: "Pump LCD".into(),
        firmware: "-".into(),
        serial: found.info.serial.clone(),
        error: None,
    });
    let result = lcd_loop(sh, &lcd);
    if sh.stopping() && sh.config().settings.restore_hardware_on_exit {
        lcd.restore_hardware_mode();
    }
    result
}

fn lcd_loop(sh: &Shared, lcd: &LcdCap) -> Result<()> {
    let mut applied: Option<(u8, u16)> = None;
    let mut media: Option<Media> = None;
    // The last rendered screen's pixels and its JPEG.
    let mut last: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut frame = 0usize;
    let mut next = Instant::now();
    let mut seen_rev = u64::MAX;
    let mut last_iter = Instant::now();

    while !sh.stopping() {
        let now = Instant::now();
        if now - last_iter > RESUME_GAP {
            bail!("resumed from suspend; reinitialising");
        }
        last_iter = now;
        let cfg = sh.config();
        let rev = sh.rev();
        let lc = cfg.profile().lcd.clone();
        if applied != Some((lc.brightness, lc.rotation)) {
            lcd.set_brightness(lc.brightness)?;
            lcd.set_rotation(lc.rotation)?;
            applied = Some((lc.brightness, lc.rotation));
        }
        if rev != seen_rev {
            next = now; // redraw immediately on config change
            seen_rev = rev;
        }

        let want_media = lc.mode == LcdMode::Image && !lc.image.is_empty();
        if want_media {
            let key = format!("{}|{}|{}", lc.image, lc.cover, lc.background);
            if media.as_ref().is_none_or(|m| m.key != key) {
                let frames = match render::lcd::load_media(
                    lc.image.as_ref(),
                    lc.cover,
                    opencue_core::config::parse_color(&lc.background),
                ) {
                    Ok(frames) => {
                        log::info!("LCD: loaded {} ({} frames)", lc.image, frames.len());
                        frames.iter().map(|f| (render::lcd::encode_jpeg(&f.image), f.delay)).collect()
                    }
                    Err(e) => {
                        log::error!("LCD: cannot load {}: {e:#}", lc.image);
                        Vec::new()
                    }
                };
                media = Some(Media { key, frames });
                frame = 0;
                next = Instant::now();
            }
        }

        if Instant::now() >= next {
            match media.as_ref().filter(|m| want_media && !m.frames.is_empty()) {
                Some(m) => {
                    let (jpeg, delay) = &m.frames[frame % m.frames.len()];
                    lcd.write_jpeg(jpeg)?;
                    frame = (frame + 1) % m.frames.len();
                    // Still images are re-sent periodically so the panel never falls back to its own screen.
                    next += if m.frames.len() == 1 { Duration::from_millis(500) } else { *delay };
                    if next < Instant::now() {
                        next = Instant::now(); // running behind (slow USB); don't try to catch up
                    }
                }
                None => {
                    let t = sh.telemetry(|t| t.clone());
                    let img = render::lcd::render(&lc, &t, cfg.settings.fahrenheit);
                    // Readings often hold steady for a while; encoding is most of the cost.
                    if last.as_ref().is_none_or(|(prev, _)| prev != img.as_raw()) {
                        let jpeg = render::lcd::encode_jpeg(&img);
                        last = Some((img.into_raw(), jpeg));
                    }
                    if let Some((_, jpeg)) = &last {
                        lcd.write_jpeg(jpeg)?;
                    }
                    next = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        thread::sleep(next.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// iCUE NEXUS

fn run_nexus(sh: &Arc<Shared>, found: &Found) -> Result<()> {
    let (nexus, touch) = Nexus::open(&found.info)?;
    sh.set_device(DeviceState {
        key: device_key(found),
        kind: Kind::Nexus,
        name: "iCUE NEXUS".into(),
        firmware: nexus.firmware.clone(),
        serial: found.info.serial.clone(),
        error: None,
    });

    let (tx, rx) = mpsc::channel::<Touch>();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let reader_stop = reader_stop.clone();
        thread::spawn(move || {
            while !reader_stop.load(Ordering::Relaxed) {
                match touch.read(Duration::from_millis(200)) {
                    Ok(Some(ev)) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("Nexus touch reader stopped: {e}");
                        break;
                    }
                }
            }
        })
    };

    let result = nexus_loop(sh, &nexus, &rx);
    reader_stop.store(true, Ordering::Relaxed);
    let _ = reader.join();
    if sh.stopping() && sh.config().settings.restore_hardware_on_exit {
        nexus.restore_hardware_mode();
    }
    result
}

fn nexus_loop(sh: &Arc<Shared>, nexus: &Nexus, touches: &mpsc::Receiver<Touch>) -> Result<()> {
    let mut brightness = None;
    let mut pressed = None;
    let mut contact: Option<(Contact, Screen, u64)> = None;
    let mut next_render = Instant::now();
    let mut seen_rev = u64::MAX;
    let mut seen_screen = None;

    while !sh.stopping() {
        let (cfg, screen, rev) = {
            let cfg = sh.config.read().unwrap();
            (cfg.clone(), sh.nexus_screen(), sh.rev())
        };
        let nx = &cfg.nexus;
        if brightness != Some(nx.brightness) {
            nexus.set_brightness(nx.brightness)?;
            brightness = Some(nx.brightness);
        }
        if rev != seen_rev || seen_screen != Some(screen) {
            seen_rev = rev;
            seen_screen = Some(screen);
            pressed = None;
            next_render = Instant::now();
        }

        if Instant::now() >= next_render {
            let t = sh.telemetry(|t| t.clone());
            let img = render::nexus::render(nx, screen.current(), screen.page, pressed, &t, cfg.settings.fahrenheit);
            nexus.write_rgba(img.as_raw())?;
            // The progress bar moves, and track changes should show up quickly.
            let live =
                matches!(screen.mode, NexusMode::Media | NexusMode::Gaming | NexusMode::Call | NexusMode::Agents);
            let every = if live { Duration::from_millis(500) } else { Duration::from_secs(1) };
            next_render = Instant::now() + every;
        }

        match touches
            .recv_timeout(next_render.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)))
        {
            Ok(ev) => {
                log::debug!("Nexus touch: pressed={} x={}", ev.pressed, ev.x);
                if ev.pressed {
                    if let Some((touch, _, _)) = &mut contact {
                        if !touch.move_to(ev.x) && pressed.take().is_some() {
                            next_render = Instant::now();
                        }
                    } else {
                        contact = Some((Contact::new(ev.x), screen, rev));
                        pressed = nexus_control_at(sh, nx, screen, ev.x);
                        if pressed.is_some() {
                            next_render = Instant::now();
                        }
                    }
                } else if let Some((touch, started_on, started_rev)) = contact.take() {
                    if pressed.take().is_some() {
                        next_render = Instant::now();
                    }
                    match touch.finish() {
                        Some(Gesture::Swipe(direction)) => sh.swipe_nexus(direction),
                        Some(Gesture::Tap(x))
                            if started_on == screen
                                && started_rev == rev
                                && sh.nexus_screen() == screen
                                && sh.rev() == rev =>
                        {
                            nexus_tap(sh, nx, screen, x);
                        }
                        _ => {}
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("Nexus touch reader stopped"),
        }
    }
    Ok(())
}

fn nexus_control_at(sh: &Shared, nx: &NexusConfig, screen: Screen, x: u16) -> Option<usize> {
    match screen.mode {
        NexusMode::Agents => sh.telemetry(|t| render::nexus::agent_control_at(x, &t.agents)),
        NexusMode::Buttons => render::nexus::button_at(x, nx.page(screen.button_screen, screen.page)?.buttons.len()),
        NexusMode::Media => render::nexus::media_control_at(x),
        NexusMode::Call => render::nexus::call_control_at(x),
        NexusMode::Sysinfo | NexusMode::Clock | NexusMode::Gaming => None,
    }
}

fn nexus_tap(sh: &Arc<Shared>, nx: &NexusConfig, screen: Screen, x: u16) {
    let control = nexus_control_at(sh, nx, screen, x);
    match (screen.mode, control) {
        (NexusMode::Agents, Some(i)) => {
            let terminal = sh.telemetry(|t| {
                render::nexus::agent_tiles(&t.agents).get(i).map(|tile| tile.agent.map(|a| a.terminal.clone()))
            });
            if let Some(terminal) = terminal {
                log::info!("Nexus: show agent {terminal:?} in herdr (touch x={x})");
                show_agent(terminal);
            }
        }
        (NexusMode::Call, Some(i)) => {
            let cmd = opencue_core::config::DISCORD_ACTIONS[i].0;
            log::info!("Nexus: Discord '{cmd}' (touch x={x})");
            let _ = sh.discord.send(discord::Request::Action(cmd.into()));
        }
        (NexusMode::Media, control) => {
            let cmd = control.map_or("switch_player", |i| render::nexus::MEDIA_CONTROLS[i]);
            log::info!("Nexus: media '{cmd}' (touch x={x})");
            let _ = sh.media.send(cmd.into());
        }
        (NexusMode::Buttons, Some(i)) => {
            let Some(button) = nx.page(screen.button_screen, screen.page).and_then(|page| page.buttons.get(i)) else {
                return;
            };
            log::info!("Nexus: '{}' tapped (touch x={x})", button.label);
            let action = button.action.clone();
            if matches!(action, Action::Page(_)) {
                if let Err(e) = perform(sh, &action) {
                    log::error!("Nexus action {action:?} failed: {e:#}");
                }
                return;
            }
            let sh = sh.clone();
            thread::spawn(move || {
                if let Err(e) = perform(&sh, &action) {
                    log::error!("Nexus action {action:?} failed: {e:#}");
                }
            });
        }
        _ => {}
    }
}

pub fn perform(sh: &Shared, action: &Action) -> Result<()> {
    match action {
        Action::None => Ok(()),
        Action::Keys(combo) => actions::press_combo(&actions::parse_combo(combo)?),
        // Volume is the system's; everything else goes to the media player.
        Action::Media(key) if matches!(key.as_str(), "volume_up" | "volume_down" | "mute") => {
            actions::press_combo(&[actions::key_code(key).ok_or_else(|| anyhow!("unknown media key {key}"))?])
        }
        Action::Media(cmd) => {
            sh.media.send(cmd.clone()).map_err(|_| anyhow!("media thread stopped"))?;
            Ok(())
        }
        Action::Discord(cmd) => {
            if !sh.telemetry(|t| t.discord.connected) {
                bail!("not connected to Discord");
            }
            sh.discord.send(discord::Request::Action(cmd.clone())).map_err(|_| anyhow!("Discord thread stopped"))?;
            Ok(())
        }
        Action::Command(cmd) => actions::run_command(cmd),
        Action::Url(url) => actions::open_url(url),
        Action::Text(text) => actions::type_text(text),
        Action::Profile(name) => {
            if !sh.config().profiles.contains_key(name) {
                bail!("no profile named {name}");
            }
            sh.update_config(|c| c.active_profile = name.clone());
            Ok(())
        }
        Action::Page(which) => {
            let cfg = sh.config.read().unwrap();
            sh.nexus_screen.lock().unwrap().change_page(&cfg.nexus, which)
        }
        Action::CycleLcd => {
            sh.update_config(|c| {
                let lcd = &mut c.profile_mut().lcd;
                let modes = LcdMode::ALL;
                let mut i = modes.iter().position(|m| *m == lcd.mode).unwrap_or(0);
                loop {
                    i = (i + 1) % modes.len();
                    let m = modes[i];
                    if !(m == LcdMode::Image && lcd.image.is_empty()) {
                        lcd.mode = m;
                        break;
                    }
                }
            });
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// MM700 mousepad

fn run_mm700(sh: &Shared, found: &Found) -> Result<()> {
    let pad = Mm700::open(&found.info)?;
    sh.set_device(DeviceState {
        key: device_key(found),
        kind: Kind::Mm700,
        name: "MM700 RGB mousepad".into(),
        firmware: pad.firmware.clone(),
        serial: found.info.serial.clone(),
        error: None,
    });
    sh.telemetry(|t| {
        let clock = zone_clock(t, "mm700");
        t.zones.retain(|z| z.id != "mm700");
        t.zones.push(LightingZone {
            id: "mm700".into(),
            name: "MM700 mousepad".into(),
            leds: mm700::ZONES,
            phase: MM700_PHASE,
            clock,
        });
    });
    let result = (|| -> Result<()> {
        let mut last: Option<Vec<[u8; 3]>> = None;
        let mut last_write = Instant::now();
        let mut last_keepalive = Instant::now();
        while !sh.stopping() {
            let now = Instant::now();
            let cfg = sh.config();
            let (liquid, sys) = sh.telemetry(|t| (t.liquid_temp, t.system.clone()));
            let colors = zone_frame(sh, cfg.profile(), "mm700", mm700::ZONES, MM700_PHASE, liquid, &sys);
            if last.as_ref() != Some(&colors) || now - last_write > Duration::from_secs(5) {
                pad.write_colors(&colors)?;
                last = Some(colors);
                last_write = now;
            }
            if now - last_keepalive > Duration::from_secs(20) {
                pad.keepalive()?;
                last_keepalive = now;
            }
            let pause = lighting_interval(cfg.profile(), &["mm700"]);
            thread::sleep(pause.saturating_sub(now.elapsed()));
        }
        Ok(())
    })();
    if sh.stopping() && sh.config().settings.restore_hardware_on_exit {
        pad.restore_hardware_mode();
    }
    sh.telemetry(|t| t.zones.retain(|z| z.id != "mm700"));
    result
}

// ---------------------------------------------------------------------------------------------
// Lian Li Strimer Plus V2 cables

fn run_strimer(sh: &Shared, found: &Found) -> Result<()> {
    let strimer = Strimer::open(&found.info)?;
    sh.set_device(DeviceState {
        key: device_key(found),
        kind: Kind::Strimer,
        name: "Lian Li Strimer Plus V2".into(),
        firmware: "-".into(),
        serial: found.info.serial.clone(),
        error: None,
    });
    let ids: Vec<&str> = STRIMER_ZONES.iter().map(|z| z.1).collect();
    sh.telemetry(|t| {
        for &(cable, id, name, phase) in &STRIMER_ZONES {
            let clock = zone_clock(t, id);
            t.zones.retain(|z| z.id != id);
            t.zones.push(LightingZone { id: id.into(), name: name.into(), leds: cable.leds(), phase, clock });
        }
    });
    let result = (|| -> Result<()> {
        let mut last: Option<Vec<Show>> = None;
        let mut last_write = Instant::now();
        while !sh.stopping() {
            let now = Instant::now();
            let cfg = sh.config();
            let profile = cfg.profile();
            let (liquid, sys) = sh.telemetry(|t| (t.liquid_temp, t.system.clone()));
            let all = profile.lighting_for("*");
            // Linked cables show the same moment of an effect, so they share the 24-pin's offset.
            let linked = profile.strimer_linked;
            // Effects the controller has built in run there, smoothly; the rest are drawn here.
            let shows: Vec<Show> = STRIMER_ZONES
                .iter()
                .map(|&(cable, id, _, phase)| {
                    let phase = if linked { STRIMER_ZONES[0].3 } else { phase };
                    match Builtin::for_lighting(&profile.lighting_for(id), &all) {
                        Some(builtin) => Show::Builtin(builtin),
                        None => Show::Frame(zone_frame(sh, profile, id, cable.leds(), phase, liquid, &sys)),
                    }
                })
                .collect();
            if last.as_ref() != Some(&shows) || now - last_write > Duration::from_secs(5) || strimer.confirm_due() {
                strimer.show(&shows[0], &shows[1], linked)?;
                last = Some(shows);
                last_write = now;
            }
            let drawn: Vec<&str> = STRIMER_ZONES
                .iter()
                .filter(|z| Builtin::for_lighting(&profile.lighting_for(z.1), &all).is_none())
                .map(|z| z.1)
                .collect();
            let pause = lighting_interval(profile, &drawn);
            thread::sleep(pause.saturating_sub(now.elapsed()));
        }
        Ok(())
    })();
    if sh.stopping() && sh.config().settings.restore_hardware_on_exit {
        strimer.restore_hardware_mode();
    }
    sh.telemetry(|t| t.zones.retain(|z| !ids.contains(&z.id.as_str())));
    result
}

// ---------------------------------------------------------------------------------------------
// Media players (MPRIS)

/// Tracks the active player while the Nexus shows it, and runs media commands at any time.
/// Without any player, commands fall back to media key presses.
fn run_media(sh: &Shared, commands: mpsc::Receiver<String>) {
    let mut mpris = media::Mpris::new();
    let mut tracking = false;
    while !sh.stopping() {
        let active = sh.nexus_screen().mode == NexusMode::Media;
        let wait = if active { Duration::from_millis(500) } else { Duration::from_secs(1) };
        let cmd = match commands.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if !active && cmd.is_none() {
            if tracking {
                sh.telemetry(|t| t.now_playing = None);
                tracking = false;
            }
            continue;
        }
        mpris.refresh();
        if let Some(cmd) = cmd {
            let res = if mpris.has_player() || cmd == "switch_player" {
                mpris.command(&cmd)
            } else {
                actions::key_code(&cmd)
                    .ok_or_else(|| anyhow!("no media player is running"))
                    .and_then(|k| actions::press_combo(&[k]))
            };
            if let Err(e) = res {
                log::warn!("media '{cmd}': {e:#}");
            }
        }
        if active {
            let np = mpris.now_playing();
            sh.telemetry(|t| t.now_playing = np);
            tracking = true;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Game stats (MangoHud logs)

/// Follows the running game's MangoHud log while the Nexus shows game stats, keeps the log folder
/// in place and deletes logs of games that have closed.
fn run_game_stats(sh: &Shared) {
    let mut tracker = LogTracker::new();
    let mut tracking = false;
    let mut last_clean: Option<Instant> = None;
    while !sh.stopping() {
        if last_clean.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            gamestats::maintain_log_dir();
            last_clean = Some(Instant::now());
        }
        if sh.nexus_screen().mode == NexusMode::Gaming {
            let stats = tracker.poll();
            sh.telemetry(|t| t.game = stats);
            tracking = true;
            nap(sh, Duration::from_millis(500));
        } else {
            if tracking {
                sh.telemetry(|t| t.game = None);
                tracker = LogTracker::new();
                tracking = false;
            }
            nap(sh, Duration::from_secs(1));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// AI agents (herdr) and plan usage

/// How long to wait before following herdr again after it stopped or couldn't be reached.
const HERDR_RETRY: Duration = Duration::from_secs(3);
/// No line from herdr for this long, heartbeats included, and the stream is started again.
const HERDR_SILENCE: Duration = Duration::from_secs(40);
/// How often agents' context windows are read again: they fill during a turn without an event.
const CONTEXT_REFRESH: Duration = Duration::from_secs(5);
const USAGE_REFRESH: Duration = Duration::from_secs(5 * 60);
const USAGE_RETRY: Duration = Duration::from_secs(60);

fn show_agent(terminal: Option<String>) {
    thread::spawn(move || {
        if let Err(e) = agents::show(terminal.as_deref()) {
            log::warn!("cannot show agent {terminal:?} in herdr: {e:#}");
        }
    });
}

/// Follows herdr's agents while the Nexus shows them, through herdr's event stream: a status
/// change reaches the screen as it happens, and nothing runs while herdr is quiet.
fn run_herdr(sh: &Shared) {
    let publish = |list: Vec<opencue_core::telemetry::Agent>, status: &str| {
        sh.telemetry(|t| {
            if t.agents.agents != list || t.agents.status != status {
                t.agents.agents = list;
                t.agents.status = status.into();
            }
        });
    };
    let mut subscription: Option<agents::Subscription> = None;
    let mut terminals = agents::Terminals::default();
    let mut heard = Instant::now();
    let mut retry_at = Instant::now();
    let mut context_at = Instant::now();
    let mut tracking = false;
    while !sh.stopping() {
        if sh.nexus_screen().mode != NexusMode::Agents {
            if tracking {
                subscription = None;
                publish(Vec::new(), "");
                tracking = false;
            }
            nap(sh, Duration::from_millis(250));
            continue;
        }
        tracking = true;
        let Some(events) = &subscription else {
            if Instant::now() >= retry_at {
                match agents::Subscription::start() {
                    Ok(started) => {
                        subscription = Some(started);
                        terminals = agents::Terminals::default();
                        heard = Instant::now();
                        context_at = Instant::now() + CONTEXT_REFRESH;
                    }
                    Err(status) => {
                        publish(Vec::new(), &status);
                        retry_at = Instant::now() + HERDR_RETRY;
                    }
                }
            } else {
                nap(sh, Duration::from_millis(250));
            }
            continue;
        };
        if Instant::now() >= context_at {
            publish(terminals.agents_with_context(), "");
            context_at = Instant::now() + CONTEXT_REFRESH;
        }
        match events.lines.recv_timeout(Duration::from_millis(250)) {
            Ok(line) => {
                heard = Instant::now();
                match terminals.apply(&line) {
                    agents::Update::Changed => {
                        publish(terminals.agents_with_context(), "");
                        context_at = Instant::now() + CONTEXT_REFRESH;
                    }
                    agents::Update::Unchanged => {}
                    agents::Update::Resubscribe => subscription = None,
                }
            }
            // herdr sends a heartbeat every 15 s: a longer silence means the stream is stuck.
            Err(RecvTimeoutError::Timeout) if heard.elapsed() > HERDR_SILENCE => subscription = None,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                subscription = None;
                publish(Vec::new(), "herdr isn't running");
                retry_at = Instant::now() + HERDR_RETRY;
            }
        }
    }
}

/// Refreshes plan usage every few minutes while the Nexus shows the agents screen. The last
/// numbers stay on screen between refreshes and while a refresh fails.
fn run_usage(sh: &Shared) {
    let mut next: Option<Instant> = None;
    while !sh.stopping() {
        if sh.nexus_screen().mode == NexusMode::Agents && next.is_none_or(|at| Instant::now() >= at) {
            let previous = sh.telemetry(|t| t.agents.usage.clone());
            let usage = agents::fetch_usage(&previous);
            let failed = usage.iter().any(|p| p.error.is_some());
            sh.telemetry(|t| t.agents.usage = usage);
            next = Some(Instant::now() + if failed { USAGE_RETRY } else { USAGE_REFRESH });
        }
        nap(sh, Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------------------------
// IPC

fn handle_client(sh: Arc<Shared>, stream: UnixStream) {
    let Ok(write_half) = stream.try_clone() else { return };
    let mut writer = std::io::BufWriter::new(write_half);
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let response = match serde_json::from_str::<Request>(&line) {
            Err(e) => Response::Error(format!("bad request: {e}")),
            Ok(Request::Telemetry) => Response::Telemetry(Box::new(sh.telemetry_snapshot())),
            Ok(Request::CoolingHistory) => Response::CoolingHistory(sh.cooling_history()),
            Ok(Request::GetConfig) => Response::Config(Box::new(sh.config())),
            Ok(Request::SetConfig(cfg)) => {
                sh.set_config(*cfg);
                Response::Ok
            }
            Ok(Request::SetProfile(name)) => match perform(&sh, &Action::Profile(name)) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(e.to_string()),
            },
            Ok(Request::RunAction(action)) => match perform(&sh, &action) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(format!("{e:#}")),
            },
            Ok(Request::ShowNexusScreen(screen)) => match sh.show_nexus_screen(screen, 0) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(e.to_string()),
            },
            Ok(Request::ShowNexusPage { screen, page }) => {
                match sh.show_nexus_screen(NexusScreen::Custom(screen), page) {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::Error(e.to_string()),
                }
            }
            Ok(Request::DiscordConnect) => {
                let _ = sh.discord.send(discord::Request::Connect);
                Response::Ok
            }
            Ok(Request::DiscordDisconnect) => {
                let _ = sh.discord.send(discord::Request::Disconnect);
                Response::Ok
            }
            Ok(Request::AmbilightStart) => {
                let _ = sh.ambilight.send(true);
                Response::Ok
            }
            Ok(Request::AmbilightStop) => {
                let _ = sh.ambilight.send(false);
                Response::Ok
            }
            Ok(Request::AmbilightPreview(after)) => Response::AmbilightPreview(sh.ambilight_preview(after)),
            Ok(Request::ShowAgent(terminal)) => {
                show_agent(terminal);
                Response::Ok
            }
            Ok(Request::Rescan) => {
                sh.rescan.store(true, Ordering::Relaxed);
                Response::Ok
            }
        };
        let Ok(mut out) = serde_json::to_string(&response) else { break };
        out.push('\n');
        if writer.write_all(out.as_bytes()).and_then(|_| writer.flush()).is_err() {
            break;
        }
    }
}

fn start_ipc(sh: Arc<Shared>) -> Result<()> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        bail!("another opencue daemon is already running ({})", path.display());
    }
    let _ = std::fs::remove_file(&path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("cannot listen on {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sh = sh.clone();
            thread::spawn(move || handle_client(sh, stream));
        }
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Manager

struct Worker {
    handle: JoinHandle<()>,
    done: Arc<AtomicBool>,
    started: Instant,
}

/// Failing device: when to try again, current backoff, last error (logged once).
struct Retry {
    at: Instant,
    backoff: Duration,
    error: String,
}

fn spawn_worker(sh: &Arc<Shared>, f: Found, has_lcd: bool) -> Result<Worker> {
    let done = Arc::new(AtomicBool::new(false));
    let key = device_key(&f);
    let handle = {
        let (sh, done) = (sh.clone(), done.clone());
        thread::Builder::new().name(key.clone()).spawn(move || {
            // A panic is treated like any other error, so the device is reopened instead of
            // freezing until the daemon restarts.
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match f.kind {
                Kind::CommanderCore => run_commander_core(&sh, &f, has_lcd),
                Kind::LcdCap => run_lcd(&sh, &f),
                Kind::Nexus => run_nexus(&sh, &f),
                Kind::Mm700 => run_mm700(&sh, &f),
                Kind::Strimer => run_strimer(&sh, &f),
            }))
            .unwrap_or_else(|panic| {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                Err(anyhow!("crashed: {msg}"))
            });
            match res {
                Ok(()) => sh.remove_device(&key),
                Err(e) => sh.device_error(&f, Some(format!("{e:#}"))),
            }
            done.store(true, Ordering::Relaxed);
        })?
    };
    Ok(Worker { handle, done, started: Instant::now() })
}

pub fn run() -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;

    let (media_tx, media_rx) = mpsc::channel();
    let (discord_tx, discord_rx) = mpsc::channel();
    let (ambilight_tx, ambilight_rx) = mpsc::channel();
    let config = Config::load();
    let mut nexus_screen = Screen { mode: config.nexus.mode, ..Default::default() };
    nexus_screen.reconcile(&config.nexus);
    let sh = Arc::new(Shared {
        config: RwLock::new(config),
        rev: AtomicU64::new(0),
        telemetry: Mutex::new(Telemetry::default()),
        cooling_history: Mutex::default(),
        stop,
        rescan: AtomicBool::new(false),
        nexus_screen: Mutex::new(nexus_screen),
        media: media_tx,
        discord: discord_tx,
        ambilight: ambilight_tx,
        epoch: Instant::now(),
    });
    start_ipc(sh.clone())?;
    log::info!("OpenCUE daemon {} started; socket {}", env!("CARGO_PKG_VERSION"), socket_path().display());

    let sensors = {
        let sh = sh.clone();
        thread::spawn(move || {
            let mut reader = SensorReader::new();
            let mut next_history = Instant::now();
            while !sh.stopping() {
                let s = reader.read();
                sh.telemetry(|t| t.system = s);
                let now = Instant::now();
                if now >= next_history {
                    sh.sample_cooling();
                    next_history = now + Duration::from_millis(COOLING_SAMPLE_MS);
                }
                nap(&sh, Duration::from_secs(1));
            }
        })
    };

    let media = {
        let sh = sh.clone();
        thread::Builder::new().name("media".into()).spawn(move || run_media(&sh, media_rx))?
    };

    let game_stats = {
        let sh = sh.clone();
        thread::Builder::new().name("game-stats".into()).spawn(move || run_game_stats(&sh))?
    };

    let discord = {
        let sh = sh.clone();
        thread::Builder::new().name("discord".into()).spawn(move || {
            discord::run(|| sh.stopping(), |state| sh.telemetry(|t| t.discord = state.clone()), discord_rx)
        })?
    };

    let herdr = {
        let sh = sh.clone();
        thread::Builder::new().name("herdr".into()).spawn(move || run_herdr(&sh))?
    };

    // Not joined on exit: a slow usage request shouldn't hold up shutdown.
    {
        let sh = sh.clone();
        thread::Builder::new().name("usage".into()).spawn(move || run_usage(&sh))?;
    }

    let ambilight = {
        let sh = sh.clone();
        thread::Builder::new().name("ambilight".into()).spawn(move || capture::run(sh, ambilight_rx))?
    };

    let mut workers: HashMap<String, Worker> = HashMap::new();
    let mut retry: HashMap<String, Retry> = HashMap::new();
    while !sh.stopping() {
        let now = Instant::now();

        // Reap workers that exited; back off the ones that failed.
        let finished: Vec<String> =
            workers.iter().filter(|(_, w)| w.done.load(Ordering::Relaxed)).map(|(k, _)| k.clone()).collect();
        for key in finished {
            let _ = workers.remove(&key).unwrap().handle.join();
            let err = sh.telemetry(|t| t.devices.iter().find(|d| d.key == key).and_then(|d| d.error.clone()));
            if let Some(err) = err {
                let r = retry.entry(key.clone()).or_insert(Retry {
                    at: now,
                    backoff: Duration::from_millis(500),
                    error: String::new(),
                });
                r.backoff = (r.backoff * 2).min(Duration::from_secs(30));
                r.at = now + r.backoff;
                if r.error != err {
                    log::error!("{key}: {err}");
                    r.error = err;
                }
            }
        }
        // A worker that has stayed up for a while has recovered.
        retry.retain(|key, _| {
            let healthy = workers.get(key).is_some_and(|w| w.started.elapsed() > Duration::from_secs(15));
            if healthy {
                log::info!("{key}: recovered");
            }
            !healthy
        });

        let found = discover();
        let has_lcd = found.iter().any(|f| f.kind == Kind::LcdCap);
        let present: Vec<String> = found.iter().map(device_key).collect();
        for f in found {
            let key = device_key(&f);
            if workers.contains_key(&key) || retry.get(&key).is_some_and(|r| now < r.at) {
                continue;
            }
            workers.insert(key, spawn_worker(&sh, f, has_lcd)?);
        }
        // Forget devices that were unplugged.
        retry.retain(|k, _| present.contains(k));
        sh.telemetry(|t| t.devices.retain(|d| present.contains(&d.key)));

        for _ in 0..20 {
            if sh.stopping() || sh.rescan.swap(false, Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    log::info!("shutting down; handing devices back to hardware mode");
    for (_, w) in workers {
        let _ = w.handle.join();
    }
    let _ = sensors.join();
    let _ = media.join();
    let _ = game_stats.join();
    let _ = herdr.join();
    let _ = discord.join();
    let _ = ambilight.join();
    let _ = std::fs::remove_file(socket_path());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencue_core::ambilight::{CaptureState, HEIGHT, ScreenFrame, WIDTH};
    use opencue_core::config::Effect;

    fn shared() -> Shared {
        Shared {
            config: RwLock::new(Config::default()),
            rev: AtomicU64::new(0),
            telemetry: Mutex::new(Telemetry::default()),
            cooling_history: Mutex::default(),
            stop: Arc::new(AtomicBool::new(false)),
            rescan: AtomicBool::new(false),
            nexus_screen: Mutex::new(Screen::default()),
            media: mpsc::channel().0,
            discord: mpsc::channel().0,
            ambilight: mpsc::channel().0,
            epoch: Instant::now(),
        }
    }

    #[test]
    fn cooling_history_returns_recent_readings_with_missing_sensors_intact() {
        let sh = shared();
        sh.cooling_history.lock().unwrap().push_sample(CoolingSample {
            at_ms: unix_ms() - opencue_core::telemetry::COOLING_HISTORY_MS - 1000,
            ..Default::default()
        });
        sh.telemetry(|t| {
            t.system.cpu_temp = Some(54.0);
            t.system.cpu_load = Some(42.0);
            t.channels.insert("fan1".into(), ChannelState { rpm: Some(900), ..Default::default() });
            t.channels.insert("fan2".into(), ChannelState::default());
        });
        sh.sample_cooling();
        let history = sh.cooling_history();
        assert_eq!(history.samples.len(), 1);
        let sample = &history.samples[0];
        assert_eq!(sample.cpu_temp, Some(54.0));
        assert_eq!(sample.cpu_load, Some(42.0));
        assert_eq!(sample.gpu_load, None);
        assert_eq!(sample.liquid_temp, None);
        assert_eq!(sample.rpm.get("fan1"), Some(&900));
        assert_eq!(sample.rpm.get("fan2"), None);
    }

    #[test]
    fn cooling_markers_are_recorded_only_when_state_changes() {
        let sh = shared();
        let mut cfg = sh.config();
        let previous = cfg.active_profile.clone();
        cfg.profiles.insert("Quiet".into(), Profile::default());
        cfg.active_profile = "Quiet".into();
        sh.apply_config(cfg.clone());
        sh.apply_config(cfg);
        sh.telemetry(|t| {
            sh.update_cooling_override(t, Some(98.0), None);
            sh.update_cooling_override(t, Some(99.0), None);
            sh.update_cooling_override(t, None, None);
            sh.update_cooling_override(t, None, None);
        });
        let kinds: Vec<_> = sh.cooling_history().events.into_iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            [
                CoolingEventKind::ActiveProfileChanged { from: previous, to: "Quiet".into() },
                CoolingEventKind::FullSpeedStarted { cpu_temp: Some(98.0), liquid_temp: None },
                CoolingEventKind::FullSpeedEnded,
            ]
        );
    }

    #[test]
    fn preview_only_transfers_changed_frames_and_telemetry_omits_pixels() {
        let sh = shared();
        let frame = ScreenFrame { pixels: vec![[80, 20, 200]; WIDTH * HEIGHT] };
        sh.set_ambilight_frame(frame.clone());
        let state = sh.ambilight_preview(0).unwrap();
        assert_eq!(state.frame.as_ref(), Some(&frame));
        sh.set_ambilight_frame(frame.clone());
        assert!(sh.ambilight_preview(state.sequence).is_none());
        assert!(sh.telemetry_snapshot().ambilight.frame.is_none());
        assert_eq!(sh.telemetry(|t| t.ambilight.frame.clone()), Some(frame));
        sh.set_ambilight(CaptureState::default());
        let stopped = sh.ambilight_preview(state.sequence).unwrap();
        assert!(stopped.sequence > state.sequence);
        assert!(!stopped.active && stopped.frame.is_none());
    }

    #[test]
    fn ambilight_uses_sixty_hz_without_changing_other_effects() {
        let mut profile = Profile::default();
        assert_eq!(lighting_interval(&profile, &["cc:fan1"]), FRAME);
        profile.lighting.insert("cc:fan1".into(), Lighting { effect: Effect::Ambilight, ..Default::default() });
        let interval = lighting_interval(&profile, &["cc:fan1"]);
        assert!(interval < Duration::from_millis(17));
        assert!(interval >= Duration::from_millis(16));
        assert_eq!(lighting_interval(&profile, &["mm700"]), FRAME);
        profile.lighting.insert("*".into(), Lighting { effect: Effect::Off, ..Default::default() });
        assert_eq!(lighting_interval(&profile, &["mm700"]), Duration::from_millis(200));
    }
}
