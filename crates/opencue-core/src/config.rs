//! Persistent configuration: profiles (cooling, lighting, LCD) plus Nexus pages and settings.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("opencue")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

/// Where images picked in the GUI are copied, so the config never points at a moved file.
pub fn media_dir() -> PathBuf {
    config_dir().join("media")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sensor {
    #[default]
    Liquid,
    Cpu,
    Gpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FanMode {
    #[default]
    Preset,
    Fixed,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Quiet,
    #[default]
    Balanced,
    Performance,
    Max,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelCooling {
    pub mode: FanMode,
    pub preset: Preset,
    pub sensor: Sensor,
    pub fixed: u8,
    /// (temperature °C, duty %) for custom curves.
    pub points: Vec<(f32, f32)>,
}

impl Default for ChannelCooling {
    fn default() -> Self {
        Self {
            mode: FanMode::Preset,
            preset: Preset::Balanced,
            sensor: Sensor::Liquid,
            fixed: 50,
            points: vec![(25.0, 30.0), (30.0, 40.0), (35.0, 55.0), (40.0, 75.0), (45.0, 100.0)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Off,
    Static,
    Gradient,
    Breathing,
    ColorShift,
    Rainbow,
    #[default]
    RainbowWave,
    ColorWave,
    Spinner,
    Marquee,
    Twinkle,
    Temperature,
    Ambilight,
    // Animations built into the Lian Li Strimer controller; only the Strimer zones offer them.
    Snooker,
    Mixing,
    PingPong,
    Runway,
    Painting,
    Tide,
    BlowUp,
    Meteor,
    ColorTransfer,
    FadeOut,
    Contest,
    CrossOver,
    Parallel,
    ShockWave,
    Ripple,
    Drizzling,
}

impl Effect {
    pub const ALL: [Effect; 13] = [
        Effect::Off,
        Effect::Static,
        Effect::Gradient,
        Effect::Breathing,
        Effect::ColorShift,
        Effect::Rainbow,
        Effect::RainbowWave,
        Effect::ColorWave,
        Effect::Spinner,
        Effect::Marquee,
        Effect::Twinkle,
        Effect::Temperature,
        Effect::Ambilight,
    ];

    /// The Strimer controller's own animations. They use the "All devices" colours.
    pub const STRIMER: [Effect; 16] = [
        Effect::Snooker,
        Effect::Mixing,
        Effect::PingPong,
        Effect::Runway,
        Effect::Painting,
        Effect::Tide,
        Effect::BlowUp,
        Effect::Meteor,
        Effect::ColorTransfer,
        Effect::FadeOut,
        Effect::Contest,
        Effect::CrossOver,
        Effect::Parallel,
        Effect::ShockWave,
        Effect::Ripple,
        Effect::Drizzling,
    ];

    /// The effects a zone can choose from.
    pub fn for_zone(zone: &str) -> Vec<Effect> {
        let mut effects = Effect::ALL.to_vec();
        if zone.starts_with("strimer:") {
            effects.extend(Effect::STRIMER);
        }
        effects
    }

    pub fn strimer_only(self) -> bool {
        Effect::STRIMER.contains(&self)
    }

    pub fn label(self) -> &'static str {
        match self {
            Effect::Off => "Off",
            Effect::Static => "Static",
            Effect::Gradient => "Gradient",
            Effect::Breathing => "Breathing",
            Effect::ColorShift => "Color shift",
            Effect::Rainbow => "Rainbow",
            Effect::RainbowWave => "Rainbow wave",
            Effect::ColorWave => "Color wave",
            Effect::Spinner => "Spinner",
            Effect::Marquee => "Marquee",
            Effect::Twinkle => "Twinkle",
            Effect::Temperature => "Temperature",
            Effect::Ambilight => "Ambilight",
            Effect::Snooker => "Snooker",
            Effect::Mixing => "Mixing",
            Effect::PingPong => "Ping pong",
            Effect::Runway => "Runway",
            Effect::Painting => "Painting",
            Effect::Tide => "Tide",
            Effect::BlowUp => "Blow up",
            Effect::Meteor => "Meteor",
            Effect::ColorTransfer => "Color transfer",
            Effect::FadeOut => "Fade out",
            Effect::Contest => "Contest",
            Effect::CrossOver => "Cross over",
            Effect::Parallel => "Parallel",
            Effect::ShockWave => "Shock wave",
            Effect::Ripple => "Ripple",
            Effect::Drizzling => "Drizzling",
        }
    }

    /// Whether OpenCUE redraws it over time. The Strimer's animations run on the controller and
    /// are drawn as a still palette anywhere else.
    pub fn is_animated(self) -> bool {
        !matches!(self, Effect::Off | Effect::Static | Effect::Gradient) && !self.strimer_only()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lighting {
    pub effect: Effect,
    pub colors: Vec<String>,
    /// 1..=100
    pub speed: u8,
    /// 0..=100
    pub brightness: u8,
    pub sensor: Sensor,
    pub reverse: bool,
    /// For the Strimer's own animations: use `colors` instead of the "All devices" colours.
    pub own_colors: bool,
}

impl Default for Lighting {
    fn default() -> Self {
        Self {
            effect: Effect::RainbowWave,
            colors: vec!["#ff0000".into(), "#0000ff".into()],
            speed: 50,
            brightness: 100,
            sensor: Sensor::Liquid,
            reverse: false,
            own_colors: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LcdMode {
    Image,
    #[default]
    Liquid,
    Cpu,
    Gpu,
    Pump,
    Dashboard,
    Clock,
    Text,
}

impl LcdMode {
    pub const ALL: [LcdMode; 8] = [
        LcdMode::Image,
        LcdMode::Liquid,
        LcdMode::Cpu,
        LcdMode::Gpu,
        LcdMode::Pump,
        LcdMode::Dashboard,
        LcdMode::Clock,
        LcdMode::Text,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LcdMode::Image => "Image / GIF",
            LcdMode::Liquid => "Liquid temperature",
            LcdMode::Cpu => "CPU temperature",
            LcdMode::Gpu => "GPU temperature",
            LcdMode::Pump => "Pump speed",
            LcdMode::Dashboard => "Dashboard",
            LcdMode::Clock => "Clock",
            LcdMode::Text => "Custom text",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LcdConfig {
    pub mode: LcdMode,
    pub image: String,
    /// true = crop to fill the circle, false = fit whole image.
    pub cover: bool,
    pub brightness: u8,
    pub rotation: u16,
    pub accent: String,
    pub background: String,
    pub text: String,
}

impl Default for LcdConfig {
    fn default() -> Self {
        Self {
            mode: LcdMode::Liquid,
            image: String::new(),
            cover: true,
            brightness: 100,
            rotation: 0,
            accent: "#00c8ff".into(),
            background: "#000000".into(),
            text: "OpenCUE".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Keys are "pump", "fan1".."fan6".
    pub cooling: BTreeMap<String, ChannelCooling>,
    /// Keys are zone ids ("cc:pump", "cc:fan1", "mm700", "strimer:atx"); "*" applies to zones without their own entry.
    pub lighting: BTreeMap<String, Lighting>,
    pub lcd: LcdConfig,
    pub ambilight: crate::ambilight::Layout,
    /// Both Strimer cables use the 24-pin's lighting and start their animations together.
    pub strimer_linked: bool,
}

/// Lighting zone of the Strimer's 24-pin cable, which both cables use when they are linked.
pub const STRIMER_ATX: &str = "strimer:atx";
pub const STRIMER_GPU: &str = "strimer:gpu";

impl Default for Profile {
    fn default() -> Self {
        let mut cooling = BTreeMap::new();
        cooling.insert("pump".into(), ChannelCooling { fixed: 75, ..Default::default() });
        for i in 1..=6 {
            cooling.insert(format!("fan{i}"), ChannelCooling::default());
        }
        Self {
            cooling,
            lighting: BTreeMap::from([("*".into(), Lighting::default())]),
            lcd: LcdConfig::default(),
            ambilight: Default::default(),
            strimer_linked: false,
        }
    }
}

impl Profile {
    /// The zone whose lighting settings `zone` uses: itself, apart from a linked Strimer GPU cable.
    pub fn lighting_zone<'a>(&self, zone: &'a str) -> &'a str {
        if self.strimer_linked && zone == STRIMER_GPU { STRIMER_ATX } else { zone }
    }

    pub fn lighting_for(&self, zone: &str) -> Lighting {
        let zone = self.lighting_zone(zone);
        self.lighting.get(zone).or_else(|| self.lighting.get("*")).cloned().unwrap_or_default()
    }

    pub fn cooling_for(&self, channel: &str) -> ChannelCooling {
        self.cooling.get(channel).cloned().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Action {
    None,
    /// Key combination, e.g. "ctrl+alt+t".
    Keys(String),
    /// play_pause | next | previous | stop | volume_up | volume_down | mute
    Media(String),
    /// Shell command, run detached.
    Command(String),
    Url(String),
    /// Type text.
    Text(String),
    /// Switch to the named profile.
    Profile(String),
    /// "next" | "prev" | page number.
    Page(String),
    /// Cycle through LCD modes.
    CycleLcd,
    /// Discord call control: one of [`DISCORD_ACTIONS`].
    Discord(String),
}

/// Discord call controls, as (value, label).
pub const DISCORD_ACTIONS: [(&str, &str); 5] = [
    ("mute", "Mute / unmute"),
    ("deafen", "Deafen / undeafen"),
    ("camera", "Camera on / off"),
    ("screenshare", "Screen share on / off"),
    ("leave", "Leave call"),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NexusButton {
    pub label: String,
    pub color: String,
    pub text_color: String,
    pub action: Action,
}

impl Default for NexusButton {
    fn default() -> Self {
        Self { label: "Button".into(), color: "#1e1e28".into(), text_color: "#ffffff".into(), action: Action::None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct NexusPage {
    pub name: String,
    pub buttons: Vec<NexusButton>,
}

impl NexusPage {
    pub fn new(name: String) -> Self {
        Self { name, buttons: vec![NexusButton::default(), next_nexus_page_button()] }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct NexusButtonScreen {
    pub name: String,
    pub hidden: bool,
    pub pages: Vec<NexusPage>,
}

impl NexusButtonScreen {
    pub fn page_target(&self, current: usize, which: &str) -> Option<usize> {
        let count = self.pages.len();
        if count == 0 {
            return None;
        }
        match which {
            "next" => Some((current + 1) % count),
            "prev" | "previous" => Some((current + count - 1) % count),
            n => n.parse::<usize>().ok().map(|n| n.saturating_sub(1).min(count - 1)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LegacyNexusPage {
    #[serde(flatten)]
    page: NexusPage,
    hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NexusMode {
    #[default]
    Buttons,
    Sysinfo,
    Clock,
    /// Now playing from the active media player, with transport controls.
    Media,
    /// FPS, frame-time lows and hardware stats while gaming.
    Gaming,
    /// Discord call controls: mute, deafen, camera, screen share, leave.
    Call,
    /// Coding agents from herdr (working, needs you, done, idle) and AI plan usage.
    Agents,
}

impl NexusMode {
    /// Swipe order after the custom button screens.
    pub const BUILT_IN_SCREENS: [Self; 6] =
        [Self::Sysinfo, Self::Clock, Self::Media, Self::Gaming, Self::Call, Self::Agents];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NexusScreen {
    #[serde(alias = "page")]
    Custom(usize),
    BuiltIn(NexusMode),
}

impl NexusScreen {
    pub fn from_mode(mode: NexusMode, screen: usize) -> Self {
        match mode {
            NexusMode::Buttons => Self::Custom(screen),
            _ => Self::BuiltIn(mode),
        }
    }

    pub fn mode(self) -> NexusMode {
        match self {
            Self::Custom(_) => NexusMode::Buttons,
            Self::BuiltIn(mode) => mode,
        }
    }
}

/// One cell of the Nexus game stats screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameMetric {
    Fps,
    FrameTime,
    Low1,
    Low01,
    P99FrameTime,
    Stutters,
    GpuTemp,
    GpuHotspot,
    GpuMemTemp,
    GpuLoad,
    GpuPower,
    GpuClock,
    Vram,
    CpuTemp,
    CpuLoad,
    LiquidTemp,
}

impl GameMetric {
    pub const ALL: [GameMetric; 16] = [
        GameMetric::Fps,
        GameMetric::FrameTime,
        GameMetric::Low1,
        GameMetric::Low01,
        GameMetric::P99FrameTime,
        GameMetric::Stutters,
        GameMetric::GpuTemp,
        GameMetric::GpuHotspot,
        GameMetric::GpuMemTemp,
        GameMetric::GpuLoad,
        GameMetric::GpuPower,
        GameMetric::GpuClock,
        GameMetric::Vram,
        GameMetric::CpuTemp,
        GameMetric::CpuLoad,
        GameMetric::LiquidTemp,
    ];
    /// The strip fits this many cells legibly.
    pub const MAX_SHOWN: usize = 6;

    /// Short label drawn on the strip.
    pub fn label(self) -> &'static str {
        match self {
            GameMetric::Fps => "FPS",
            GameMetric::FrameTime => "FRAME",
            GameMetric::Low1 => "1% LOW",
            GameMetric::Low01 => "0.1% LOW",
            GameMetric::P99FrameTime => "99TH %",
            GameMetric::Stutters => "STUTTERS",
            GameMetric::GpuTemp => "GPU",
            GameMetric::GpuHotspot => "HOTSPOT",
            GameMetric::GpuMemTemp => "VRAM TEMP",
            GameMetric::GpuLoad => "GPU LOAD",
            GameMetric::GpuPower => "GPU POWER",
            GameMetric::GpuClock => "GPU CLOCK",
            GameMetric::Vram => "VRAM",
            GameMetric::CpuTemp => "CPU",
            GameMetric::CpuLoad => "CPU LOAD",
            GameMetric::LiquidTemp => "LIQUID",
        }
    }

    /// Longer name for the app's settings.
    pub fn description(self) -> &'static str {
        match self {
            GameMetric::Fps => "FPS",
            GameMetric::FrameTime => "Frame time (ms)",
            GameMetric::Low1 => "1% low FPS",
            GameMetric::Low01 => "0.1% low FPS",
            GameMetric::P99FrameTime => "99th percentile frame time",
            GameMetric::Stutters => "Stutters (last 30 s)",
            GameMetric::GpuTemp => "GPU temperature",
            GameMetric::GpuHotspot => "GPU hotspot temperature",
            GameMetric::GpuMemTemp => "GPU memory temperature",
            GameMetric::GpuLoad => "GPU load",
            GameMetric::GpuPower => "GPU power",
            GameMetric::GpuClock => "GPU clock",
            GameMetric::Vram => "VRAM used",
            GameMetric::CpuTemp => "CPU temperature",
            GameMetric::CpuLoad => "CPU load",
            GameMetric::LiquidTemp => "Liquid temperature",
        }
    }

    /// Needs a game running with MangoHud.
    pub fn needs_game(self) -> bool {
        matches!(
            self,
            GameMetric::Fps
                | GameMetric::FrameTime
                | GameMetric::Low1
                | GameMetric::Low01
                | GameMetric::P99FrameTime
                | GameMetric::Stutters
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NexusConfig {
    pub mode: NexusMode,
    pub brightness: u8,
    pub button_screens: Vec<NexusButtonScreen>,
    #[serde(rename = "pages", skip_serializing)]
    pub legacy_pages: Vec<LegacyNexusPage>,
    pub hidden_screens: Vec<NexusMode>,
    /// Cells of the game stats screen, left to right.
    pub game_metrics: Vec<GameMetric>,
}

impl NexusConfig {
    pub fn screens(&self) -> impl DoubleEndedIterator<Item = NexusScreen> + '_ {
        (0..self.button_screens.len())
            .map(NexusScreen::Custom)
            .chain(NexusMode::BUILT_IN_SCREENS.into_iter().map(NexusScreen::BuiltIn))
    }

    pub fn visible_screens(&self) -> impl DoubleEndedIterator<Item = NexusScreen> + '_ {
        self.screens().filter(|&screen| self.is_visible(screen))
    }

    pub fn is_visible(&self, screen: NexusScreen) -> bool {
        match screen {
            NexusScreen::Custom(i) => self.button_screens.get(i).is_some_and(|screen| !screen.hidden),
            NexusScreen::BuiltIn(mode) => mode != NexusMode::Buttons && !self.hidden_screens.contains(&mode),
        }
    }

    pub fn set_visible(&mut self, screen: NexusScreen, visible: bool) {
        if self.is_visible(screen) == visible || (!visible && self.visible_screens().count() == 1) {
            return;
        }
        match screen {
            NexusScreen::Custom(i) => {
                if let Some(screen) = self.button_screens.get_mut(i) {
                    screen.hidden = !visible;
                }
            }
            NexusScreen::BuiltIn(mode) if mode != NexusMode::Buttons => {
                if visible {
                    self.hidden_screens.retain(|&hidden| hidden != mode);
                } else {
                    self.hidden_screens.push(mode);
                }
            }
            NexusScreen::BuiltIn(_) => {}
        }
    }

    pub fn page(&self, screen: usize, page: usize) -> Option<&NexusPage> {
        self.button_screens.get(screen)?.pages.get(page)
    }

    pub fn page_mut(&mut self, screen: usize, page: usize) -> Option<&mut NexusPage> {
        self.button_screens.get_mut(screen)?.pages.get_mut(page)
    }

    fn normalize(&mut self) {
        if !self.legacy_pages.is_empty() {
            let mut pages = std::mem::take(&mut self.legacy_pages).into_iter().peekable();
            self.button_screens.clear();
            while let Some(LegacyNexusPage { page, hidden }) = pages.next() {
                let name = page.name.clone();
                let mut screen = NexusButtonScreen { name, hidden, pages: vec![page] };
                // The original Media page's next button was followed by Apps. Keep that pair together.
                if self.button_screens.is_empty()
                    && screen.name == "Media"
                    && pages.peek().is_some_and(|next| next.page.name == "Apps" && next.hidden == hidden)
                {
                    screen.pages.push(pages.next().unwrap().page);
                }
                self.button_screens.push(screen);
            }
        }
        if self.button_screens.is_empty() {
            self.button_screens = Self::default().button_screens;
        }
        for screen in &mut self.button_screens {
            if screen.pages.is_empty() {
                screen.pages.push(NexusPage::new("Page 1".into()));
            }
        }
        if self.visible_screens().next().is_none() {
            self.button_screens[0].hidden = false;
        }
    }
}

#[cfg(test)]
mod nexus_config_tests {
    use super::*;

    #[test]
    fn visibility_defaults_to_shown_and_survives_saving() {
        let mut config: NexusConfig =
            serde_json::from_str(r#"{"mode":"clock","pages":[{"name":"My page","buttons":[]}]}"#).unwrap();
        config.normalize();
        let clock = NexusScreen::BuiltIn(NexusMode::Clock);
        assert!(config.is_visible(clock));
        assert!(config.is_visible(NexusScreen::Custom(0)));

        config.set_visible(clock, false);
        config.set_visible(NexusScreen::Custom(0), false);
        let restored: NexusConfig = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(!restored.is_visible(clock));
        assert!(!restored.is_visible(NexusScreen::Custom(0)));
        assert!(restored.is_visible(NexusScreen::BuiltIn(NexusMode::Media)));
    }

    #[test]
    fn migrates_media_and_apps_to_pages_of_one_screen_and_keeps_other_screens() {
        let mut config: NexusConfig = serde_json::from_str(
            r#"{"pages":[{"name":"Media","buttons":[{"label":"Keep me"}]},{"name":"Apps"},{"name":"Work","hidden":true}]}"#,
        )
        .unwrap();
        config.normalize();
        assert_eq!(config.button_screens.len(), 2);
        assert_eq!(config.button_screens[0].name, "Media");
        assert_eq!(config.page(0, 0).unwrap().buttons[0].label, "Keep me");
        assert_eq!(config.page(0, 1).unwrap().name, "Apps");
        assert_eq!(config.button_screens[1].name, "Work");
        assert!(!config.is_visible(NexusScreen::Custom(1)));
        let restored: NexusConfig = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored, config);
    }
}

fn button(label: &str, action: Action) -> NexusButton {
    NexusButton { label: label.into(), action, ..Default::default() }
}

fn next_nexus_page_button() -> NexusButton {
    NexusButton {
        label: "›".into(),
        color: "#2a2a3a".into(),
        text_color: "#00c8ff".into(),
        action: Action::Page("next".into()),
    }
}

impl Default for NexusConfig {
    fn default() -> Self {
        let next = next_nexus_page_button();
        Self {
            mode: NexusMode::Buttons,
            brightness: 100,
            hidden_screens: Vec::new(),
            legacy_pages: Vec::new(),
            game_metrics: vec![
                GameMetric::Fps,
                GameMetric::Low1,
                GameMetric::Stutters,
                GameMetric::GpuTemp,
                GameMetric::GpuHotspot,
                GameMetric::CpuTemp,
            ],
            button_screens: vec![NexusButtonScreen {
                name: "Media".into(),
                hidden: false,
                pages: vec![
                    NexusPage {
                        name: "Media".into(),
                        buttons: vec![
                            button("Prev", Action::Media("previous".into())),
                            button("Play", Action::Media("play_pause".into())),
                            button("Next", Action::Media("next".into())),
                            button("Vol -", Action::Media("volume_down".into())),
                            button("Vol +", Action::Media("volume_up".into())),
                            next.clone(),
                        ],
                    },
                    NexusPage {
                        name: "Apps".into(),
                        buttons: vec![
                            button("Terminal", Action::Command("konsole".into())),
                            button("Files", Action::Command("dolphin".into())),
                            button("Browser", Action::Url("https://github.com".into())),
                            button("Screenshot", Action::Keys("print".into())),
                            next,
                        ],
                    },
                ],
            }],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub fahrenheit: bool,
    /// Lowest duty for fans (the pump has its own hard floor of 50%).
    pub min_fan_duty: u8,
    /// Above this liquid temperature every fan and the pump go to 100%.
    pub critical_liquid_temp: f32,
    pub critical_cpu_temp: f32,
    /// On exit, hand control back to the devices' built-in (hardware) mode.
    pub restore_hardware_on_exit: bool,
    /// The app checks GitHub for a newer release when it opens and once a day.
    pub check_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fahrenheit: false,
            min_fan_duty: 20,
            critical_liquid_temp: 60.0,
            critical_cpu_temp: 95.0,
            restore_hardware_on_exit: true,
            check_updates: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub active_profile: String,
    pub profiles: BTreeMap<String, Profile>,
    pub nexus: NexusConfig,
    pub settings: Settings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            active_profile: "Default".into(),
            profiles: BTreeMap::from([("Default".into(), Profile::default())]),
            nexus: NexusConfig::default(),
            settings: Settings::default(),
        }
    }
}

impl Config {
    /// Repair anything that would leave the rest of the program without a valid choice.
    pub fn normalize(mut self) -> Self {
        if self.profiles.is_empty() {
            self.profiles.insert("Default".into(), Profile::default());
        }
        if !self.profiles.contains_key(&self.active_profile) {
            self.active_profile = self.profiles.keys().next().unwrap().clone();
        }
        self.nexus.normalize();
        self.settings.min_fan_duty = self.settings.min_fan_duty.min(100);
        for profile in self.profiles.values_mut() {
            profile.ambilight.normalize();
        }
        self
    }

    pub fn profile(&self) -> &Profile {
        &self.profiles[&self.active_profile]
    }

    pub fn profile_mut(&mut self) -> &mut Profile {
        self.profiles.get_mut(&self.active_profile).expect("normalized config")
    }

    pub fn load() -> Self {
        let path = config_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Config>(&text) {
                Ok(cfg) => cfg.normalize(),
                Err(e) => {
                    let backup = path.with_extension("broken.json");
                    let _ = std::fs::rename(&path, &backup);
                    log::error!("config unreadable ({e}); moved to {} and using defaults", backup.display());
                    Config::default()
                }
            },
            Err(_) => Config::default(),
        }
    }

    /// Atomic save (write temp file, then rename).
    pub fn save(&self) -> std::io::Result<()> {
        let path = config_file();
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, path)
    }
}

/// Parse "#rrggbb" (or "rrggbb"). Falls back to white.
pub fn parse_color(s: &str) -> [u8; 3] {
    let h = s.trim().trim_start_matches('#');
    if h.len() == 6
        && let Ok(v) = u32::from_str_radix(h, 16)
    {
        return [(v >> 16) as u8, (v >> 8) as u8, v as u8];
    }
    [255, 255, 255]
}

pub fn format_color(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}
