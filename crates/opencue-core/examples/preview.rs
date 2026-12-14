//! Render every LCD and Nexus screen to PNG files: `cargo run --example preview -- <out_dir>`.

use opencue_core::config::{LcdConfig, LcdMode, NexusConfig, NexusMode, NexusScreen};
use opencue_core::render::{lcd, nexus};
use opencue_core::telemetry::{
    Agent, AgentStatus, ChannelState, ContextWindow, NowPlaying, Telemetry, UsageProvider, UsageWindow,
};

fn main() {
    let out = std::path::PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&out).unwrap();
    let mut t = Telemetry { liquid_temp: Some(31.4), ..Default::default() };
    t.system.cpu_temp = Some(54.2);
    t.system.gpu_temp = Some(47.0);
    t.system.cpu_load = Some(12.0);
    t.system.gpu_load = Some(3.0);
    t.channels.insert("pump".into(), ChannelState { name: "Pump".into(), rpm: Some(2280), duty: Some(75) });
    for mode in LcdMode::ALL {
        let cfg = LcdConfig { mode, ..Default::default() };
        lcd::render(&cfg, &t, false).save(out.join(format!("lcd_{mode:?}.png"))).unwrap();
    }
    t.now_playing = Some(NowPlaying {
        player: "Spotify".into(),
        title: "Song Title".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        playing: true,
        length_us: Some(214_000_000),
        position_us: 83_000_000,
        rate: 1.0,
        players: 1,
        ..Default::default()
    });
    let agent = |name: &str, app: &str, machine: Option<&str>, status| Agent {
        terminal: name.into(),
        name: name.into(),
        app: app.into(),
        machine: machine.map(Into::into),
        status,
        context: (app == "claude-code").then_some(ContextWindow { used: 41_000, size: 1_000_000 }),
    };
    t.agents.agents = vec![
        agent("opencue", "claude-code", None, AgentStatus::Working),
        agent("api", "codex", None, AgentStatus::Blocked),
        agent("website", "claude-code", Some("server"), AgentStatus::Done),
        agent("docs", "codex", None, AgentStatus::Idle),
    ];
    let window = |label: &str, used_percent| UsageWindow { label: label.into(), used_percent, resets_at: None };
    t.agents.usage = vec![
        UsageProvider {
            name: "Claude".into(),
            windows: vec![window("5h", 4.0), window("Wk", 74.0)],
            ..Default::default()
        },
        UsageProvider {
            name: "Codex".into(),
            windows: vec![window("5h", 93.0), window("Wk", 16.0)],
            ..Default::default()
        },
    ];
    let modes = [NexusMode::Buttons, NexusMode::Sysinfo, NexusMode::Clock, NexusMode::Media, NexusMode::Agents];
    for (i, mode) in modes.into_iter().enumerate() {
        let cfg = NexusConfig::default();
        nexus::render(&cfg, NexusScreen::from_mode(mode, 0), 0, Some(1), &t, false)
            .save(out.join(format!("nexus_{i}_{mode:?}.png")))
            .unwrap();
    }
    println!("wrote previews to {}", out.display());
}
