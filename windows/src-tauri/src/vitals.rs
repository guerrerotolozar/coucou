//! Dual system vitals: local Windows PC (Win32 native, zero subprocesses) +
//! Torre Arturo (`GET https://arturo.tail8cece7.ts.net/api/telemetry`, overridable
//! via `TORRE_TELEMETRY_URL`). Polled strictly on-demand from the island's
//! Vitals tab (zero background work).

use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const DEFAULT_TORRE_TELEMETRY_URL: &str = "https://arturo.tail8cece7.ts.net/api/telemetry";

fn torre_telemetry_url() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        std::env::var("TORRE_TELEMETRY_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TORRE_TELEMETRY_URL.to_string())
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalVitals {
    pub cpu_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_pct: f32,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TorrePayload {
    #[serde(default)]
    pub cpu_pct: f32,
    #[serde(default)]
    pub ram_used_gb: f32,
    #[serde(default)]
    pub ram_total_gb: f32,
    #[serde(default)]
    pub gpu_pct: f32,
    #[serde(default)]
    pub gpu_temp_c: Option<f32>,
    #[serde(default)]
    pub vram_used_gb: f32,
    #[serde(default)]
    pub vram_total_gb: f32,
    #[serde(default)]
    pub ollama_model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteVitals {
    pub online: bool,
    pub cpu_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub gpu_pct: f32,
    pub gpu_temp_c: Option<f32>,
    pub vram_used_gb: f32,
    pub vram_total_gb: f32,
    pub ollama_model: Option<String>,
}

impl RemoteVitals {
    fn offline() -> Self {
        Self {
            online: false,
            cpu_pct: 0.0,
            ram_used_gb: 0.0,
            ram_total_gb: 0.0,
            gpu_pct: 0.0,
            gpu_temp_c: None,
            vram_used_gb: 0.0,
            vram_total_gb: 0.0,
            ollama_model: None,
        }
    }

    fn from_payload(p: TorrePayload) -> Self {
        Self {
            online: true,
            cpu_pct: p.cpu_pct.clamp(0.0, 100.0),
            ram_used_gb: p.ram_used_gb.max(0.0),
            ram_total_gb: p.ram_total_gb.max(0.0),
            gpu_pct: p.gpu_pct.clamp(0.0, 100.0),
            gpu_temp_c: p.gpu_temp_c.filter(|v| v.is_finite()),
            vram_used_gb: p.vram_used_gb.max(0.0),
            vram_total_gb: p.vram_total_gb.max(0.0),
            ollama_model: p.ollama_model.filter(|s| !s.trim().is_empty()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VitalsSnapshot {
    pub local: LocalVitals,
    pub remote: RemoteVitals,
}

#[derive(Debug, Clone, Copy)]
struct CpuSample {
    idle: u64,
    kernel: u64,
    user: u64,
}

static PREV_CPU: Mutex<Option<CpuSample>> = Mutex::new(None);
static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("vitals reqwest client")
    })
}

fn cpu_pct_from_delta(prev: CpuSample, curr: CpuSample) -> f32 {
    let idle = curr.idle.saturating_sub(prev.idle);
    let kernel = curr.kernel.saturating_sub(prev.kernel);
    let user = curr.user.saturating_sub(prev.user);
    // Win32 GetSystemTimes includes idle time inside kernel time.
    let total = kernel.saturating_add(user);
    if total == 0 {
        return 0.0;
    }
    let busy = total.saturating_sub(idle);
    ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
}

#[cfg(target_os = "windows")]
fn sample_cpu() -> Option<CpuSample> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;

    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) };
    if ok.is_err() {
        return None;
    }
    let to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    Some(CpuSample {
        idle: to_u64(idle),
        kernel: to_u64(kernel),
        user: to_u64(user),
    })
}

#[cfg(not(target_os = "windows"))]
fn sample_cpu() -> Option<CpuSample> {
    None
}

#[cfg(target_os = "windows")]
fn read_memory() -> (f32, f32, f32) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut st = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut st) }.is_err() {
        return (0.0, 0.0, 0.0);
    }
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let total = (st.ullTotalPhys as f64) / GIB;
    let used = (st.ullTotalPhys.saturating_sub(st.ullAvailPhys) as f64) / GIB;
    let pct = if total > 0.0 {
        ((used / total) * 100.0).clamp(0.0, 100.0)
    } else {
        st.dwMemoryLoad as f64
    };
    (used as f32, total as f32, pct as f32)
}

#[cfg(not(target_os = "windows"))]
fn read_memory() -> (f32, f32, f32) {
    (0.0, 0.0, 0.0)
}

async fn read_local_vitals() -> LocalVitals {
    let mut prev = *PREV_CPU.lock().unwrap_or_else(|e| e.into_inner());
    if prev.is_none() {
        if let Some(first) = sample_cpu() {
            *PREV_CPU.lock().unwrap_or_else(|e| e.into_inner()) = Some(first);
            prev = Some(first);
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    let cpu_pct = match (prev, sample_cpu()) {
        (Some(p), Some(c)) => {
            *PREV_CPU.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
            cpu_pct_from_delta(p, c)
        }
        _ => 0.0,
    };
    let (ram_used_gb, ram_total_gb, ram_pct) = read_memory();
    LocalVitals {
        cpu_pct,
        ram_used_gb,
        ram_total_gb,
        ram_pct,
    }
}

async fn read_remote_vitals() -> RemoteVitals {
    let resp = match http_client().get(torre_telemetry_url()).send().await {
        Ok(r) if r.status().is_success() => r,
        _ => return RemoteVitals::offline(),
    };
    match resp.json::<TorrePayload>().await {
        Ok(payload) => RemoteVitals::from_payload(payload),
        Err(_) => RemoteVitals::offline(),
    }
}

#[tauri::command]
pub async fn vitals_snapshot() -> Result<VitalsSnapshot, String> {
    let (local, remote) = tokio::join!(read_local_vitals(), read_remote_vitals());
    Ok(VitalsSnapshot { local, remote })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_delta_computes_busy_percentage() {
        let a = CpuSample { idle: 100, kernel: 200, user: 100 };
        let b = CpuSample { idle: 150, kernel: 300, user: 200 };
        // total = (300-200) + (200-100) = 200; idle = 50; busy = 150 -> 75%
        let pct = cpu_pct_from_delta(a, b);
        assert!((pct - 75.0).abs() < 0.01, "expected 75.0, got {pct}");
    }

    #[test]
    fn torre_payload_deserializes_with_nullable_fields() {
        let raw = r#"{
            "cpu_pct": 12.5,
            "ram_used_gb": 10.03,
            "ram_total_gb": 15.25,
            "gpu_pct": 42.0,
            "gpu_temp_c": null,
            "vram_used_gb": 9.8,
            "vram_total_gb": 16,
            "ollama_model": "gemma4:12b-it-qat"
        }"#;
        let p: TorrePayload = serde_json::from_str(raw).unwrap();
        let r = RemoteVitals::from_payload(p);
        assert!(r.online);
        assert_eq!(r.gpu_temp_c, None);
        assert_eq!(r.ollama_model.as_deref(), Some("gemma4:12b-it-qat"));
        assert!((r.vram_used_gb - 9.8).abs() < 0.01);
    }
}
