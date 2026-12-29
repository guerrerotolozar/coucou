// SLATE v2 local inbox bridge (http://127.0.0.1:47821).
//
// Exposes health, dynamic Antigravity targets, clipboard inspection with
// in-memory hash deduplication, note ingestion, and a background SSE listener
// forwarding `note-updated` events to the island window.

use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::island::WINDOW_LABEL;

const SLATE_BASE: &str = "http://127.0.0.1:47821";
const MAX_CLIP_CHARS: usize = 20_000;

static LAST_CLIP_HASH: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClipboardCapture {
    Empty,
    Text { text: String, hash: String },
    Image { data_url: String, hash: String },
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut c: u32 = 0xffff_ffff;
    for &b in bytes {
        c ^= u32::from(b);
        for _ in 0..8 {
            let mask = (c & 1).wrapping_neg();
            c = (c >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !c
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encodes raw RGBA8 pixels into a valid PNG byte buffer using `miniz_oxide`.
fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let row = (width as usize).checked_mul(4)?;
    let expected = row.checked_mul(height as usize)?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return None;
    }
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        let off = y * row;
        raw.extend_from_slice(&rgba[off..off + row]);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 4);

    let mut png = Vec::with_capacity(compressed.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &compressed);
    push_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn filter_clipboard_text(raw: &str, last_hash: Option<&str>) -> ClipboardCapture {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_CLIP_CHARS {
        return ClipboardCapture::Empty;
    }
    let hash = format!("txt:{}", fnv1a_hex(trimmed.as_bytes()));
    if last_hash == Some(hash.as_str()) {
        return ClipboardCapture::Empty;
    }
    ClipboardCapture::Text { text: trimmed.to_string(), hash }
}

fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn slate_inspect_clipboard() -> ClipboardCapture {
    let last = LAST_CLIP_HASH.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Ok(mut cb) = arboard::Clipboard::new() else {
        return ClipboardCapture::Empty;
    };

    #[cfg(windows)]
    if let Ok(img) = cb.get_image() {
        let mut key = Vec::with_capacity(16 + img.bytes.len().min(65_536));
        key.extend_from_slice(&(img.width as u64).to_le_bytes());
        key.extend_from_slice(&(img.height as u64).to_le_bytes());
        key.extend_from_slice(&img.bytes);
        let hash = format!("img:{}", fnv1a_hex(&key));
        if last.as_deref() == Some(hash.as_str()) {
            return ClipboardCapture::Empty;
        }
        if let Some(png) = encode_rgba_png(img.width as u32, img.height as u32, &img.bytes) {
            let b64 = crate::claude::base64_for(&png);
            return ClipboardCapture::Image {
                data_url: format!("data:image/png;base64,{b64}"),
                hash,
            };
        }
    }

    if let Ok(text) = cb.get_text() {
        return filter_clipboard_text(&text, last.as_deref());
    }
    ClipboardCapture::Empty
}

#[tauri::command]
pub async fn slate_health() -> Result<Value, String> {
    let url = format!("{SLATE_BASE}/api/v1/health");
    let resp = client(Duration::from_secs(2))?
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("SLATE offline: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("SLATE health {}", resp.status()));
    }
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn slate_targets() -> Result<Value, String> {
    let url = format!("{SLATE_BASE}/api/v1/targets");
    let resp = client(Duration::from_secs(3))?
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("SLATE offline: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("SLATE targets {}", resp.status()));
    }
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn slate_ingest(
    content: Option<String>,
    image_base64: Option<String>,
    conversation_id: Option<String>,
    clip_hash: Option<String>,
) -> Result<Value, String> {
    let mut payload = serde_json::Map::new();
    if let Some(c) = content.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        payload.insert("content".into(), json!(c));
    }
    if let Some(img) = image_base64.filter(|s| !s.trim().is_empty()) {
        payload.insert("image_base64".into(), json!(img));
    }
    if let Some(cid) = conversation_id.filter(|s| !s.trim().is_empty()) {
        payload.insert("conversation_id".into(), json!(cid));
    }

    let url = format!("{SLATE_BASE}/api/v1/ingest");
    let resp = client(Duration::from_secs(10))?
        .post(&url)
        .json(&Value::Object(payload))
        .send()
        .await
        .map_err(|e| format!("SLATE ingest error: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("SLATE ingest {status}: {body}"));
    }
    let out = resp.json::<Value>().await.unwrap_or_else(|_| json!({ "ok": true }));
    if let Some(h) = clip_hash.filter(|s| !s.is_empty()) {
        *LAST_CLIP_HASH.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
    }
    Ok(out)
}

#[tauri::command]
pub async fn slate_pending_clarifications() -> Result<Value, String> {
    let http = client(Duration::from_secs(3))?;
    let mut all: Vec<Value> = Vec::new();
    let mut any_ok = false;
    let mut last_err = String::new();
    for status in ["needs_clarification", "queued", "processing"] {
        let url = format!("{SLATE_BASE}/api/v1/notes?status={status}");
        match http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                any_ok = true;
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.get("notes").and_then(|v| v.as_array()) {
                        all.extend(arr.iter().cloned());
                    }
                }
            }
            Ok(resp) => {
                last_err = format!("SLATE notes {}", resp.status());
            }
            Err(e) => {
                last_err = format!("SLATE offline: {e}");
            }
        }
    }
    if !any_ok {
        return Err(last_err);
    }
    Ok(json!({ "notes": all }))
}

#[tauri::command]
pub async fn slate_answer(
    note_id: String,
    answers: Option<Vec<String>>,
    content: Option<String>,
) -> Result<Value, String> {
    let id = note_id.trim();
    if id.is_empty() {
        return Err("Missing note_id".into());
    }
    let mut payload = serde_json::Map::new();
    if let Some(list) = answers.filter(|v| !v.is_empty()) {
        payload.insert("answers".into(), json!(list));
    } else if let Some(c) = content.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        payload.insert("content".into(), json!(c));
    } else {
        return Err("Answer is empty".into());
    }
    let url = format!("{SLATE_BASE}/api/v1/notes/{id}/answer");
    let resp = client(Duration::from_secs(10))?
        .post(&url)
        .json(&Value::Object(payload))
        .send()
        .await
        .map_err(|e| format!("SLATE answer error: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("SLATE answer {status}: {body}"));
    }
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

/// Parses a single SSE frame (`event:` + `data:` lines) into `(event_name, data)`.
fn parse_sse_frame(frame: &str) -> Option<(String, String)> {
    let mut event = String::new();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        }
    }
    if event.is_empty() && data_lines.is_empty() {
        return None;
    }
    Some((event, data_lines.join("\n")))
}

/// Background SSE listener for SLATE `/api/v1/events`. Reconnects softly when SLATE is offline.
pub fn spawn_events(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let url = format!("{SLATE_BASE}/api/v1/events");
        let http = match reqwest::Client::builder().no_proxy().build() {
            Ok(c) => c,
            Err(_) => return,
        };
        loop {
            match http.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let _ = app.emit_to(WINDOW_LABEL, "slate-connected", ());
                    let mut stream = resp.bytes_stream();
                    let mut buf = String::new();
                    while let Some(chunk) = stream.next().await {
                        let Ok(bytes) = chunk else { break };
                        buf.push_str(&String::from_utf8_lossy(&bytes));
                        let norm = buf.replace("\r\n", "\n");
                        let mut parts = norm.split("\n\n").collect::<Vec<_>>();
                        let tail = parts.pop().unwrap_or("").to_string();
                        for frame in parts {
                            if let Some((ev, data)) = parse_sse_frame(frame) {
                                if ev == "note-updated" {
                                    let val = serde_json::from_str::<Value>(&data)
                                        .unwrap_or_else(|_| json!({ "raw": data }));
                                    let _ = app.emit_to(WINDOW_LABEL, "slate-event", json!({ "event": ev, "data": val }));
                                }
                            }
                        }
                        buf = tail;
                    }
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_text_trims_limits_and_deduplicates_by_hash() {
        let first = filter_clipboard_text("  hola slate  ", None);
        let hash = match first {
            ClipboardCapture::Text { text, hash } => {
                assert_eq!(text, "hola slate");
                hash
            }
            other => panic!("expected text, got {other:?}"),
        };
        assert_eq!(filter_clipboard_text("hola slate", Some(&hash)), ClipboardCapture::Empty);
        assert_eq!(filter_clipboard_text("   \n\t ", None), ClipboardCapture::Empty);
        let huge = "a".repeat(MAX_CLIP_CHARS + 1);
        assert_eq!(filter_clipboard_text(&huge, None), ClipboardCapture::Empty);
    }

    #[test]
    fn png_encoder_produces_valid_header_and_iend() {
        let rgba = [255u8, 0, 0, 255, 0, 255, 0, 255];
        let png = encode_rgba_png(2, 1, &rgba).expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.ends_with(b"IEND\xaeB`\x82"));
    }

    #[test]
    fn sse_frame_parses_event_and_json_data() {
        let frame = "event: note-updated\ndata: {\"id\":\"n1\",\"status\":\"ready\"}";
        let (ev, data) = parse_sse_frame(frame).unwrap();
        assert_eq!(ev, "note-updated");
        assert_eq!(data, r#"{"id":"n1","status":"ready"}"#);
    }
}
