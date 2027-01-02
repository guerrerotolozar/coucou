// Mochy Desktop (`Mochy.exe`) + Mochy Link (S24 Ultra LAN `/now` & `/control`) +
// Windows Core Audio (`Mochy.exe` & `A2DP SNK` AudioPlaybackConnector2) integration.
//
// How the three playback paths work cleanly together:
//   1. Local playback in `Mochy.exe`: Windows SMTC owns live state + `Mochy.exe` mixer volume.
//   2. Remote playback on S24 Ultra (with or without Mochy Desktop steering it):
//      Mochy Desktop leaves Windows SMTC `Stopped` with `position = 0` during remote control,
//      so Coucou polls the paired phone's Mochy Link `/now` endpoint (HMAC-SHA256 `x-mochy-auth: v2`
//      from `Link.json`) for real `playing`, exact ms `position`/`duration`, `1200x1200` artwork,
//      and sends `play`/`pause`/`next`/`previous`/`seek`/`shuffle`/`repeat` to `POST /control`.
//   3. Audio 2→1 volume: AudioPlaybackConnector2 routes phone audio through `svchost` under a Core
//      Audio session whose DisplayName contains `A2DP SNK` (e.g. `Micrófono (S24 Ultra de Ronald A2DP SNK)`),
//      so the Coucou volume slider adjusts that exact session in real time (falling back to remote
//      `/control` volume when A2DP SNK is not active).

use tauri::AppHandle;

use crate::spotify::{
    data_url, now_ms, ticks_to_secs, windows_time_to_unix_ms, windows_track, Artwork, PlayerState,
    Track, ARTWORK_LIMIT,
};

pub const PILL_ID: &str = "integration_ytmusic";
const STATE_EVENT: &str = "ytmusic";
const ARTWORK_EVENT: &str = "ytmusic-artwork";
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const MOCHY_DATA_DIRS: &[&str] = &[
    r"C:\Local\YtMusicGlobal\Mochy-Desktop\Mochy",
    r"C:\Local\Mochy\Mochy",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Mochy,
    Bluetooth,
    MochyLink,
}

/// Matches Mochy Desktop SMTC session identifiers (`Mochy.exe` / `souvlaki`).
pub fn is_mochy_app(app_id: &str) -> bool {
    app_id.to_ascii_lowercase().contains("mochy")
}

/// Matches Bluetooth AVRCP / AudioPlaybackConnector2 SMTC session identifiers.
pub fn is_bt_avrcp_app(app_id: &str) -> bool {
    let lower = app_id.to_ascii_lowercase();
    lower.contains("audioplaybackconnector")
        || lower.contains("btavrcp")
        || lower.contains("bthavrcp")
        || lower.contains("bluetooth")
        || lower.contains("avrcp")
        || lower.contains("a2dp")
}

pub fn classify_app(app_id: &str) -> Option<SessionKind> {
    if is_mochy_app(app_id) {
        Some(SessionKind::Mochy)
    } else if is_bt_avrcp_app(app_id) {
        Some(SessionKind::Bluetooth)
    } else {
        None
    }
}

/// Priority score for choosing the active SMTC session:
/// Playing Mochy (4) > Playing BT AVRCP (3) > Paused Mochy (2) > Paused BT AVRCP (1).
pub fn session_priority(kind: SessionKind, playing: bool) -> u8 {
    match (kind, playing) {
        (SessionKind::Mochy, true) => 4,
        (SessionKind::Bluetooth, true) => 3,
        (SessionKind::Mochy, false) => 2,
        (SessionKind::Bluetooth, false) => 1,
        (SessionKind::MochyLink, true) => 3,
        (SessionKind::MochyLink, false) => 1,
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_mochy_exe(file_name: &str) -> bool {
    file_name.eq_ignore_ascii_case("Mochy.exe")
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_apc2_exe(file_name: &str) -> bool {
    file_name.to_ascii_lowercase().contains("audioplaybackconnector")
}

/// Matches Windows Core Audio session DisplayName for AudioPlaybackConnector2 A2DP sink
/// (e.g. `Micrófono (S24 Ultra de Ronald A2DP SNK)`).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_a2dp_snk_display_name(display_name: &str) -> bool {
    let lower = display_name.to_ascii_lowercase();
    lower.contains("a2dp snk") || lower.contains("a2dp_snk")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn emit_state(app: &AppHandle, state: &PlayerState) {
    use tauri::Emitter;
    let _ = app.emit_to(crate::island::WINDOW_LABEL, STATE_EVENT, state);
}

// ── Mochy Link v2 HMAC auth + `/now` parser (pure Rust, unit-tested) ─────────

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub struct LinkPeer {
    pub me: String,
    pub device_id: String,
    pub name: String,
    pub key: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub struct MochyLinkNow {
    pub playing: bool,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub shuffle: bool,
    pub repeat: bool,
    pub volume_pct: Option<i32>,
    pub track: Option<Track>,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Builds the `x-mochy-auth` v2 header matching `ryukeicii/Mochy-Desktop/core/src/link/auth.rs`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn build_mochy_auth_header(
    me: &str,
    key: &str,
    method: &str,
    path: &str,
    time_ms: i64,
    nonce: &str,
    body: &[u8],
) -> String {
    let body_hash = hex_lower(ring::digest::digest(&ring::digest::SHA256, body).as_ref());
    let canonical = format!(
        "{}\n{}\n\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path,
        time_ms,
        nonce,
        body_hash
    );
    let signing_key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key.as_bytes());
    let mac = hex_lower(ring::hmac::sign(&signing_key, canonical.as_bytes()).as_ref());
    format!("v2 {me} {time_ms} {nonce} {mac}")
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn parse_link_json(raw: &str) -> Vec<LinkPeer> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(me) = v.get("deviceId").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Some(devs) = v.get("devices").and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    devs.iter()
        .filter_map(|d| {
            let id = d.get("id")?.as_str()?.trim().to_string();
            let key = d.get("key")?.as_str()?.trim().to_string();
            let host = d.get("host")?.as_str()?.trim().to_string();
            let port = d.get("port").and_then(|x| x.as_u64()).unwrap_or(47801) as u16;
            let name = d
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("Phone")
                .trim()
                .to_string();
            if id.is_empty() || key.is_empty() || host.is_empty() || port == 0 {
                return None;
            }
            Some(LinkPeer {
                me: me.to_string(),
                device_id: id,
                name,
                key,
                host,
                port,
            })
        })
        .collect()
}

/// Parses the JSON returned by Mochy Link's `GET /now`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn parse_mochy_now(raw: &str) -> Option<MochyLinkNow> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if !v.is_object() {
        return None;
    }
    let playing = v
        .get("playing")
        .and_then(|x| x.as_bool())
        .or_else(|| v.get("playWhenReady").and_then(|x| x.as_bool()))
        .unwrap_or(false);
    let position_sec = v
        .get("position")
        .and_then(|x| x.as_f64())
        .map(|ms| (ms / 1000.0).max(0.0))
        .unwrap_or(0.0);
    let top_duration_sec = v
        .get("duration")
        .and_then(|x| x.as_f64())
        .map(|ms| (ms / 1000.0).max(0.0))
        .unwrap_or(0.0);
    let shuffle = v.get("shuffle").and_then(|x| x.as_bool()).unwrap_or(false);
    let repeat = v.get("repeat").and_then(|x| x.as_i64()).unwrap_or(0) != 0;
    let volume_pct = v
        .get("volume")
        .and_then(|x| x.as_f64())
        .map(|lv| (lv * 100.0).round().clamp(0.0, 100.0) as i32);

    let track = v.get("song").and_then(|s| {
        let obj = s.as_object()?;
        let title = obj.get("title")?.as_str()?.trim().to_string();
        if title.is_empty() {
            return None;
        }
        let id = obj
            .get("id")
            .and_then(|x| x.as_str())
            .filter(|x| !x.is_empty())
            .unwrap_or(&title)
            .to_string();
        let artist = obj
            .get("artists")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()).map(str::trim))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let album = obj
            .get("album")
            .and_then(|a| a.get("title").or_else(|| a.get("name")))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let song_dur = obj.get("duration").and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
        let duration = if top_duration_sec > 0.0 { top_duration_sec } else { song_dur };
        let art_url = obj
            .get("thumbnailUrl")
            .or_else(|| obj.get("thumbnail"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .map(str::to_string)
            .or_else(|| Some(format!("mochy-link:{id}")));
        Some(Track {
            id: format!("mochy-link:{id}"),
            title,
            artist,
            album,
            duration,
            art_url,
            object_path: String::new(),
        })
    });

    let duration_sec = track.as_ref().map(|t| t.duration).unwrap_or(top_duration_sec);
    Some(MochyLinkNow {
        playing: playing && track.is_some(),
        position_sec,
        duration_sec,
        shuffle,
        repeat,
        volume_pct,
        track,
    })
}

// ── Artwork metadata lookup helpers (pure Rust, unit-tested) ─────────────────

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn norm_text(raw: &str) -> String {
    raw.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn strip_parens(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0u32;
    for ch in raw.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    norm_text(&out)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn extract_item_thumbnail(
    item: &serde_json::Value,
    target_title: &str,
    target_artist: &str,
) -> Option<(u8, String)> {
    let obj = item.as_object()?;
    let title = obj.get("title")?.as_str()?.trim();
    let thumb = obj
        .get("thumbnail")
        .or_else(|| obj.get("thumbnailUrl"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))?;

    let item_title = norm_text(title);
    let item_title_base = strip_parens(title);
    let q_title = norm_text(target_title);
    let q_title_base = strip_parens(target_title);
    if q_title.is_empty() {
        return None;
    }
    let title_exact =
        item_title == q_title || (!q_title_base.is_empty() && item_title_base == q_title_base);
    let title_loose = item_title.contains(&q_title) || q_title.contains(&item_title);
    if !title_exact && !title_loose {
        return None;
    }

    let artists = obj
        .get("artists")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let item_artist = norm_text(&artists);
    let q_artist = norm_text(target_artist);
    let artist_match = !q_artist.is_empty()
        && !item_artist.is_empty()
        && (item_artist.contains(&q_artist)
            || q_artist.contains(&item_artist)
            || q_artist
                .split_whitespace()
                .any(|w| w.len() >= 3 && item_artist.contains(w)));

    let score = match (title_exact, artist_match) {
        (true, true) => 4,
        (true, false) if q_artist.is_empty() => 3,
        (false, true) => 2,
        (true, false) => 1,
        (false, false) => return None,
    };
    Some((score, thumb.to_string()))
}

/// Searches Mochy Desktop's `Library.json` (`session.queue` first, then `songs.<id>.item`)
/// for the best-matching thumbnail URL for `(title, artist)`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn find_library_thumbnail(raw_json: &str, title: &str, artist: &str) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    let mut best: Option<(u8, String)> = None;

    if let Some(queue) = root
        .get("session")
        .and_then(|s| s.get("queue"))
        .and_then(|q| q.as_array())
    {
        for item in queue {
            if let Some((score, url)) = extract_item_thumbnail(item, title, artist) {
                if score == 4 {
                    return Some(url);
                }
                if best.as_ref().is_none_or(|(b, _)| score > *b) {
                    best = Some((score, url));
                }
            }
        }
    }

    if let Some(songs) = root.get("songs").and_then(|s| s.as_object()) {
        for entry in songs.values() {
            let item = entry.get("item").unwrap_or(entry);
            if let Some((score, url)) = extract_item_thumbnail(item, title, artist) {
                if score == 4 {
                    return Some(url);
                }
                if best.as_ref().is_none_or(|(b, _)| score > *b) {
                    best = Some((score, url));
                }
            }
        }
    }

    best.map(|(_, u)| u)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn upscale_itunes_artwork(url: &str) -> String {
    url.replace("100x100bb", "300x300bb")
        .replace("100x100", "300x300")
}

// ── Commands ──────────────────────────────────────────────────────────────────

/// The player as it is now, read again from Mochy Desktop / Mochy Link / Bluetooth AVRCP.
#[tauri::command]
pub async fn ytmusic_refresh(app: AppHandle) -> Option<PlayerState> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(move || win::refresh(&app))
            .await
            .ok()
            .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        None
    }
}

/// A control from the card or the pill: `playPause`, `next`, `previous`,
/// `seek` (seconds), `shuffle` / `repeat` (1 on, 0 off), `volume` (0..=100).
#[tauri::command]
pub async fn ytmusic_control(app: AppHandle, action: String, value: Option<f64>) -> bool {
    #[cfg(windows)]
    {
        win::control(&app, &action, value).await
    }
    #[cfg(not(windows))]
    {
        let _ = (app, action, value);
        false
    }
}

/// Brings a running `Mochy.exe` window forward, or launches it.
#[tauri::command]
pub async fn ytmusic_open() -> bool {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(crate::platform::open_ytmusic)
            .await
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// For Settings: whether `Mochy.exe` is running or installed.
#[tauri::command]
pub fn ytmusic_installed() -> bool {
    crate::platform::ytmusic_installed()
}

/// Starts the listener when the pill is declared, stops it when it is not.
/// Called at launch and after every settings save.
pub fn sync(app: &AppHandle, active_integrations: &[String]) {
    let on = active_integrations.iter().any(|id| id == PILL_ID);
    #[cfg(windows)]
    {
        win::sync(app, on);
    }
    #[cfg(not(windows))]
    let _ = (app, on);
}

// ── Windows: SMTC + Mochy Link LAN poller + Core Audio (`Mochy.exe` / `A2DP SNK`) ──

#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use ring::rand::{SecureRandom, SystemRandom};
    use windows::core::Interface;
    use windows::Foundation::TypedEventHandler;
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionMediaProperties as MediaProperties,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    };
    use windows::Media::MediaPlaybackAutoRepeatMode;
    use windows::Storage::Streams::DataReader;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
        ISimpleAudioVolume, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    enum Wake {
        Changed,
        Sessions,
        Stop,
    }

    struct Shared {
        generation: u64,
        active: bool,
        wake: Option<Sender<Wake>>,
        active_kind: Option<SessionKind>,
        smtc_playing: bool,
        state: PlayerState,
    }

    static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(|| {
        Mutex::new(Shared {
            generation: 0,
            active: false,
            wake: None,
            active_kind: None,
            smtc_playing: false,
            state: PlayerState::default(),
        })
    });

    /// Latest Mochy Link phone state and active peer (updated by the LAN poller).
    static REMOTE_LINK: LazyLock<Mutex<Option<(LinkPeer, MochyLinkNow, i64)>>> =
        LazyLock::new(|| Mutex::new(None));

    /// Covers already read, cached by `art_url`; newest last.
    static ART: LazyLock<Mutex<VecDeque<(String, String)>>> =
        LazyLock::new(|| Mutex::new(VecDeque::new()));

    /// In-flight cover lookups so track events never trigger duplicate downloads.
    static ART_INFLIGHT: LazyLock<Mutex<HashSet<String>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    fn com() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
    }

    fn current(generation: u64) -> bool {
        let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        s.active && s.generation == generation
    }

    fn mochy_data_dirs() -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        // If `Mochy.exe` is running, prefer its sibling `../Mochy` folder first.
        if let Some(running_data) = running_mochy_data_dir() {
            dirs.push(running_data);
        }
        for fallback in MOCHY_DATA_DIRS {
            let p = PathBuf::from(fallback);
            if !dirs.iter().any(|d| d == &p) {
                dirs.push(p);
            }
        }
        dirs
    }

    fn running_mochy_data_dir() -> Option<PathBuf> {
        let exe = running_exe_path_by_name(is_mochy_exe)?;
        // `...\Mochy Desktop\Mochy.exe` -> sibling `...\Mochy`
        let sibling = exe.parent()?.parent()?.join("Mochy");
        sibling.is_dir().then_some(sibling)
    }

    fn running_exe_path_by_name(pred: fn(&str) -> bool) -> Option<PathBuf> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut found = None;
            if Process32FirstW(snap, &mut entry).is_ok() {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    if pred(&name) {
                        if let Some(full) = process_image_path(entry.th32ProcessID) {
                            found = Some(PathBuf::from(full));
                            break;
                        }
                    }
                    if Process32NextW(snap, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            found
        }
    }

    fn process_image_path(pid: u32) -> Option<String> {
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let named = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(process);
            named.ok()?;
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn load_link_peers() -> Vec<LinkPeer> {
        let mut peers = Vec::new();
        for dir in mochy_data_dirs() {
            let path = dir.join("Link.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                for peer in parse_link_json(&raw) {
                    if !peers.iter().any(|p: &LinkPeer| p.me == peer.me && p.device_id == peer.device_id) {
                        peers.push(peer);
                    }
                }
            }
        }
        peers
    }

    fn random_nonce_hex() -> String {
        let mut bytes = [0u8; 12];
        let _ = SystemRandom::new().fill(&mut bytes);
        hex_lower(&bytes)
    }

    pub fn sync(app: &AppHandle, on: bool) {
        let (tx, rx) = mpsc::channel();
        let (old, generation, state) = {
            let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if s.active == on {
                return;
            }
            s.active = on;
            s.generation += 1;
            s.active_kind = None;
            s.smtc_playing = false;
            s.state = PlayerState {
                installed: crate::platform::ytmusic_installed(),
                ..PlayerState::default()
            };
            let old = s.wake.take();
            if on {
                s.wake = Some(tx.clone());
            }
            (old, s.generation, s.state.clone())
        };
        if let Some(old) = old {
            let _ = old.send(Wake::Stop);
        }
        if on {
            let app_smtc = app.clone();
            let spawned = std::thread::Builder::new()
                .name("coucou-ytmusic".into())
                .spawn(move || listen(app_smtc, generation, tx, rx));
            if let Err(err) = spawned {
                crate::log::line(format!("ytmusic: no listener thread: {err}"));
            }
            spawn_mochy_link_poller(app.clone(), generation);
        } else {
            *REMOTE_LINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
            emit_state(app, &state);
        }
    }

    fn listen(app: AppHandle, generation: u64, tx: Sender<Wake>, rx: Receiver<Wake>) {
        com();
        let manager = match Manager::RequestAsync().and_then(|op| op.get()) {
            Ok(m) => m,
            Err(err) => {
                crate::log::line(format!("ytmusic: no media sessions: {err}"));
                return;
            }
        };
        let sessions_token = {
            let tx = tx.clone();
            manager
                .SessionsChanged(&TypedEventHandler::new(move |_, _| {
                    let _ = tx.send(Wake::Sessions);
                    Ok(())
                }))
                .ok()
        };

        let mut bound: Vec<Bound> = Vec::new();
        let mut rebind = true;
        while current(generation) {
            if rebind {
                for b in bound.drain(..) {
                    b.unbind();
                }
                bound = find_candidate_sessions(&manager)
                    .into_iter()
                    .filter_map(|(kind, s)| Bound::bind(kind, s, &tx))
                    .collect();
                rebind = false;
            }
            let best = pick_best_bound(&bound);
            read_and_emit(&app, generation, best);

            let mut stop = false;
            match rx.recv() {
                Ok(Wake::Changed) => {}
                Ok(Wake::Sessions) => rebind = true,
                Ok(Wake::Stop) | Err(_) => stop = true,
            }
            while let Ok(more) = rx.try_recv() {
                match more {
                    Wake::Changed => {}
                    Wake::Sessions => rebind = true,
                    Wake::Stop => stop = true,
                }
            }
            if stop {
                break;
            }
        }

        for b in bound {
            b.unbind();
        }
        if let Some(token) = sessions_token {
            let _ = manager.RemoveSessionsChanged(token);
        }
    }

    struct Bound {
        kind: SessionKind,
        session: Session,
        tokens: [Option<i64>; 3],
    }

    impl Bound {
        fn bind(kind: SessionKind, session: Session, tx: &Sender<Wake>) -> Option<Bound> {
            let tokens = [
                session.MediaPropertiesChanged(&wake_on(tx)).ok(),
                session.PlaybackInfoChanged(&wake_on(tx)).ok(),
                session.TimelinePropertiesChanged(&wake_on(tx)).ok(),
            ];
            Some(Bound { kind, session, tokens })
        }

        fn unbind(self) {
            let [media, playback, timeline] = self.tokens;
            if let Some(t) = media {
                let _ = self.session.RemoveMediaPropertiesChanged(t);
            }
            if let Some(t) = playback {
                let _ = self.session.RemovePlaybackInfoChanged(t);
            }
            if let Some(t) = timeline {
                let _ = self.session.RemoveTimelinePropertiesChanged(t);
            }
        }
    }

    fn wake_on<A: windows::core::RuntimeType + 'static>(
        tx: &Sender<Wake>,
    ) -> TypedEventHandler<Session, A> {
        let tx = tx.clone();
        TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Wake::Changed);
            Ok(())
        })
    }

    fn find_candidate_sessions(manager: &Manager) -> Vec<(SessionKind, Session)> {
        let Ok(sessions) = manager.GetSessions() else {
            return Vec::new();
        };
        let Ok(len) = sessions.Size() else {
            return Vec::new();
        };
        (0..len)
            .filter_map(|i| sessions.GetAt(i).ok())
            .filter_map(|s| {
                let app_id = s.SourceAppUserModelId().ok()?.to_string_lossy();
                let kind = classify_app(&app_id)?;
                Some((kind, s))
            })
            .collect()
    }

    fn is_session_playing(session: &Session) -> bool {
        session
            .GetPlaybackInfo()
            .and_then(|i| i.PlaybackStatus())
            .is_ok_and(|st| st == Status::Playing)
    }

    fn pick_best_bound(bound: &[Bound]) -> Option<(SessionKind, &Session)> {
        bound
            .iter()
            .max_by_key(|b| session_priority(b.kind, is_session_playing(&b.session)))
            .map(|b| (b.kind, &b.session))
    }

    fn find_best_session(manager: &Manager) -> Option<(SessionKind, Session)> {
        find_candidate_sessions(manager)
            .into_iter()
            .max_by_key(|(kind, s)| session_priority(*kind, is_session_playing(s)))
    }

    // ── Mochy Link LAN poller (`GET http://<phone>:47801/now`) ───────────────

    async fn query_peer_now(
        client: &reqwest::Client,
        peer: &LinkPeer,
        skew_ms: &mut i64,
    ) -> Option<MochyLinkNow> {
        let url = format!("http://{}:{}/now", peer.host, peer.port);
        for attempt in 0..2 {
            let time_ms = now_ms() as i64 + *skew_ms;
            let nonce = random_nonce_hex();
            let auth = build_mochy_auth_header(&peer.me, &peer.key, "GET", "/now", time_ms, &nonce, &[]);
            let Ok(resp) = client.get(&url).header("x-mochy-auth", auth).send().await else {
                return None;
            };
            if resp.status().is_success() {
                let body = resp.text().await.ok()?;
                return parse_mochy_now(&body);
            }
            if resp.status().as_u16() == 401 && attempt == 0 {
                let reason = resp
                    .headers()
                    .get("x-mochy-reason")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let srv_time = resp
                    .headers()
                    .get("x-mochy-time")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<i64>().ok());
                if reason == "clock" {
                    if let Some(st) = srv_time {
                        *skew_ms = st - now_ms() as i64;
                        continue;
                    }
                }
            }
            return None;
        }
        None
    }

    async fn send_peer_control(
        peer: &LinkPeer,
        skew_ms: i64,
        payload: serde_json::Value,
    ) -> bool {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()
        else {
            return false;
        };
        let url = format!("http://{}:{}/control", peer.host, peer.port);
        let body = payload.to_string();
        let mut skew = skew_ms;
        for attempt in 0..2 {
            let time_ms = now_ms() as i64 + skew;
            let nonce = random_nonce_hex();
            let auth = build_mochy_auth_header(
                &peer.me,
                &peer.key,
                "POST",
                "/control",
                time_ms,
                &nonce,
                body.as_bytes(),
            );
            let Ok(resp) = client
                .post(&url)
                .header("x-mochy-auth", auth)
                .header("Content-Type", "application/json")
                .body(body.clone())
                .send()
                .await
            else {
                return false;
            };
            if resp.status().is_success() {
                return true;
            }
            if resp.status().as_u16() == 401 && attempt == 0 {
                let reason = resp
                    .headers()
                    .get("x-mochy-reason")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let srv_time = resp
                    .headers()
                    .get("x-mochy-time")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<i64>().ok());
                if reason == "clock" {
                    if let Some(st) = srv_time {
                        skew = st - now_ms() as i64;
                        continue;
                    }
                }
            }
            return false;
        }
        false
    }

    fn apply_mochy_link_to_state(
        state: &mut PlayerState,
        remote: &MochyLinkNow,
        volume_override: Option<i32>,
        installed: bool,
        now: f64,
    ) {
        state.running = true;
        state.installed = installed;
        state.track = remote.track.clone();
        state.playing = remote.playing;
        state.anchor(remote.position_sec, now);
        state.shuffle = remote.shuffle;
        state.repeat = remote.repeat;
        if let Some(v) = volume_override.or(remote.volume_pct) {
            state.volume = v;
        }
    }

    fn should_emit_remote_update(prev: &PlayerState, next: &PlayerState, now: f64) -> bool {
        if prev.running != next.running
            || prev.playing != next.playing
            || prev.shuffle != next.shuffle
            || prev.repeat != next.repeat
            || prev.volume != next.volume
            || prev.track != next.track
        {
            return true;
        }
        // Only re-emit position if the remote clock drifted > 1.8 s from our local extrapolation
        // (e.g. a seek on the phone or Mochy Desktop).
        let extrapolated = prev.position_at_time(now);
        (extrapolated - next.position_sec_ref()).abs() > 1.8
    }

    trait StatePosExt {
        fn position_sec_ref(&self) -> f64;
    }
    impl StatePosExt for PlayerState {
        fn position_sec_ref(&self) -> f64 {
            self.position
        }
    }

    fn spawn_mochy_link_poller(app: AppHandle, generation: u64) {
        tauri::async_runtime::spawn(async move {
            let Ok(client) = reqwest::Client::builder()
                .timeout(Duration::from_millis(1200))
                .no_proxy()
                .build()
            else {
                return;
            };
            let mut active_peer: Option<LinkPeer> = None;
            let mut skew_ms: i64 = 0;

            while current(generation) {
                let mut polled: Option<(LinkPeer, MochyLinkNow)> = None;
                if let Some(peer) = active_peer.clone() {
                    if let Some(now_snap) = query_peer_now(&client, &peer, &mut skew_ms).await {
                        polled = Some((peer, now_snap));
                    } else {
                        active_peer = None;
                    }
                }
                if polled.is_none() {
                    let peers = tauri::async_runtime::spawn_blocking(load_link_peers)
                        .await
                        .unwrap_or_default();
                    for peer in peers {
                        if let Some(now_snap) = query_peer_now(&client, &peer, &mut skew_ms).await {
                            active_peer = Some(peer.clone());
                            polled = Some((peer, now_snap));
                            break;
                        }
                    }
                }

                let sleep_ms = if let Some((peer, remote)) = polled {
                    *REMOTE_LINK.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((peer, remote.clone(), skew_ms));

                    let a2dp_vol = tauri::async_runtime::spawn_blocking(|| {
                        player_volume(SessionKind::MochyLink)
                    })
                    .await
                    .ok()
                    .flatten();
                    let installed = crate::platform::ytmusic_installed();
                    let now = now_ms();

                    let to_emit = {
                        let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                        if !(s.active && s.generation == generation) {
                            break;
                        }
                        if s.smtc_playing {
                            // Local PC playback owns the pill while playing.
                            None
                        } else if remote.track.is_some() {
                            let prev = s.state.clone();
                            s.active_kind = Some(SessionKind::MochyLink);
                            apply_mochy_link_to_state(&mut s.state, &remote, a2dp_vol, installed, now);
                            if should_emit_remote_update(&prev, &s.state, now) {
                                Some(s.state.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };

                    if let Some(state) = to_emit {
                        emit_state(&app, &state);
                        if let Some(track) = state.track.as_ref() {
                            if let Some(key) = track.art_url.clone() {
                                if cached_artwork(&key).is_none() {
                                    spawn_fallback_artwork(
                                        app.clone(),
                                        key,
                                        track.title.clone(),
                                        track.artist.clone(),
                                    );
                                } else if let Some(cached) = cached_artwork(&key) {
                                    use tauri::Emitter;
                                    let _ = app.emit_to(
                                        crate::island::WINDOW_LABEL,
                                        ARTWORK_EVENT,
                                        Artwork { art_url: key, data_url: cached },
                                    );
                                }
                            }
                        }
                    }

                    if remote.playing { 1500 } else { 2500 }
                } else {
                    *REMOTE_LINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    5000
                };

                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        });
    }

    // ── Reading SMTC ──────────────────────────────────────────────────────────

    struct Snapshot {
        track: Option<Track>,
        playing: bool,
        position: f64,
        updated_at: Option<f64>,
        shuffle: bool,
        repeat: bool,
    }

    fn snapshot(session: &Session) -> windows::core::Result<(Snapshot, MediaProperties)> {
        let props = session.TryGetMediaPropertiesAsync()?.get()?;
        let timeline = session.GetTimelineProperties()?;
        let start = timeline.StartTime()?.Duration;
        let duration = ticks_to_secs(timeline.EndTime()?.Duration - start);
        let track = windows_track(
            &props.Title()?.to_string_lossy(),
            &props.Artist()?.to_string_lossy(),
            &props.AlbumTitle()?.to_string_lossy(),
            duration,
        );
        let info = session.GetPlaybackInfo()?;
        let snapshot = Snapshot {
            playing: info.PlaybackStatus()? == Status::Playing && track.is_some(),
            track,
            position: ticks_to_secs(timeline.Position()?.Duration - start),
            updated_at: windows_time_to_unix_ms(timeline.LastUpdatedTime()?.UniversalTime),
            shuffle: info.IsShuffleActive().and_then(|r| r.Value()).unwrap_or(false),
            repeat: info
                .AutoRepeatMode()
                .and_then(|r| r.Value())
                .is_ok_and(|mode| mode != MediaPlaybackAutoRepeatMode::None),
        };
        Ok((snapshot, props))
    }

    fn read_and_emit(app: &AppHandle, generation: u64, selected: Option<(SessionKind, &Session)>) {
        let read = selected.and_then(|(kind, s)| snapshot(s).ok().map(|r| (kind, r)));
        let now = now_ms();
        let installed = crate::platform::ytmusic_installed();
        let remote_cached = REMOTE_LINK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, snap, _)| snap.clone());

        let (state, props) = {
            let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.generation == generation) {
                return;
            }
            match read {
                Some((kind, (snap, props))) if snap.playing => {
                    // Local SMTC is actively playing: it wins immediately.
                    s.smtc_playing = true;
                    s.active_kind = Some(kind);
                    s.state.running = true;
                    s.state.installed = true;
                    s.state.track = snap.track;
                    s.state.playing = true;
                    let at = snap.updated_at.filter(|&t| t <= now).unwrap_or(now);
                    s.state.anchor(snap.position, at);
                    s.state.shuffle = snap.shuffle;
                    s.state.repeat = snap.repeat;
                    if let Some(v) = player_volume(kind) {
                        s.state.volume = v;
                    }
                    (s.state.clone(), Some(props))
                }
                other => {
                    s.smtc_playing = false;
                    // When local SMTC is Stopped/Paused (e.g. Mochy Desktop steering S24 Ultra),
                    // prefer the live Mochy Link phone state if available.
                    if let Some(remote) = remote_cached.filter(|r| r.track.is_some()) {
                        s.active_kind = Some(SessionKind::MochyLink);
                        let vol = player_volume(SessionKind::MochyLink);
                        apply_mochy_link_to_state(&mut s.state, &remote, vol, installed, now);
                        (s.state.clone(), None)
                    } else if let Some((kind, (snap, props))) = other {
                        s.active_kind = Some(kind);
                        s.state.running = true;
                        s.state.installed = true;
                        s.state.track = snap.track;
                        s.state.playing = false;
                        let at = snap.updated_at.filter(|&t| t <= now).unwrap_or(now);
                        s.state.anchor(snap.position, at);
                        s.state.shuffle = snap.shuffle;
                        s.state.repeat = snap.repeat;
                        if let Some(v) = player_volume(kind) {
                            s.state.volume = v;
                        }
                        (s.state.clone(), Some(props))
                    } else {
                        s.active_kind = None;
                        s.state.running = false;
                        s.state.installed = installed;
                        s.state.clear(now);
                        (s.state.clone(), None)
                    }
                }
            }
        };
        emit_state(app, &state);
        if let Some(track) = state.track.as_ref() {
            if let Some(props) = props {
                artwork(app, track, &props);
            } else if let Some(key) = track.art_url.clone() {
                if let Some(cached) = cached_artwork(&key) {
                    use tauri::Emitter;
                    let _ = app.emit_to(
                        crate::island::WINDOW_LABEL,
                        ARTWORK_EVENT,
                        Artwork { art_url: key, data_url: cached },
                    );
                } else {
                    spawn_fallback_artwork(app.clone(), key, track.title.clone(), track.artist.clone());
                }
            }
        }
    }

    // ── Artwork: direct HTTPS / SMTC Thumbnail -> Library.json -> iTunes API ─

    fn store_and_emit_artwork(app: &AppHandle, key: String, data: String) {
        {
            let mut art = ART.lock().unwrap_or_else(|e| e.into_inner());
            art.retain(|(k, _)| *k != key);
            art.push_back((key.clone(), data.clone()));
            while art.len() > 32 {
                art.pop_front();
            }
        }
        use tauri::Emitter;
        let _ = app.emit_to(
            crate::island::WINDOW_LABEL,
            ARTWORK_EVENT,
            Artwork { art_url: key, data_url: data },
        );
    }

    fn cached_artwork(key: &str) -> Option<String> {
        ART.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, d)| d.clone())
    }

    fn artwork(app: &AppHandle, track: &Track, props: &MediaProperties) {
        let Some(key) = track.art_url.clone() else { return };
        if let Some(cached) = cached_artwork(&key) {
            use tauri::Emitter;
            let _ = app.emit_to(
                crate::island::WINDOW_LABEL,
                ARTWORK_EVENT,
                Artwork { art_url: key, data_url: cached },
            );
            return;
        }
        if let Some(data) = thumbnail(props).and_then(|bytes| data_url(&bytes)) {
            store_and_emit_artwork(app, key, data);
            return;
        }
        spawn_fallback_artwork(app.clone(), key, track.title.clone(), track.artist.clone());
    }

    fn thumbnail(props: &MediaProperties) -> Option<Vec<u8>> {
        let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
        let size = stream.Size().ok()?;
        if size == 0 || size > ARTWORK_LIMIT as u64 {
            return None;
        }
        let reader = DataReader::CreateDataReader(&stream).ok()?;
        let loaded = reader.LoadAsync(size as u32).ok()?.get().ok()?;
        let mut bytes = vec![0u8; loaded as usize];
        reader.ReadBytes(&mut bytes).ok()?;
        Some(bytes)
    }

    fn retry_smtc_thumbnail(expected_title: &str) -> Option<Vec<u8>> {
        com();
        let manager = Manager::RequestAsync().and_then(|op| op.get()).ok()?;
        let (_, session) = find_best_session(&manager)?;
        let props = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
        let title = props.Title().ok()?.to_string_lossy();
        if !expected_title.is_empty() && !title.eq_ignore_ascii_case(expected_title) {
            return None;
        }
        thumbnail(&props)
    }

    async fn fetch_image_bytes(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
        let resp = client.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        if bytes.is_empty() || bytes.len() > ARTWORK_LIMIT {
            return None;
        }
        Some(bytes.to_vec())
    }

    async fn fetch_itunes_artwork_url(
        client: &reqwest::Client,
        title: &str,
        artist: &str,
    ) -> Option<String> {
        let term = format!("{} {}", artist.trim(), title.trim()).trim().to_string();
        if term.is_empty() {
            return None;
        }
        let url = reqwest::Url::parse_with_params(
            "https://itunes.apple.com/search",
            &[("term", term.as_str()), ("entity", "song"), ("limit", "1")],
        )
        .ok()?;
        let resp = client.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: serde_json::Value = resp.json().await.ok()?;
        let raw = body
            .get("results")?
            .as_array()?
            .first()?
            .get("artworkUrl100")?
            .as_str()?;
        Some(upscale_itunes_artwork(raw))
    }

    fn spawn_fallback_artwork(app: AppHandle, key: String, title: String, artist: String) {
        if cached_artwork(&key).is_some() {
            return;
        }
        {
            let mut inflight = ART_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(key.clone()) {
                return;
            }
        }
        tauri::async_runtime::spawn(async move {
            let result = async {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(6))
                    .build()
                    .ok()?;

                // Level 0: Mochy Link already gave a direct HTTPS `thumbnailUrl` (1200x1200).
                if key.starts_with("https://") || key.starts_with("http://") {
                    if let Some(bytes) = fetch_image_bytes(&client, &key).await {
                        if let Some(d) = data_url(&bytes) {
                            return Some(d);
                        }
                    }
                }

                // Level 1b: short retry for WinRT SMTC (souvlaki resolves remote URIs asynchronously).
                tokio::time::sleep(Duration::from_millis(300)).await;
                let title_for_retry = title.clone();
                if let Ok(Some(bytes)) =
                    tauri::async_runtime::spawn_blocking(move || retry_smtc_thumbnail(&title_for_retry))
                        .await
                {
                    if let Some(d) = data_url(&bytes) {
                        return Some(d);
                    }
                }

                // Level 2: local Mochy Desktop Library.json (`session.queue` + `songs`).
                let title_for_lib = title.clone();
                let artist_for_lib = artist.clone();
                let lib_url = tauri::async_runtime::spawn_blocking(move || {
                    for dir in mochy_data_dirs() {
                        let path = dir.join("Library.json");
                        if let Ok(raw) = std::fs::read_to_string(&path) {
                            if let Some(u) = find_library_thumbnail(&raw, &title_for_lib, &artist_for_lib) {
                                return Some(u);
                            }
                        }
                    }
                    None
                })
                .await
                .ok()
                .flatten();

                if let Some(url) = lib_url {
                    if let Some(bytes) = fetch_image_bytes(&client, &url).await {
                        if let Some(d) = data_url(&bytes) {
                            return Some(d);
                        }
                    }
                }

                // Level 3: public iTunes Search API (300x300, no API keys).
                let itunes_url = fetch_itunes_artwork_url(&client, &title, &artist).await?;
                let bytes = fetch_image_bytes(&client, &itunes_url).await?;
                data_url(&bytes)
            }
            .await;

            {
                let mut inflight = ART_INFLIGHT.lock().unwrap_or_else(|e| e.into_inner());
                inflight.remove(&key);
            }

            if let Some(data) = result {
                store_and_emit_artwork(&app, key, data);
            }
        });
    }

    // ── Volume: Core Audio (`Mochy.exe` + `A2DP SNK` AudioPlaybackConnector2) ─

    fn player_audio(kind: SessionKind) -> Vec<ISimpleAudioVolume> {
        com();
        let mut mochy_vols = Vec::new();
        let mut a2dp_vols = Vec::new();
        unsafe {
            let Ok(devices) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return Vec::new();
            };
            let Ok(device) = devices.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return Vec::new();
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                return Vec::new();
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                return Vec::new();
            };
            for i in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(control) = sessions.GetSession(i) else { continue };
                let Ok(control) = control.cast::<IAudioSessionControl2>() else { continue };
                let display = control
                    .GetDisplayName()
                    .ok()
                    .map(|p| {
                        let s = p.to_string().unwrap_or_default();
                        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
                        s
                    })
                    .unwrap_or_default();
                let pid = control.GetProcessId().unwrap_or(0);
                let exe = (pid != 0)
                    .then(|| process_image_path(pid))
                    .flatten()
                    .and_then(|p| p.rsplit(['\\', '/']).next().map(str::to_string))
                    .unwrap_or_default();

                let is_a2dp = is_a2dp_snk_display_name(&display) || is_apc2_exe(&exe);
                let is_mochy = is_mochy_exe(&exe);
                if !is_a2dp && !is_mochy {
                    continue;
                }
                let Ok(volume) = control.cast::<ISimpleAudioVolume>() else { continue };
                if is_a2dp {
                    a2dp_vols.push(volume);
                } else {
                    mochy_vols.push(volume);
                }
            }
        }
        match kind {
            SessionKind::Mochy => {
                if !mochy_vols.is_empty() { mochy_vols } else { a2dp_vols }
            }
            SessionKind::Bluetooth | SessionKind::MochyLink => {
                if !a2dp_vols.is_empty() { a2dp_vols } else { mochy_vols }
            }
        }
    }

    fn player_volume(kind: SessionKind) -> Option<i32> {
        let level = unsafe { player_audio(kind).first()?.GetMasterVolume().ok()? };
        Some((level * 100.0).round().clamp(0.0, 100.0) as i32)
    }

    fn set_player_volume(kind: SessionKind, percent: f64) -> bool {
        let level = (percent / 100.0).clamp(0.0, 1.0) as f32;
        let sessions = player_audio(kind);
        let mut done = false;
        for volume in &sessions {
            done |= unsafe { volume.SetMasterVolume(level, std::ptr::null()).is_ok() };
        }
        done
    }

    // ── Commands ──────────────────────────────────────────────────────────────

    pub fn refresh(app: &AppHandle) -> Option<PlayerState> {
        let generation = {
            let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !s.active {
                return None;
            }
            s.generation
        };
        com();
        let manager = Manager::RequestAsync().and_then(|op| op.get()).ok();
        let selected = manager.as_ref().and_then(find_best_session);
        read_and_emit(
            app,
            generation,
            selected.as_ref().map(|(k, s)| (*k, s)),
        );
        let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        (s.active && s.generation == generation).then(|| s.state.clone())
    }

    pub async fn control(app: &AppHandle, action: &str, value: Option<f64>) -> bool {
        let (state, active_kind) = {
            let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.state.running) {
                return false;
            }
            (s.state.clone(), s.active_kind.unwrap_or(SessionKind::Mochy))
        };
        let v = value.unwrap_or(0.0);

        // Volume: always adjust Windows Core Audio (`A2DP SNK` for S24 Ultra Audio 2→1,
        // or `Mochy.exe` for local playback); fall back to remote Mochy Link volume if no
        // local mixer session exists.
        if action == "volume" {
            let local_done = tauri::async_runtime::spawn_blocking(move || {
                set_player_volume(active_kind, v)
            })
            .await
            .unwrap_or(false);
            let done = if local_done {
                true
            } else if active_kind == SessionKind::MochyLink {
                let peer = REMOTE_LINK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|(p, _, skew)| (p.clone(), *skew));
                if let Some((p, skew)) = peer {
                    send_peer_control(
                        &p,
                        skew,
                        serde_json::json!({ "action": "volume", "value": (v / 100.0).clamp(0.0, 1.0) }),
                    )
                    .await
                } else {
                    false
                }
            } else {
                false
            };
            if !done {
                return false;
            }
            let next = {
                let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                s.state.volume = v.round().clamp(0.0, 100.0) as i32;
                s.state.clone()
            };
            emit_state(app, &next);
            return true;
        }

        let seek_to = state
            .track
            .as_ref()
            .map(|t| v.clamp(0.0, (t.duration - 1.0).max(0.0)));

        // If the active source is Mochy Link (S24 Ultra), send commands directly over LAN `/control`.
        if active_kind == SessionKind::MochyLink {
            let peer = REMOTE_LINK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|(p, _, skew)| (p.clone(), *skew));
            let Some((p, skew)) = peer else { return false };
            let payload = match action {
                "playPause" => serde_json::json!({ "action": if state.playing { "pause" } else { "play" } }),
                "next" => serde_json::json!({ "action": "next" }),
                "previous" => serde_json::json!({ "action": "previous" }),
                "seek" => {
                    let Some(target) = seek_to else { return false };
                    serde_json::json!({ "action": "seek", "position": (target * 1000.0).round() as i64 })
                }
                "shuffle" => serde_json::json!({ "action": "shuffle", "value": v != 0.0 }),
                "repeat" => serde_json::json!({ "action": "repeat", "value": if v != 0.0 { 2 } else { 0 } }),
                _ => return false,
            };
            if !send_peer_control(&p, skew, payload).await {
                return false;
            }
            let now = now_ms();
            let next = {
                let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                match action {
                    "playPause" => {
                        let at = s.state.position_at_time(now);
                        s.state.anchor(at, now);
                        s.state.playing = !s.state.playing;
                    }
                    "seek" => {
                        if let Some(target) = seek_to {
                            s.state.anchor(target, now);
                        }
                    }
                    "shuffle" => s.state.shuffle = v != 0.0,
                    "repeat" => s.state.repeat = v != 0.0,
                    _ => {}
                }
                s.state.clone()
            };
            emit_state(app, &next);
            return true;
        }

        // Local SMTC control (`Mochy.exe` or Bluetooth AVRCP).
        let action_owned = action.to_string();
        let done = tauri::async_runtime::spawn_blocking(move || {
            com();
            let Some((_, session)) = Manager::RequestAsync()
                .and_then(|op| op.get())
                .ok()
                .and_then(|m| find_best_session(&m))
            else {
                return false;
            };
            macro_rules! asked {
                ($op:expr) => {
                    $op.and_then(|op| op.get()).unwrap_or(false)
                };
            }
            match action_owned.as_str() {
                "playPause" => asked!(session.TryTogglePlayPauseAsync()),
                "next" => asked!(session.TrySkipNextAsync()),
                "previous" => asked!(session.TrySkipPreviousAsync()),
                "seek" => match (seek_to, session.GetTimelineProperties().and_then(|t| t.StartTime())) {
                    (Some(target), Ok(start)) => {
                        asked!(session.TryChangePlaybackPositionAsync(
                            start.Duration + (target * 10_000_000.0) as i64
                        ))
                    }
                    _ => false,
                },
                "shuffle" => asked!(session.TryChangeShuffleActiveAsync(v != 0.0)),
                "repeat" => asked!(session.TryChangeAutoRepeatModeAsync(if v != 0.0 {
                    MediaPlaybackAutoRepeatMode::List
                } else {
                    MediaPlaybackAutoRepeatMode::None
                })),
                _ => false,
            }
        })
        .await
        .unwrap_or(false);

        if !done {
            return false;
        }
        let optimistic = matches!(action, "seek" | "shuffle" | "repeat");
        if optimistic {
            let state = {
                let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                match action {
                    "seek" => {
                        if let Some(target) = seek_to {
                            s.state.anchor(target, now_ms());
                        }
                    }
                    "shuffle" => s.state.shuffle = v != 0.0,
                    _ => s.state.repeat = v != 0.0,
                }
                s.state.clone()
            };
            emit_state(app, &state);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_mochy_auth_header, classify_app, find_library_thumbnail, is_a2dp_snk_display_name,
        is_apc2_exe, is_mochy_exe, parse_link_json, parse_mochy_now, session_priority,
        upscale_itunes_artwork, SessionKind,
    };

    #[test]
    fn recognises_mochy_and_bluetooth_avrcp_sessions_only() {
        assert_eq!(classify_app("Mochy.exe"), Some(SessionKind::Mochy));
        assert_eq!(classify_app("Mochy"), Some(SessionKind::Mochy));
        assert_eq!(
            classify_app("12144NoahMeyer.AudioPlaybackConnector2_n1qskbqzt8f3p!App"),
            Some(SessionKind::Bluetooth)
        );
        assert_eq!(classify_app("Windows.Bluetooth.Avrcp"), Some(SessionKind::Bluetooth));
        assert_eq!(classify_app("Spotify.exe"), None);
        assert_eq!(classify_app("ytm-hybrid.exe"), None);
    }

    #[test]
    fn prioritizes_playing_sessions_and_mochy_over_bluetooth() {
        assert!(
            session_priority(SessionKind::Mochy, true)
                > session_priority(SessionKind::Bluetooth, true)
        );
        assert!(
            session_priority(SessionKind::Bluetooth, true)
                > session_priority(SessionKind::Mochy, false)
        );
        assert!(
            session_priority(SessionKind::Mochy, false)
                > session_priority(SessionKind::Bluetooth, false)
        );
    }

    #[test]
    fn recognises_mochy_apc2_and_a2dp_snk_audio_sessions() {
        assert!(is_mochy_exe("Mochy.exe"));
        assert!(is_apc2_exe("AudioPlaybackConnector2.exe"));
        assert!(is_a2dp_snk_display_name("Micrófono (S24 Ultra de Ronald A2DP SNK)"));
        assert!(!is_a2dp_snk_display_name("@%SystemRoot%\\System32\\AudioSrv.Dll,-202"));
    }

    #[test]
    fn parses_mochy_link_json_and_now_payload() {
        let link = r#"{
            "deviceId": "pc-1",
            "devices": [{ "id": "phone-1", "name": "S24 Ultra", "key": "abc", "host": "192.168.1.81", "port": 47801 }]
        }"#;
        let peers = parse_link_json(link);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].host, "192.168.1.81");

        let hdr = build_mochy_auth_header("pc-1", "abc", "GET", "/now", 1700000000000, "deadbeef", &[]);
        assert!(hdr.starts_with("v2 pc-1 1700000000000 deadbeef "));
        assert_eq!(hdr.split(' ').nth(4).unwrap().len(), 64);

        let now_json = r#"{
            "playing": true,
            "playWhenReady": true,
            "shuffle": false,
            "repeat": 0,
            "position": 42069,
            "duration": 78702,
            "volume": 0.85,
            "song": {
                "id": "CVsqB9LJmKw",
                "title": "lost",
                "duration": 79,
                "thumbnailUrl": "https://yt3.googleusercontent.com/cover=w1200-h1200",
                "artists": [{ "name": "limly" }],
                "album": { "title": "lost" }
            }
        }"#;
        let snap = parse_mochy_now(now_json).unwrap();
        assert!(snap.playing);
        assert!((snap.position_sec - 42.069).abs() < 0.01);
        assert!((snap.duration_sec - 78.702).abs() < 0.01);
        assert_eq!(snap.volume_pct, Some(85));
        let t = snap.track.unwrap();
        assert_eq!(t.title, "lost");
        assert_eq!(t.artist, "limly");
        assert_eq!(t.album, "lost");
        assert_eq!(t.art_url.as_deref(), Some("https://yt3.googleusercontent.com/cover=w1200-h1200"));
    }

    #[test]
    fn finds_thumbnails_in_mochy_library_queue_and_songs() {
        let json = r#"{
            "session": {
                "queue": [
                    {
                        "id": "gmvYZwd8ulM",
                        "title": "Permítame (feat. Yandel)",
                        "artists": [{ "name": "Tony Dize" }],
                        "thumbnail": "https://yt3.googleusercontent.com/queue-thumb"
                    }
                ]
            },
            "songs": {
                "_YNv6JJsMV0": {
                    "id": "_YNv6JJsMV0",
                    "item": {
                        "id": "_YNv6JJsMV0",
                        "title": "nostalgia",
                        "artists": [{ "name": "Øneheart" }],
                        "thumbnail": "https://yt3.googleusercontent.com/song-thumb"
                    }
                }
            }
        }"#;
        assert_eq!(
            find_library_thumbnail(json, "Permítame", "Tony Dize").as_deref(),
            Some("https://yt3.googleusercontent.com/queue-thumb")
        );
        assert_eq!(
            find_library_thumbnail(json, "nostalgia", "Øneheart").as_deref(),
            Some("https://yt3.googleusercontent.com/song-thumb")
        );
        assert_eq!(find_library_thumbnail(json, "Unknown Song", "Nobody"), None);
    }

    #[test]
    fn upscales_itunes_artwork_urls() {
        assert_eq!(
            upscale_itunes_artwork("https://is1-ssl.mzstatic.com/image/thumb/100x100bb.jpg"),
            "https://is1-ssl.mzstatic.com/image/thumb/300x300bb.jpg"
        );
    }
}
