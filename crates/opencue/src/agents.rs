//! Coding agents from herdr and AI plan usage, for the Nexus AI agents screen.
//!
//! herdr's app lists every space, tab and terminal in its window, those on other machines
//! included, with each agent's status. When the window is closed, herdr-core (`hc`) still lists
//! the terminals on this computer. Usage comes from the same endpoints the Claude Code and Codex
//! CLIs use, with their logins.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use opencue_core::telemetry::{Agent, AgentStatus, UsageProvider, UsageWindow};
use serde_json::Value;

use crate::actions;

const HERDR_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT_S: &str = "15";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// A program on PATH, or where herdr's installer puts it (systemd's PATH may lack ~/.local/bin).
fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([home().join(".local/bin"), home().join(format!(".local/share/{name}"))])
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// Run a program and return what it printed, giving up after `timeout`.
fn run(program: &Path, args: &[&str], stdin: Option<&str>, timeout: Duration) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {}", program.display()))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())?;
    }
    // Read output on other threads so a chatty program can't fill its pipe and stall.
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut out);
            }
            String::from_utf8_lossy(&out).into_owned()
        })
    };
    let stdout = reader(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = reader(child.stderr.take().map(|p| Box::new(p) as _));
    let end = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{} timed out", program.display());
        }
        thread::sleep(Duration::from_millis(20));
    };
    let (out, err) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
    if !status.success() {
        let msg = if err.trim().is_empty() { out.trim() } else { err.trim() };
        bail!("{} failed: {msg}", program.display());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// herdr

fn status(s: Option<&str>) -> AgentStatus {
    match s {
        Some("blocked") => AgentStatus::Blocked,
        Some("done") => AgentStatus::Done,
        Some("working") => AgentStatus::Working,
        _ => AgentStatus::Idle,
    }
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// Agents in `herdr-app ls` output: terminals running a known agent app, in window order.
pub fn parse_app_ls(json: &str) -> Result<Vec<Agent>> {
    let v: Value = serde_json::from_str(json)?;
    let spaces = v["spaces"].as_array().ok_or_else(|| anyhow!("herdr-app ls: no spaces"))?;
    let mut agents = Vec::new();
    for space in spaces {
        for tab in space["tabs"].as_array().into_iter().flatten() {
            for term in tab["terminals"].as_array().into_iter().flatten() {
                let (Some(app), Some(terminal)) = (text(&term["app"]), text(&term["terminal"])) else { continue };
                let name = text(&term["name"]).or(text(&space["name"])).unwrap_or(terminal);
                agents.push(Agent {
                    terminal: terminal.into(),
                    name: name.into(),
                    app: app.into(),
                    machine: text(&space["machine"]).map(Into::into),
                    status: status(text(&term["status"])),
                });
            }
        }
    }
    Ok(agents)
}

const SHELLS: [&str; 8] = ["sh", "bash", "zsh", "fish", "nu", "dash", "ksh", "tcsh"];

/// Agents in `hc ls --json` output, for when herdr's window is closed: terminals whose agent has
/// reported a status or whose program isn't a shell.
pub fn parse_core_ls(json: &str) -> Result<Vec<Agent>> {
    let v: Value = serde_json::from_str(json)?;
    let terminals = v["terminals"].as_array().ok_or_else(|| anyhow!("hc ls: no terminals"))?;
    Ok(terminals
        .iter()
        .filter(|t| t["state"].as_str() == Some("live"))
        .filter_map(|t| {
            let terminal = text(&t["address"])?;
            let app = text(&t["agent"]).unwrap_or_default();
            let reported = text(&t["status"]);
            if reported.is_none() && (app.is_empty() || SHELLS.contains(&app)) {
                return None;
            }
            let name = text(&t["where"]).and_then(|w| w.split(" / ").next()).unwrap_or(terminal);
            Some(Agent {
                terminal: terminal.into(),
                name: name.into(),
                app: app.into(),
                machine: None,
                status: status(reported),
            })
        })
        .collect())
}

/// The agents herdr knows about, or why there are none to show.
pub fn poll_herdr() -> std::result::Result<Vec<Agent>, String> {
    let app = find_program("herdr-app");
    let core = find_program("herdr-core").or_else(|| find_program("hc"));
    if app.is_none() && core.is_none() {
        return Err("herdr isn't installed".into());
    }
    if let Some(app) = &app
        && let Ok(agents) = run(app, &["ls"], None, HERDR_TIMEOUT).and_then(|out| parse_app_ls(&out))
    {
        return Ok(agents);
    }
    if let Some(core) = &core
        && let Ok(agents) = run(core, &["ls", "--json"], None, HERDR_TIMEOUT).and_then(|out| parse_core_ls(&out))
    {
        return Ok(agents);
    }
    Err("herdr isn't running".into())
}

/// The ids of the space and tab holding `terminal`, from `herdr-app ls` output.
pub fn find_terminal(json: &str, terminal: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(json).ok()?;
    v["spaces"].as_array()?.iter().find_map(|space| {
        space["tabs"].as_array()?.iter().find_map(|tab| {
            let here = tab["terminals"].as_array()?.iter().any(|t| t["terminal"].as_str() == Some(terminal));
            here.then(|| Some((text(&space["id"])?.to_string(), text(&tab["id"])?.to_string())))?
        })
    })
}

/// Go to an agent in herdr's window: its space, its tab and its pane, opening or raising the
/// window. With no terminal, only bring the window up.
pub fn show(terminal: Option<&str>) -> Result<()> {
    let app = find_program("herdr-app").context("herdr-app isn't installed")?;
    let app_str = app.to_string_lossy().into_owned();
    let Some(terminal) = terminal else { return actions::spawn(&app_str, &[]) };
    let go = || -> Result<()> {
        let ls = run(&app, &["ls"], None, HERDR_TIMEOUT)?;
        let doing = |command: &str, args: Value| run(&app, &["do", command, &args.to_string()], None, HERDR_TIMEOUT);
        if let Some((space, tab)) = find_terminal(&ls, terminal) {
            doing("space.select", serde_json::json!({ "id": space }))?;
            doing("tab.select", serde_json::json!({ "id": tab }))?;
            // A sub-agent or parked terminal has no pane; agent.focus still shows it.
            let _ = doing("pane.focus", serde_json::json!({ "terminal": terminal }));
        }
        doing("agent.focus", serde_json::json!({ "terminal": terminal }))?;
        Ok(())
    };
    // A bare herdr-app opens the window, or raises the one already open.
    actions::spawn(&app_str, &[])?;
    // When the window was closed, it takes a moment before it answers.
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        match go() {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= end => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(500)),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Plan usage

/// GET `url` with `headers` (sent on stdin, so tokens never appear in a process list).
fn get_json(url: &str, headers: &[(&str, &str)]) -> Result<Value> {
    let curl = find_program("curl").context("curl isn't installed")?;
    let headers: String = headers.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
    let args = ["-sS", "--fail", "--max-time", HTTP_TIMEOUT_S, "-H", "@-", url];
    let out = run(&curl, &args, Some(&headers), Duration::from_secs(20)).map_err(|e| {
        let e = e.to_string();
        if e.contains("401") || e.contains("403") { anyhow!("Login expired") } else { anyhow!("Offline") }
    })?;
    Ok(serde_json::from_str(&out)?)
}

fn iso_to_unix(s: &str) -> Option<u64> {
    // "2026-12-14T15:20:00.478367+00:00": the usage endpoints answer in UTC.
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.get(..8)?.split(':').map(|p| p.parse::<i64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next()??);
    let offset = match time.get(time.len().saturating_sub(6)..) {
        Some(tz) if tz.starts_with(['+', '-']) && tz.as_bytes().get(3) == Some(&b':') => {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            sign * (tz[1..3].parse::<i64>().ok()? * 3600 + tz[4..6].parse::<i64>().ok()? * 60)
        }
        _ => 0,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss - offset).ok()
}

fn unix_now() -> u64 {
    opencue_core::telemetry::unix_ms() / 1000
}

/// Claude's 5-hour session and weekly limit from its usage endpoint.
pub fn parse_claude(v: &Value) -> Result<Vec<UsageWindow>> {
    let window = |label: &str, used: Option<f64>, resets: &Value| {
        used.map(|u| UsageWindow {
            label: label.into(),
            used_percent: u as f32,
            resets_at: resets.as_str().and_then(iso_to_unix),
        })
    };
    let mut windows = Vec::new();
    for (kind, label) in [("session", "5h"), ("weekly_all", "Wk")] {
        if let Some(l) = v["limits"].as_array().into_iter().flatten().find(|l| l["kind"].as_str() == Some(kind)) {
            windows.extend(window(label, l["percent_precise"].as_f64().or(l["percent"].as_f64()), &l["resets_at"]));
        }
    }
    if windows.is_empty() {
        for (key, label) in [("five_hour", "5h"), ("seven_day", "Wk")] {
            windows.extend(window(label, v[key]["utilization"].as_f64(), &v[key]["resets_at"]));
        }
    }
    if windows.is_empty() {
        bail!("No limits");
    }
    Ok(windows)
}

/// "5h", "Wk" or "3d" for a window this many seconds long.
fn window_label(seconds: u64) -> String {
    let hours = (seconds as f64 / 3600.0).round() as u64;
    match hours {
        168 => "Wk".into(),
        h if h >= 24 && h % 24 == 0 => format!("{}d", h / 24),
        h => format!("{h}h"),
    }
}

/// ChatGPT's Codex windows (5-hour and weekly, whichever the plan has).
pub fn parse_codex(v: &Value) -> Result<Vec<UsageWindow>> {
    let mut windows: Vec<UsageWindow> = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| {
            let w = &v["rate_limit"][key];
            let used = w["used_percent"].as_f64()?;
            let resets_at =
                w["reset_at"].as_u64().or_else(|| w["reset_after_seconds"].as_u64().map(|s| unix_now() + s));
            let label = w["limit_window_seconds"].as_u64().map_or_else(|| "Lim".into(), window_label);
            Some(UsageWindow { label, used_percent: used as f32, resets_at })
        })
        .collect();
    windows.sort_by_key(|w| w.label == "Wk");
    if windows.is_empty() {
        bail!("No limits");
    }
    Ok(windows)
}

fn claude_credentials() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map_or_else(|| home().join(".claude"), PathBuf::from)
        .join(".credentials.json")
}

fn codex_auth() -> PathBuf {
    std::env::var_os("CODEX_HOME").map_or_else(|| home().join(".codex"), PathBuf::from).join("auth.json")
}

fn fetch_claude() -> Result<Vec<UsageWindow>> {
    let creds: Value = serde_json::from_str(&std::fs::read_to_string(claude_credentials())?)?;
    let oauth = &creds["claudeAiOauth"];
    let token = oauth["accessToken"].as_str().context("Log in to Claude")?;
    if oauth["expiresAt"].as_u64().is_some_and(|ms| ms / 1000 < unix_now()) {
        bail!("Login expired");
    }
    let auth = format!("Bearer {token}");
    let v = get_json(
        "https://api.anthropic.com/api/oauth/usage",
        &[("Authorization", &auth), ("anthropic-beta", "oauth-2025-04-20")],
    )?;
    parse_claude(&v)
}

fn fetch_codex() -> Result<Vec<UsageWindow>> {
    let auth: Value = serde_json::from_str(&std::fs::read_to_string(codex_auth())?)?;
    let tokens = &auth["tokens"];
    let token = tokens["access_token"].as_str().context("No ChatGPT login")?;
    let bearer = format!("Bearer {token}");
    let mut headers = vec![("Authorization", bearer.as_str()), ("User-Agent", "codex_cli_rs")];
    if let Some(account) = tokens["account_id"].as_str() {
        headers.push(("ChatGPT-Account-Id", account));
    }
    parse_codex(&get_json("https://chatgpt.com/backend-api/wham/usage", &headers)?)
}

/// Usage of every provider the user is logged in to. A provider that fails keeps its previous
/// numbers, marked stale (a window that has reset since starts again from zero).
pub fn fetch_usage(previous: &[UsageProvider]) -> Vec<UsageProvider> {
    type Fetch = fn() -> Result<Vec<UsageWindow>>;
    let providers: [(&str, PathBuf, Fetch); 2] =
        [("Claude", claude_credentials(), fetch_claude), ("Codex", codex_auth(), fetch_codex)];
    providers
        .into_iter()
        .filter(|(_, login, _)| login.exists())
        .map(|(name, _, fetch)| match fetch() {
            Ok(windows) => UsageProvider { name: name.into(), windows, stale: false, error: None },
            Err(e) => {
                log::warn!("{name} usage: {e:#}");
                let now = unix_now();
                let windows = previous
                    .iter()
                    .find(|p| p.name == name)
                    .map(|p| {
                        p.windows
                            .iter()
                            .map(|w| match w.resets_at {
                                Some(at) if at <= now => {
                                    UsageWindow { used_percent: 0.0, resets_at: None, ..w.clone() }
                                }
                                _ => w.clone(),
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                UsageProvider { name: name.into(), stale: !windows.is_empty(), windows, error: Some(e.to_string()) }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_from_the_app_include_remote_ones_and_skip_shells() {
        let json = r#"{"spaces":[
            {"name":"api","machine":null,"tabs":[{"name":"1","terminals":[
                {"terminal":"t5","status":"working","app":"codex","name":null},
                {"terminal":"t1b","status":null,"app":"claude-code","name":"review"},
                {"terminal":"t6","status":null,"app":null,"name":null}]}]},
            {"name":"backend","machine":"server","tabs":[{"name":"1","terminals":[
                {"terminal":"m1:t2","status":"blocked","app":"claude-code","name":null}]}]}]}"#;
        let agents = parse_app_ls(json).unwrap();
        assert_eq!(agents.len(), 3);
        assert_eq!((agents[0].name.as_str(), agents[0].status), ("api", AgentStatus::Working));
        assert_eq!((agents[1].name.as_str(), agents[1].status), ("review", AgentStatus::Idle));
        assert_eq!(agents[2].machine.as_deref(), Some("server"));
        assert_eq!(agents[2].status, AgentStatus::Blocked);
    }

    #[test]
    fn finds_the_space_and_tab_of_a_terminal() {
        let json = r#"{"spaces":[
            {"id":"sp1","tabs":[{"id":"tb1","terminals":[{"terminal":"t2"}]}]},
            {"id":"sp2","tabs":[{"id":"tb2","terminals":[]},{"id":"tb3","terminals":[{"terminal":"t5"}]}]}]}"#;
        assert_eq!(find_terminal(json, "t5"), Some(("sp2".into(), "tb3".into())));
        assert_eq!(find_terminal(json, "t9"), None);
    }

    #[test]
    fn agents_from_the_core_when_the_window_is_closed() {
        let json = r#"{"terminals":[
            {"address":"t2","agent":"zsh","state":"live","where":"website / 1"},
            {"address":"t5","agent":"codex","state":"live","status":"done","where":"api / 1"},
            {"address":"t9","agent":"claude-code","state":"finished","status":"done","where":"x / 1"},
            {"address":"t16","agent":"claude-code","state":"live","where":"opencue / 1"}]}"#;
        let agents = parse_core_ls(json).unwrap();
        assert_eq!(agents.iter().map(|a| a.terminal.as_str()).collect::<Vec<_>>(), ["t5", "t16"]);
        assert_eq!((agents[0].name.as_str(), agents[0].status), ("api", AgentStatus::Done));
        assert_eq!(agents[1].status, AgentStatus::Idle);
    }

    #[test]
    fn claude_usage_in_both_response_shapes() {
        let v: Value = serde_json::from_str(
            r#"{"limits":[{"kind":"session","percent":4,"percent_precise":3.7,"resets_at":"2026-12-14T15:20:00.478367+00:00"},
                {"kind":"weekly_all","percent":29,"resets_at":"2026-12-14T23:00:00+01:00"},
                {"kind":"weekly_opus","percent":50}]}"#,
        )
        .unwrap();
        let w = parse_claude(&v).unwrap();
        assert_eq!(w.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["5h", "Wk"]);
        assert_eq!(w[0].used_percent, 3.7);
        assert_eq!(w[0].resets_at, Some(1797261600));
        assert_eq!(w[1].resets_at, Some(1797285600));

        let legacy: Value = serde_json::from_str(r#"{"five_hour":{"utilization":12.0},"seven_day":null}"#).unwrap();
        assert_eq!(parse_claude(&legacy).unwrap().len(), 1);
        assert!(parse_claude(&Value::Null).is_err());
    }

    #[test]
    fn codex_usage_puts_the_short_window_first() {
        let v: Value = serde_json::from_str(
            r#"{"rate_limit":{
                "primary_window":{"used_percent":16,"limit_window_seconds":604800,"reset_at":1797779384},
                "secondary_window":{"used_percent":4,"limit_window_seconds":18000,"reset_after_seconds":60}}}"#,
        )
        .unwrap();
        let w = parse_codex(&v).unwrap();
        assert_eq!((w[0].label.as_str(), w[0].used_percent), ("5h", 4.0));
        assert_eq!((w[1].label.as_str(), w[1].resets_at), ("Wk", Some(1797779384)));
        assert_eq!(window_label(3 * 86400), "3d");
    }

    #[test]
    fn utc_timestamps() {
        assert_eq!(iso_to_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_to_unix("2000-03-01T12:30:15+00:00"), Some(951_913_815));
        assert_eq!(iso_to_unix("nonsense"), None);
    }
}
