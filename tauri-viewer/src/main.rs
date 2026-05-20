//! Tauri desktop shell around the embedded `sensorium::viewer` HTTP server,
//! plus a quickcapture popup wired to a global hotkey.
//!
//! Two webview windows:
//!   * `main`     — full timeline viewer, served from the in-process axum router.
//!   * `capture`  — small hidden popup (`capture.html`) that the global hotkey
//!                  pulls into focus. Reads the clipboard for an image, lets the
//!                  user type an optional note, and POSTs `/capture` on the
//!                  daemon's quickcapture endpoint.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use std::io::Cursor;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

fn parse_root() -> Result<PathBuf> {
    if let Some(arg) = std::env::args().nth(1) {
        return Ok(PathBuf::from(arg));
    }
    if let Ok(env) = std::env::var("SENSORIUM_FS_ROOT") {
        return Ok(PathBuf::from(env));
    }
    anyhow::bail!(
        "fs-sink root not provided: pass as first arg or set SENSORIUM_FS_ROOT"
    )
}

/// Snapshot of the clipboard image we picked up at the most recent hotkey
/// press, handed to the popup webview via the `capture_get_pending` command.
/// Field names stay snake_case on purpose — the popup's JS reads them as-is.
#[derive(Default, Clone, Serialize)]
struct PendingCapture {
    image_b64: Option<String>,
    mime: Option<String>,
}

#[derive(Default)]
struct CaptureState {
    pending: Mutex<PendingCapture>,
}

#[derive(Deserialize, Serialize)]
struct CaptureImageBody {
    data: String,
    mime: String,
}

#[derive(Default, Serialize)]
struct CaptureBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    shot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<CaptureImageBody>,
}

#[tauri::command]
fn capture_get_pending(state: State<'_, CaptureState>) -> PendingCapture {
    state.pending.lock().unwrap().clone()
}

#[tauri::command]
async fn capture_submit(
    note: Option<String>,
    include_image: bool,
    state: State<'_, CaptureState>,
    window: WebviewWindow,
) -> Result<(), String> {
    let pending = state.pending.lock().unwrap().clone();
    let trimmed_note = note
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut body = CaptureBody::default();
    if let Some(n) = trimmed_note {
        body.note = Some(n);
    }
    if include_image {
        match (pending.image_b64.clone(), pending.mime.clone()) {
            (Some(data), Some(mime)) => {
                body.image = Some(CaptureImageBody { data, mime });
            }
            _ => {
                body.shot = Some(true);
            }
        }
    }
    if body.shot.is_none() && body.note.is_none() && body.image.is_none() {
        return Err("nothing to submit (image off and note empty)".into());
    }

    let base = std::env::var("SENSORIUM_QUICKCAPTURE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:7733".into());
    let url = format!("{}/capture", base.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("post {url}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("{status}: {text}"));
    }

    *state.pending.lock().unwrap() = PendingCapture::default();
    let _ = window.hide();
    Ok(())
}

#[tauri::command]
async fn capture_cancel(
    state: State<'_, CaptureState>,
    window: WebviewWindow,
) -> Result<(), String> {
    *state.pending.lock().unwrap() = PendingCapture::default();
    let _ = window.hide();
    Ok(())
}

/// Pull an image off the system clipboard (if any) and re-encode it as PNG.
/// The clipboard plugin gives us raw RGBA bytes; the daemon expects a typed
/// blob, and PNG is the safest cross-platform interchange format here.
fn read_clipboard_image(app: &AppHandle) -> Option<PendingCapture> {
    let img = app.clipboard().read_image().ok()?;
    let rgba = img.rgba();
    let w = img.width();
    let h = img.height();
    let buf: image::RgbaImage = image::ImageBuffer::from_raw(w, h, rgba.to_vec())?;
    let mut png: Vec<u8> = Vec::with_capacity(rgba.len() / 2);
    buf.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(PendingCapture {
        image_b64: Some(B64.encode(&png)),
        mime: Some("image/png".into()),
    })
}

/// Global-hotkey entry: refresh clipboard state then show the popup. The
/// popup's JS reruns `capture_get_pending` whenever it's shown, so we can
/// share a single hidden window across hotkey presses instead of recreating
/// it each time.
fn on_hotkey(app: &AppHandle) {
    let pending = read_clipboard_image(app).unwrap_or_default();
    if let Some(state) = app.try_state::<CaptureState>() {
        *state.pending.lock().unwrap() = pending;
    }
    let Some(win) = app.get_webview_window("capture") else {
        warn!("quickcapture popup window not found");
        return;
    };
    let _ = win.show();
    let _ = win.set_focus();
    // The popup's `window.refreshCapture()` reruns init() to pick up the new
    // pending state. We poke it via eval since `focus` events aren't always
    // delivered to a hidden→shown webview.
    let _ = win.eval("if (typeof window.refreshCapture === 'function') window.refreshCapture();");
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let root = parse_root()?;
    let rt = tokio::runtime::Runtime::new().context("build tokio runtime")?;

    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let listener = rt
        .block_on(sensorium::viewer::bind(&root, addr))
        .context("bind viewer listener")?;
    let bound = listener.local_addr()?;
    let url = format!("http://{}/", bound);
    info!(%url, root = %root.display(), "tauri viewer starting");

    let serve_root = root.clone();
    rt.spawn(async move {
        if let Err(e) = sensorium::viewer::serve(listener, serve_root).await {
            tracing::error!(error = %e, "viewer server exited");
        }
    });

    let _guard = rt.enter();

    // Ctrl+Alt+Q. Common Windows-friendly combo that doesn't clash with the
    // built-in Win+Shift+S snip tool or Ctrl+Shift+S "save as". Configurable
    // later via settings; hard-coded for now.
    let hotkey = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyQ);

    tauri::Builder::default()
        .manage(CaptureState::default())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, _sc, event| {
                    if event.state() == ShortcutState::Pressed {
                        on_hotkey(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            capture_get_pending,
            capture_submit,
            capture_cancel,
        ])
        .setup(move |app| {
            let url_parsed: tauri::Url = url.parse().expect("valid http url");
            WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::External(url_parsed),
            )
            .title("Sensorium Viewer")
            .inner_size(1280.0, 800.0)
            .build()?;

            // Quickcapture popup — hidden until the hotkey shows it. We
            // intercept the OS close button so the window is hidden rather
            // than destroyed; otherwise later hotkey presses would no-op
            // because `get_webview_window("capture")` returns None.
            let capture_win = WebviewWindowBuilder::new(
                app,
                "capture",
                WebviewUrl::App("capture.html".into()),
            )
            .title("Quickcapture")
            .inner_size(520.0, 380.0)
            .min_inner_size(360.0, 260.0)
            .resizable(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false)
            .build()?;

            let close_target = capture_win.clone();
            capture_win.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = close_target.hide();
                }
            });

            app.global_shortcut().register(hotkey)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .context("run tauri app")?;

    drop(_guard);
    drop(rt);
    Ok(())
}
