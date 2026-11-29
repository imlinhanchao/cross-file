// CrossFile mobile shell (Tauri 2, Android / iOS).
//
// Reuses the exact JS-facing command signatures of the desktop shell
// (`docs/desktop.md` §4) so `apps/web` needs no mobile-specific branch:
//
//   save_open(name) -> u64            save_write(handle, offset, bytes)
//   save_close(handle) -> path        save_abort(handle)
//   set_transfer_active(bool)         confirm_close()
//
// Mobile differences:
//   * save root is the app sandbox (`app_data_dir()/downloads`) because Android
//     scoped storage (API 29+) forbids plain writes to /sdcard/Download.
//     MediaStore export is a documented TODO (docs/mobile.md §4).
//   * signaling URL cannot be derived from `location` inside the WebView, so the
//     shell injects `window.__CROSSFILE_SIGNALING_URL__` before the web app
//     connects (see `docs/mobile.md` §7).
//   * transfer start/end also tries to keep the screen awake via the Screen Wake
//     Lock API (best effort, no change needed on the web side).
//   * server-address settings page (self-hosted instances): Android has no native
//     menu, so the shell injects a small "服务器设置" entry button into the bundled
//     web page and serves the page itself through a local custom protocol
//     (server_config.rs).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod server_config;

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use tauri::webview::{PageLoadEvent, PageLoadPayload};
use tauri::{AppHandle, Manager, State, Webview};

use server_config::{normalize_server_input, ServerSettingsSnapshot, OFFICIAL_ORIGIN};

/// Self-hosted / official instance endpoint, derived from the user's setting
/// (or CROSSFILE_SIGNALING_URL for self-hosted builds).
const DEFAULT_SIGNALING_URL: &str = server_config::OFFICIAL_SIGNALING_URL;

/// Name of the sub-directory the receiver writes into inside the app sandbox.
const SAVE_SUBDIR: &str = "downloads";
// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct SaveHandle {
    file: File,
    path: PathBuf,
}

#[derive(Default)]
struct AppState {
    /// Set by the web app while bytes are in flight (mirrors the desktop shell).
    transfer_active: AtomicBool,
    /// Best-effort screen wake lock requested through the WebView.
    screen_awake: AtomicBool,
    next_handle: AtomicU64,
    saves: Mutex<HashMap<u64, SaveHandle>>,
}

/// Shell UI state for the settings overlay round-trip.
#[derive(Default)]
struct ShellUiState {
    /// True until the first server choice is saved (drives the first-run overlay).
    first_run: AtomicBool,
}

/// Config snapshot returned to the web app through `get_shell_config`.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ShellConfig {
    shell: &'static str,
    platform: &'static str,
    signaling_url: String,
    save_root: String,
    save_strategy: &'static str,
    version: &'static str,
    /// Debug builds only: automated acceptance runs may auto-accept without taps.
    debug_auto_accept: bool,
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else {
        "desktop"
    }
}

fn save_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|error| io_err("无法定位应用数据目录", error))?;
    Ok(base.join(SAVE_SUBDIR))
}

// ---------------------------------------------------------------------------
// Native save sink (same contract as the desktop shell)
// ---------------------------------------------------------------------------

/// Turn an untrusted file name into a single safe path component.
fn safe_file_name(raw: &str) -> String {
    // Split on both separators so Windows-style paths are handled on every OS.
    let base = raw
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .next_back()
        .unwrap_or("");
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => cleaned.push('_'),
            c if (c as u32) < 0x20 => cleaned.push('_'),
            c => cleaned.push(c),
        }
    }
    let cleaned = cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string();
    if cleaned.is_empty() {
        "crossfile-download.bin".to_string()
    } else {
        cleaned
    }
}

/// Never overwrite: append " (n)" before the extension, like a browser download.
fn unique_path(dir: &Path, file_name: &str) -> PathBuf {
    let first = dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let name = Path::new(file_name);
    let stem = name
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("crossfile-download");
    let ext = name.extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        let candidate = match ext {
            Some(ext) => dir.join(format!("{stem} ({n}).{ext}")),
            None => dir.join(format!("{stem} ({n})")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}", std::process::id()))
}

fn lock_saves(
    state: &AppState,
) -> Result<std::sync::MutexGuard<'_, HashMap<u64, SaveHandle>>, String> {
    state
        .saves
        .lock()
        .map_err(|_| "保存句柄表已损坏（panic 后中毒）".to_string())
}

fn io_err(context: &str, error: impl std::fmt::Display) -> String {
    format!("{context}: {error}")
}

/// Open a save target in the app sandbox download directory and return its handle.
#[tauri::command]
async fn save_open(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> Result<u64, String> {
    let dir = save_root(&app)?;
    fs::create_dir_all(&dir).map_err(|error| io_err("无法创建应用下载目录", error))?;

    let file_name = safe_file_name(&name);
    let path = unique_path(&dir, &file_name);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .read(true)
        .open(&path)
        .map_err(|error| io_err(&format!("无法创建 {}", path.display()), error))?;

    let handle = state.next_handle.fetch_add(1, Ordering::Relaxed) + 1;
    lock_saves(&state)?.insert(handle, SaveHandle { file, path });
    Ok(handle)
}

/// Write one chunk at its absolute offset (resume-safe, order-independent).
#[tauri::command]
async fn save_write(
    state: State<'_, AppState>,
    handle: u64,
    offset: u64,
    bytes_b64: String,
) -> Result<(), String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let bytes = STANDARD
        .decode(bytes_b64.as_bytes())
        .map_err(|error| format!("无效的写入数据：{error}"))?;
    let mut saves = lock_saves(&state)?;
    let entry = saves
        .get_mut(&handle)
        .ok_or_else(|| format!("未知的保存句柄 {handle}"))?;
    entry
        .file
        .seek(SeekFrom::Start(offset))
        .map_err(|error| io_err("保存定位失败", error))?;
    entry
        .file
        .write_all(&bytes)
        .map_err(|error| io_err("保存写入失败", error))
}

/// Flush, release the handle, and return the final path for the UI.
#[tauri::command]
async fn save_close(state: State<'_, AppState>, handle: u64) -> Result<String, String> {
    let entry = lock_saves(&state)?
        .remove(&handle)
        .ok_or_else(|| format!("未知的保存句柄 {handle}"))?;
    entry
        .file
        .sync_all()
        .map_err(|error| io_err("保存刷盘失败", error))?;
    Ok(entry.path.to_string_lossy().into_owned())
}

/// Drop the handle and delete the partial file (transfer cancelled / hash mismatch).
#[tauri::command]
async fn save_abort(state: State<'_, AppState>, handle: u64) -> Result<(), String> {
    let entry = lock_saves(&state)?
        .remove(&handle)
        .ok_or_else(|| format!("未知的保存句柄 {handle}"))?;
    let path = entry.path.clone();
    drop(entry.file);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_err(
            &format!("无法删除未完成文件 {}", path.display()),
            error,
        )),
    }
}

// ---------------------------------------------------------------------------
// Transfer lifecycle: close guard (reused by the web layer) + keep-screen-on
// ---------------------------------------------------------------------------

/// Web app tells the shell whether bytes are in flight. Also toggles the screen
/// wake lock so a long transfer does not let the phone display sleep.
#[tauri::command]
fn set_transfer_active(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    active: bool,
) -> Result<(), String> {
    state.transfer_active.store(active, Ordering::SeqCst);
    state.screen_awake.store(active, Ordering::SeqCst);
    apply_wake_lock(&app, active);
    Ok(())
}

/// Explicit keep-awake command for the web layer (not required by the web app:
/// `set_transfer_active` already drives it). Returns whether a wake lock is held.
#[tauri::command]
fn set_keep_awake(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    active: bool,
) -> Result<bool, String> {
    state.screen_awake.store(active, Ordering::SeqCst);
    apply_wake_lock(&app, active);
    Ok(active)
}

/// Called after the web app's own confirmation; finishes the Android activity.
#[tauri::command]
fn confirm_close(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.transfer_active.store(false, Ordering::SeqCst);
    state.screen_awake.store(false, Ordering::SeqCst);
    apply_wake_lock(&app, false);
    app.exit(0);
    Ok(())
}

/// Config snapshot so the web layer can show the real save directory / endpoint.
#[tauri::command]
fn get_shell_config(app: tauri::AppHandle) -> Result<ShellConfig, String> {
    Ok(ShellConfig {
        shell: "mobile",
        platform: platform_name(),
        signaling_url: server_config::effective_choice(&app).signaling_url,
        save_root: save_root(&app)?.to_string_lossy().into_owned(),
        save_strategy: "native",
        version: env!("CARGO_PKG_VERSION"),
        debug_auto_accept: cfg!(debug_assertions)
            && std::env::var("CROSSFILE_DEV_AUTOACCEPT").is_ok_and(|value| value == "1"),
    })
}

// ---------------------------------------------------------------------------
// Screen wake lock (best effort, Screen Wake Lock API inside the WebView)
// ---------------------------------------------------------------------------

/// JS helper installed once per page. `__ACTIVE__` is replaced with true/false.
///
/// Android WebView and iOS WKWebView both expose `navigator.wakeLock` on recent
/// OS versions. It keeps the display on while the app is foreground; it is not a
/// foreground service, so background survival still needs the Kotlin service
/// described in `docs/mobile.md` §5.
const WAKE_LOCK_SCRIPT: &str = r#"
(function (active) {
  var w = window;
  if (!w.__crossfileWakeLock) {
    w.__crossfileWakeLock = {
      installed: true,
      active: false,
      lock: null,
      acquire: function () {
        if (!navigator.wakeLock || w.__crossfileWakeLock.lock) return;
        navigator.wakeLock.request('screen').then(function (lock) {
          w.__crossfileWakeLock.lock = lock;
          lock.addEventListener('release', function () {
            if (w.__crossfileWakeLock.lock === lock) w.__crossfileWakeLock.lock = null;
          });
        }).catch(function () {});
      },
      release: function () {
        var lock = w.__crossfileWakeLock.lock;
        w.__crossfileWakeLock.lock = null;
        if (lock) lock.release().catch(function () {});
      }
    };
    if (document.addEventListener) {
      document.addEventListener('visibilitychange', function () {
        if (document.visibilityState === 'visible' && w.__crossfileWakeLock.active) {
          w.__crossfileWakeLock.acquire();
        }
      });
    }
  }
  w.__crossfileWakeLock.active = active;
  if (active) w.__crossfileWakeLock.acquire();
  else w.__crossfileWakeLock.release();
})("__ACTIVE__");
"#;

fn apply_wake_lock(app: &tauri::AppHandle, active: bool) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let script = WAKE_LOCK_SCRIPT.replace("__ACTIVE__", if active { "true" } else { "false" });
    let _ = window.eval(&script);
}

// ---------------------------------------------------------------------------
// Server settings (see server_config.rs)
// ---------------------------------------------------------------------------

fn transfer_active(app: &AppHandle) -> bool {
    app.state::<AppState>()
        .transfer_active
        .load(Ordering::SeqCst)
}

/// Full-screen settings overlay injected into the bundled web page.
///
/// Mobile WebViews are single-page: navigating the main webview to a shell-owned
/// page needs a custom protocol and, on Android, a cleartext `http://*.localhost`
/// URL (the app has `usesCleartextTraffic=false`). A failed navigation leaves the
/// user on a blank page, so the shell renders the settings as an overlay instead —
/// no navigation, no URL change, the app page underneath stays loaded.
const SETTINGS_OVERLAY_SCRIPT: &str = r##"
(function () {
  var api = window.__TAURI__ && window.__TAURI__.core;
  if (!api || typeof api.invoke !== 'function') return;
  if (document.getElementById('crossfile-settings-overlay')) return;

  var host = document.createElement('div');
  host.id = 'crossfile-settings-overlay';
  host.style.cssText = 'position:fixed;inset:0;z-index:2147483000;';
  var root = host.attachShadow ? host.attachShadow({ mode: 'open' }) : host;
  root.innerHTML = [
    '<style>',
    '*{box-sizing:border-box}',
    '.backdrop{position:fixed;inset:0;display:grid;place-items:center;padding:20px;background:rgba(6,8,12,.62);font-family:-apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;color:#f4f6f8}',
    '.panel{width:100%;max-width:440px;max-height:calc(100dvh - 40px);overflow:auto;background:#151a1f;border:1px solid #2a3036;border-radius:16px;padding:20px;box-shadow:0 24px 64px rgba(0,0,0,.5)}',
    'h2{margin:0 0 6px;font-size:20px;line-height:1.3}',
    'p{margin:0 0 14px;font-size:14px;line-height:1.55;color:#aab3bd}',
    'label{display:block;font-size:13px;font-weight:600;margin-bottom:6px;color:#cbd3db}',
    'input{width:100%;min-height:46px;padding:0 12px;border:1px solid #3a434c;border-radius:10px;background:#101418;color:#f4f6f8;font:inherit;font-size:15px}',
    'input:focus{outline:2px solid #5fdfb4;outline-offset:1px;border-color:#5fdfb4}',
    '.hint{margin:8px 0 0;font-size:12px;color:#8b95a0}',
    '.error{margin:10px 0 0;padding:8px 10px;border-radius:8px;background:#3a1f24;color:#ffb4b4;font-size:13px}',
    '.actions{display:flex;flex-wrap:wrap;gap:8px;margin-top:18px}',
    'button{min-height:44px;padding:0 16px;border-radius:10px;border:1px solid #3a434c;background:#1c2229;color:#f4f6f8;font:inherit;font-size:14px;font-weight:600;cursor:pointer}',
    'button:disabled{opacity:.55;cursor:default}',
    'button.primary{background:#5fdfb4;border-color:#5fdfb4;color:#07080a}',
    'button.ghost{background:transparent}',
    '.actions .spacer{flex:1}',
    '</style>',
    '<div class="backdrop"><div class="panel" role="dialog" aria-modal="true" aria-labelledby="cf-settings-title">',
    '<h2 id="cf-settings-title">服务器地址</h2>',
    '<p>填写自托管 CrossFile 实例的地址。留空/恢复官方实例即使用默认服务。</p>',
    '<label for="cf-origin">服务器地址</label>',
    '<input id="cf-origin" type="url" inputmode="url" autocomplete="off" spellcheck="false" placeholder="https://file.example.com" />',
    '<p class="hint" id="cf-signaling">连接地址：—</p>',
    '<p class="error" id="cf-error" hidden></p>',
    '<div class="actions">',
    '<button type="button" class="primary" id="cf-save">保存并连接</button>',
    '<button type="button" id="cf-test">测试连接</button>',
    '<button type="button" class="ghost" id="cf-reset">恢复官方实例</button>',
    '<span class="spacer"></span>',
    '<button type="button" class="ghost" id="cf-close">关闭</button>',
    '</div>',
    '</div></div>'
  ].join('');

  function q(id) { return root.getElementById ? root.getElementById(id) : root.querySelector('#' + id); }
  var input = q('cf-origin'), error = q('cf-error'), signaling = q('cf-signaling');
  var save = q('cf-save'), test = q('cf-test'), reset = q('cf-reset'), close = q('cf-close');

  function showError(message) { error.textContent = message; error.hidden = false; }
  function clearError() { error.hidden = true; }
  function busy(on) { [save, test, reset, close].forEach(function (b) { b.disabled = on; }); }
  function updateSignaling(url) { signaling.textContent = '连接地址：' + (url || '—'); }

  function normalize(value) {
    return api.invoke('normalize_server_origin', { origin: value }).then(function (result) {
      updateSignaling(result.signalingUrl);
      return result;
    });
  }

  function load() {
    return api.invoke('get_server_settings').then(function (snapshot) {
      input.value = snapshot.origin || '';
      updateSignaling(snapshot.signalingUrl || '');
    });
  }

  input.addEventListener('input', function () {
    clearError();
    normalize(input.value.trim()).catch(function () { updateSignaling(''); });
  });

  test.addEventListener('click', function () {
    clearError(); busy(true);
    normalize(input.value.trim()).then(function (result) {
      return new Promise(function (resolve, reject) {
        var socket, timer;
        try { socket = new WebSocket(result.signalingUrl); } catch (e) { reject(e); return; }
        timer = setTimeout(function () { try { socket.close(); } catch (e) {} reject(new Error('连接超时')); }, 5000);
        socket.onopen = function () {
          try {
            socket.send(JSON.stringify({ v: 2, type: 'hello', clientCaps: {
              platform: 'android', uaFamily: 'unknown', nativeShell: true, secureContext: true,
              fsAccess: false, sw: false, swDownload: false, saveStrategies: ['native', 'blob'], screen: 'phone'
            } }));
          } catch (e) {}
          clearTimeout(timer);
          try { socket.close(); } catch (e) {}
          resolve('连接成功');
        };
        socket.onerror = function () { clearTimeout(timer); reject(new Error('无法连接到该服务器')); };
      });
    }).then(function (message) {
      signaling.textContent = '连接地址：' + (message === '连接成功' ? signaling.textContent.replace('连接地址：', '') : '');
      clearError();
      root.querySelector('.hint').textContent = '连接地址：' + input.value.trim() + '（测试通过）';
    }).catch(function (e) {
      showError(String((e && e.message) || e));
    }).finally(function () { busy(false); });
  });

  save.addEventListener('click', function () {
    clearError(); busy(true);
    api.invoke('save_server_settings', { origin: input.value.trim() }).then(function () {
      location.reload();
    }).catch(function (e) {
      showError(String((e && e.message) || e)); busy(false);
    });
  });

  reset.addEventListener('click', function () {
    clearError(); busy(true);
    api.invoke('reset_server_settings').then(function () {
      location.reload();
    }).catch(function (e) {
      showError(String((e && e.message) || e)); busy(false);
    });
  });

  close.addEventListener('click', function () {
    api.invoke('close_server_settings').then(function () {
      host.remove();
    }).catch(function (e) { showError(String((e && e.message) || e)); });
  });

  document.addEventListener('keydown', function onKey(event) {
    if (event.key !== 'Escape') return;
    document.removeEventListener('keydown', onKey);
    close.click();
  });

  document.body.appendChild(host);
  load().catch(function (e) { showError(String((e && e.message) || e)); });
  input.focus();
})();
"##;

fn open_settings(app: &AppHandle) -> Result<(), String> {
    if transfer_active(app) {
        return Err("正在传输文件，传输结束后才能打开服务器设置".to_string());
    }
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;
    window
        .eval(SETTINGS_OVERLAY_SCRIPT)
        .map_err(|error| format!("无法打开服务器设置：{error}"))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct NormalizedServer {
    origin: String,
    signaling_url: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsMutation {
    settings: ServerSettingsSnapshot,
    applied: bool,
    message: String,
}

fn server_settings_snapshot(app: &AppHandle) -> ServerSettingsSnapshot {
    let shell = app.state::<ShellUiState>();
    ServerSettingsSnapshot::new(
        &server_config::effective_choice(app),
        shell.first_run.load(Ordering::SeqCst),
        transfer_active(app),
    )
}

#[tauri::command]
fn get_server_settings(app: AppHandle) -> ServerSettingsSnapshot {
    server_settings_snapshot(&app)
}

#[tauri::command]
fn normalize_server_origin(origin: String) -> Result<NormalizedServer, String> {
    let (origin, signaling_url) = normalize_server_input(&origin)?;
    Ok(NormalizedServer {
        origin,
        signaling_url,
    })
}

#[tauri::command]
fn open_server_settings(app: AppHandle) -> Result<(), String> {
    open_settings(&app)
}

#[tauri::command]
fn save_server_settings(app: AppHandle, origin: String) -> Result<SettingsMutation, String> {
    let path = server_config::settings_path(&app)?;
    server_config::save_choice(&path, &origin)?;
    app.state::<ShellUiState>()
        .first_run
        .store(false, Ordering::SeqCst);
    let applied = !transfer_active(&app);
    Ok(SettingsMutation {
        settings: server_settings_snapshot(&app),
        applied,
        message: if applied {
            "已保存，正在连接…".to_string()
        } else {
            "已保存；当前正在传输文件，重新打开应用后生效。".to_string()
        },
    })
}

#[tauri::command]
fn reset_server_settings(app: AppHandle) -> Result<SettingsMutation, String> {
    let path = server_config::settings_path(&app)?;
    server_config::clear_saved_choice(&path)?;
    app.state::<ShellUiState>()
        .first_run
        .store(false, Ordering::SeqCst);
    let applied = !transfer_active(&app);
    Ok(SettingsMutation {
        settings: server_settings_snapshot(&app),
        applied,
        message: if applied {
            format!("已恢复官方实例 {OFFICIAL_ORIGIN}，正在连接…")
        } else {
            "已恢复官方实例；当前正在传输文件，重新打开应用后生效。".to_string()
        },
    })
}

#[tauri::command]
fn close_server_settings(app: AppHandle) -> Result<(), String> {
    // Closing the first-run overlay keeps the app usable with the default
    // (official) instance instead of exiting; the user can reopen it any time.
    app.state::<ShellUiState>()
        .first_run
        .store(false, Ordering::SeqCst);
    Ok(())
}

// ---------------------------------------------------------------------------
// Shell globals injected before the web app connects (signaling URL, nature)
// ---------------------------------------------------------------------------

fn shell_init_script(app: &AppHandle) -> String {
    shell_init_script_for(&server_config::effective_choice(app).signaling_url)
}

fn shell_init_script_for(signaling_url: &str) -> String {
    let url = serde_json::to_string(signaling_url)
        .unwrap_or_else(|_| format!("\"{DEFAULT_SIGNALING_URL}\""));
    format!(
        r#"(function () {{
  window.__CROSSFILE_SHELL__ = 'mobile';
  window.__CROSSFILE_NATIVE__ = true;
  if (!window.__CROSSFILE_SIGNALING_URL__) {{
    window.__CROSSFILE_SIGNALING_URL__ = {url};
  }}
}})();"#
    )
}

/// Settings entry for Android: there is no native menu, so the shell adds a
/// small, labelled button to the bundled web page (shadow DOM keeps the styles
/// scoped; no global CSS is injected). The web app is expected to grow its own
/// settings entry later — then this overlay goes away.
const SETTINGS_ENTRY_SCRIPT: &str = r#"
(function () {
  if (document.getElementById('crossfile-settings-entry')) return;
  if (document.getElementById('crossfile-settings-overlay')) return;
  function mount() {
    if (document.getElementById('crossfile-settings-entry')) return;
    if (!document.body) {
      setTimeout(mount, 50);
      return;
    }
    var wrapper = document.createElement('div');
    wrapper.id = 'crossfile-settings-entry';
    wrapper.style.cssText = 'position:fixed;right:16px;bottom:calc(16px + env(safe-area-inset-bottom, 0px));z-index:50;';
    var root = wrapper.attachShadow ? wrapper.attachShadow({ mode: 'open' }) : wrapper;
    var style = document.createElement('style');
    style.textContent = 'button{display:flex;align-items:center;justify-content:center;width:44px;height:44px;padding:0;margin:0;border:1px solid rgba(128,128,128,.45);border-radius:999px;background:rgba(24,28,36,.72);color:#fff;box-shadow:0 2px 8px rgba(0,0,0,.32);cursor:pointer;touch-action:manipulation;}button:focus-visible{outline:3px solid #6ea8ff;outline-offset:2px;}button:active{transform:scale(.96);}svg{display:block;}';
    var button = document.createElement('button');
    button.type = 'button';
    button.setAttribute('aria-label', '服务器设置');
    button.setAttribute('title', '服务器设置');
    button.innerHTML = '<svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="3"></circle><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1 0 2.83 2 2 0 0 1-2.83 0l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-2 2 2 2 0 0 1-2-2v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83 0 2 2 0 0 1 0-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1-2-2 2 2 0 0 1 2-2h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 0-2.83 2 2 0 0 1 2.83 0l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 2-2 2 2 0 0 1 2 2v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 0 2 2 0 0 1 0 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 2 2 2 2 0 0 1-2 2h-.09a1.65 1.65 0 0 0-1.51 1z"></path></svg>';
    button.addEventListener('click', function (event) {
      event.preventDefault();
      event.stopPropagation();
      var api = window.__TAURI__ && window.__TAURI__.core;
      if (!api || typeof api.invoke !== 'function') return;
      api.invoke('open_server_settings').catch(function (error) {
        window.alert(String(error && error.message ? error.message : error));
      });
    });
    root.appendChild(style);
    root.appendChild(button);
    document.body.appendChild(wrapper);
  }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', mount);
  } else {
    mount();
  }
})();
"#;

/// Runs on every page load (including a WebView reload): re-assert the shell
/// globals because a reload recreates the JS global scope.
fn on_page_load(webview: &Webview, payload: &PageLoadPayload<'_>) {
    match payload.event() {
        // Inject as early as possible so the web app sees the shell globals before
        // it connects (also after a reload, which recreates the JS global scope).
        PageLoadEvent::Started => {
            let _ = webview.eval(&shell_init_script(webview.app_handle()));
        }
        PageLoadEvent::Finished => {
            let _ = webview.eval(&shell_init_script(webview.app_handle()));
            // Android has no menu: add the shell-owned settings entry.
            let _ = webview.eval(SETTINGS_ENTRY_SCRIPT);
            // First launch: ask for the server address as an overlay (no navigation).
            if webview
                .app_handle()
                .state::<ShellUiState>()
                .first_run
                .load(Ordering::SeqCst)
            {
                let _ = webview.eval(SETTINGS_OVERLAY_SCRIPT);
            }
            #[cfg(debug_assertions)]
            if let Some(script) = dev_join_script() {
                let _ = webview.eval(&script);
            }
        }
    }
}

/// Debug acceptance runs (docs/mobile.md debug hooks) navigate the webview
/// themselves, so the first-run settings page must not intercept them.
#[cfg(debug_assertions)]
fn dev_harness_skips_settings() -> bool {
    std::env::var("CROSSFILE_DEV_JOIN").is_ok_and(|value| !value.trim().is_empty())
}

#[cfg(not(debug_assertions))]
fn dev_harness_skips_settings() -> bool {
    false
}

/// Debug-only navigation harness: `CROSSFILE_DEV_JOIN=<room link>` makes the shell
/// open that room so acceptance runs need no touch input (release builds omit this).
#[cfg(debug_assertions)]
fn dev_join_script() -> Option<String> {
    let link = std::env::var("CROSSFILE_DEV_JOIN")
        .ok()
        .filter(|value| !value.trim().is_empty())?;
    let target = serde_json::to_string(&link).ok()?;
    // Navigate inside the app origin (not to the remote https page): a remote page is
    // denied the shell's own IPC by Tauri's ACL, while the local page can save. The
    // room key travels as a dev-only query parameter instead of the fragment.
    Some(format!(
        r#"(function () {{
  var target = {target};
  try {{
    var u = new URL(target);
    var key = u.hash ? u.hash.slice(1) : '';
    var room = u.pathname.split('/').filter(Boolean).pop() || '';
    var report = u.searchParams.get('report') || '';
    var next = '/?devroom=' + encodeURIComponent(room) + '&devkey=' + encodeURIComponent(key) +
      '&autoaccept=1&debug=1&relay=' + (/[?&]relay=1/.test(u.search) ? '1' : '0') +
      (report ? '&report=' + encodeURIComponent(report) : '');
    if (!/[?&]devkey=/.test(location.search)) {{
      setTimeout(function () {{ location.href = next; }}, 1200);
    }}
  }} catch (e) {{}}
}})();"#
    ))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .manage(ShellUiState::default())
        .on_page_load(on_page_load)
        .setup(|app| {
            // The main window starts hidden (tauri.conf.json "visible": false) so a
            // first-time user sees the server-address page before anything else.
            let handle = app.handle();
            if let Some(window) = app.get_webview_window("main") {
                let first_run =
                    !dev_harness_skips_settings() && server_config::is_first_run(&handle);
                handle
                    .state::<ShellUiState>()
                    .first_run
                    .store(first_run, Ordering::SeqCst);
                // The first-run server prompt is an overlay injected once the page has
                // loaded (see on_page_load); the window itself is always visible.
                let _ = window.eval(&shell_init_script(&handle));
                if let Err(error) = window.show() {
                    eprintln!("[crossfile] 无法显示主窗口：{error}");
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_transfer_active,
            set_keep_awake,
            confirm_close,
            get_shell_config,
            save_open,
            save_write,
            save_close,
            save_abort,
            get_server_settings,
            normalize_server_origin,
            open_server_settings,
            save_server_settings,
            reset_server_settings,
            close_server_settings,
        ])
        .run(tauri::generate_context!())
        .expect("CrossFile mobile shell failed to start");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_cannot_escape_the_download_dir() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("/tmp/a:b*.txt"), "a_b_.txt");
        assert_eq!(safe_file_name("..\\..\\windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_file_name("C:\\Users\\me\\报告.pdf"), "报告.pdf");
        assert_eq!(safe_file_name(""), "crossfile-download.bin");
        assert_eq!(safe_file_name(".."), "crossfile-download.bin");
        assert_eq!(safe_file_name("报告 2026.pdf"), "报告 2026.pdf");
    }

    #[test]
    fn duplicate_names_do_not_overwrite() {
        let dir =
            std::env::temp_dir().join(format!("crossfile-mobile-test-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let first = unique_path(&dir, "a.bin");
        assert_eq!(first, dir.join("a.bin"));
        File::create(&first).expect("first file");
        assert_eq!(unique_path(&dir, "a.bin"), dir.join("a (1).bin"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_overlay_is_self_contained_and_uses_shell_commands() {
        // The overlay is injected into the app page: it must not navigate the
        // webview (that is what blanked the app on Android) and it must go through
        // the shell commands for reading/saving the server choice.
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("attachShadow"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("role=\"dialog\""));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("服务器地址"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("get_server_settings"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("save_server_settings"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("normalize_server_origin"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("reset_server_settings"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("close_server_settings"));
        assert!(SETTINGS_OVERLAY_SCRIPT.contains("WebSocket"));
        assert!(!SETTINGS_OVERLAY_SCRIPT.contains("location.href"));
        assert!(!SETTINGS_OVERLAY_SCRIPT.contains("crossfile-settings.localhost"));
    }

    #[test]
    fn init_script_embeds_the_shell_globals_and_signaling_url() {
        let script = shell_init_script_for("wss://files.example.com/v1/ws");
        assert!(script.contains("__CROSSFILE_SHELL__ = 'mobile'"));
        assert!(script.contains("__CROSSFILE_NATIVE__ = true"));
        assert!(script.contains("wss://files.example.com/v1/ws"));
    }

    #[test]
    fn settings_entry_script_is_scoped_and_labelled() {
        assert!(SETTINGS_ENTRY_SCRIPT.contains("attachShadow"));
        assert!(SETTINGS_ENTRY_SCRIPT.contains("aria-label"));
        assert!(SETTINGS_ENTRY_SCRIPT.contains("服务器设置"));
        assert!(SETTINGS_ENTRY_SCRIPT.contains("open_server_settings"));
        assert!(SETTINGS_ENTRY_SCRIPT.contains("44px"));
        assert!(SETTINGS_ENTRY_SCRIPT.contains("env(safe-area-inset-bottom"));
        // Never inject on the shell's own settings page.
        assert!(SETTINGS_ENTRY_SCRIPT.contains("crossfile-settings"));
    }
}
