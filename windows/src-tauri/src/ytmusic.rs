// YTM Hybrid (ytm-hybrid.exe) + Arturo Music unified state integration.
//
// Windows reads the system media controls (SMTC) strictly for YTM Hybrid and
// adjusts its mixer volume through Core Audio (ISimpleAudioVolume). When SMTC
// omits the cover (e.g. `ArturoProvider` with `public_art = false`), Coucou
// fetches the authenticated artwork from Arturo Music (`/api/music/artwork`)
// using `%LOCALAPPDATA%\ytm-hybrid\arturo\credentials.json` without duplicating
// secrets, and subscribes to `/api/music/events` (SSE) so remote playback (e.g.
// S24 Ultra via Mochy-Music) also surfaces cleanly when local SMTC is idle.

use tauri::AppHandle;

use crate::spotify::{
    data_url, now_ms, ticks_to_secs, windows_time_to_unix_ms, windows_track, Artwork, PlayerState,
    Track, ARTWORK_LIMIT,
};

pub const PILL_ID: &str = "integration_ytmusic";
const STATE_EVENT: &str = "ytmusic";
const ARTWORK_EVENT: &str = "ytmusic-artwork";

/// Matches only YTM Hybrid SMTC session identifiers.
pub fn is_ytm_hybrid_app(app_id: &str) -> bool {
    let lower = app_id.to_ascii_lowercase();
    lower.contains("ytmhybrid") || lower.contains("ytm-hybrid") || lower.contains("ytm hybrid")
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_ytm_hybrid_exe(file_name: &str) -> bool {
    file_name.eq_ignore_ascii_case("ytm-hybrid.exe")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn emit_state(app: &AppHandle, state: &PlayerState) {
    use tauri::Emitter;
    let _ = app.emit_to(crate::island::WINDOW_LABEL, STATE_EVENT, state);
}

// ── Commands ──────────────────────────────────────────────────────────────────

/// The player as it is now, read again from YTM Hybrid.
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

/// Brings a running `ytm-hybrid.exe` window forward, or launches it.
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

/// For Settings: whether `ytm-hybrid.exe` is running or installed.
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

// ── Windows: SMTC + per-process mixer volume ──────────────────────────────────

#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{LazyLock, Mutex};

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
        smtc_running: bool,
        state: PlayerState,
    }

    static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(|| {
        Mutex::new(Shared {
            generation: 0,
            active: false,
            wake: None,
            smtc_running: false,
            state: PlayerState::default(),
        })
    });

    /// Covers already read, cached by `art_url`; newest last.
    static ART: LazyLock<Mutex<VecDeque<(String, String)>>> =
        LazyLock::new(|| Mutex::new(VecDeque::new()));

    /// Latest unified playback snapshot from Arturo Music (`/api/music/state` & SSE).
    static ARTURO_STATE: LazyLock<Mutex<Option<arturo::ArturoMusicState>>> =
        LazyLock::new(|| Mutex::new(None));

    /// In-flight artwork keys so we never hammer `/api/music/artwork` twice for the same track.
    static ART_INFLIGHT: LazyLock<Mutex<std::collections::HashSet<String>>> =
        LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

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
            arturo::spawn_sse(app.clone(), generation);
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

        let mut bound: Option<Bound> = None;
        let mut rebind = true;
        while current(generation) {
            if rebind {
                if let Some(b) = bound.take() {
                    b.unbind();
                }
                bound = find_session(&manager).and_then(|s| Bound::bind(s, &tx));
                rebind = false;
            }
            read_and_emit(&app, generation, bound.as_ref().map(|b| &b.session));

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

        if let Some(b) = bound {
            b.unbind();
        }
        if let Some(token) = sessions_token {
            let _ = manager.RemoveSessionsChanged(token);
        }
    }

    struct Bound {
        session: Session,
        tokens: [Option<i64>; 3],
    }

    impl Bound {
        fn bind(session: Session, tx: &Sender<Wake>) -> Option<Bound> {
            let tokens = [
                session.MediaPropertiesChanged(&wake_on(tx)).ok(),
                session.PlaybackInfoChanged(&wake_on(tx)).ok(),
                session.TimelinePropertiesChanged(&wake_on(tx)).ok(),
            ];
            Some(Bound { session, tokens })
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

    fn find_session(manager: &Manager) -> Option<Session> {
        let sessions = manager.GetSessions().ok()?;
        (0..sessions.Size().ok()?)
            .filter_map(|i| sessions.GetAt(i).ok())
            .find(|s| {
                s.SourceAppUserModelId()
                    .is_ok_and(|id| is_ytm_hybrid_app(&id.to_string_lossy()))
            })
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

    fn read_and_emit(app: &AppHandle, generation: u64, session: Option<&Session>) {
        let read = session.and_then(|s| snapshot(s).ok());
        let volume = read.as_ref().and_then(|_| hybrid_volume());
        let now = now_ms();
        let installed = crate::platform::ytmusic_installed();
        let (state, props) = {
            let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.generation == generation) {
                return;
            }
            let props = match read {
                Some((snap, props)) => {
                    s.smtc_running = true;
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
                    s.smtc_running = false;
                    // Fall back to Arturo Music unified state (e.g. S24 Ultra via Mochy-Music)
                    // when local YTM Hybrid SMTC is not active.
                    let remote = ARTURO_STATE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .filter(|r| r.is_playing && r.track.is_some());
                    if let Some(remote) = remote {
                        arturo::apply_remote_to_state(&mut s.state, &remote, installed, now);
                    } else {
                        s.state.running = false;
                        s.state.installed = installed;
                        s.state.clear(now);
                    }
                    None
                }
            };
            (s.state.clone(), props)
        };
        emit_state(app, &state);
        if let Some(track) = state.track.as_ref() {
            if let Some(props) = props {
                artwork(app, track, &props);
            } else if let Some(art_url) = track.art_url.clone() {
                arturo::spawn_artwork_for_key(app.clone(), art_url, track.title.clone());
            }
        }
    }

    // ── Artwork ───────────────────────────────────────────────────────────────

    pub(super) fn store_and_emit_artwork(app: &AppHandle, key: String, data: String) {
        {
            let mut art = ART.lock().unwrap_or_else(|e| e.into_inner());
            art.retain(|(k, _)| *k != key);
            art.push_back((key.clone(), data.clone()));
            while art.len() > 12 {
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

    pub(super) fn cached_artwork(key: &str) -> Option<String> {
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
        // SMTC had no thumbnail (expected for YtmHybridClient's ArturoProvider
        // where `public_art() == false`): fetch the authenticated cover from Arturo Music.
        arturo::spawn_artwork_for_key(app.clone(), key, track.title.clone());
    }

    /// Called by the Arturo Music SSE listener whenever `/api/music/state` updates.
    pub(super) fn on_arturo_update(app: &AppHandle, generation: u64, next: arturo::ArturoMusicState) {
        {
            let mut latest = ARTURO_STATE.lock().unwrap_or_else(|e| e.into_inner());
            *latest = Some(next.clone());
        }
        let installed = crate::platform::ytmusic_installed();
        let now = now_ms();
        let (emit, smtc_art_target) = {
            let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.generation == generation) {
                return;
            }
            if s.smtc_running {
                // Local SMTC owns playback; only fill missing artwork if it matches.
                let missing = s.state.track.as_ref().and_then(|t| {
                    let key = t.art_url.clone()?;
                    cached_artwork(&key).is_none().then(|| (key, t.title.clone()))
                });
                (None, missing)
            } else if next.is_playing && next.track.is_some() {
                arturo::apply_remote_to_state(&mut s.state, &next, installed, now);
                (Some(s.state.clone()), None)
            } else if s.state.running {
                // Remote playback paused or stopped while SMTC is inactive.
                s.state.playing = false;
                if let Some(pos_ms) = next.position_ms {
                    s.state.anchor(pos_ms / 1000.0, now);
                }
                (Some(s.state.clone()), None)
            } else {
                (None, None)
            }
        };
        if let Some(state) = emit {
            emit_state(app, &state);
            if let Some(track) = state.track.as_ref() {
                if let Some(key) = track.art_url.clone() {
                    arturo::spawn_artwork_for_key(app.clone(), key, track.title.clone());
                }
            }
        } else if let Some((key, title)) = smtc_art_target {
            arturo::spawn_artwork_for_key(app.clone(), key, title);
        }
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

    // ── Volume: ytm-hybrid.exe in the Windows mixer ───────────────────────────

    fn hybrid_audio() -> Vec<ISimpleAudioVolume> {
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
                if pid != 0 && is_hybrid_process(pid) {
                    if let Ok(volume) = control.cast::<ISimpleAudioVolume>() {
                        out.push(volume);
                    }
                }
            }
        }
        out
    }

    fn is_hybrid_process(pid: u32) -> bool {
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
            path.rsplit(['\\', '/']).next().is_some_and(is_ytm_hybrid_exe)
        }
    }

    fn hybrid_volume() -> Option<i32> {
        let level = unsafe { hybrid_audio().first()?.GetMasterVolume().ok()? };
        Some((level * 100.0).round().clamp(0.0, 100.0) as i32)
    }

    fn set_hybrid_volume(percent: f64) -> bool {
        let level = (percent / 100.0).clamp(0.0, 1.0) as f32;
        let sessions = hybrid_audio();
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
        let session = manager.as_ref().and_then(find_session);
        read_and_emit(app, generation, session.as_ref());
        let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        (s.active && s.generation == generation).then(|| s.state.clone())
    }

    pub fn control(app: &AppHandle, action: &str, value: Option<f64>) -> bool {
        let state = {
            let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            if !(s.active && s.state.running) {
                return false;
            }
            s.state.clone()
        };
        let v = value.unwrap_or(0.0);
        if action == "volume" {
            if !set_hybrid_volume(v) {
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
        let Some(session) = Manager::RequestAsync()
            .and_then(|op| op.get())
            .ok()
            .and_then(|m| find_session(&m))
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

    // ── Arturo Music gateway client (authenticated artwork + SSE state) ──────

    pub(super) mod arturo {
        use super::*;
        use futures_util::StreamExt;
        use serde_json::Value;
        use std::time::Duration;

        #[derive(Clone, Debug)]
        pub struct Creds {
            pub server: String,
            pub api_key: String,
        }

        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct ArturoTrack {
            pub id: String,
            pub title: String,
            pub artist: String,
            pub album: String,
            pub duration_sec: f64,
            pub artwork_url: Option<String>,
        }

        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct ArturoMusicState {
            pub track: Option<ArturoTrack>,
            pub position_ms: Option<f64>,
            pub is_playing: bool,
            pub shuffle: bool,
            pub repeat: bool,
        }

        pub fn load_creds() -> Option<Creds> {
            let local = std::env::var_os("LOCALAPPDATA")?;
            let path = std::path::PathBuf::from(local)
                .join("ytm-hybrid")
                .join("arturo")
                .join("credentials.json");
            let raw = std::fs::read_to_string(path).ok()?;
            let v: Value = serde_json::from_str(&raw).ok()?;
            let server = v.get("server")?.as_str()?.trim().trim_end_matches('/').to_string();
            let api_key = v.get("api_key")?.as_str()?.trim().to_string();
            if server.is_empty() || api_key.is_empty() {
                return None;
            }
            Some(Creds { server, api_key })
        }

        pub fn resolve_url(server: &str, raw: &str) -> String {
            let trimmed = raw.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                trimmed.to_string()
            } else if trimmed.starts_with('/') {
                format!("{}{}", server.trim_end_matches('/'), trimmed)
            } else {
                format!("{}/{}", server.trim_end_matches('/'), trimmed)
            }
        }

        pub fn parse_state(v: &Value) -> Option<ArturoMusicState> {
            if !v.is_object() {
                return None;
            }
            let track = v.get("track").and_then(|t| {
                let obj = t.as_object()?;
                let title = obj.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
                if title.is_empty() {
                    return None;
                }
                let id = obj
                    .get("videoId")
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or(&title)
                    .to_string();
                let artist = obj
                    .get("artists")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| a.get("name").and_then(Value::as_str).map(str::trim))
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let album_obj = obj.get("album").and_then(Value::as_object);
                let album = album_obj
                    .and_then(|a| a.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let artwork_url = obj
                    .get("artworkUrl")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        album_obj
                            .and_then(|a| a.get("artworkUrl"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .map(str::to_string);
                let duration_sec = obj
                    .get("durationSec")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .max(0.0);
                Some(ArturoTrack { id, title, artist, album, duration_sec, artwork_url })
            });
            let position_ms = v.get("positionMs").and_then(Value::as_f64);
            let is_playing = v.get("isPlaying").and_then(Value::as_bool).unwrap_or(false);
            let shuffle = v.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
            let repeat = v
                .get("repeat")
                .and_then(Value::as_str)
                .is_some_and(|r| !r.eq_ignore_ascii_case("off") && !r.is_empty());
            Some(ArturoMusicState { track, position_ms, is_playing, shuffle, repeat })
        }

        pub fn apply_remote_to_state(
            state: &mut PlayerState,
            remote: &ArturoMusicState,
            installed: bool,
            now: f64,
        ) {
            state.running = true;
            state.installed = installed;
            state.playing = remote.is_playing && remote.track.is_some();
            state.shuffle = remote.shuffle;
            state.repeat = remote.repeat;
            state.anchor(remote.position_ms.unwrap_or(0.0) / 1000.0, now);
            state.track = remote.track.as_ref().map(|t| Track {
                id: format!("arturo:{}", t.id),
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                duration: t.duration_sec,
                art_url: t.artwork_url.clone().or_else(|| Some(format!("arturo:{}", t.id))),
                object_path: String::new(),
            });
        }

        fn http_client(timeout: Duration) -> Option<reqwest::Client> {
            reqwest::Client::builder().timeout(timeout).build().ok()
        }

        async fn fetch_state(creds: &Creds) -> Option<ArturoMusicState> {
            let client = http_client(Duration::from_secs(6))?;
            let url = format!("{}/api/music/state", creds.server);
            let resp = client
                .get(&url)
                .header("X-Arturo-Key", &creds.api_key)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let body: Value = resp.json().await.ok()?;
            parse_state(&body)
        }

        async fn fetch_artwork_bytes(creds: &Creds, artwork_url: &str) -> Option<Vec<u8>> {
            let client = http_client(Duration::from_secs(8))?;
            let full = resolve_url(&creds.server, artwork_url);
            let resp = client
                .get(&full)
                .header("X-Arturo-Key", &creds.api_key)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let bytes = resp.bytes().await.ok()?;
            if bytes.is_empty() || bytes.len() > ARTWORK_LIMIT {
                return None;
            }
            Some(bytes.to_vec())
        }

        pub fn spawn_artwork_for_key(app: AppHandle, key: String, expected_title: String) {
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
                    let creds = load_creds()?;
                    // First try cached Arturo state if it matches or carries an artwork URL.
                    let cached_url = ARTURO_STATE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .and_then(|st| st.track.as_ref())
                        .filter(|t| {
                            expected_title.is_empty()
                                || t.title.eq_ignore_ascii_case(&expected_title)
                                || key.starts_with("/api/music/artwork")
                        })
                        .and_then(|t| t.artwork_url.clone());

                    let art_url = if key.starts_with("/api/music/artwork") {
                        Some(key.clone())
                    } else if let Some(u) = cached_url {
                        Some(u)
                    } else {
                        let fresh = fetch_state(&creds).await?;
                        {
                            let mut latest = ARTURO_STATE.lock().unwrap_or_else(|e| e.into_inner());
                            *latest = Some(fresh.clone());
                        }
                        fresh.track.and_then(|t| {
                            if expected_title.is_empty() || t.title.eq_ignore_ascii_case(&expected_title) {
                                t.artwork_url
                            } else {
                                None
                            }
                        })
                    }?;

                    let bytes = fetch_artwork_bytes(&creds, &art_url).await?;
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

        pub fn spawn_sse(app: AppHandle, generation: u64) {
            tauri::async_runtime::spawn(async move {
                let mut backoff = Duration::from_secs(3);
                while current(generation) {
                    let Some(creds) = load_creds() else {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        continue;
                    };
                    if let Some(snap) = fetch_state(&creds).await {
                        on_arturo_update(&app, generation, snap);
                    }
                    let Ok(client) = reqwest::Client::builder().build() else {
                        tokio::time::sleep(backoff).await;
                        continue;
                    };
                    let url = format!("{}/api/music/events", creds.server);
                    match client
                        .get(&url)
                        .header("X-Arturo-Key", &creds.api_key)
                        .header("Accept", "text/event-stream")
                        .send()
                        .await
                    {
                        Ok(resp) if resp.status().is_success() => {
                            backoff = Duration::from_secs(3);
                            let mut stream = resp.bytes_stream();
                            let mut buf = String::new();
                            let mut current_event = String::new();
                            while current(generation) {
                                match stream.next().await {
                                    Some(Ok(chunk)) => {
                                        buf.push_str(&String::from_utf8_lossy(&chunk));
                                        while let Some(pos) = buf.find('\n') {
                                            let line = buf[..pos].trim_end_matches('\r').to_string();
                                            buf.drain(..=pos);
                                            if line.is_empty() {
                                                current_event.clear();
                                            } else if let Some(ev) = line.strip_prefix("event:") {
                                                current_event = ev.trim().to_string();
                                            } else if let Some(data) = line.strip_prefix("data:") {
                                                if current_event.is_empty() || current_event == "state" {
                                                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                                                        if let Some(st) = parse_state(&v) {
                                                            on_arturo_update(&app, generation, st);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    _ => break,
                                }
                            }
                        }
                        _ => {}
                    }
                    if !current(generation) {
                        break;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_ytm_hybrid_app, is_ytm_hybrid_exe};

    #[test]
    fn recognises_only_ytm_hybrid_sessions() {
        assert!(is_ytm_hybrid_app("YTMHybrid"));
        assert!(is_ytm_hybrid_app("ytm-hybrid.exe"));
        assert!(is_ytm_hybrid_app("YTM Hybrid"));
        assert!(!is_ytm_hybrid_app("Spotify.exe"));
        assert!(!is_ytm_hybrid_app("Chrome._crx_cinhimbnkkghhklpknlkffjgod"));
        assert!(!is_ytm_hybrid_app("Brave._crx_cinhimbnkkghhklpknlkffjgod"));
        assert!(!is_ytm_hybrid_app("YouTube Music"));
        assert!(!is_ytm_hybrid_app("ytmdesktop"));
    }

    #[test]
    fn recognises_only_ytm_hybrid_executable() {
        assert!(is_ytm_hybrid_exe("ytm-hybrid.exe"));
        assert!(is_ytm_hybrid_exe("YTM-HYBRID.EXE"));
        assert!(!is_ytm_hybrid_exe("brave.exe"));
        assert!(!is_ytm_hybrid_exe("ytmdesktop.exe"));
    }
}
