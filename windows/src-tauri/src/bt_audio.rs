// AudioPlaybackConnector2 (Audio 2→1) integration via its official `apc2ctl.exe` CLI.
//
// Exposes three Tauri commands for the top-right header toggle button:
//   * `bt_audio_status`: reads `apc2ctl.exe status --json`
//   * `bt_audio_toggle`: runs `apc2ctl.exe toggle --default` (launching APC2 if needed)
//   * `bt_audio_show`: opens the native AudioPlaybackConnector2 device picker (right-click)

use serde::Serialize;

const APC2_APP_URI: &str =
    r"shell:AppsFolder\12144NoahMeyer.AudioPlaybackConnector2_n1qskbqzt8f3p!App";
const DEFAULT_FALLBACK_MAC: &str = "5879E04BCF0F";

#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BtAudioStatus {
    pub running: bool,
    pub connected: bool,
    pub connected_count: usize,
    pub device_name: Option<String>,
}

pub fn parse_status_json(raw: &str) -> BtAudioStatus {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return BtAudioStatus::default();
    };
    let running = v.get("running").and_then(|x| x.as_bool()).unwrap_or(false);
    let connected_count = v
        .get("connectedCount")
        .and_then(|x| x.as_u64())
        .unwrap_or(0) as usize;
    let devices = v
        .get("connectedDevices")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let device_name = devices.iter().find_map(|d| {
        let display = d.get("displayName").and_then(|x| x.as_str()).map(str::trim);
        let name = d.get("name").and_then(|x| x.as_str()).map(str::trim);
        display
            .filter(|s| !s.is_empty())
            .or_else(|| name.filter(|s| !s.is_empty()))
            .map(str::to_string)
    });
    let connected = connected_count > 0 || !devices.is_empty();
    BtAudioStatus {
        running,
        connected,
        connected_count: connected_count.max(devices.len()),
        device_name,
    }
}

#[cfg(windows)]
fn run_apc2(args: &[&str]) -> Option<std::process::Output> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("apc2ctl.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
}

#[cfg(windows)]
fn launch_apc2_app() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("explorer.exe")
        .arg(APC2_APP_URI)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(windows)]
fn query_status_blocking() -> BtAudioStatus {
    let Some(out) = run_apc2(&["status", "--json"]) else {
        return BtAudioStatus::default();
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_status_json(&stdout)
}

#[cfg(windows)]
fn toggle_blocking() -> BtAudioStatus {
    let before = query_status_blocking();
    if !before.running {
        launch_apc2_app();
        std::thread::sleep(std::time::Duration::from_millis(900));
    }
    let ok = run_apc2(&["toggle", "--default"])
        .is_some_and(|o| o.status.success());
    if !ok {
        let _ = run_apc2(&["toggle", "--mac", DEFAULT_FALLBACK_MAC]);
    }
    std::thread::sleep(std::time::Duration::from_millis(450));
    query_status_blocking()
}

#[cfg(windows)]
fn show_blocking() -> bool {
    run_apc2(&["show"]).is_some_and(|o| o.status.success())
}

#[tauri::command]
pub async fn bt_audio_status() -> BtAudioStatus {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(query_status_blocking)
            .await
            .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        BtAudioStatus::default()
    }
}

#[tauri::command]
pub async fn bt_audio_toggle() -> BtAudioStatus {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(toggle_blocking)
            .await
            .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        BtAudioStatus::default()
    }
}

#[tauri::command]
pub async fn bt_audio_show() -> bool {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(show_blocking)
            .await
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_status_json, BtAudioStatus};

    #[test]
    fn parses_connected_apc2_status() {
        let json = r#"{
            "running": true,
            "connectedCount": 1,
            "connectedDevices": [
                { "name": "S24 Ultra", "displayName": "S24 Ultra de Ronald", "connected": true }
            ]
        }"#;
        assert_eq!(
            parse_status_json(json),
            BtAudioStatus {
                running: true,
                connected: true,
                connected_count: 1,
                device_name: Some("S24 Ultra de Ronald".into()),
            }
        );
    }

    #[test]
    fn parses_disconnected_and_invalid_status() {
        let json = r#"{"running": true, "connectedCount": 0, "connectedDevices": []}"#;
        assert_eq!(
            parse_status_json(json),
            BtAudioStatus {
                running: true,
                connected: false,
                connected_count: 0,
                device_name: None,
            }
        );
        assert_eq!(parse_status_json("not json"), BtAudioStatus::default());
    }
}
