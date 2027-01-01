// Mochy Desktop (`Mochy.exe`) + Bluetooth AVRCP (`AudioPlaybackConnector2`) SMTC integration.
//
// Reads Windows SMTC sessions for Mochy Desktop and Bluetooth AVRCP (Audio 2→1 from S24 Ultra),
// prioritizing whichever session is actively Playing (Mochy > Bluetooth AVRCP > paused Mochy > paused BT),
// adjusts per-process volume through Core Audio (`ISimpleAudioVolume`), and resolves missing album art
// cleanly via:
//   1. WinRT SMTC `Thumbnail` (with a short 300 ms retry on track change)
//   2. Local `C:\Local\Mochy\Mochy\Library.json` (`session.queue` + `songs`)
//   3. Public iTunes Search API fallback (`300x300`, LRU-cached in memory, no API keys)

use tauri::AppHandle;

use crate::spotify::{
    data_url, now_ms, ticks_to_secs, windows_time_to_unix_ms, windows_track, Artwork, PlayerState,
    Track, ARTWORK_LIMIT,
};

pub const PILL_ID: &str = "integration_ytmusic";
const STATE_EVENT: &str = "ytmusic";
const ARTWORK_EVENT: &str = "ytmusic-artwork";
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const MOCHY_LIBRARY_PATH: &str = r"C:\Local\Mochy\Mochy\Library.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Mochy,
    Bluetooth,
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

/// Priority score for choosing the active session when multiple SMTC sessions exist:
/// Playing Mochy (4) > Playing BT AVRCP (3) > Paused Mochy (2) > Paused BT AVRCP (1).
pub fn session_priority(kind: SessionKind, playing: bool) -> u8 {
    match (kind, playing) {
        (SessionKind::Mochy, true) => 4,
        (SessionKind::Bluetooth, true) => 3,
        (SessionKind::Mochy, false) => 2,
        (SessionKind::Bluetooth, false) => 1,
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

#[cfg_attr(not(windows), allow(dead_code))]
fn emit_state(app: &AppHandle, state: &PlayerState) {
    use tauri::Emitter;
    let _ = app.emit_to(crate::island::WINDOW_LABEL, STATE_EVENT, state);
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
fn extract_item_thumbnail(item: &serde_json::Value, target_title: &str, target_artist: &str) -> Option<(u8, String)> {
    let obj = item.as_object()?;
    let title = obj.get("title")?.as_str()?.trim();
    let thumb = obj
        .get("thumbnail")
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
    let title_exact = item_title == q_title || (!q_title_base.is_empty() && item_title_base == q_title_base);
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

/// The player as it is now, read again from Mochy Desktop / Bluetooth AVRCP.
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
        tauri::async_runtime::spawn_blocking(move || win::control(&app, &action, value))
            .await
            .unwrap_or(false)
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

// ── Windows: SMTC (Mochy + Bluetooth AVRCP) + per-process mixer volume ───────

#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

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
        state: PlayerState,
    }

    static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(|| {
        Mutex::new(Shared {
            generation: 0,
            active: false,
            wake: None,
            active_kind: None,
            state: PlayerState::default(),
        })
    });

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
            let app = app.clone();
            let spawned = std::thread::Builder::new()
                .name("coucou-ytmusic".into())
                .spawn(move || listen(app, generation, tx, rx));
            if let Err(err) = spawned {
                crate::log::line(format!("ytmusic: no listener thread: {err}"));
            }
        } else {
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

    // ── Reading ───────────────────────────────────────────────────────────────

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
        let volume = read.as_ref().and_then(|(kind, _)| player_volume(*kind));
        let now = now_ms();
        let installed = crate::platform::ytmusic_installed();
        let (state, props) = {
            let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.generation == generation) {
                return;
            }
            let props = match read {
                Some((kind, (snap, props))) => {
                    s.active_kind = Some(kind);
                    s.state.running = true;
                    s.state.installed = true;
                    s.state.track = snap.track;
                    s.state.playing = snap.playing;
                    let at = snap.updated_at.filter(|&t| t <= now).unwrap_or(now);
                    s.state.anchor(snap.position, at);
                    s.state.shuffle = snap.shuffle;
                    s.state.repeat = snap.repeat;
                    if let Some(v) = volume {
                        s.state.volume = v;
                    }
                    Some(props)
                }
                None => {
                    s.active_kind = None;
                    s.state.running = false;
                    s.state.installed = installed;
                    s.state.clear(now);
                    None
                }
            };
            (s.state.clone(), props)
        };
        emit_state(app, &state);
        if let (Some(props), Some(track)) = (props, state.track.as_ref()) {
            artwork(app, track, &props);
        }
    }

    // ── Artwork: SMTC Thumbnail -> Mochy Library.json -> iTunes Search API ───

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
        // Level 1: immediate WinRT SMTC thumbnail.
        if let Some(data) = thumbnail(props).and_then(|bytes| data_url(&bytes)) {
            store_and_emit_artwork(app, key, data);
            return;
        }
        // Level 1b (300 ms retry) + Level 2 (Library.json) + Level 3 (iTunes Search API).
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
                // Short retry for WinRT SMTC (souvlaki resolves remote URIs asynchronously).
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

                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(6))
                    .build()
                    .ok()?;

                // Level 2: local Mochy Desktop Library.json (`session.queue` + `songs`).
                let title_for_lib = title.clone();
                let artist_for_lib = artist.clone();
                let lib_url = tauri::async_runtime::spawn_blocking(move || {
                    let raw = std::fs::read_to_string(MOCHY_LIBRARY_PATH).ok()?;
                    find_library_thumbnail(&raw, &title_for_lib, &artist_for_lib)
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

    // ── Volume: Mochy.exe / AudioPlaybackConnector2 in Windows mixer ─────────

    fn player_audio(kind: SessionKind) -> Vec<ISimpleAudioVolume> {
        com();
        let mut out = Vec::new();
        unsafe {
            let Ok(devices) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return out;
            };
            let Ok(device) = devices.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return out;
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                return out;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                return out;
            };
            for i in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(control) = sessions.GetSession(i) else { continue };
                let Ok(control) = control.cast::<IAudioSessionControl2>() else { continue };
                let pid = control.GetProcessId().unwrap_or(0);
                if pid != 0 && is_matching_process(pid, kind) {
                    if let Ok(volume) = control.cast::<ISimpleAudioVolume>() {
                        out.push(volume);
                    }
                }
            }
        }
        out
    }

    fn is_matching_process(pid: u32, kind: SessionKind) -> bool {
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let named = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(process);
            if named.is_err() {
                return false;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            let Some(exe) = path.rsplit(['\\', '/']).next() else {
                return false;
            };
            match kind {
                SessionKind::Mochy => is_mochy_exe(exe),
                SessionKind::Bluetooth => is_apc2_exe(exe) || is_mochy_exe(exe),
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

    pub fn control(app: &AppHandle, action: &str, value: Option<f64>) -> bool {
        let (state, active_kind) = {
            let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.state.running) {
                return false;
            }
            (s.state.clone(), s.active_kind.unwrap_or(SessionKind::Mochy))
        };
        let v = value.unwrap_or(0.0);
        if action == "volume" {
            if !set_player_volume(active_kind, v) {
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
        let seek_to = state
            .track
            .as_ref()
            .map(|t| v.clamp(0.0, (t.duration - 1.0).max(0.0)));
        let done = match action {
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
        };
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
        classify_app, find_library_thumbnail, is_apc2_exe, is_mochy_exe, session_priority,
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
        assert_eq!(classify_app("Brave._crx_cinhimbnkkghhklpknlkffjgod"), None);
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
    fn recognises_mochy_and_apc2_executables() {
        assert!(is_mochy_exe("Mochy.exe"));
        assert!(is_mochy_exe("mochy.exe"));
        assert!(!is_mochy_exe("ytm-hybrid.exe"));
        assert!(is_apc2_exe("AudioPlaybackConnector2.exe"));
        assert!(!is_apc2_exe("brave.exe"));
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
