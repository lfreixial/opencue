//! Now playing: follows MPRIS media players (Spotify, browsers, mpv, VLC, ...) over the session
//! D-Bus, picks the one worth showing and sends it transport commands.
//!
//! Players that are playing win over paused ones, and music players win over everything else,
//! so a paused YouTube tab doesn't hide Spotify. Tapping the track info pins another player.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use opencue_core::ipc::socket_path;
use opencue_core::telemetry::{NowPlaying, unix_ms};
use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;
use zbus::zvariant::{OwnedValue, Value};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const SEEK_US: i64 = 10_000_000;

const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "webm", "avi", "mov", "m4v", "wmv", "flv", "ts", "mpg", "mpeg", "ogv"];
const AUDIO_EXTS: &[&str] = &["mp3", "flac", "ogg", "opus", "m4a", "wav", "aac", "wma", "alac", "aiff"];

/// Bus names of apps that are mainly music players.
const MUSIC_APPS: &[&str] = &[
    "spotify",
    "strawberry",
    "elisa",
    "rhythmbox",
    "clementine",
    "lollypop",
    "amarok",
    "cmus",
    "mpd",
    "audacious",
    "quodlibet",
    "tauon",
    "cider",
    "deadbeef",
    "gapless",
    "amberol",
    "g4music",
    "feishin",
    "sonixd",
    "supersonic",
    "youtube-music",
    "youtubemusic",
    "tidal",
    "deezer",
    "plexamp",
    "musikcube",
    "ncspot",
    "spotify_player",
    "psst",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Stopped,
    Paused,
    Playing,
}

#[derive(Debug, Clone)]
struct Player {
    bus: String,
    identity: String,
    status: Status,
    title: String,
    artist: String,
    album: String,
    art_url: String,
    /// The media itself (`xesam:url`), used to make a thumbnail for videos without art.
    url: String,
    length_us: Option<u64>,
    position_us: u64,
    rate: f64,
    music: bool,
}

pub struct Mpris {
    conn: Option<Connection>,
    identities: HashMap<String, String>,
    /// Priority order, best first.
    players: Vec<Player>,
    current: Option<String>,
    /// Player chosen by hand; kept while it plays or nothing else does.
    pinned: Option<String>,
    sampled_ms: u64,
    art: Art,
}

impl Mpris {
    pub fn new() -> Self {
        Self {
            conn: None,
            identities: HashMap::new(),
            players: Vec::new(),
            current: None,
            pinned: None,
            sampled_ms: 0,
            art: Art::default(),
        }
    }

    fn conn(&mut self) -> Result<&Connection> {
        if self.conn.is_none() {
            let conn =
                zbus::blocking::connection::Builder::session()?.method_timeout(Duration::from_secs(1)).build()?;
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().unwrap())
    }

    /// Re-read every player. On a D-Bus failure the connection is rebuilt next time.
    pub fn refresh(&mut self) {
        if let Err(e) = self.try_refresh() {
            log::debug!("MPRIS refresh failed: {e:#}");
            self.conn = None;
            self.players.clear();
        }
        self.choose();
    }

    fn try_refresh(&mut self) -> Result<()> {
        let conn = self.conn()?.clone();
        let names: Vec<String> = DBusProxy::new(&conn)?
            .list_names()?
            .into_iter()
            .map(|n| n.to_string())
            .filter(|n| n.starts_with(PREFIX) && !n.ends_with(".playerctld"))
            .collect();
        self.identities.retain(|bus, _| names.contains(bus));
        let mut players = Vec::new();
        for bus in names {
            match read_player(&conn, &bus, &mut self.identities) {
                Ok(p) => players.push(p),
                Err(e) => log::debug!("{bus}: {e:#}"),
            }
        }
        self.sampled_ms = unix_ms();
        // Stable sort keeps D-Bus order for ties; then drop duplicates (a browser and the
        // Plasma browser integration both announce the same tab).
        players.sort_by_key(|p| std::cmp::Reverse((p.status, p.music)));
        let mut seen = Vec::new();
        players.retain(|p| {
            let key = (p.title.clone(), p.artist.clone());
            if p.title.is_empty() || !seen.contains(&key) {
                seen.push(key);
                true
            } else {
                false
            }
        });
        self.players = players;
        Ok(())
    }

    fn choose(&mut self) {
        let find = |bus: &Option<String>| bus.as_ref().and_then(|b| self.players.iter().find(|p| &p.bus == b));
        let best = self.players.first();
        let anything_playing = best.is_some_and(|p| p.status == Status::Playing);
        if find(&self.pinned).is_none_or(|p| p.status != Status::Playing && anything_playing) {
            self.pinned = None;
        }
        self.current = if self.pinned.is_some() {
            self.pinned.clone()
        } else {
            // Stay on the current player unless a better-ranked one shows up, so two paused
            // players don't swap places on every refresh.
            match (find(&self.current), best) {
                (Some(cur), Some(best)) if cur.status >= best.status && cur.music >= best.music => self.current.clone(),
                (_, best) => best.map(|p| p.bus.clone()),
            }
        };
    }

    fn current(&self) -> Option<&Player> {
        self.current.as_ref().and_then(|b| self.players.iter().find(|p| &p.bus == b))
    }

    pub fn now_playing(&mut self) -> Option<NowPlaying> {
        let p = self.current()?.clone();
        Some(NowPlaying {
            player: p.identity,
            title: p.title,
            artist: p.artist,
            album: p.album,
            art: self.art.local_path(&p.art_url, &p.url),
            playing: p.status == Status::Playing,
            length_us: p.length_us,
            position_us: p.position_us,
            rate: p.rate,
            sampled_ms: self.sampled_ms,
            players: self.players.len(),
        })
    }

    pub fn has_player(&self) -> bool {
        self.current().is_some()
    }

    /// Run a `Action::Media` command on the current player.
    pub fn command(&mut self, name: &str) -> Result<()> {
        if name == "switch_player" {
            let n = self.players.len();
            if n > 1 {
                let i = self.current().and_then(|c| self.players.iter().position(|p| p.bus == c.bus)).unwrap_or(0);
                self.pinned = Some(self.players[(i + 1) % n].bus.clone());
                self.current = self.pinned.clone();
            }
            return Ok(());
        }
        let bus = self.current.clone().ok_or_else(|| anyhow!("no media player"))?;
        let conn = self.conn()?.clone();
        let call = |method: &str| conn.call_method(Some(bus.as_str()), PATH, Some(PLAYER_IFACE), method, &());
        match name {
            "play_pause" | "playpause" => call("PlayPause")?,
            "play" => call("Play")?,
            "pause" => call("Pause")?,
            "stop" => call("Stop")?,
            "next" => call("Next")?,
            "previous" | "prev" => call("Previous")?,
            "rewind" | "forward" => {
                let offset = if name == "rewind" { -SEEK_US } else { SEEK_US };
                conn.call_method(Some(bus.as_str()), PATH, Some(PLAYER_IFACE), "Seek", &(offset,))?
            }
            other => bail!("unknown media command {other}"),
        };
        // Show the result straight away rather than on the next poll.
        if let Some(p) = self.players.iter_mut().find(|p| p.bus == bus) {
            match name {
                "play_pause" | "playpause" => {
                    p.status = if p.status == Status::Playing { Status::Paused } else { Status::Playing }
                }
                "rewind" | "forward" => {
                    let pos = p.position_us as i64 + (unix_ms().saturating_sub(self.sampled_ms) as i64 * 1000);
                    let delta = if name == "rewind" { -SEEK_US } else { SEEK_US };
                    p.position_us = (pos + delta).max(0) as u64;
                    self.sampled_ms = unix_ms();
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn read_player(conn: &Connection, bus: &str, identities: &mut HashMap<String, String>) -> Result<Player> {
    let props = get_all(conn, bus, PLAYER_IFACE)?;
    if !identities.contains_key(bus) {
        let identity = get_all(conn, bus, ROOT_IFACE)
            .ok()
            .and_then(|root| root.get("Identity").and_then(|v| as_str(v)).map(String::from))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| bus_app(bus).to_string());
        identities.insert(bus.to_string(), identity);
    }
    let status = match props.get("PlaybackStatus").and_then(|v| as_str(v)) {
        Some("Playing") => Status::Playing,
        Some("Paused") => Status::Paused,
        _ => Status::Stopped,
    };
    let mut meta: HashMap<String, &Value> = HashMap::new();
    if let Some(Value::Dict(d)) = props.get("Metadata").map(|v| unwrap(v)) {
        for (k, v) in d.iter() {
            if let Some(k) = as_str(k) {
                meta.insert(k.to_string(), unwrap(v));
            }
        }
    }
    let text = |key: &str| meta.get(key).map(|v| strings(v).join(", ")).unwrap_or_default();
    let album = text("xesam:album");
    let app = bus_app(bus).to_ascii_lowercase();
    Ok(Player {
        bus: bus.to_string(),
        identity: identities[bus].clone(),
        status,
        title: strip_media_ext(&text("xesam:title")),
        artist: text("xesam:artist"),
        art_url: text("mpris:artUrl"),
        url: text("xesam:url"),
        length_us: meta.get("mpris:length").and_then(|v| as_i64(v)).filter(|&l| l > 0).map(|l| l as u64),
        position_us: props.get("Position").and_then(|v| as_i64(v)).unwrap_or(0).max(0) as u64,
        rate: props.get("Rate").and_then(|v| as_f64(v)).filter(|r| *r > 0.0).unwrap_or(1.0),
        music: MUSIC_APPS.iter().any(|m| app.starts_with(m)) || !album.is_empty(),
        album,
    })
}

fn get_all(conn: &Connection, bus: &str, iface: &str) -> Result<HashMap<String, OwnedValue>> {
    let reply = conn.call_method(Some(bus), PATH, Some("org.freedesktop.DBus.Properties"), "GetAll", &(iface,))?;
    Ok(reply.body().deserialize()?)
}

fn extension(name: &str) -> Option<String> {
    name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map(|(_, ext)| ext.to_ascii_lowercase())
}

/// Players such as mpv use the file name as the title: "Holiday.mp4" -> "Holiday".
fn strip_media_ext(title: &str) -> String {
    match extension(title) {
        Some(ext) if VIDEO_EXTS.contains(&ext.as_str()) || AUDIO_EXTS.contains(&ext.as_str()) => {
            title[..title.len() - ext.len() - 1].to_string()
        }
        _ => title.to_string(),
    }
}

/// "org.mpris.MediaPlayer2.chromium.instance1234" -> "chromium"
fn bus_app(bus: &str) -> &str {
    let rest = bus.strip_prefix(PREFIX).unwrap_or(bus);
    rest.split('.').next().unwrap_or(rest)
}

fn unwrap<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => unwrap(inner),
        v => v,
    }
}

fn as_str<'a>(v: &'a Value<'a>) -> Option<&'a str> {
    match unwrap(v) {
        Value::Str(s) => Some(s.as_str()),
        Value::ObjectPath(p) => Some(p.as_str()),
        _ => None,
    }
}

fn strings(v: &Value) -> Vec<String> {
    match unwrap(v) {
        Value::Array(a) => a.inner().iter().filter_map(as_str).map(String::from).collect(),
        v => as_str(v).map(String::from).into_iter().collect(),
    }
}

fn as_i64(v: &Value) -> Option<i64> {
    Some(match unwrap(v) {
        Value::I64(x) => *x,
        Value::U64(x) => *x as i64,
        Value::I32(x) => *x as i64,
        Value::U32(x) => *x as i64,
        Value::F64(x) => *x as i64,
        _ => return None,
    })
}

fn as_f64(v: &Value) -> Option<f64> {
    match unwrap(v) {
        Value::F64(x) => Some(*x),
        v => as_i64(v).map(|x| x as f64),
    }
}

/// Cover art as a local file. `file://` URLs are used directly; web URLs are downloaded and local
/// videos without art get a frame grabbed with ffmpeg, both in the background into the runtime
/// directory, where only the current cover is kept.
#[derive(Default)]
struct Art {
    source: String,
    current: Arc<Mutex<Cover>>,
}

#[derive(Default)]
struct Cover {
    request: u64,
    path: Option<String>,
}

impl Art {
    fn local_path(&mut self, art_url: &str, media_url: &str) -> Option<String> {
        let source = art_source(art_url, media_url);
        if source != self.source {
            let request = self.select(&source);
            if source.starts_with("https://") || source.starts_with("http://") {
                self.fetch_in_background(request, source, |url, out| {
                    run(Command::new("curl")
                        .args(["-sfL", "--proto", "=http,https", "--proto-redir", "=http,https"])
                        .args(["--max-time", "10", "--max-filesize", "10000000", "-o"])
                        .arg(out)
                        .arg(url))
                });
            } else if source.starts_with("thumbnail:") {
                self.fetch_in_background(request, source, |source, out| {
                    let video = source.strip_prefix("thumbnail:").unwrap();
                    // A few seconds in skips black intros; short clips fall back to the start.
                    thumbnail(video, out, Some("5")).or_else(|_| thumbnail(video, out, None))
                });
            }
        }
        self.current.lock().unwrap().path.clone()
    }

    fn select(&mut self, source: &str) -> u64 {
        self.source = source.to_string();
        let mut current = self.current.lock().unwrap();
        current.request += 1;
        current.path = source.strip_prefix("file://").map(String::from);
        current.request
    }

    fn fetch_in_background(&self, request: u64, source: String, make: fn(&str, &Path) -> Result<()>) {
        let current = self.current.clone();
        thread::spawn(move || {
            let dir = socket_path().with_file_name("opencue-art");
            if let Err(e) = cached(&current, request, &dir, &source, make) {
                log::debug!("cover art {source}: {e:#}");
            }
        });
    }
}

/// Where a player's cover comes from. Players are any app on the session bus, so only web URLs and
/// absolute local paths are accepted; anything else (other URL schemes, `file://` URLs that don't
/// name a local path) gets no art.
fn art_source(art_url: &str, media_url: &str) -> String {
    let local = |url: &str| url.strip_prefix("file://").map(percent_decode).filter(|p| p.starts_with('/'));
    if art_url.starts_with("https://") || art_url.starts_with("http://") {
        return art_url.to_string();
    }
    if let Some(path) = local(art_url) {
        return format!("file://{path}");
    }
    match local(media_url) {
        Some(video) if art_url.is_empty() && extension(&video).is_some_and(|e| VIDEO_EXTS.contains(&e.as_str())) => {
            format!("thumbnail:{video}")
        }
        _ => String::new(),
    }
}

fn thumbnail(video: &str, out: &Path, seek: Option<&str>) -> Result<()> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-y"]);
    if let Some(seek) = seek {
        cmd.args(["-ss", seek]);
    }
    // The "file:" protocol makes ffmpeg treat the input as a local file, never a URL or other protocol.
    cmd.arg("-i")
        .arg(format!("file:{video}"))
        .args(["-frames:v", "1", "-vf", "scale=160:-2", "-f", "image2", "-c:v", "mjpeg"])
        .arg(out);
    run(&mut cmd)?;
    if std::fs::metadata(out).map_or(true, |m| m.len() == 0) {
        bail!("no frame");
    }
    Ok(())
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status()?;
    if !status.success() {
        bail!("{:?} failed ({status})", cmd.get_program());
    }
    Ok(())
}

/// Download outside the lock. Only the selected request may publish its file or remove older covers.
fn cached(
    current: &Mutex<Cover>,
    request: u64,
    dir: &Path,
    source: &str,
    mut make: impl FnMut(&str, &Path) -> Result<()>,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    let path = dir.join(format!("{:016x}", h.finish()));
    // A quick A -> B -> A can have two downloads for the very same source.
    let tmp = path.with_extension(format!("{request}.part"));
    for attempt in 0..2 {
        {
            let mut cover = current.lock().unwrap();
            if cover.request != request {
                return Ok(());
            }
            if path.is_file() {
                cover.path = Some(path.to_string_lossy().into_owned());
                return Ok(());
            }
        }

        let result = make(source, &tmp);
        let mut cover = current.lock().unwrap();
        if cover.request != request {
            let _ = std::fs::remove_file(&tmp);
            return Ok(());
        }
        if let Err(e) = result.and_then(|_| std::fs::rename(&tmp, &path).map_err(Into::into)) {
            let _ = std::fs::remove_file(&tmp);
            if attempt == 0 {
                continue;
            }
            return Err(e);
        }
        cover.path = Some(path.to_string_lossy().into_owned());
        for entry in std::fs::read_dir(dir)?.flatten() {
            let old = entry.path();
            if old != path && old.extension().is_none() {
                let _ = std::fs::remove_file(old);
            }
        }
        break;
    }
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(byte) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cover_dir(name: &str) -> Result<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("opencue-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        Ok(dir)
    }

    #[test]
    fn an_older_fetch_finishing_mid_download_leaves_the_current_cover_alone() -> Result<()> {
        let dir = cover_dir("overlap")?;
        let mut art = Art::default();
        let current = art.current.clone();
        let first = art.select("first");
        let song = "https://example.org/next";

        // Pause the first download until the second has written its partial file.
        thread::scope(|scope| -> Result<()> {
            let (ready, started) = std::sync::mpsc::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            let folder = &dir;
            let worker = scope.spawn(move || {
                cached(&current, first, folder, "first", |_, tmp| {
                    std::fs::write(tmp, b"old")?;
                    ready.send(())?;
                    wait.recv_timeout(Duration::from_secs(5))?;
                    Ok(())
                })
            });
            started.recv_timeout(Duration::from_secs(5))?;
            let next = art.select(song);
            let mut worker = Some(worker);
            cached(&art.current, next, &dir, song, |_, tmp| {
                std::fs::write(tmp, b"next")?;
                resume.send(())?;
                worker.take().unwrap().join().unwrap()?;
                assert!(tmp.exists());
                assert!(art.current.lock().unwrap().path.is_none());
                Ok(())
            })
        })?;
        let path = art.local_path(song, "").unwrap();
        assert_eq!(std::fs::read(path)?, b"next");
        assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn only_the_latest_cover_is_published_after_quick_skips() -> Result<()> {
        let dir = cover_dir("skip")?;
        let mut art = Art::default();
        let current = art.current.clone();
        let song = "https://example.org/a";
        let first = art.select(song);
        // Finish a second fetch of A inside the first one. They have the same final
        // path but the first one must neither lose its temp file nor replace the new art.
        cached(&current, first, &dir, song, |_, old| {
            std::fs::write(old, b"old")?;
            art.select("https://example.org/b");
            let last = art.select(song);
            cached(&current, last, &dir, song, |_, new| {
                assert_ne!(old, new);
                std::fs::write(new, b"new")?;
                Ok(())
            })?;
            assert!(old.exists());
            Ok(())
        })?;
        let path = art.local_path(song, "").unwrap();
        assert_eq!(std::fs::read(&path)?, b"new");
        assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_skipped_cover_cannot_remove_another_download_or_retry() -> Result<()> {
        let dir = cover_dir("slow")?;
        let mut art = Art::default();
        let current = art.current.clone();
        let first = art.select("first");
        let other = dir.join("next.part");
        let mut attempts = 0;
        cached(&current, first, &dir, "first", |_, tmp| {
            attempts += 1;
            std::fs::write(tmp, b"incomplete")?;
            art.local_path("file:///music/art.jpg", "");
            std::fs::write(&other, b"next")?;
            bail!("skipped")
        })?;
        assert_eq!(attempts, 1);
        assert_eq!(art.local_path("file:///music/art.jpg", "").as_deref(), Some("/music/art.jpg"));
        assert_eq!(std::fs::read(&other)?, b"next");
        assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_failed_download_retries_once_and_reuses_the_finished_file() -> Result<()> {
        let dir = cover_dir("retry")?;
        let mut art = Art::default();
        let request = art.select("track");
        let mut attempts = 0;
        cached(&art.current, request, &dir, "track", |_, tmp| {
            attempts += 1;
            assert!(!tmp.exists());
            if attempts == 1 {
                std::fs::write(tmp, b"incomplete")?;
                bail!("interrupted");
            }
            std::fs::write(tmp, b"ok")?;
            Ok(())
        })?;
        assert_eq!(attempts, 2);
        let again = art.select("track");
        cached(&art.current, again, &dir, "track", |_, _| panic!("already cached"))?;
        let path = art.current.lock().unwrap().path.clone().unwrap();
        assert_eq!(std::fs::read(path)?, b"ok");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_permanent_failure_stops_after_one_retry_and_removes_the_partial_file() -> Result<()> {
        let dir = cover_dir("failure")?;
        let mut art = Art::default();
        let request = art.select("track");
        let mut attempts = 0;
        let result = cached(&art.current, request, &dir, "track", |_, tmp| {
            attempts += 1;
            std::fs::write(tmp, b"partial")?;
            bail!("failed");
        });
        assert!(result.is_err());
        assert_eq!(attempts, 2);
        assert!(art.current.lock().unwrap().path.is_none());
        assert_eq!(std::fs::read_dir(&dir)?.count(), 0);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn decodes_file_urls() {
        assert_eq!(percent_decode("/home/me/My%20Music/cover.jpg"), "/home/me/My Music/cover.jpg");
        assert_eq!(percent_decode("/a%2"), "/a%2");
    }

    #[test]
    fn strips_media_extensions_from_titles() {
        assert_eq!(strip_media_ext("My Holiday Video.mp4"), "My Holiday Video");
        assert_eq!(strip_media_ext("track.FLAC"), "track");
        assert_eq!(strip_media_ext("Mr. Brightside"), "Mr. Brightside");
        assert_eq!(strip_media_ext(".mp4"), ".mp4");
    }

    #[test]
    fn art_sources_are_web_or_local_paths_only() {
        let web = "https://i.scdn.co/image/abc";
        assert_eq!(art_source(web, ""), web);
        assert_eq!(art_source("file:///home/me/My%20Music/cover.jpg", ""), "file:///home/me/My Music/cover.jpg");
        assert_eq!(art_source("", "file:///home/me/Holiday.mp4"), "thumbnail:/home/me/Holiday.mp4");
        // A player's art takes precedence over a thumbnail, even when it is rejected.
        assert_eq!(art_source("ftp://host/x.jpg", "file:///home/me/Holiday.mp4"), "");
        for (art, media) in [
            ("", "file://http://evil.example/x.mp4"),
            ("", "file://relative/x.mp4"),
            ("", "https://example.com/x.mp4"),
            ("", "file:///home/me/song.mp3"),
            ("file://evil.example/x.jpg", ""),
            ("data:image/png;base64,AAAA", ""),
        ] {
            assert_eq!(art_source(art, media), "", "{art:?} {media:?}");
        }
    }

    #[test]
    fn app_from_bus_name() {
        assert_eq!(bus_app("org.mpris.MediaPlayer2.spotify"), "spotify");
        assert_eq!(bus_app("org.mpris.MediaPlayer2.chromium.instance1234"), "chromium");
    }
}
