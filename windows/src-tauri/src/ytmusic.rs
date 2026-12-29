// YTM Hybrid (ytm-hybrid.exe) integration.
//
// Windows reads the system media controls (SMTC) strictly for YTM Hybrid and
// adjusts its mixer volume through Core Audio (ISimpleAudioVolume).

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
        state: PlayerState,
    }

    static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(|| {
        Mutex::new(Shared {
            generation: 0,
            active: false,
            wake: None,
            state: PlayerState::default(),
        })
    });

    /// Covers already read, cached by `art_url`; newest last.
    static ART: LazyLock<Mutex<VecDeque<(String, String)>>> =
        LazyLock::new(|| Mutex::new(VecDeque::new()));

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

    // ── Artwork ───────────────────────────────────────────────────────────────

    fn artwork(app: &AppHandle, track: &Track, props: &MediaProperties) {
        let Some(key) = track.art_url.clone() else { return };
        if let Some(cached) = ART
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, d)| d.clone())
        {
            use tauri::Emitter;
            let _ = app.emit_to(
                crate::island::WINDOW_LABEL,
                ARTWORK_EVENT,
                Artwork { art_url: key, data_url: cached },
            );
            return;
        }
        let Some(data) = thumbnail(props).and_then(|bytes| data_url(&bytes)) else {
            return;
        };
        {
            let mut art = ART.lock().unwrap_or_else(|e| e.into_inner());
            art.retain(|(k, _)| *k != key);
            art.push_back((key.clone(), data.clone()));
            while art.len() > 8 {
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
