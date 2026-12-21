//! Live state shared by the daemon with the GUI and CLI.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::devices::Kind;
use crate::sensors::SystemSensors;

pub const COOLING_HISTORY_MS: u64 = 30 * 60 * 1000;
pub const COOLING_SAMPLE_MS: u64 = 2000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoolingHistory {
    /// Daemon time when this snapshot was taken, in Unix milliseconds.
    pub now_ms: u64,
    pub samples: Vec<CoolingSample>,
    #[serde(default)]
    pub events: Vec<CoolingEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoolingEvent {
    pub at_ms: u64,
    pub kind: CoolingEventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoolingEventKind {
    ActiveProfileChanged { from: String, to: String },
    FullSpeedStarted { cpu_temp: Option<f32>, liquid_temp: Option<f32> },
    FullSpeedEnded,
}

#[derive(Default)]
pub struct CoolingHistoryBuffer {
    samples: VecDeque<CoolingSample>,
    events: VecDeque<CoolingEvent>,
    last_ms: u64,
}

impl CoolingHistoryBuffer {
    fn advance(&mut self, now_ms: u64) {
        if now_ms < self.last_ms {
            self.samples.clear();
            self.events.clear();
        }
        self.last_ms = now_ms;
        let oldest = now_ms.saturating_sub(COOLING_HISTORY_MS);
        while self.samples.front().is_some_and(|s| s.at_ms < oldest) {
            self.samples.pop_front();
        }
        while self.events.front().is_some_and(|e| e.at_ms < oldest) {
            self.events.pop_front();
        }
    }

    pub fn push_sample(&mut self, sample: CoolingSample) {
        self.advance(sample.at_ms);
        self.samples.push_back(sample);
        // Keep memory bounded even if the clock stops advancing.
        if self.samples.len() > (COOLING_HISTORY_MS / COOLING_SAMPLE_MS + 1) as usize {
            self.samples.pop_front();
        }
    }

    pub fn push_event(&mut self, event: CoolingEvent) {
        self.advance(event.at_ms);
        self.events.push_back(event);
        if self.events.len() > 2048 {
            self.events.pop_front();
        }
    }

    pub fn snapshot(&mut self, now_ms: u64) -> CoolingHistory {
        self.advance(now_ms);
        CoolingHistory {
            now_ms,
            samples: self.samples.iter().cloned().collect(),
            events: self.events.iter().cloned().collect(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoolingSample {
    pub at_ms: u64,
    pub liquid_temp: Option<f32>,
    pub cpu_temp: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub cpu_load: Option<f32>,
    pub gpu_load: Option<f32>,
    /// Channel IDs match `Telemetry::channels`.
    pub rpm: BTreeMap<String, u16>,
}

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
    /// How full its context window is, when the agent's session can be read from here.
    pub context: Option<ContextWindow>,
}

/// Tokens in an agent's context and the most its model takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextWindow {
    pub used: u64,
    pub size: u64,
}

impl ContextWindow {
    /// "41k/1M".
    pub fn label(self) -> String {
        format!("{}/{}", tokens(self.used), tokens(self.size))
    }

    /// "41k": the tokens used alone, where "41k/1M" doesn't fit.
    pub fn used_label(self) -> String {
        tokens(self.used)
    }
}

/// A token count, short: "950", "41k", "1M", "1.2M".
fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..999_500 => format!("{}k", (n + 500) / 1_000),
        _ => {
            let tenths = (n + 50_000) / 100_000;
            if tenths.is_multiple_of(10) {
                format!("{}M", tenths / 10)
            } else {
                format!("{}.{}M", tenths / 10, tenths % 10)
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::ContextWindow;

    #[test]
    fn context_window_labels() {
        let label = |used, size| ContextWindow { used, size }.label();
        assert_eq!(label(950, 200_000), "950/200k");
        assert_eq!(label(40_822, 1_000_000), "41k/1M");
        assert_eq!(label(999_700, 1_000_000), "1M/1M");
        assert_eq!(label(1_234_000, 2_000_000), "1.2M/2M");
    }
}
