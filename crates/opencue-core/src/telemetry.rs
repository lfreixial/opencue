//! Live state shared by the daemon with the GUI and CLI.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::devices::Kind;
use crate::sensors::SystemSensors;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelState {
    pub name: String,
    pub rpm: Option<u16>,
    pub duty: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceState {
    pub key: String,
    pub kind: Kind,
    pub name: String,
    pub firmware: String,
    pub serial: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LightingZone {
    /// "cc:pump", "cc:fan1", "mm700", "strimer:atx"
    pub id: String,
    pub name: String,
    pub leds: usize,
    /// The offset effects get on this zone (see `lighting::render`), so the preview matches it.
    #[serde(default)]
    pub phase: f32,
    /// Where this zone's effect is, so the preview shows the same moment.
    #[serde(default)]
    pub clock: crate::lighting::EffectClock,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    pub devices: Vec<DeviceState>,
    pub system: SystemSensors,
    pub liquid_temp: Option<f32>,
    /// "pump", "fan1".."fan6" -> state, only connected channels.
    pub channels: BTreeMap<String, ChannelState>,
    pub zones: Vec<LightingZone>,
    pub nexus_page: usize,
    /// Set when the daemon has forced everything to 100% because of a critical temperature.
    pub emergency: bool,
    /// Bumped whenever the daemon's config changes (GUI uses it to refetch).
    #[serde(default)]
    pub config_rev: u64,
    /// What the chosen media player is playing (only tracked while the Nexus shows it).
    #[serde(default)]
    pub now_playing: Option<NowPlaying>,
    /// FPS and lows of the running game (only tracked while the Nexus shows game stats).
    #[serde(default)]
    pub game: Option<crate::gamestats::GameStats>,
    #[serde(default)]
    pub discord: DiscordState,
    #[serde(default)]
    pub ambilight: crate::ambilight::CaptureState,
    /// Coding agents from herdr and AI plan usage (only tracked while the Nexus shows them).
    #[serde(default)]
    pub agents: AgentsState,
}

/// What the Nexus AI agents screen shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsState {
    /// Why no agents are listed ("herdr isn't running", ...); empty when herdr answered.
    pub status: String,
    pub agents: Vec<Agent>,
    /// Plan limits of the AI providers the user is logged in to.
    pub usage: Vec<UsageProvider>,
}

/// One coding agent running in a herdr terminal.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Agent {
    /// herdr's terminal address ("t5"), used to show it.
    pub terminal: String,
    /// The pane's name, or the space it is in.
    pub name: String,
    /// The program, e.g. "claude-code" or "codex".
    pub app: String,
    /// The machine it runs on, when it is not this computer.
    pub machine: Option<String>,
    pub status: AgentStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// Waiting for the person: a question or a permission prompt.
    Blocked,
    /// Finished while nobody was looking.
    Done,
    Working,
    #[default]
    Idle,
}

impl AgentStatus {
    pub fn label(self) -> &'static str {
        match self {
            AgentStatus::Blocked => "Needs you",
            AgentStatus::Done => "Done",
            AgentStatus::Working => "Working",
            AgentStatus::Idle => "Idle",
        }
    }
}

/// An AI provider's plan limits, e.g. Claude's 5-hour session and weekly limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageProvider {
    pub name: String,
    pub windows: Vec<UsageWindow>,
    /// The last refresh failed and these are older numbers.
    pub stale: bool,
    /// Why the last refresh failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageWindow {
    /// Short label for the strip: "5h", "Wk".
    pub label: String,
    pub used_percent: f32,
    /// Unix time in seconds.
    pub resets_at: Option<u64>,
}

impl UsageWindow {
    pub fn left_percent(&self) -> f32 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }
}

/// Discord connection and call state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscordState {
    /// Authenticated with Discord's local RPC and receiving updates.
    pub connected: bool,
    /// What to tell the user when not connected ("Discord isn't running", ...).
    pub status: String,
    pub in_call: bool,
    /// Channel name, or "Call with Alex" for direct calls.
    pub call_name: String,
    pub mute: bool,
    pub deaf: bool,
}

/// A snapshot of an MPRIS media player.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NowPlaying {
    /// Player name, e.g. "Spotify".
    pub player: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Local file holding the cover art, once it has been fetched.
    pub art: Option<String>,
    pub playing: bool,
    pub length_us: Option<u64>,
    /// Position when sampled; see [`NowPlaying::position_us`].
    pub position_us: u64,
    pub rate: f64,
    /// Unix time in milliseconds when `position_us` was read.
    pub sampled_ms: u64,
    /// How many players are available (tap the track info to switch).
    pub players: usize,
}

impl NowPlaying {
    /// The playback position now, extrapolated from the last sample.
    pub fn position_now_us(&self) -> u64 {
        let mut pos = self.position_us as f64;
        if self.playing {
            let elapsed_ms = unix_ms().saturating_sub(self.sampled_ms) as f64;
            pos += elapsed_ms * 1000.0 * self.rate;
        }
        let pos = pos.max(0.0) as u64;
        self.length_us.map_or(pos, |l| pos.min(l))
    }
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Telemetry {
    pub fn pump_rpm(&self) -> Option<u16> {
        self.channels.get("pump").and_then(|c| c.rpm)
    }
}
