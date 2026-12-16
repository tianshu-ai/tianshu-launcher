// Tianshu Launcher — one-click desktop app that spawns tianshu server
// + optional Local Bridge sidecar from bundled Node runtime.
//
// Design mirrors bridge-desktop's main.rs but with two differences:
//   1. We manage TWO children: the server (always) and the local-bridge
//      sidecar (optional, enabled when the user ticks "Local Bridge").
//   2. The tray + webview UI expose Start/Stop/Open-WebUI + a logs
//      panel; config is otherwise all delegated to the server's own
//      Web UI at http://localhost:3110.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(unix)]
extern crate libc;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// Strip the Windows extended-length path prefix (`\\?\`) that Tauri's
/// `resource_dir()` returns. Node.js's module loader cannot handle this
/// prefix — `realpathSync('C:')` crashes with EISDIR.
#[cfg(windows)]
fn strip_unc_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        p
    }
}
#[cfg(not(windows))]
fn strip_unc_prefix(p: PathBuf) -> PathBuf { p }

use serde::{Deserialize, Serialize};
use tauri_plugin_updater::UpdaterExt;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::TrayIconBuilder,
    Emitter, Manager, State,
};

/// Badge count for the tray icon update notification.
#[derive(Default)]
struct BadgeState {
    count: Mutex<u32>,
}

/// Handles to tray MenuItems whose labels change with state. Stored
/// as app-managed state so refresh_tray can mutate them from any
/// thread without re-building the menu.
#[derive(Default)]
struct TrayItems {
    toggle_server: Mutex<Option<MenuItem<tauri::Wry>>>,
    start_all_bridges: Mutex<Option<MenuItem<tauri::Wry>>>,
    stop_all_bridges: Mutex<Option<MenuItem<tauri::Wry>>>,
    restart_server: Mutex<Option<MenuItem<tauri::Wry>>>,
    bridge_submenu: Mutex<Option<Submenu<tauri::Wry>>>,
    /// Per-profile Start/Stop MenuItems. Keyed by profile id so
    /// refresh_tray can toggle the label on each as state changes;
    /// cleared and rebuilt when the profile list itself changes.
    bridge_profile_items: Mutex<HashMap<String, MenuItem<tauri::Wry>>>,
    /// Snapshot of the profile ids currently in the submenu, so we
    /// can detect when a rebuild is needed (added, removed, renamed).
    bridge_profile_signature: Mutex<Vec<(String, String)>>, // (id, name)
}

/// Update the tray icon + dynamic menu labels to reflect current
/// running state. Synchronous — called from inside each start/stop
/// command after it releases its own state locks. Deliberately NOT
/// wired through app.listen() to avoid any chance of the event loop
/// + lock-reacquire deadlocking the webview.
fn refresh_tray(app: &tauri::AppHandle) {
    let state: State<ProcState> = app.state();
    let server_running = state.server.lock().unwrap().is_some();
    let bridge_running_ids: std::collections::HashSet<String> =
        state.bridges.lock().unwrap().keys().cloned().collect();
    let bridge_count = bridge_running_ids.len();
    let any_bridge = bridge_count > 0;
    let active = server_running || any_bridge;

    if let Some(tray) = app.tray_by_id("main") {
        let base_bytes: &[u8] = if active { ICON_RUNNING } else { ICON_STOPPED };
        let badge_count = app.try_state::<BadgeState>()
            .map(|s| *s.count.lock().unwrap())
            .unwrap_or(0);
        let icon_bytes = if badge_count > 0 {
            overlay_badge(base_bytes, badge_count)
        } else {
            base_bytes.to_vec()
        };
        if let Ok(img) = tauri::image::Image::from_bytes(&icon_bytes) {
            let _ = tray.set_icon(Some(img));
        }
    }

    if let Some(items) = app.try_state::<TrayItems>() {
        if let Some(toggle) = items.toggle_server.lock().unwrap().as_ref() {
            let _ = toggle.set_text(if server_running { "Stop Server" } else { "Start Server" });
        }
        if let Some(restart) = items.restart_server.lock().unwrap().as_ref() {
            let _ = restart.set_enabled(server_running);
        }
        // Start/Stop All only make sense when there are profiles at
        // all, and respectively when at least one is NOT running /
        // IS running.
        let total_profiles = load_bridge_config().profiles.len();
        let any_stopped = total_profiles > bridge_count;
        if let Some(start_all) = items.start_all_bridges.lock().unwrap().as_ref() {
            let _ = start_all.set_enabled(any_stopped);
            let stopped_count = total_profiles - bridge_count;
            let _ = start_all.set_text(if total_profiles > 1 && stopped_count > 1 {
                format!("Start All Bridges ({stopped_count})")
            } else {
                "Start All Bridges".to_string()
            });
        }
        if let Some(stop_all) = items.stop_all_bridges.lock().unwrap().as_ref() {
            let _ = stop_all.set_enabled(any_bridge);
            let _ = stop_all.set_text(if bridge_count > 1 {
                format!("Stop All Bridges ({bridge_count})")
            } else {
                "Stop All Bridges".to_string()
            });
        }

        // Rebuild per-profile menu entries if the profile list changed.
        let profiles = load_bridge_config().profiles;
        let current_sig: Vec<(String, String)> =
            profiles.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
        let mut sig_slot = items.bridge_profile_signature.lock().unwrap();
        if *sig_slot != current_sig {
            rebuild_bridge_submenu(app, &items, &profiles);
            *sig_slot = current_sig;
        }

        // Toggle per-profile labels (Start/Stop) based on live state.
        for (id, mi) in items.bridge_profile_items.lock().unwrap().iter() {
            let running = bridge_running_ids.contains(id);
            if let Some(profile) = profiles.iter().find(|p| &p.id == id) {
                let _ = mi.set_text(format!(
                    "{} {}",
                    if running { "Stop" } else { "Start" },
                    profile.name,
                ));
            }
        }
    }
}

/// Rebuild the per-profile section of the bridge submenu. Keeps the
/// trailing 'Manage Profiles…' + 'Stop All Bridges' + separator and
/// discards whatever is above them.
fn rebuild_bridge_submenu(
    app: &tauri::AppHandle,
    items: &TrayItems,
    profiles: &[BridgeProfile],
) {
    let Some(submenu) = items.bridge_submenu.lock().unwrap().clone() else { return };
    // Clear everything and rebuild from scratch. The 2 tail items are
    // appended last so their order stays stable.
    while let Ok(Some(_)) = submenu.remove_at(0) {}
    items.bridge_profile_items.lock().unwrap().clear();

    // Head: one Start/Stop MenuItem per profile (label refined by the
    // next refresh_tray pass with the real running state).
    if profiles.is_empty() {
        if let Ok(none) = MenuItem::with_id(
            app,
            "bridge_none",
            "(no profiles)",
            false,
            None::<&str>,
        ) {
            let _ = submenu.append(&none);
        }
    } else {
        for p in profiles {
            let id = format!("bridge_toggle_{}", p.id);
            if let Ok(mi) = MenuItem::with_id(app, &id, format!("Start {}", p.name), true, None::<&str>) {
                let _ = submenu.append(&mi);
                items
                    .bridge_profile_items
                    .lock()
                    .unwrap()
                    .insert(p.id.clone(), mi);
            }
        }
    }

    // Tail: separator + Manage Profiles… + Stop All Bridges.
    if let Ok(sep) = PredefinedMenuItem::separator(app) {
        let _ = submenu.append(&sep);
    }
    if let Ok(manage) = MenuItem::with_id(
        app,
        "manage_bridge",
        "Manage Profiles\u{2026}",
        true,
        None::<&str>,
    ) {
        let _ = submenu.append(&manage);
    }
    if let Some(start_all) = items.start_all_bridges.lock().unwrap().as_ref() {
        let _ = submenu.append(start_all);
    }
    if let Some(stop_all) = items.stop_all_bridges.lock().unwrap().as_ref() {
        let _ = submenu.append(stop_all);
    }
}

static ICON_STOPPED: &[u8] = include_bytes!("../icons/tray/stopped.png");
static ICON_RUNNING: &[u8] = include_bytes!("../icons/tray/running.png");

/// Overlay a red circle badge with a white digit on a PNG tray icon.
/// Returns the composited PNG bytes, or the original bytes on error.
fn overlay_badge(base_png: &[u8], count: u32) -> Vec<u8> {
    use image::{DynamicImage, Rgba};

    let img = match image::load_from_memory(base_png) {
        Ok(i) => i,
        Err(_) => return base_png.to_vec(),
    };
    let mut img = img.to_rgba8();
    let (w, h) = (img.width() as i32, img.height() as i32);

    // Badge sizing: ~28% of icon, positioned top-right
    let r = (w.min(h) as f64 * 0.28).round() as i32;
    let cx = w - r - 1;
    let cy = r + 1;
    let r_sq = r * r;

    // Draw filled red circle
    let red = Rgba([239u8, 68, 68, 255]);
    for py in 0..h {
        for px in 0..w {
            let dx = px - cx;
            let dy = py - cy;
            if dx * dx + dy * dy <= r_sq {
                img.put_pixel(px as u32, py as u32, red);
            }
        }
    }

    // 3×5 bitmap font for digits 0–9
    #[rustfmt::skip]
    static GLYPHS: [[u8; 5]; 10] = [
        [0b111, 0b101, 0b101, 0b101, 0b111], // 0
        [0b010, 0b110, 0b010, 0b010, 0b111], // 1
        [0b111, 0b001, 0b111, 0b100, 0b111], // 2
        [0b111, 0b001, 0b111, 0b001, 0b111], // 3
        [0b101, 0b101, 0b111, 0b001, 0b001], // 4
        [0b111, 0b100, 0b111, 0b001, 0b111], // 5
        [0b111, 0b100, 0b111, 0b101, 0b111], // 6
        [0b111, 0b001, 0b010, 0b010, 0b010], // 7
        [0b111, 0b101, 0b111, 0b101, 0b111], // 8
        [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    ];

    let digit = count.min(9) as usize;
    let glyph = &GLYPHS[digit];
    // Scale glyph to fit inside badge circle (~70% of diameter)
    let scale = ((r as f64 * 1.4) / 5.0).floor().max(1.0) as i32;
    let gw = 3 * scale;
    let gh = 5 * scale;
    let gx0 = cx - gw / 2;
    let gy0 = cy - gh / 2;
    let white = Rgba([255u8, 255, 255, 255]);

    for row in 0..5i32 {
        for col in 0..3i32 {
            if glyph[row as usize] & (1 << (2 - col)) != 0 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = gx0 + col * scale + sx;
                        let py = gy0 + row * scale + sy;
                        if px >= 0 && px < w && py >= 0 && py < h {
                            img.put_pixel(px as u32, py as u32, white);
                        }
                    }
                }
            }
        }
    }

    // Encode back to PNG
    let dyn_img = DynamicImage::ImageRgba8(img);
    let mut cursor = std::io::Cursor::new(Vec::new());
    match dyn_img.write_to(&mut cursor, image::ImageFormat::Png) {
        Ok(_) => cursor.into_inner(),
        Err(_) => base_png.to_vec(),
    }
}

#[tauri::command]
fn set_update_badge(count: u32, app: tauri::AppHandle) {
    if let Some(state) = app.try_state::<BadgeState>() {
        *state.count.lock().unwrap() = count;
    }
    refresh_tray(&app);
}

// ─── child-process state ────────────────────────────────────────────

#[derive(Default)]
struct ProcState {
    server: Mutex<Option<Child>>,
    /// Running bridge children keyed by profile id. Multiple profiles
    /// can run concurrently (same model as bridge-desktop).
    bridges: Mutex<HashMap<String, Child>>,
    /// Optional Qwen3-TTS server child process.
    tts: Mutex<Option<Child>>,
    /// Optional Clef decision model server child process.
    decision: Mutex<Option<Child>>,
    /// PID of the npm install child spawned by update_payload, killable via cancel_update.
    update_pid: Mutex<Option<u32>>,
}

// ─── bridge profile config (compatible with bridge-desktop) ─────────
//
// Config lives at ~/.tianshu-bridge/config.json so launcher and the
// standalone bridge-desktop app share the same profile list.

#[derive(Serialize, Deserialize, Clone, Debug)]
struct BridgeProfile {
    #[serde(default = "gen_id")]
    id: String,
    #[serde(default = "default_name")]
    name: String,
    #[serde(default = "default_server")]
    server: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    device: String,
    #[serde(default = "default_true")]
    auto_start: bool,
    #[serde(default = "default_true")]
    browser: bool,
    #[serde(default = "default_engine")]
    engine: String,
    #[serde(default)]
    headless: bool,
    #[serde(default)]
    shell: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct BridgeConfig {
    #[serde(default)]
    profiles: Vec<BridgeProfile>,
}

fn default_name() -> String { "Default".into() }
fn default_server() -> String { "ws://localhost:3110/ws".into() }
fn default_true() -> bool { true }
fn default_engine() -> String { "own".into() }

fn gen_id() -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    std::time::SystemTime::now().hash(&mut h);
    std::thread::current().id().hash(&mut h);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("p_{:x}_{:x}", ms, h.finish() as u32)
}

fn bridge_config_dir() -> PathBuf { home_dir().join(".tianshu-bridge") }

fn bridge_config_path() -> PathBuf { bridge_config_dir().join("config.json") }

fn load_bridge_config() -> BridgeConfig {
    let path = bridge_config_path();
    let Ok(content) = std::fs::read_to_string(&path) else {
        return BridgeConfig::default();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

fn save_bridge_config(cfg: &BridgeConfig) -> Result<(), String> {
    let dir = bridge_config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(bridge_config_path(), json).map_err(|e| e.to_string())
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Status {
    server_running: bool,
    bridge_running: bool,
    server_port: u16,
}

// ─── bundled payload paths ──────────────────────────────────────────

/// Where the Node sidecar lives after Tauri unpacks externalBin.
/// At dev time it's src-tauri/binaries/; at install time it's the app's
/// Resources dir (handled by tauri::path::resolve_resource).
/// On macOS, check if the node binary has JIT entitlements.
/// If not, re-sign it with entitlements so V8 doesn't get killed by SIGTRAP.
#[cfg(target_os = "macos")]
fn ensure_node_entitlements(node: &Path) {
    // Check if node already has allow-jit entitlement
    let check = Command::new("codesign")
        .args(["-d", "--entitlements", "-"])
        .arg(node)
        .output();
    if let Ok(out) = check {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stdout.contains("allow-jit") || stderr.contains("allow-jit") {
            return; // already has entitlements
        }
    }
    // Write a temporary entitlements plist and re-sign
    println!("[launcher] node binary missing JIT entitlements, re-signing...");
    let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
<key>com.apple.security.cs.disable-library-validation</key><true/>\n\
<key>com.apple.security.cs.allow-unsigned-executable-memory</key><true/>\n\
<key>com.apple.security.cs.allow-jit</key><true/>\n\
<key>com.apple.security.network.client</key><true/>\n\
</dict></plist>";
    let tmp = std::env::temp_dir().join("tianshu-node-entitlements.plist");
    if std::fs::write(&tmp, plist).is_ok() {
        let result = Command::new("codesign")
            .args(["--force", "--sign", "-", "--entitlements"])
            .arg(&tmp)
            .arg(node)
            .output();
        match result {
            Ok(o) if o.status.success() => println!("[launcher] node re-signed with entitlements"),
            Ok(o) => println!("[launcher] codesign failed: {}", String::from_utf8_lossy(&o.stderr)),
            Err(e) => println!("[launcher] codesign error: {e}"),
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

fn node_sidecar_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let triple = rustc_target_triple();
    // Tauri 2 is inconsistent about how it ships externalBin on
    // different OSes / bundlers:
    //   - macOS .app: Contents/MacOS/node-<triple>  (preserved name)
    //   - macOS .dmg: same as .app
    //   - Windows NSIS .exe: node.exe at app root (STRIPS the triple!)
    //   - Windows MSI: Bin_node.exe at root (prefixed, not what we want)
    //   - Linux .deb: /usr/lib/<app>/node-<triple>  (preserved)
    //   - Linux AppImage: node-<triple> next to the launched binary
    //
    // So we try several name forms + several roots.
    let triple_name = if cfg!(windows) {
        format!("node-{triple}.exe")
    } else {
        format!("node-{triple}")
    };
    let plain_name = if cfg!(windows) { "node.exe" } else { "node" };

    let mut tried: Vec<PathBuf> = Vec::new();
    let probe = |p: PathBuf, out: &mut Vec<PathBuf>| -> Option<PathBuf> {
        if p.exists() {
            Some(p)
        } else {
            out.push(p);
            None
        }
    };

    // 1. Resource dir (where Tauri says it put resources).
    if let Ok(raw_base) = app.path().resource_dir() {
        let base = strip_unc_prefix(raw_base);
        for name in [triple_name.as_str(), plain_name] {
            if let Some(hit) = probe(base.join(name), &mut tried) { return Ok(hit); }
            if let Some(hit) = probe(base.join("binaries").join(name), &mut tried) { return Ok(hit); }
        }
    }

    // 2. Alongside the launcher's own exe (NSIS layout: Tauri drops
    //    node.exe directly next to tianshu-launcher.exe).
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in [triple_name.as_str(), plain_name] {
                if let Some(hit) = probe(dir.join(name), &mut tried) { return Ok(hit); }
                if let Some(hit) = probe(dir.join("binaries").join(name), &mut tried) { return Ok(hit); }
            }
        }

        // 3. Dev-mode: walk up from target/<profile>/<exe> to src-tauri/binaries/.
        if let Some(src_tauri) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            for name in [triple_name.as_str(), plain_name] {
                if let Some(hit) = probe(src_tauri.join("binaries").join(name), &mut tried) {
                    return Ok(hit);
                }
            }
        }
    }

    Err(format!("node sidecar not found. Tried: {tried:?}"))
}

/// Where the bundled payload (server + bridge) lives.
/// Resolve the payload entry for 'server' or 'bridge', preferring the
/// user's override directory (~/.tianshu-launcher/overrides/<sub>/
/// index.js) when it exists. That's how runtime payload upgrades
/// work: 'Check for Updates' writes a fresh npm install into the
/// override location, and subsequent spawns pick it up without
/// re-bundling the launcher.
fn resource_payload_path(app: &tauri::AppHandle, sub: &str) -> Result<PathBuf, String> {
    // 1. Prefer runtime-installed override.
    let override_entry = payload_override_dir(sub).join("index.js");
    if override_entry.exists() {
        return Ok(override_entry);
    }

    // 2. Bundled resource dir (production install).
    let base = strip_unc_prefix(app
        .path()
        .resource_dir()
        .map_err(|e| format!("resource_dir: {e}"))?);
    let candidate = base.join("resources").join(sub).join("index.js");
    if candidate.exists() {
        return Ok(candidate);
    }

    // 3. Dev-mode fallback: resources/ isn't copied to target/debug.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(src_tauri) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            let dev = src_tauri.join("resources").join(sub).join("index.js");
            if dev.exists() {
                return Ok(dev);
            }
        }
    }
    Err(format!("payload entry not found: {candidate:?}"))
}

/// Locate the Qwen3-TTS scripts directory inside the server payload.
/// Path: <server-payload-root>/node_modules/@tianshu-ai/tianshu/scripts/qwen3-tts-server/
fn tts_scripts_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let server_entry = resource_payload_path(app, "server")?;
    // server_entry is <root>/index.js → go up to <root>, then into the package
    let root = server_entry.parent().ok_or("no parent")?;
    let scripts = root.join("node_modules").join("@tianshu-ai").join("tianshu")
        .join("scripts").join("qwen3-tts-server");
    if scripts.exists() {
        Ok(scripts)
    } else {
        Err(format!("TTS scripts not found at {scripts:?}. Update Tianshu server first."))
    }
}

/// Where runtime-installed payload lives. Separate from bundled
/// resources so a reinstall of the launcher never clobbers the user's
/// upgraded tianshu/bridge versions, and uninstalling the launcher
/// doesn't nuke a known-good override.
fn payload_override_dir(sub: &str) -> PathBuf {
    launcher_data_dir().join("overrides").join(sub)
}

fn launcher_data_dir() -> PathBuf { home_dir().join(".tianshu-launcher") }

fn launcher_settings_path() -> PathBuf { launcher_data_dir().join("settings.json") }

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LauncherSettings {
    /// Custom npm registry URL, e.g. "https://registry.npmmirror.com".
    /// Empty or absent = default (https://registry.npmjs.org).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    npm_registry: Option<String>,
    /// Custom PyPI index URL for pip install, e.g. "https://pypi.tuna.tsinghua.edu.cn/simple".
    /// Empty or absent = default (https://pypi.org/simple).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pip_index: Option<String>,
    /// Mirror base URL for standalone Python downloads.
    /// e.g. "https://mirrors.aliyun.com/github/releases/astral-sh/python-build-standalone"
    /// Empty or absent = default (GitHub Releases direct).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    python_mirror: Option<String>,
    /// Update channel: "stable" (npm latest) or "dev" (npm next/pre-release).
    /// Empty or absent = "stable".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update_channel: Option<String>,
    /// HTTP/HTTPS proxy URL, e.g. "http://127.0.0.1:7890" or "socks5://..."
    /// Applied as HTTP_PROXY/HTTPS_PROXY/http_proxy/https_proxy env vars
    /// to all child processes (npm, pip, node, etc.).
    /// Empty or absent = no proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_url: Option<String>,
}

fn load_launcher_settings() -> LauncherSettings {
    let path = launcher_settings_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_launcher_settings(s: &LauncherSettings) -> Result<(), String> {
    let dir = launcher_data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(launcher_settings_path(), json).map_err(|e| e.to_string())
}

fn effective_proxy(settings: &LauncherSettings) -> Option<String> {
    settings.proxy_url.as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

/// Inject HTTP_PROXY / HTTPS_PROXY / http_proxy / https_proxy / no_proxy
/// into a Command. Covers both upper and lowercase variants because
/// different tools check different cases (npm uses lowercase, curl uses
/// uppercase, Python requests checks both).
fn apply_proxy_env(cmd: &mut Command, proxy: &Option<String>) {
    if let Some(url) = proxy.as_deref() {
        cmd.env("HTTP_PROXY", url)
           .env("HTTPS_PROXY", url)
           .env("http_proxy", url)
           .env("https_proxy", url)
           .env("no_proxy", "localhost,127.0.0.1");
    }
}

fn effective_npm_registry(settings: &LauncherSettings) -> String {
    settings.npm_registry.as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("https://registry.npmjs.org")
        .trim_end_matches('/')
        .to_string()
}

/// Cross-platform home directory resolver.
/// Windows uses %USERPROFILE% (HOME is unset in a default install);
/// macOS/Linux use $HOME. Falls back to '.' only in degenerate setups.
fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("HOME") {
        return PathBuf::from(p);
    }
    PathBuf::from(".")
}

fn rustc_target_triple() -> &'static str {
    // These must match prepare-payload.mjs's rustTargetTriple().
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    }
}

// ─── child spawn/kill ───────────────────────────────────────────────


/// Locate the bundled web UI dist directory next to the server payload.
/// The @tianshu-ai/tianshu npm package ships packages/web/dist/ as part of
/// the install; the server mounts it via TIANSHU_WEB_DIST (see
/// packages/server/dist/boot/static-spa.js).
fn web_dist_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    // Server shim is at resources/server/index.js and the real web dist
    // sits at resources/server/node_modules/@tianshu-ai/tianshu/packages/web/dist/.
    let server_entry = resource_payload_path(app, "server")?;
    let server_root = server_entry
        .parent()
        .ok_or_else(|| "no parent for server entry".to_string())?;
    let web = server_root
        .join("node_modules")
        .join("@tianshu-ai")
        .join("tianshu")
        .join("packages")
        .join("web")
        .join("dist");
    if web.join("index.html").exists() {
        Ok(web)
    } else {
        Err(format!("web dist not found at {web:?}"))
    }
}

/// Graceful shutdown timeout: send SIGTERM (or taskkill without /F) and
/// wait this long for the child to exit before escalating to SIGKILL.
/// Gives the bridge time to send its unregister message to the server.
const GRACEFUL_SHUTDOWN_MS: u64 = 3000;

/// Kill a child process and its entire process tree.
/// Two-phase: first try graceful termination (SIGTERM / taskkill without
/// /F) so the child can run cleanup handlers (e.g. bridge unregister),
/// then escalate to SIGKILL / taskkill /F if it doesn't exit in time.
/// Windows: taskkill /T walks the tree.
/// Unix: killpg targets the whole process group (child was spawned with
/// setsid so pid == pgid).
fn kill_child_ref(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        // Phase 1: graceful — taskkill without /F sends WM_CLOSE, letting
        // the app run cleanup. If it has a console handler it gets CTRL_BREAK.
        let mut kill_cmd = std::process::Command::new("taskkill");
        kill_cmd.args(["/T", "/PID", &pid.to_string()]);
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            kill_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = kill_cmd.output();

        // Wait up to GRACEFUL_SHUTDOWN_MS for the child to exit.
        let start = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return, // exited cleanly
                Ok(None) if start.elapsed().as_millis() < GRACEFUL_SHUTDOWN_MS as u128 => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                _ => break, // error or timeout → escalate
            }
        }

        // Phase 2: force kill.
        let mut kill_cmd = std::process::Command::new("taskkill");
        kill_cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            kill_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = kill_cmd.output();
    }
    #[cfg(unix)]
    {
        // Phase 1: SIGTERM — lets the child run signal handlers (bridge
        // unregister, socket close, etc.).
        unsafe {
            libc::killpg(pid as i32, libc::SIGTERM);
        }

        // Wait up to GRACEFUL_SHUTDOWN_MS for the child to exit.
        let start = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return, // exited cleanly
                Ok(None) if start.elapsed().as_millis() < GRACEFUL_SHUTDOWN_MS as u128 => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                _ => break, // error or timeout → escalate
            }
        }

        // Phase 2: SIGKILL — nothing left to clean up at this point.
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn kill_child(child_opt: &mut Option<Child>) {
    if let Some(ref mut child) = child_opt.take() {
        kill_child_ref(child);
    }
}

/// Spawn a child like spawn_child, but hook up stdout+stderr pumps
/// that write to <launcher_data_dir>/logs/<label>.log. Rotates on
/// each launch (overwrite) so a crash loop can't fill the disk.
///
/// Critical for Windows debugging: tianshu's own log-tee writes to
/// ~/.tianshu/logs/server-*.log, but if the server crashes during
/// its module imports (missing native dep, bad path) the log-tee
/// never gets a chance to install. This gives us a floor-level log.
fn spawn_child_logged(
    node: &PathBuf,
    entry: &PathBuf,
    extra_env: &[(&str, PathBuf)],
    label: &str,
    extra_args: &[String],
) -> Result<Child, String> {
    use std::io::{BufRead, BufReader, Write};

    let log_dir = launcher_data_dir().join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join(format!("{label}.log"));
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .map_err(|e| format!("open {log_path:?}: {e}"))?;

    let mut cmd = Command::new(node);
    cmd.arg(entry);
    for a in extra_args {
        cmd.arg(a);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let settings = load_launcher_settings();
    let proxy = effective_proxy(&settings);
    apply_proxy_env(&mut cmd, &proxy);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: don't flash a console window.
        // CREATE_NEW_PROCESS_GROUP: launcher Ctrl+C doesn't propagate
        // to the sidecar; also makes taskkill /T semantics clean.
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        // setsid: child becomes session leader with pid == pgid, so
        // killpg(pid, SIGKILL) at shutdown fells every descendant
        // (Node's workers, playwright, native binaries) at once.
        // Without this, Quit on macOS leaves Node sidecars owning
        // 3110 across launcher restarts.
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;

    // Windows: assign the child to our process-wide Job Object so
    // the OS tears down the whole tree when the launcher exits
    // (including crashes / taskmgr force-kill, since the kernel
    // owns the lifecycle, not us). The job is created once at
    // startup; see ensure_job_object().
    #[cfg(windows)]
    {
        if let Err(e) = assign_to_launcher_job(&child) {
            eprintln!("[warn] AssignProcessToJobObject failed: {e}");
        }
    }

    // Header so a tail of the file shows the latest boot's args.
    {
        let mut hdr = log_file.try_clone().ok();
        if let Some(ref mut f) = hdr {
            let _ = writeln!(
                f,
                "=== {label} launched node={node:?} entry={entry:?} args={extra_args:?} env={:?} ===",
                extra_env.iter().map(|(k, v)| format!("{k}={v:?}")).collect::<Vec<_>>(),
            );
        }
    }

    if let Some(pipe) = child.stdout.take() {
        let mut sink = log_file.try_clone().map_err(|e| format!("clone: {e}"))?;
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
                let _ = writeln!(sink, "{ts} [INFO] {line}");
            }
        });
    }
    if let Some(pipe) = child.stderr.take() {
        let mut sink = log_file;
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
                let level = if line.contains("error") || line.contains("Error") || line.contains("ERROR") {
                    "ERROR"
                } else {
                    "WARN"
                };
                let _ = writeln!(sink, "{ts} [{level}] {line}");
            }
        });
    }

    Ok(child)
}

/// Build the CLI argv for a bridge profile. Must stay in sync with
/// bridge-desktop's spawn args in its main.rs.
fn bridge_cli_args(profile: &BridgeProfile) -> Vec<String> {
    let mut args: Vec<String> = vec!["--server".into(), profile.server.clone()];
    if !profile.token.is_empty() {
        args.push("--token".into());
        args.push(profile.token.clone());
    }
    if profile.browser {
        if profile.engine == "stealth" {
            args.push("--browser-engine".into());
            args.push("stealth".into());
        }
        if profile.headless {
            args.push("--headless".into());
        }
    } else {
        args.push("--no-browser".into());
    }
    if profile.shell {
        args.push("--shell".into());
    }
    if !profile.device.is_empty() {
        args.push("--device".into());
        args.push(profile.device.clone());
    }
    args
}



#[derive(Serialize, Clone, Debug)]
struct ComponentVersion {
    name: String,
    current: String,
    latest: String,
    update_available: bool,
}

#[derive(Serialize, Clone, Debug)]
struct VersionReport {
    components: Vec<ComponentVersion>,
    any_update: bool,
    /// "stable" or "next" — tells the UI which channel was checked.
    channel: String,
}

fn read_payload_version(app: &tauri::AppHandle, sub: &str, package: &str) -> String {
    let entry = match resource_payload_path(app, sub) {
        Ok(p) => p,
        Err(_) => return "unknown".to_string(),
    };
    let Some(root) = entry.parent() else { return "unknown".to_string() };
    let pkg_json = root.join("node_modules").join(package).join("package.json");
    let Ok(content) = std::fs::read_to_string(&pkg_json) else { return "unknown".to_string() };
    serde_json::from_str::<serde_json::Value>(&content)
        .ok()
        .and_then(|v| v.get("version")?.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn effective_update_channel(settings: &LauncherSettings) -> &str {
    settings.update_channel.as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("stable")
}

async fn fetch_npm_latest(package: &str) -> String {
    let settings = load_launcher_settings();
    let registry = effective_npm_registry(&settings);
    let tag = match effective_update_channel(&settings) {
        "next" => "next",
        _ => "latest",
    };
    let proxy = effective_proxy(&settings);
    let url = format!("{registry}/{package}/{tag}");
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8));
    if let Some(ref p) = proxy {
        if let Ok(px) = reqwest::Proxy::all(p) { builder = builder.proxy(px); }
    }
    let client = builder.build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[update] fetch {url}: {e}");
            return "unknown".to_string();
        }
    };
    if !resp.status().is_success() {
        eprintln!("[update] fetch {url}: HTTP {}", resp.status());
        return "unknown".to_string();
    }
    resp.json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v.get("version")?.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "unknown".to_string())
}

async fn fetch_launcher_latest() -> String {
    let url = "https://api.github.com/repos/tianshu-ai/tianshu-launcher/releases/latest";
    let settings = load_launcher_settings();
    let proxy = effective_proxy(&settings);
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8));
    if let Some(ref p) = proxy {
        if let Ok(px) = reqwest::Proxy::all(p) { builder = builder.proxy(px); }
    }
    let client = builder.build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let resp = match client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "tianshu-launcher")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[update] fetch launcher latest: {e}");
            return "unknown".to_string();
        }
    };
    if !resp.status().is_success() {
        eprintln!("[update] fetch launcher latest: HTTP {}", resp.status());
        return "unknown".to_string();
    }
    resp.json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v.get("tag_name")?.as_str().map(|s| s.trim_start_matches('v').to_string()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn is_update_available(current: &str, latest: &str) -> bool {
    if current == "unknown" || latest == "unknown" || current == latest { return false; }
    // Parse "0.88.0-next.42" → base=[0,88,0], pre_num=Some(42)
    let parse = |v: &str| -> (Vec<u64>, Option<u64>) {
        let (base, pre) = v.split_once('-').map_or((v, ""), |(a, b)| (a, b));
        let nums = base.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect();
        // Extract trailing number from pre-release: "next.42" → 42
        let pre_num = if pre.is_empty() {
            None
        } else {
            pre.rsplit('.').next().and_then(|s| s.parse::<u64>().ok())
        };
        (nums, pre_num)
    };
    let (cur_base, cur_pre) = parse(current);
    let (lat_base, lat_pre) = parse(latest);
    match lat_base.cmp(&cur_base) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            match (cur_pre, lat_pre) {
                // both stable, same base → no update
                (None, None) => false,
                // current is pre, latest is stable → update
                (Some(_), None) => true,
                // current is stable, latest is pre → update available.
                // This only happens on the Next channel (Stable queries
                // npm `latest` which never returns pre-release versions).
                // The next build contains commits beyond the stable release.
                (None, Some(_)) => true,
                // both pre-release → compare pre-release number
                (Some(c), Some(l)) => l > c,
            }
        }
    }
}

#[derive(Serialize, Clone, Debug)]
struct LocalVersions {
    launcher: String,
    tianshu: String,
    bridge: String,
}

#[tauri::command]
fn server_log() -> Result<String, String> {
    // Prefer tianshu's own date-rotated logs over launcher's truncated copy
    let tianshu_log_dir = home_dir().join(".tianshu").join("logs");
    if tianshu_log_dir.is_dir() {
        let mut files: Vec<_> = std::fs::read_dir(&tianshu_log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                if name.starts_with("server-") && name.ends_with(".log") {
                    Some((name, e.path()))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0)); // newest first
        if let Some((_, path)) = files.first() {
            return read_log_tail(&path.file_stem().unwrap_or_default().to_string_lossy());
        }
    }
    read_log_tail("server")
}

#[tauri::command]
fn bridge_log(id: String) -> Result<String, String> {
    let cfg = load_bridge_config();
    let profile = cfg.profiles.iter().find(|p| p.id == id)
        .ok_or_else(|| format!("profile not found: {id}"))?;
    let safe: String = profile.name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    read_log_tail(&format!("bridge-{safe}"))
}

/// List all available log files from ~/.tianshu/logs/ (unified log dir).
#[tauri::command]
fn list_logs() -> Vec<String> {
    let log_dir = home_dir().join(".tianshu").join("logs");
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&log_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".log") {
                    names.push(name.trim_end_matches(".log").to_string());
                }
            }
        }
    }
    names.sort();
    names.reverse(); // newest first
    names
}

/// Read any log file by label (used by log.html switcher).
#[tauri::command]
fn read_log(label: String) -> Result<String, String> {
    read_log_tail(&label)
}

/// Read multiple log files, merged and sorted by line content (timestamps sort naturally).
/// Used for cross-file queries like "all server logs" or "all bridge logs".
#[tauri::command]
fn read_logs_merged(labels: Vec<String>, max_lines: Option<usize>) -> Result<String, String> {
    let max = max_lines.unwrap_or(10_000);
    let log_dir = home_dir().join(".tianshu").join("logs");
    let fallback_dir = launcher_data_dir().join("logs");
    let mut all_lines: Vec<String> = Vec::new();
    for label in &labels {
        let path = log_dir.join(format!("{label}.log"));
        let path = if path.exists() { path } else { fallback_dir.join(format!("{label}.log")) };
        if let Ok(content) = std::fs::read_to_string(&path) {
            all_lines.extend(content.lines().map(|l| l.to_string()));
        }
    }
    // Lines with ISO timestamps sort lexicographically
    all_lines.sort();
    let start = if all_lines.len() > max { all_lines.len() - max } else { 0 };
    Ok(all_lines[start..].join("\n"))
}

fn read_log_tail(label: &str) -> Result<String, String> {
    // Primary: ~/.tianshu/logs/
    let path = home_dir().join(".tianshu").join("logs").join(format!("{label}.log"));
    if path.exists() {
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        let lines: Vec<&str> = content.lines().collect();
        let start = if lines.len() > 5000 { lines.len() - 5000 } else { 0 };
        return Ok(lines[start..].join("\n"));
    }
    // Fallback: launcher's own logs dir
    let fallback = launcher_data_dir().join("logs").join(format!("{label}.log"));
    let content = std::fs::read_to_string(&fallback)
        .map_err(|e| format!("read {}: {e}", fallback.display()))?;
    let lines: Vec<&str> = content.lines().collect();
    let start = if lines.len() > 5000 { lines.len() - 5000 } else { 0 };
    Ok(lines[start..].join("\n"))
}

#[tauri::command]
fn get_versions(app: tauri::AppHandle) -> LocalVersions {
    LocalVersions {
        launcher: env!("CARGO_PKG_VERSION").to_string(),
        tianshu: read_payload_version(&app, "server", "@tianshu-ai/tianshu"),
        bridge: read_payload_version(&app, "bridge", "@tianshu-ai/local-bridge"),
    }
}

#[tauri::command]
async fn check_updates(app: tauri::AppHandle) -> Result<VersionReport, String> {
    let launcher_current = env!("CARGO_PKG_VERSION").to_string();
    let tianshu_current = read_payload_version(&app, "server", "@tianshu-ai/tianshu");
    let bridge_current = read_payload_version(&app, "bridge", "@tianshu-ai/local-bridge");
    let launcher_latest = fetch_launcher_latest().await;
    let tianshu_latest = fetch_npm_latest("@tianshu-ai/tianshu").await;
    let bridge_latest = fetch_npm_latest("@tianshu-ai/local-bridge").await;
    let sidecars_current = sidecars_version_inner();
    let sidecars_latest = fetch_sidecars_latest().await;
    let components = vec![
        ComponentVersion {
            name: "Launcher".to_string(),
            update_available: is_update_available(&launcher_current, &launcher_latest),
            current: launcher_current, latest: launcher_latest,
        },
        ComponentVersion {
            name: "Tianshu Server".to_string(),
            update_available: is_update_available(&tianshu_current, &tianshu_latest),
            current: tianshu_current, latest: tianshu_latest,
        },
        ComponentVersion {
            name: "Local Bridge".to_string(),
            update_available: is_update_available(&bridge_current, &bridge_latest),
            current: bridge_current, latest: bridge_latest,
        },
        ComponentVersion {
            name: "Python Sidecars".to_string(),
            update_available: is_update_available(&sidecars_current, &sidecars_latest),
            current: sidecars_current, latest: sidecars_latest,
        },
    ];
    let any_update = components.iter().any(|c| c.update_available);
    let channel = effective_update_channel(&load_launcher_settings()).to_string();
    Ok(VersionReport { components, any_update, channel })
}

#[tauri::command]
async fn update_payload(app: tauri::AppHandle, state: State<'_, ProcState>, sub: String, package: String) -> Result<(), String> {
    if sub != "server" && sub != "bridge" {
        return Err(format!("unknown payload component: {sub}"));
    }
    let node = node_sidecar_path(&app)?;
    let npm_cli = bundled_npm_cli(&app)?;
    let app2 = app.clone();
    let sub2 = sub.clone();
    let result = tauri::async_runtime::spawn_blocking(move || install_payload_override_cancellable(&sub2, &package, &node, &npm_cli, &app2))
        .await
        .map_err(|e| format!("update_payload join: {e}"))?;
    *state.update_pid.lock().unwrap() = None;
    result?;

    // After a bridge payload update, restart all running bridge profiles
    // so they pick up the new code instead of running stale.
    if sub == "bridge" {
        let running_ids: Vec<String> = state.bridges.lock().unwrap().keys().cloned().collect();
        if !running_ids.is_empty() {
            println!("[launcher] bridge updated, restarting {} running profile(s)", running_ids.len());
            for id in running_ids {
                // stop old
                {
                    let mut bridges = state.bridges.lock().unwrap();
                    if let Some(mut child) = bridges.remove(&id) {
                        kill_child_ref(&mut child);
                    }
                }
                // start new
                let _ = start_bridge_profile(id, app.clone(), app.state());
            }
        }
    }

    // After a server payload update, restart the server so it picks up new code.
    if sub == "server" {
        let server_running = state.server.lock().unwrap().is_some();
        if server_running {
            println!("[launcher] server updated, restarting");
            {
                let mut server = state.server.lock().unwrap();
                kill_child(&mut server);
            }
            // Emit status so UI knows server stopped; auto-start will
            // be triggered by the UI or the user can click Start.
            let _ = app.emit("status-changed", ());
            let _ = start_server(app.clone(), app.state()).await;
        }
    }

    Ok(())
}

#[tauri::command]
fn cancel_update(state: State<ProcState>) -> Result<(), String> {
    let mut guard = state.update_pid.lock().unwrap();
    if let Some(pid) = guard.take() {
        kill_process_tree(pid);
        Ok(())
    } else {
        Err("no update in progress".into())
    }
}

/// Kill a process and its children by PID (best-effort).
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let mut cmd = Command::new("taskkill");
        cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.output();
    }
    #[cfg(unix)]
    {
        unsafe { libc::killpg(pid as i32, libc::SIGKILL); }
        unsafe { libc::kill(pid as i32, libc::SIGKILL); }
    }
}

#[tauri::command]
async fn update_launcher(app: tauri::AppHandle) -> Result<String, String> {
    let settings = load_launcher_settings();
    let mut builder = app.updater_builder();
    if let Some(ref proxy_url) = effective_proxy(&settings) {
        if let Ok(url) = proxy_url.parse::<url::Url>() {
            builder = builder.proxy(url);
        }
    }
    let updater = builder.build().map_err(|e| format!("updater init: {e}"))?;
    let update = updater.check().await.map_err(|e| format!("check: {e}"))?;
    match update {
        Some(up) => {
            let version = up.version.clone();
            println!("[launcher] downloading update v{version}...");
            // Kill all child processes BEFORE the updater restarts us,
            // otherwise they become orphans (updater doesn't go through
            // restart_launcher's cleanup path).
            {
                let state: State<ProcState> = app.state();
                let mut server = state.server.lock().unwrap();
                kill_child(&mut server);
            }
            {
                let state: State<ProcState> = app.state();
                let mut bridges = state.bridges.lock().unwrap();
                for (_, child) in bridges.iter_mut() {
                    kill_child_ref(child);
                }
                bridges.clear();
            }
            {
                let state: State<ProcState> = app.state();
                let mut tts = state.tts.lock().unwrap();
                kill_child(&mut tts);
            }
            {
                let state: State<ProcState> = app.state();
                let mut decision = state.decision.lock().unwrap();
                kill_child(&mut decision);
            }
            up.download_and_install(|_, _| {}, || {}).await.map_err(|e| format!("install: {e}"))?;
            println!("[launcher] update v{version} installed, restart required");
            Ok(format!("Updated to {version}. Restarting..."))
        }
        None => Ok("Already up to date".into()),
    }
}

#[tauri::command]
fn get_launcher_settings() -> LauncherSettings {
    load_launcher_settings()
}

#[tauri::command]
fn set_launcher_settings(settings: LauncherSettings) -> Result<(), String> {
    save_launcher_settings(&settings)
}

/// TTS server status response.
#[derive(Serialize, Clone)]
struct TtsStatus {
    installed: bool,
    running: bool,
    /// Port is listening and server responded to health check.
    ready: bool,
    pid: Option<u32>,
    port: u16,
}

const TTS_PORT: u16 = 50000;

/// Check if TTS server is responding on the health endpoint.
fn tts_health_check() -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], TTS_PORT)),
        std::time::Duration::from_millis(500),
    ).is_ok()
}

#[tauri::command]
fn tts_status(state: State<ProcState>) -> TtsStatus {
    let venv_py = if cfg!(windows) {
        home_dir().join(".tianshu").join("qwen-tts-venv").join("Scripts").join("python.exe")
    } else {
        home_dir().join(".tianshu").join("qwen-tts-venv").join("bin").join("python")
    };
    let installed = venv_py.exists();
    let mut child_guard = state.tts.lock().unwrap();
    // Check if the child is still alive via try_wait (cross-platform).
    let running = match child_guard.as_mut() {
        Some(c) => match c.try_wait() {
            Ok(None) => true,   // still running
            _ => false,         // exited or error
        },
        None => false,
    };
    if !running {
        // Clean up dead child
        if child_guard.is_some() {
            let _ = child_guard.take();
        }
    }
    let pid = if running { child_guard.as_ref().map(|c| c.id()) } else { None };
    let ready = running && tts_health_check();
    TtsStatus { installed, running, ready, pid, port: TTS_PORT }
}

#[tauri::command]
async fn install_tts(app: tauri::AppHandle) -> Result<String, String> {
    let _scripts = tts_scripts_dir(&app)?;
    install_tts_native()
}

// ---- Standalone Python download + TTS install ----

/// Standalone Python version and release tag from astral-sh/python-build-standalone.
const PYTHON_VERSION: &str = "3.12.15";
const PYTHON_BUILD_TAG: &str = "20261003";

/// Effective pip index URL from settings.
fn effective_pip_index(settings: &LauncherSettings) -> Option<String> {
    settings.pip_index.as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().trim_end_matches('/').to_string())
}

/// Effective python mirror base URL from settings.
fn effective_python_mirror(settings: &LauncherSettings) -> Option<String> {
    settings.python_mirror.as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().trim_end_matches('/').to_string())
}

/// Platform-specific download URLs for standalone Python.
/// Returns (primary_url, fallback_url) — if mirror configured, try that first.
fn standalone_python_urls() -> Result<(String, String), String> {
    let triple = if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else if cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") {
        "x86_64-apple-darwin"
    } else if cfg!(target_os = "windows") && cfg!(target_arch = "x86_64") {
        "x86_64-pc-windows-msvc"
    } else if cfg!(target_os = "windows") && cfg!(target_arch = "aarch64") {
        "aarch64-pc-windows-msvc"
    } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(target_os = "linux") && cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu"
    } else {
        return Err("Unsupported platform for standalone Python".into());
    };
    let filename_encoded = format!(
        "cpython-{ver}%2B{tag}-{triple}-install_only.tar.gz",
        ver = PYTHON_VERSION, tag = PYTHON_BUILD_TAG, triple = triple
    );
    let filename_plain = format!(
        "cpython-{ver}+{tag}-{triple}-install_only.tar.gz",
        ver = PYTHON_VERSION, tag = PYTHON_BUILD_TAG, triple = triple
    );
    let settings = load_launcher_settings();
    let primary = if let Some(base) = effective_python_mirror(&settings) {
        // User-configured mirror
        format!("{base}/{tag}/{filename_encoded}", tag = PYTHON_BUILD_TAG)
    } else {
        // Default: aliyun mirror (fast in China, works globally)
        format!(
            "https://mirrors.aliyun.com/github/releases/astral-sh/python-build-standalone/{tag}/{filename}",
            tag = PYTHON_BUILD_TAG, filename = filename_encoded
        )
    };
    let fallback = format!(
        "https://github.com/astral-sh/python-build-standalone/releases/download/{tag}/{filename}",
        tag = PYTHON_BUILD_TAG, filename = filename_plain
    );
    Ok((primary, fallback))
}

/// Directory where standalone Python is installed.
fn bundled_python_dir() -> PathBuf {
    home_dir().join(".tianshu").join("python")
}

/// Path to the bundled Python binary.
fn bundled_python_bin() -> PathBuf {
    let base = bundled_python_dir();
    if cfg!(windows) {
        base.join("python").join("python.exe")
    } else {
        base.join("python").join("bin").join("python3")
    }
}

/// Download and extract standalone Python if not already present.
/// Download a file with fallback: try primary URL first, then fallback.
fn download_file(primary: &str, fallback: &str, dest: &std::path::Path) -> Result<(), String> {
    let settings = load_launcher_settings();
    let proxy = effective_proxy(&settings);
    for (i, url) in [primary, fallback].iter().enumerate() {
        println!("[tts] downloading from {} ...", url);
        let ok = if cfg!(windows) {
            let mut ps_cmd = format!("[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; ");
            if let Some(ref p) = proxy {
                ps_cmd.push_str(&format!("$proxy = New-Object System.Net.WebProxy('{}'); ", p));
                ps_cmd.push_str("$proxy.BypassProxyOnLocal = $true; ");
            }
            ps_cmd.push_str(&format!("Invoke-WebRequest -Uri '{}' -OutFile '{}' -TimeoutSec 60", url, dest.display()));
            if proxy.is_some() {
                ps_cmd.push_str(" -Proxy $proxy");
            }
            Command::new("powershell")
                .args(["-NoProfile", "-Command", &ps_cmd])
                .output()
                .map_or(false, |o| o.status.success())
        } else {
            let mut cmd = Command::new("curl");
            cmd.args(["-fSL", "--connect-timeout", "15", "--retry", "2", "-o"])
                .arg(dest)
                .arg(url);
            if let Some(ref p) = proxy {
                cmd.args(["--proxy", p]);
            }
            cmd.output()
                .map_or(false, |o| o.status.success())
        };
        if ok && dest.exists() && std::fs::metadata(dest).map_or(0, |m| m.len()) > 1000 {
            println!("[tts] download complete");
            return Ok(());
        }
        let _ = std::fs::remove_file(dest);
        if i == 0 {
            println!("[tts] primary download failed, trying fallback ...");
        }
    }
    Err(format!("Download failed from both:\n  {primary}\n  {fallback}"))
}

fn ensure_standalone_python() -> Result<PathBuf, String> {
    let python_bin = bundled_python_bin();
    if python_bin.exists() {
        println!("[tts] standalone Python already at {python_bin:?}");
        return Ok(python_bin);
    }

    let (primary, fallback) = standalone_python_urls()?;
    let dest_dir = bundled_python_dir();
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("mkdir {dest_dir:?}: {e}"))?;

    let tarball = dest_dir.join("python.tar.gz");
    download_file(&primary, &fallback, &tarball)?;

    println!("[tts] extracting ...");
    let out = Command::new("tar")
        .args(["-xzf"])
        .arg(&tarball)
        .arg("-C")
        .arg(&dest_dir)
        .output()
        .map_err(|e| format!("extract: {e}"))?;
    if !out.status.success() {
        return Err(format!("extract failed: {}", String::from_utf8_lossy(&out.stderr)));
    }

    let _ = std::fs::remove_file(&tarball);

    if python_bin.exists() {
        println!("[tts] standalone Python ready at {python_bin:?}");
        Ok(python_bin)
    } else {
        Err(format!("Python binary not found after extraction at {python_bin:?}"))
    }
}

/// Cross-platform TTS install: download standalone Python, create venv, pip install deps.
fn install_tts_native() -> Result<String, String> {
    let install_log = home_dir().join(".tianshu").join("tts-install.log");
    // Truncate previous log
    let _ = std::fs::create_dir_all(home_dir().join(".tianshu"));
    let _ = std::fs::write(&install_log, "");
    let log_append = |msg: &str| {
        let _ = std::fs::OpenOptions::new().create(true).append(true)
            .open(&install_log).and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "{msg}")
            });
        println!("{msg}");
    };

    // Step 1: Ensure standalone Python is available
    log_append("[tts] ensuring standalone Python ...");
    let python = ensure_standalone_python().map_err(|e| {
        log_append(&format!("[tts] Python setup failed: {e}"));
        e
    })?;
    log_append(&format!("[tts] Python: {python:?}"));

    // Step 2: Create venv
    let venv_dir = home_dir().join(".tianshu").join("qwen-tts-venv");
    let (_venv_py, pip) = if cfg!(windows) {
        (venv_dir.join("Scripts").join("python.exe"), venv_dir.join("Scripts").join("pip.exe"))
    } else {
        (venv_dir.join("bin").join("python"), venv_dir.join("bin").join("pip"))
    };

    // Always recreate venv to ensure it uses the correct Python and is clean.
    // --clear wipes an existing venv before recreating.
    log_append(&format!("[tts] creating venv at {venv_dir:?} ..."));
    let out = Command::new(&python)
        .args(["-m", "venv", "--clear"])
        .arg(&venv_dir)
        .output()
        .map_err(|e| {
            let msg = format!("create venv: {e}");
            log_append(&msg);
            msg
        })?;
    if !out.status.success() {
        let msg = format!("venv creation failed: {}", String::from_utf8_lossy(&out.stderr));
        log_append(&msg);
        return Err(msg);
    }

    // Step 3: pip install dependencies
    log_append("[tts] installing dependencies ...");
    let _ = run_cmd(&pip, &["install", "--upgrade", "pip"]);

    let is_mac_arm = cfg!(target_os = "macos") && cfg!(target_arch = "aarch64");
    let has_nvidia = Command::new("nvidia-smi").output().map_or(false, |o| o.status.success());
    let settings = load_launcher_settings();

    // Helper to run pip install with optional index and CREATE_NO_WINDOW on Windows.
    let proxy = effective_proxy(&settings);
    let pip_install = |args: &[&str], index_url: Option<&str>| -> Result<(), String> {
        log_append(&format!("[tts] pip install {}", args.join(" ")));
        let mut cmd = Command::new(&pip);
        cmd.arg("install");
        if let Some(idx) = index_url {
            cmd.args(["-i", idx]);
        } else if let Some(idx) = effective_pip_index(&settings) {
            cmd.args(["-i", &idx]);
        }
        cmd.args(args);
        apply_proxy_env(&mut cmd, &proxy);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output().map_err(|e| {
            let msg = format!("pip install spawn: {e}");
            log_append(&msg);
            msg
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let msg = format!("pip install failed:\n{stderr}\n{stdout}");
            log_append(&msg);
            return Err(msg);
        }
        log_append("[tts] pip install ok");
        Ok(())
    };

    let backend_label;
    let common_deps = ["soundfile", "numpy", "fastapi", "uvicorn", "python-multipart"];

    if is_mac_arm {
        backend_label = "mlx (Apple Silicon)";
        pip_install(&["mlx", "mlx-audio", "sounddevice", "soundfile", "numpy",
                      "fastapi", "uvicorn", "python-multipart"], None)?;
    } else if has_nvidia {
        backend_label = "faster-qwen3-tts (CUDA)";
        // Step 1: Install CUDA-enabled PyTorch first
        log_append("[tts] installing CUDA PyTorch ...");
        pip_install(&["torch", "torchaudio"], Some("https://download.pytorch.org/whl/cu124"))?;
        // Step 2: Install faster-qwen3-tts (torch already satisfied → won't pull CPU version)
        log_append("[tts] installing TTS backends ...");
        let mut deps: Vec<&str> = vec!["faster-qwen3-tts"];
        deps.extend_from_slice(&common_deps);
        pip_install(&deps, None)?;
    } else {
        backend_label = "qwen-tts (CPU)";
        let mut deps: Vec<&str> = vec!["qwen-tts"];
        deps.extend_from_slice(&common_deps);
        pip_install(&deps, None)?;
    };

    log_append(&format!("[tts] install complete (backend: {backend_label})"));
    Ok(format!("Installation complete ({backend_label}).\nVenv: {venv_dir:?}\nLog: {install_log:?}"))
}

/// Helper: run a command and return stdout, ignoring errors.
fn run_cmd(program: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[tauri::command]
async fn start_tts(app: tauri::AppHandle, state: State<'_, ProcState>) -> Result<TtsStatus, String> {
    // Kill existing if any
    {
        let mut tts = state.tts.lock().unwrap();
        if let Some(mut child) = tts.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    let scripts = tts_scripts_dir(&app)?;
    let server_py = scripts.join("server.py");
    if !server_py.exists() {
        return Err("server.py not found. Install TTS first.".into());
    }
    let venv_python = if cfg!(windows) {
        home_dir().join(".tianshu").join("qwen-tts-venv").join("Scripts").join("python.exe")
    } else {
        home_dir().join(".tianshu").join("qwen-tts-venv").join("bin").join("python")
    };
    if !venv_python.exists() {
        return Err("TTS not installed. Click \"Install\" first.".into());
    }
    // Log file for TTS server output — readable from UI for diagnostics.
    let log_path = home_dir().join(".tianshu").join("qwen-tts-server.log");
    let log_file = std::fs::File::create(&log_path)
        .map_err(|e| format!("create log file: {e}"))?;
    let log_err = log_file.try_clone()
        .map_err(|e| format!("clone log file: {e}"))?;

    println!("[tts] starting server on port {TTS_PORT}, log: {log_path:?}");
    let mut cmd = Command::new(&venv_python);
    cmd.arg(&server_py)
        .args(["--port", &TTS_PORT.to_string(), "--voice", "yujie"])
        .stdout(log_file)
        .stderr(log_err)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()
        .map_err(|e| format!("spawn TTS server: {e}"))?;
    let pid = child.id();
    println!("[tts] spawned pid={pid}");

    // Wait a few seconds and check if the process is still alive.
    std::thread::sleep(std::time::Duration::from_secs(3));
    match child.try_wait() {
        Ok(Some(exit)) => {
            // Process already exited — read log file for the error
            let log_content = std::fs::read_to_string(&log_path).unwrap_or_default();
            // Take last 2000 chars to avoid huge messages
            let tail: String = log_content.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
            Err(format!("TTS server exited immediately (code: {exit}).\n{tail}"))
        }
        Ok(None) => {
            // Still running — good
            let mut tts = state.tts.lock().unwrap();
            *tts = Some(child);
            Ok(TtsStatus { installed: true, running: true, ready: false, pid: Some(pid), port: TTS_PORT })
        }
        Err(e) => {
            Err(format!("Failed to check TTS process status: {e}"))
        }
    }
}

#[tauri::command]
fn stop_tts(state: State<ProcState>) -> TtsStatus {
    let mut tts = state.tts.lock().unwrap();
    if let Some(mut child) = tts.take() {
        println!("[tts] stopping pid={}", child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
    let venv = home_dir().join(".tianshu").join("qwen-tts-venv").join("bin").join("python");
    TtsStatus { installed: venv.exists(), running: false, ready: false, pid: None, port: TTS_PORT }
}

#[tauri::command]
fn tts_log() -> String {
    let log_path = home_dir().join(".tianshu").join("qwen-tts-server.log");
    std::fs::read_to_string(&log_path).unwrap_or_else(|_| "No log file found.".into())
}

#[tauri::command]
fn tts_install_log() -> String {
    let log_path = home_dir().join(".tianshu").join("tts-install.log");
    std::fs::read_to_string(&log_path).unwrap_or_else(|_| "No install log found.".into())
}

// ─── Decision Model sidecar (Clef/Laya) ────────────────────────

const DECISION_PORT: u16 = 8710;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DecisionStatus {
    installed: bool,
    running: bool,
    ready: bool,
    pid: Option<u32>,
    port: u16,
}

fn decision_health_check() -> bool {
    // HTTP GET /health — returns true only when the model is fully loaded
    // and the server responds with 200. TCP-only check would return true
    // while the model is still loading, causing status flicker.
    Command::new("curl")
        .args(["-sf", "--max-time", "2", &format!("http://127.0.0.1:{DECISION_PORT}/health")])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// python-sidecars repo location.
fn sidecars_dir() -> PathBuf {
    home_dir().join(".tianshu").join("python-sidecars")
}

/// Decision venv python binary.
fn decision_venv_python() -> PathBuf {
    let venv = home_dir().join(".tianshu").join("clef-decision-venv");
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

#[tauri::command]
fn decision_status(state: State<ProcState>) -> DecisionStatus {
    let installed = decision_venv_python().exists();
    let mut child_guard = state.decision.lock().unwrap();
    let running = match child_guard.as_mut() {
        Some(c) => match c.try_wait() {
            Ok(None) => true,
            _ => false,
        },
        None => false,
    };
    if !running {
        if child_guard.is_some() {
            let _ = child_guard.take();
        }
    }
    let pid = if running { child_guard.as_ref().map(|c| c.id()) } else { None };
    let ready = running && decision_health_check();
    DecisionStatus { installed, running, ready, pid, port: DECISION_PORT }
}

/// Clone or update python-sidecars repo, then run decision/install.sh.
#[tauri::command]
async fn install_decision() -> Result<String, String> {
    let dir = sidecars_dir();
    let install_sh = dir.join("decision").join("install.sh");
    if !install_sh.exists() {
        return Err("Python Sidecars not downloaded yet. Go to Settings → Update Sidecars first.".into());
    }
    let log_path = home_dir().join(".tianshu").join("decision-install.log");
    let log_file = std::fs::File::create(&log_path)
        .map_err(|e| format!("create log: {e}"))?;
    let log_err = log_file.try_clone().map_err(|e| format!("clone log: {e}"))?;

    println!("[decision] running install.sh (venv + model download)...");
    let model_dir = home_dir().join(".tianshu").join("models");
    let status = Command::new("bash")
        .arg(&install_sh)
        .env("PYTHONUNBUFFERED", "1")
        .env("CLEF_MODEL_DIR", &model_dir)
        .stdout(log_file)
        .stderr(log_err)
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("bash install.sh: {e}"))?;
    if !status.success() {
        let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
        let tail: String = tail.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("install.sh failed (exit {status}).\n{tail}"));
    }
    Ok("Decision model installed successfully.".into())
}

#[tauri::command]
async fn start_decision(state: State<'_, ProcState>) -> Result<DecisionStatus, String> {
    {
        let mut d = state.decision.lock().unwrap();
        if let Some(mut child) = d.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    // Check if something is already listening on the decision port
    if std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], DECISION_PORT)),
        std::time::Duration::from_millis(500),
    ).is_ok() {
        println!("[decision] port {DECISION_PORT} already in use — reusing existing server");
        return Ok(DecisionStatus { installed: true, running: true, ready: true, pid: None, port: DECISION_PORT });
    }
    let venv_python = decision_venv_python();
    if !venv_python.exists() {
        return Err("Decision model not installed. Click Install first.".into());
    }
    let server_py = sidecars_dir().join("decision").join("server.py");
    if !server_py.exists() {
        return Err("server.py not found. Run Install first.".into());
    }
    let log_path = home_dir().join(".tianshu").join("clef-decision-server.log");
    let log_file = std::fs::File::create(&log_path)
        .map_err(|e| format!("create log: {e}"))?;
    let log_err = log_file.try_clone().map_err(|e| format!("clone log: {e}"))?;

    println!("[decision] starting server on port {DECISION_PORT}");
    // Model cache: ~/.tianshu/models/ (ModelScope adds models/ subdir).
    let model_dir = home_dir().join(".tianshu").join("models");
    let mut cmd = Command::new(&venv_python);
    cmd.arg(&server_py)
        .args(["--port", &DECISION_PORT.to_string()])
        .env("CLEF_MODEL_DIR", &model_dir)
        .stdout(log_file)
        .stderr(log_err)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()
        .map_err(|e| format!("spawn decision server: {e}"))?;
    let pid = child.id();
    println!("[decision] spawned pid={pid}");

    std::thread::sleep(std::time::Duration::from_secs(3));
    match child.try_wait() {
        Ok(Some(exit)) => {
            let log_content = std::fs::read_to_string(&log_path).unwrap_or_default();
            let tail: String = log_content.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
            Err(format!("Decision server exited immediately (code: {exit}).\n{tail}"))
        }
        Ok(None) => {
            let mut d = state.decision.lock().unwrap();
            *d = Some(child);
            Ok(DecisionStatus { installed: true, running: true, ready: false, pid: Some(pid), port: DECISION_PORT })
        }
        Err(e) => Err(format!("Failed to check process status: {e}")),
    }
}

#[tauri::command]
fn stop_decision(state: State<ProcState>) -> DecisionStatus {
    let mut d = state.decision.lock().unwrap();
    if let Some(mut child) = d.take() {
        println!("[decision] stopping pid={}", child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
    DecisionStatus { installed: decision_venv_python().exists(), running: false, ready: false, pid: None, port: DECISION_PORT }
}

#[tauri::command]
fn decision_log() -> String {
    let log_path = home_dir().join(".tianshu").join("clef-decision-server.log");
    std::fs::read_to_string(&log_path).unwrap_or_else(|_| "No log file found.".into())
}

/// Read local sidecars version (non-tauri-command helper).
fn sidecars_version_inner() -> String {
    let version_file = sidecars_dir().join("version.json");
    match std::fs::read_to_string(&version_file) {
        Ok(content) => {
            content.split("\"version\":").nth(1)
                .and_then(|s| s.split('"').nth(1))
                .unwrap_or("unknown")
                .to_string()
        }
        Err(_) => "not installed".into(),
    }
}

/// Fetch latest python-sidecars release version from GitHub.
async fn fetch_sidecars_latest() -> String {
    let url = format!("https://api.github.com/repos/{SIDECARS_REPO}/releases/latest");
    match Command::new("curl")
        .args(["-sfL", "--max-time", "10", "-H", "Accept: application/vnd.github+json", &url])
        .output()
    {
        Ok(out) => {
            let body = String::from_utf8_lossy(&out.stdout);
            body.split("\"tag_name\":").nth(1)
                .and_then(|s| s.split('"').nth(1))
                .map(|t| t.trim_start_matches('v').to_string())
                .unwrap_or_else(|| "unknown".into())
        }
        Err(_) => "unknown".into(),
    }
}

#[tauri::command]
fn sidecars_version() -> String {
    let version_file = sidecars_dir().join("version.json");
    match std::fs::read_to_string(&version_file) {
        Ok(content) => {
            // Simple parse: {"version": "0.1.0"}
            content.split("\"version\":").nth(1)
                .and_then(|s| s.split('"').nth(1))
                .unwrap_or("unknown")
                .to_string()
        }
        Err(_) => "not installed".into(),
    }
}

#[tauri::command]
fn decision_install_log() -> String {
    let log_path = home_dir().join(".tianshu").join("decision-install.log");
    std::fs::read_to_string(&log_path).unwrap_or_else(|_| "No install log found.".into())
}

const SIDECARS_REPO: &str = "tianshu-ai/python-sidecars";

/// Download/update python-sidecars from GitHub Release.
#[tauri::command]
async fn update_sidecars() -> Result<String, String> {
    let dir = sidecars_dir();
    std::fs::create_dir_all(&dir).ok();

    // Fetch latest release tag from GitHub API
    println!("[sidecars] checking latest release...");
    let api_url = format!("https://api.github.com/repos/{SIDECARS_REPO}/releases/latest");
    let out = Command::new("curl")
        .args(["-sL", "-H", "Accept: application/vnd.github+json", &api_url])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    let body = String::from_utf8_lossy(&out.stdout);
    // Parse tag_name from JSON (simple extraction without serde_json dependency)
    let tag = body.split("\"tag_name\":").nth(1)
        .and_then(|s| s.split('"').nth(1))
        .ok_or_else(|| format!("Failed to parse release info. Response: {}", &body[..body.len().min(200)]))?
        .to_string();
    println!("[sidecars] latest release: {tag}");

    // Check current version
    let version_file = dir.join("version.json");
    if version_file.exists() {
        let current = std::fs::read_to_string(&version_file).unwrap_or_default();
        let current_ver = current.split("\"version\":").nth(1)
            .and_then(|s| s.split('"').nth(1))
            .unwrap_or("");
        if format!("v{current_ver}") == tag {
            return Ok(format!("Already up to date ({tag})."));
        }
    }

    // Download tarball
    let tarball_url = format!("https://github.com/{SIDECARS_REPO}/releases/download/{tag}/python-sidecars-{tag}.tar.gz");
    let tmp = dir.join(".download.tar.gz");
    println!("[sidecars] downloading {tarball_url}...");
    let dl = Command::new("curl")
        .args(["-sL", "-o"])
        .arg(&tmp)
        .arg(&tarball_url)
        .output()
        .map_err(|e| format!("download: {e}"))?;
    if !dl.status.success() {
        return Err(format!("Download failed: {}", String::from_utf8_lossy(&dl.stderr)));
    }

    // Extract (overwrites existing scripts, preserves venvs/models outside)
    println!("[sidecars] extracting to {dir:?}...");
    let extract = Command::new("tar")
        .args(["xzf"])
        .arg(&tmp)
        .arg("-C")
        .arg(&dir)
        .output()
        .map_err(|e| format!("extract: {e}"))?;
    if !extract.status.success() {
        return Err(format!("Extract failed: {}", String::from_utf8_lossy(&extract.stderr)));
    }
    let _ = std::fs::remove_file(&tmp);

    println!("[sidecars] updated to {tag}");
    Ok(format!("Updated to {tag}."))
}

/// Locate the bundled npm-cli.js shipped in resources/npm/.
fn bundled_npm_cli(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    // Bundled: resources/npm/bin/npm-cli.js
    let res = strip_unc_prefix(app
        .path()
        .resource_dir()
        .map_err(|e| format!("resource_dir: {e}"))?);
    let cli = res.join("resources").join("npm").join("bin").join("npm-cli.js");
    if cli.exists() {
        return Ok(cli);
    }
    // Dev mode: src-tauri/resources/npm/bin/npm-cli.js
    let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");
    if dev.exists() {
        return Ok(dev);
    }
    Err("bundled npm-cli.js not found in resources/npm/bin/".into())
}

/// Locate npm on the system. Tauri-packaged .exe doesn't inherit the
/// user's shell PATH, so `Command::new("npm")` fails on Windows where
/// npm lives in `C:\Program Files\nodejs\` or `%APPDATA%\npm` — neither
/// of which is on the process's PATH.
///
/// Strategy: try the bare name first (works when PATH is inherited,
/// e.g. `npm run dev`), then probe well-known locations.
#[allow(dead_code)] // Kept as fallback if bundled npm is unavailable.
fn find_npm() -> Result<PathBuf, String> {
    // 1. If npm is on PATH, use it (covers dev mode + Unix + nvm).
    let bare = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let mut where_cmd = Command::new(if cfg!(windows) { "where" } else { "which" });
    where_cmd.arg(bare);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        where_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(output) = where_cmd.output()
    {
        if output.status.success() {
            let found = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !found.is_empty() {
                return Ok(PathBuf::from(found));
            }
        }
    }

    // 2. Windows well-known paths.
    #[cfg(windows)]
    {
        let candidates: Vec<PathBuf> = [
            std::env::var("ProgramFiles").ok().map(|p| PathBuf::from(p).join("nodejs").join("npm.cmd")),
            std::env::var("APPDATA").ok().map(|p| PathBuf::from(p).join("npm").join("npm.cmd")),
            Some(PathBuf::from(r"C:\Program Files\nodejs\npm.cmd")),
        ]
        .into_iter()
        .flatten()
        .collect();
        for c in &candidates {
            if c.exists() {
                return Ok(c.clone());
            }
        }
    }

    // 3. macOS / Linux: nvm, homebrew, system.
    #[cfg(unix)]
    {
        let home = home_dir();
        let candidates = [
            home.join(".nvm/versions/node"),  // nvm: pick latest
            PathBuf::from("/opt/homebrew/bin/npm"),
            PathBuf::from("/usr/local/bin/npm"),
            PathBuf::from("/usr/bin/npm"),
        ];
        // nvm: find the newest installed version's npm
        if candidates[0].is_dir() {
            if let Ok(entries) = std::fs::read_dir(&candidates[0]) {
                let mut versions: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.path().join("bin/npm"))
                    .filter(|p| p.exists())
                    .collect();
                versions.sort();
                if let Some(latest) = versions.pop() {
                    return Ok(latest);
                }
            }
        }
        for c in &candidates[1..] {
            if c.exists() {
                return Ok(c.clone());
            }
        }
    }

    Err("npm not found: not on PATH and not in well-known locations. Install Node.js or add npm to PATH.".into())
}

#[allow(dead_code)] // retained as non-cancellable fallback
fn install_payload_override(sub: &str, package: &str, node: &Path, npm_cli: &Path) -> Result<(), String> {
    let override_dir = payload_override_dir(sub);
    let tmp = override_dir.with_file_name(format!("{sub}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("mkdir tmp: {e}"))?;
    std::fs::write(tmp.join("package.json"), serde_json::json!({"name":"x","private":true}).to_string())
        .map_err(|e| format!("write package.json: {e}"))?;

    // Use the bundled node + npm-cli.js. This way the launcher doesn't
    // need a system npm at all — the node sidecar already ships a full
    // npm distribution in resources/npm/.
    // Also inject node's parent dir into PATH so any lifecycle scripts
    // that use `#!/usr/bin/env node` resolve correctly.
    let enriched_path = {
        let sys_path = std::env::var("PATH").unwrap_or_default();
        match node.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                let sep = if cfg!(windows) { ";" } else { ":" };
                format!("{}{sep}{sys_path}", dir.display())
            }
            _ => sys_path,
        }
    };
    let settings = load_launcher_settings();
    let registry = effective_npm_registry(&settings);
    let install_tag = match effective_update_channel(&settings) {
        "next" => "next",
        _ => "latest",
    };
    let proxy = effective_proxy(&settings);
    let mut cmd = Command::new(node);
    cmd.arg(npm_cli)
        .args(["install", "--omit=dev", "--no-audit", "--no-fund", "--legacy-peer-deps",
               &format!("--registry={registry}"), &format!("{package}@{install_tag}")])
        .current_dir(&tmp)
        .env("PATH", &enriched_path);
    apply_proxy_env(&mut cmd, &proxy);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output()
        .map_err(|e| format!("npm install via bundled node: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("npm install failed: {}", String::from_utf8_lossy(&out.stderr)));
    }

    let pkg_dir = tmp.join("node_modules").join(package);
    if !pkg_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("installed package not found at {pkg_dir:?}"));
    }

    let bin_rel = if sub == "server" {
        pkg_dir.join("packages/server/dist/index.js")
    } else {
        let pkg_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(pkg_dir.join("package.json")).unwrap_or_default()
        ).unwrap_or(serde_json::Value::Null);
        let bin = pkg_json.get("bin").and_then(|b| match b {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Object(m) => m.values().next().and_then(|v| v.as_str().map(|s| s.to_string())),
            _ => None,
        }).unwrap_or_else(|| "dist/index.js".to_string());
        pkg_dir.join(&bin)
    };
    if !bin_rel.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("entry not found: {bin_rel:?}"));
    }

    let rel = bin_rel.strip_prefix(&tmp).map_err(|e| format!("strip_prefix: {e}"))?;
    let shim = format!("import \"./{}\";\n", rel.to_string_lossy().replace('\\', "/"));
    std::fs::write(tmp.join("index.js"), shim).map_err(|e| format!("write shim: {e}"))?;
    std::fs::write(
        tmp.join("package.json"),
        serde_json::json!({"name": format!("tianshu-{sub}-override"), "private": true, "type": "module"}).to_string(),
    ).map_err(|e| format!("write override package.json: {e}"))?;

    if override_dir.exists() {
        let backup = override_dir.with_file_name(format!("{sub}.old.{}", std::process::id()));
        std::fs::rename(&override_dir, &backup).map_err(|e| format!("backup rename: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, &override_dir) {
            let _ = std::fs::rename(&backup, &override_dir);
            return Err(format!("swap rename: {e}"));
        }
        let _ = std::fs::remove_dir_all(&backup);
    } else {
        if let Some(parent) = override_dir.parent() { let _ = std::fs::create_dir_all(parent); }
        std::fs::rename(&tmp, &override_dir).map_err(|e| format!("swap rename: {e}"))?;
    }
    Ok(())
}

/// Same as `install_payload_override` but stores the child PID in
/// `ProcState.update_pid` so `cancel_update` can kill it mid-flight.
fn install_payload_override_cancellable(sub: &str, package: &str, node: &Path, npm_cli: &Path, app: &tauri::AppHandle) -> Result<(), String> {
    let override_dir = payload_override_dir(sub);
    let tmp = override_dir.with_file_name(format!("{sub}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("mkdir tmp: {e}"))?;
    std::fs::write(tmp.join("package.json"), serde_json::json!({"name":"x","private":true}).to_string())
        .map_err(|e| format!("write package.json: {e}"))?;

    let enriched_path = {
        let sys_path = std::env::var("PATH").unwrap_or_default();
        match node.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                let sep = if cfg!(windows) { ";" } else { ":" };
                format!("{}{sep}{sys_path}", dir.display())
            }
            _ => sys_path,
        }
    };
    let settings = load_launcher_settings();
    let registry = effective_npm_registry(&settings);
    let install_tag = match effective_update_channel(&settings) {
        "next" => "next",
        _ => "latest",
    };
    let proxy = effective_proxy(&settings);
    let mut cmd = Command::new(node);
    cmd.arg(npm_cli)
        .args(["install", "--omit=dev", "--no-audit", "--no-fund", "--legacy-peer-deps",
               &format!("--registry={registry}"), &format!("{package}@{install_tag}")])
        .current_dir(&tmp)
        .env("PATH", &enriched_path)
        .stderr(Stdio::piped());
    apply_proxy_env(&mut cmd, &proxy);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Start in its own process group so killpg kills all descendants.
        unsafe { cmd.pre_exec(|| { libc::setpgid(0, 0); Ok(()) }); }
    }
    let mut child = cmd.spawn()
        .map_err(|e| format!("npm install spawn: {e}"))?;

    // Store PID so cancel_update can kill it.
    let pid = child.id();
    {
        let state: State<ProcState> = app.state();
        *state.update_pid.lock().unwrap() = Some(pid);
    }

    let status = child.wait().map_err(|e| format!("npm install wait: {e}"))?;

    // Clear PID.
    {
        let state: State<ProcState> = app.state();
        *state.update_pid.lock().unwrap() = None;
    }

    if !status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        // If the PID was cleared by cancel_update, this is a user-initiated cancellation.
        let was_cancelled = {
            let state: State<ProcState> = app.state();
            let x = state.update_pid.lock().unwrap().is_none(); x
        };
        if was_cancelled {
            return Err("Cancelled".into());
        }
        let stderr = child.stderr.take().map(|mut s| {
            let mut buf = String::new();
            use std::io::Read;
            let _ = s.read_to_string(&mut buf);
            buf
        }).unwrap_or_default();
        return Err(format!("npm install failed (exit {}): {}", status, stderr.trim()));
    }

    // Post-install: same logic as install_payload_override.
    let pkg_dir = tmp.join("node_modules").join(package);
    if !pkg_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("installed package not found at {pkg_dir:?}"));
    }

    let bin_rel = if sub == "server" {
        pkg_dir.join("packages/server/dist/index.js")
    } else {
        let pkg_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(pkg_dir.join("package.json")).unwrap_or_default()
        ).unwrap_or(serde_json::Value::Null);
        let bin = pkg_json.get("bin").and_then(|b| match b {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Object(m) => m.values().next().and_then(|v| v.as_str().map(|s| s.to_string())),
            _ => None,
        }).unwrap_or_else(|| "dist/index.js".to_string());
        pkg_dir.join(&bin)
    };
    if !bin_rel.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("entry not found: {bin_rel:?}"));
    }

    let rel = bin_rel.strip_prefix(&tmp).map_err(|e| format!("strip_prefix: {e}"))?;
    let shim = format!("import \"./{}\";
", rel.to_string_lossy().replace('\\', "/"));
    std::fs::write(tmp.join("index.js"), shim).map_err(|e| format!("write shim: {e}"))?;
    std::fs::write(
        tmp.join("package.json"),
        serde_json::json!({"name": format!("tianshu-{sub}-override"), "private": true, "type": "module"}).to_string(),
    ).map_err(|e| format!("write override package.json: {e}"))?;

    if override_dir.exists() {
        let backup = override_dir.with_file_name(format!("{sub}.old.{}", std::process::id()));
        std::fs::rename(&override_dir, &backup).map_err(|e| format!("backup rename: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, &override_dir) {
            let _ = std::fs::rename(&backup, &override_dir);
            return Err(format!("swap rename: {e}"));
        }
        let _ = std::fs::remove_dir_all(&backup);
    } else {
        if let Some(parent) = override_dir.parent() { let _ = std::fs::create_dir_all(parent); }
        std::fs::rename(&tmp, &override_dir).map_err(|e| format!("swap rename: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
fn restart_launcher(app: tauri::AppHandle, state: State<ProcState>) {
    // Mirror the tray's Quit handler: kill server + every bridge child
    // before exiting so a stale shim doesn't survive to squat on 3110.
    {
        let mut server = state.server.lock().unwrap();
        kill_child(&mut server);
    }
    {
        let mut bridges = state.bridges.lock().unwrap();
        for (_, mut child) in bridges.drain() {
            kill_child_ref(&mut child);
        }
    }
    {
        let mut tts = state.tts.lock().unwrap();
        if let Some(mut child) = tts.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    // Spawn a new instance of ourselves before exiting. The child
    // inherits no stdio (detached) so it outlives this process.
    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = Command::new(&exe);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| { libc::setsid(); Ok(()) });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
            const DETACHED_PROCESS: u32 = 0x00000008;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
        }
        match cmd.spawn() {
            Ok(_) => println!("[launcher] spawned new instance for restart"),
            Err(e) => eprintln!("[launcher] failed to spawn restart: {e}"),
        }
    }
    // Brief delay so the child has time to start before we exit.
    std::thread::sleep(std::time::Duration::from_millis(500));
    app.exit(0);
}


// ─── Tauri commands (invoked from UI) ───────────────────────────────

#[tauri::command]
fn status(state: State<ProcState>) -> Status {
    status_inner(&state)
}

#[tauri::command]
async fn start_server(app: tauri::AppHandle, state: State<'_, ProcState>) -> Result<Status, String> {
    {
        let server = state.server.lock().unwrap();
        if server.is_some() {
            drop(server);
            return Ok(status_inner(&state));
        }
    }
    let node = node_sidecar_path(&app)?;
    #[cfg(target_os = "macos")]
    ensure_node_entitlements(&node);
    let entry = resource_payload_path(&app, "server")?;
    let web = web_dist_path(&app)?;
    let ignore = PathBuf::from("1");
    let child = spawn_child_logged(
        &node,
        &entry,
        &[
            ("TIANSHU_WEB_DIST", web),
            ("TIANSHU_IGNORE_SETUP", ignore),
        ],
        "server",
        &[],
    )?;
    {
        let mut server = state.server.lock().unwrap();
        *server = Some(child);
    }
    // Emit early so UI can show "Starting…" immediately.
    let _ = app.emit("server-starting", ());
    refresh_tray(&app);

    // Wait for port 3110 to accept connections (up to 30s).
    let ready = wait_for_port(3110, std::time::Duration::from_secs(30)).await;
    if !ready {
        // Server process may have crashed — check if still alive.
        let mut server = state.server.lock().unwrap();
        if let Some(ref mut child) = *server {
            match child.try_wait() {
                Ok(Some(_)) => { *server = None; } // exited
                _ => {} // still running, port just slow
            }
        }
    }
    let _ = app.emit("status-changed", ());
    refresh_tray(&app);
    Ok(status_inner(&state))
}

/// Non-command status helper (avoids move issues with State).
fn status_inner(state: &ProcState) -> Status {
    let server = state.server.lock().unwrap();
    let bridges = state.bridges.lock().unwrap();
    Status {
        server_running: server.is_some(),
        bridge_running: !bridges.is_empty(),
        server_port: 3110,
    }
}

/// Poll a TCP port until it accepts a connection or timeout expires.
async fn wait_for_port(port: u16, timeout: std::time::Duration) -> bool {
    tauri::async_runtime::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        while start.elapsed() < timeout {
            match std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200)) {
                Ok(_) => return true,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
fn stop_server(app: tauri::AppHandle, state: State<ProcState>) -> Result<Status, String> {
    {
        let mut server = state.server.lock().unwrap();
        kill_child(&mut server);
    }
    let _ = app.emit("status-changed", ());
    refresh_tray(&app);
    Ok(status(state))
}

// ─── bridge profile commands ────────────────────────────────────────

#[derive(Serialize)]
struct ProfileStatus {
    id: String,
    name: String,
    server: String,
    running: bool,
}

#[tauri::command]
fn load_bridge_profiles() -> BridgeConfig {
    load_bridge_config()
}

#[tauri::command]
fn save_bridge_profiles(cfg: BridgeConfig) -> Result<(), String> {
    save_bridge_config(&cfg)
}

/// Atomically create-or-replace a single profile. The frontend never
/// round-trips the whole list to add/edit one entry, so a stale UI
/// snapshot can't clobber unrelated profiles.
#[tauri::command]
fn upsert_bridge_profile(profile: BridgeProfile) -> Result<(), String> {
    let mut cfg = load_bridge_config();
    match cfg.profiles.iter_mut().find(|p| p.id == profile.id) {
        Some(existing) => *existing = profile,
        None => cfg.profiles.push(profile),
    }
    save_bridge_config(&cfg)
}

/// Atomically remove a single profile by id.
#[tauri::command]
fn delete_bridge_profile(id: String) -> Result<(), String> {
    let mut cfg = load_bridge_config();
    let before = cfg.profiles.len();
    cfg.profiles.retain(|p| p.id != id);
    if cfg.profiles.len() == before {
        return Err(format!("profile not found: {id}"));
    }
    save_bridge_config(&cfg)
}

#[tauri::command]
fn bridge_status(state: State<ProcState>) -> Vec<ProfileStatus> {
    let cfg = load_bridge_config();
    let mut bridges = state.bridges.lock().unwrap();
    // Reap dead children before reporting.
    let dead: Vec<String> = bridges
        .iter_mut()
        .filter_map(|(id, child)| match child.try_wait() {
            Ok(Some(_)) => Some(id.clone()),
            _ => None,
        })
        .collect();
    for id in &dead {
        bridges.remove(id);
    }
    cfg.profiles
        .iter()
        .map(|p| ProfileStatus {
            id: p.id.clone(),
            name: p.name.clone(),
            server: p.server.clone(),
            running: bridges.contains_key(&p.id),
        })
        .collect()
}

#[tauri::command]
fn start_bridge_profile(
    id: String,
    app: tauri::AppHandle,
    state: State<ProcState>,
) -> Result<(), String> {
    let cfg = load_bridge_config();
    let profile = cfg
        .profiles
        .iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("profile not found: {id}"))?
        .clone();
    let node = node_sidecar_path(&app)?;
    #[cfg(target_os = "macos")]
    ensure_node_entitlements(&node);
    let entry = resource_payload_path(&app, "bridge")?;
    let args = bridge_cli_args(&profile);
    // Sanitise profile name for a filename: 'My WSS!' -> 'my-wss'.
    let safe = profile
        .name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>();
    let label = format!("bridge-{safe}");
    let child = spawn_child_logged(&node, &entry, &[], &label, &args)?;
    {
        let mut bridges = state.bridges.lock().unwrap();
        if let Some(mut old) = bridges.remove(&id) {
            kill_child_ref(&mut old);
        }
        bridges.insert(id, child);
    }
    let _ = app.emit("status-changed", ());
    refresh_tray(&app);
    Ok(())
}

#[tauri::command]
fn stop_bridge_profile(
    id: String,
    app: tauri::AppHandle,
    state: State<ProcState>,
) -> Result<(), String> {
    {
        let mut bridges = state.bridges.lock().unwrap();
        if let Some(mut child) = bridges.remove(&id) {
            kill_child_ref(&mut child);
        }
    }
    let _ = app.emit("status-changed", ());
    refresh_tray(&app);
    Ok(())
}

/// Kill orphaned bridge processes from a previous launcher run.
///
/// Scans the process table for node processes whose command line
/// references the bridge payload entry (`.../bridge/index.js`) and
/// kills them. This handles the case where the launcher crashed or
/// was force-quit without cleaning up its children, leaving stale
/// bridges that would conflict with the new instances.
fn kill_orphaned_bridges(bridge_entry: &Path) {
    let entry_str = bridge_entry.to_string_lossy();
    // Normalize for substring match: on Windows paths use backslashes,
    // but /proc and wmic may report either. Match on the tail component.
    let entry_tail = bridge_entry.file_name().map(|f| f.to_string_lossy().to_string());
    let _parent_name = bridge_entry.parent().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().to_string());

    #[cfg(unix)]
    {
        // Use `ps -eo pid,args` to list all processes with their full args.
        let output = std::process::Command::new("ps")
            .args(["-eo", "pid=,args="])
            .output();
        let output = match output {
            Ok(o) if o.status.success() => o,
            _ => return,
        };
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() { continue; }
            // Split pid from args (first whitespace delimits).
            let mut parts = line.splitn(2, char::is_whitespace);
            let pid_str = parts.next().unwrap_or("").trim();
            let args = parts.next().unwrap_or("").trim();
            if pid_str.is_empty() { continue; }
            let pid: i32 = match pid_str.parse() { Ok(p) => p, Err(_) => continue };
            // Skip our own process tree (pid <= 0 is kernel, skip ourselves).
            if pid <= 1 { continue; }
            // Match: the args must contain the bridge entry path.
            // Be careful not to match the launcher itself or other node
            // processes that happen to have "bridge" in their args.
            let matches = if let Some(ref tail) = entry_tail {
                // Check for "bridge/index.js" pattern — specific enough
                // to avoid false positives.
                args.contains("bridge/") && args.contains(tail)
            } else {
                args.contains(&*entry_str)
            };
            if !matches { continue; }
            // Verify it's actually a node process running our bridge,
            // not just any process that mentions "bridge" in its args.
            // The args should start with a node-like binary.
            let first_word = args.split_whitespace().next().unwrap_or("");
            let is_node = first_word.contains("node") || first_word.ends_with("/node");
            if !is_node { continue; }
            eprintln!("[launcher] killing orphaned bridge process pid={pid}");
            unsafe { libc::kill(pid, libc::SIGKILL); }
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        // Use wmic to list node processes and their command lines.
        let mut wmic_cmd = std::process::Command::new("wmic");
        wmic_cmd.args(["process", "where", "name='node.exe'", "get", "processid,commandline", "/format:csv"]);
        wmic_cmd.creation_flags(CREATE_NO_WINDOW);
        let output = wmic_cmd.output();
        let output = match output {
            Ok(o) if o.status.success() => o,
            Err(_) => {
                // Fallback: tasklist + PowerShell
                let mut ps_cmd = std::process::Command::new("powershell");
                ps_cmd.args(["-NoProfile", "-Command",
                    "Get-CimInstance Win32_Process -Filter \"name='node.exe'\" | Select-Object ProcessId,CommandLine | ConvertTo-Csv -NoTypeInformation"]);
                ps_cmd.creation_flags(CREATE_NO_WINDOW);
                let ps = ps_cmd.output();
                match ps {
                    Ok(o) if o.status.success() => o,
                    _ => return,
                }
            }
            _ => return,
        };
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            // CSV format: Node,CommandLine,ProcessId (wmic) or "CommandLine",ProcessId (PS)
            let parts: Vec<&str> = line.split(',').map(|s| s.trim().trim_matches('"')).collect();
            if parts.len() < 2 { continue; }
            let (cmdline, pid_str) = if parts.len() >= 3 {
                // wmic: Node,CommandLine,ProcessId
                (parts[1], parts[2])
            } else {
                // PS CSV: "CommandLine",ProcessId
                (parts[0], parts[1])
            };
            let pid: u32 = match pid_str.parse() { Ok(p) => p, Err(_) => continue };
            if pid <= 4 { continue; } // skip system
            let matches = if let Some(ref tail) = entry_tail {
                cmdline.contains("bridge") && cmdline.contains(tail)
            } else {
                cmdline.contains(&*entry_str)
            };
            if !matches { continue; }
            eprintln!("[launcher] killing orphaned bridge process pid={pid}");
            let mut tk = std::process::Command::new("taskkill");
            tk.args(["/T", "/F", "/PID", &pid.to_string()]);
            tk.creation_flags(CREATE_NO_WINDOW);
            let _ = tk.output();
        }
    }
}

/// Return the PIDs of every running process whose executable is the same
/// binary as the current one, excluding our own PID. Used at startup so a
/// fresh build can stop older launcher instances before they both vie for
/// :3110.
#[cfg(target_os = "linux")]
fn other_instance_pids() -> Vec<u32> {
    let self_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<u32>() else { continue };
        if pid == self_pid { continue; }
        // Read this process's executable; if it's the same binary as ours,
        // it's another launcher instance.
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
        let Ok(exe) = exe else { continue };
        if exe == std::fs::read_link("/proc/self/exe").unwrap_or_default() {
            pids.push(pid);
        }
    }
    pids
}

/// macOS/BSD fallback for other_instance_pids: enumerate via `ps`.
#[cfg(all(unix, not(target_os = "linux")))]
fn other_instance_pids() -> Vec<u32> {
    let self_pid = std::process::id();
    let Ok(out) = Command::new("ps").args(["-eo", "pid=,comm="]).output() else { return Vec::new() };
    // macOS has no /proc; use the running executable's own path instead.
    let Ok(self_exe) = std::env::current_exe() else { return Vec::new() };
    let self_name = self_exe.file_name().map(|n| n.to_string_lossy().to_string());
    let Some(self_name) = self_name else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = Vec::new();
    for line in text.lines() {
        let mut parts = line.trim().splitn(2, char::is_whitespace);
        let (Some(pid_s), Some(comm)) = (parts.next(), parts.next()) else { continue };
        let Ok(pid) = pid_s.trim().parse::<u32>() else { continue };
        if pid == self_pid { continue; }
        if comm.trim().ends_with(&self_name) {
            pids.push(pid);
        }
    }
    pids
}

/// Windows: list PIDs of processes running the same executable.
#[cfg(windows)]
fn other_instance_pids() -> Vec<u32> {
    let self_pid = std::process::id();
    // PowerShell CIM query is the most reliable way to get ExecutablePath
    // + ProcessId together.
    let script = "Get-CimInstance Win32_Process | Select-Object ProcessId,ExecutablePath | ConvertTo-Csv -NoTypeInformation";
    let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output() else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = Vec::new();
    let Ok(self_exe) = std::env::current_exe() else { return Vec::new() };
    let self_str = self_exe.to_string_lossy().to_string();
    for line in text.lines().skip(1) {
        // CSV: "ProcessId","ExecutablePath"
        let mut cols = line.split(',').map(|c| c.trim().trim_matches('"'));
        let (Some(pid_s), Some(path)) = (cols.next(), cols.next()) else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if pid == self_pid { continue; }
        if path == self_str {
            pids.push(pid);
        }
    }
    pids
}

/// Stop every other running instance of this launcher. Called at startup so
/// a fresh build replaces (rather than duplicates) an older one. Sends a
/// graceful request first is not possible cross-process here, so we SIGTERM
/// (unix) / TerminateProcess (win) directly; each instance's own RunEvent::Exit
/// handler kills its server/bridge children before dying.
fn stop_other_instances() {
    let pids = other_instance_pids();
    if pids.is_empty() { return; }
    eprintln!("[launcher] stopping {} older instance(s): {pids:?}", pids.len());
    #[cfg(unix)]
    {
        for pid in pids {
            unsafe { libc::kill(pid as i32, libc::SIGTERM); }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        for pid in pids {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .creation_flags(0x08000000)
                .output();
        }
    }
}

#[tauri::command]
fn open_web_ui(app: tauri::AppHandle, state: State<ProcState>) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let port = status(state).server_port;
    app.opener()
        .open_url(format!("http://localhost:{port}"), None::<&str>)
        .map_err(|e| format!("open_url: {e}"))
}

// ─── main ───────────────────────────────────────────────────────────

/// Windows-only: a process-wide Job Object configured so every
/// process assigned to it is killed when the launcher exits (even
/// via taskmgr /F). Created once at startup; every spawned sidecar
/// gets added via AssignProcessToJobObject.
///
/// We store the HANDLE as a usize in an AtomicU64 so the whole thing
/// is Send+Sync without requiring a global Mutex<HANDLE>. HANDLE is
/// a pointer; usize is wide enough on both 32- and 64-bit Windows.
#[cfg(windows)]
static LAUNCHER_JOB: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

#[cfg(windows)]
fn ensure_job_object() -> Result<isize, String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, SetInformationJobObject,
        JobObjectExtendedLimitInformation, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    if let Some(h) = LAUNCHER_JOB.get() {
        return Ok(*h);
    }
    unsafe {
        let job: HANDLE = CreateJobObjectW(None, windows::core::PCWSTR::null())
            .map_err(|e| format!("CreateJobObjectW: {e}"))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation = JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            ..Default::default()
        };
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .map_err(|e| format!("SetInformationJobObject: {e}"))?;
        let raw = job.0 as isize;
        let _ = LAUNCHER_JOB.set(raw);
        Ok(raw)
    }
}

#[cfg(windows)]
fn assign_to_launcher_job(child: &Child) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::AssignProcessToJobObject;

    let job_raw = ensure_job_object()?;
    let job = HANDLE(job_raw as *mut _);
    let proc_handle = HANDLE(child.as_raw_handle() as *mut _);
    unsafe {
        AssignProcessToJobObject(job, proc_handle)
            .map_err(|e| format!("AssignProcessToJobObject: {e}"))?;
    }
    Ok(())
}

fn main() {
    // A fresh build should replace any older launcher instance rather than
    // run beside it (two instances would both fight for :3110). Stop them
    // first; each dying instance's RunEvent::Exit handler cleans up its own
    // server/bridge children.
    stop_other_instances();

    // Windows: create the kill-on-close Job Object before any sidecar
    // can spawn. Failure here is non-fatal — we fall back to taskkill
    // /T on shutdown, which is less reliable (misses children spawned
    // after Rust loses track) but still catches the common case.
    #[cfg(windows)]
    {
        if let Err(e) = ensure_job_object() {
            eprintln!("[warn] launcher Job Object init failed: {e}");
        }
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(ProcState::default())
        .manage(TrayItems::default())
        .manage(BadgeState::default())
        .setup(|app| {
            // Grouped tray menu. Tauri 2 doesn't expose NSMenuItem
            // image/icon APIs cross-platform, so emoji glyphs in the
            // label are the only consistent visual cue we have.

            // Header: brand + version, disabled so it reads as a title.
            let header = MenuItem::with_id(
                app,
                "header",
                format!("Tianshu  v{}", env!("CARGO_PKG_VERSION")),
                false,
                None::<&str>,
            )?;
            let sep1 = PredefinedMenuItem::separator(app)?;

            // Primary actions.
            let open_settings =
                MenuItem::with_id(app, "open_settings", "Settings\u{2026}", true, None::<&str>)?;
            let open_ui =
                MenuItem::with_id(app, "open_ui", "Open Web UI", true, None::<&str>)?;
            let open_config =
                MenuItem::with_id(app, "open_config", "Open Config Folder", true, None::<&str>)?;
            let sep2 = PredefinedMenuItem::separator(app)?;

            // Server submenu.
            let toggle_server =
                MenuItem::with_id(app, "toggle_server", "Start Server", true, None::<&str>)?;
            let restart_server =
                MenuItem::with_id(app, "restart_server", "Restart Server", true, None::<&str>)?;
            let server_submenu = Submenu::with_id_and_items(
                app,
                "server_submenu",
                "Server",
                true,
                &[&toggle_server, &restart_server],
            )?;

            // Bridge submenu.
            let manage_bridge = MenuItem::with_id(
                app,
                "manage_bridge",
                "Manage Profiles\u{2026}",
                true,
                None::<&str>,
            )?;
            let start_all_bridges = MenuItem::with_id(
                app,
                "start_all_bridges",
                "Start All Bridges",
                true,
                None::<&str>,
            )?;
            let stop_all_bridges = MenuItem::with_id(
                app,
                "stop_all_bridges",
                "Stop All Bridges",
                true,
                None::<&str>,
            )?;
            let bridge_submenu = Submenu::with_id_and_items(
                app,
                "bridge_submenu",
                "Local Bridge",
                true,
                &[&manage_bridge, &start_all_bridges, &stop_all_bridges],
            )?;
            // Keep the submenu handle for dynamic per-profile rebuilds.
            // The initial content (manage_bridge + stop_all_bridges)
            // will be cleared on first refresh_tray — that's fine, we
            // re-append fresh handles there.

            let sep3 = PredefinedMenuItem::separator(app)?;
            let quit =
                MenuItem::with_id(app, "quit", "Quit Tianshu", true, None::<&str>)?;

            let menu = Menu::with_items(
                app,
                &[
                    &header,
                    &sep1,
                    &open_settings,
                    &open_ui,
                    &open_config,
                    &sep2,
                    &server_submenu,
                    &bridge_submenu,
                    &sep3,
                    &quit,
                ],
            )?;

            // Stash handles for the items whose labels/enabled flag
            // change at runtime. refresh_tray looks them up via
            // app.state::<TrayItems>().
            let items: State<TrayItems> = app.state();
            *items.toggle_server.lock().unwrap() = Some(toggle_server.clone());
            *items.restart_server.lock().unwrap() = Some(restart_server.clone());
            *items.start_all_bridges.lock().unwrap() = Some(start_all_bridges.clone());
            *items.stop_all_bridges.lock().unwrap() = Some(stop_all_bridges.clone());
            *items.bridge_submenu.lock().unwrap() = Some(bridge_submenu.clone());
            // Initial state: no server, no bridges — reflect that.
            let _ = restart_server.set_enabled(false);
            let _ = start_all_bridges.set_enabled(false);
            let _ = stop_all_bridges.set_enabled(false);
            // Populate per-profile items from config on first launch.
            let profiles = load_bridge_config().profiles;
            rebuild_bridge_submenu(app.handle(), &items, &profiles);
            *items.bridge_profile_signature.lock().unwrap() =
                profiles.iter().map(|p| (p.id.clone(), p.name.clone())).collect();

            let icon = tauri::image::Image::from_bytes(ICON_STOPPED)?;
            let _tray = TrayIconBuilder::with_id("main")
                .icon(icon)
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "quit" => {
                        let state: State<ProcState> = app.state();
                        {
                            let mut server = state.server.lock().unwrap();
                            kill_child(&mut server);
                        }
                        {
                            let mut bridges = state.bridges.lock().unwrap();
                            for (_, child) in bridges.iter_mut() {
                                kill_child_ref(child);
                            }
                            bridges.clear();
                        }
                        app.exit(0);
                    }
                    "open_settings" | "manage_bridge" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "open_ui" => {
                        use tauri_plugin_opener::OpenerExt;
                        let _ = app
                            .opener()
                            .open_url("http://localhost:3110", None::<&str>);
                    }
                    "open_config" => {
                        use tauri_plugin_opener::OpenerExt;
                        let tianshu_dir = home_dir().join(".tianshu");
                        // Create it if missing so the file manager
                        // doesn't bail with 'folder does not exist'.
                        let _ = std::fs::create_dir_all(&tianshu_dir);
                        let _ = app
                            .opener()
                            .open_path(tianshu_dir.to_string_lossy().to_string(), None::<&str>);
                    }
                    "toggle_server" => {
                        let state: State<ProcState> = app.state();
                        let running = state.server.lock().unwrap().is_some();
                        if running {
                            let _ = stop_server(app.clone(), state);
                        } else {
                            let _ = start_server(app.clone(), state);
                        }
                    }
                    "restart_server" => {
                        let state: State<ProcState> = app.state();
                        let _ = stop_server(app.clone(), state);
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        let state: State<ProcState> = app.state();
                        let _ = start_server(app.clone(), state);
                    }
                    "start_all_bridges" => {
                        let profiles = load_bridge_config().profiles;
                        let state: State<ProcState> = app.state();
                        let running: std::collections::HashSet<String> = state
                            .bridges
                            .lock()
                            .unwrap()
                            .keys()
                            .cloned()
                            .collect();
                        for p in profiles {
                            if running.contains(&p.id) {
                                continue;
                            }
                            let state: State<ProcState> = app.state();
                            let _ = start_bridge_profile(p.id, app.clone(), state);
                        }
                    }
                    "stop_all_bridges" => {
                        let state: State<ProcState> = app.state();
                        let ids: Vec<String> = state
                            .bridges
                            .lock()
                            .unwrap()
                            .keys()
                            .cloned()
                            .collect();
                        for id in ids {
                            let state: State<ProcState> = app.state();
                            let _ = stop_bridge_profile(id, app.clone(), state);
                        }
                    }
                    other if other.starts_with("bridge_toggle_") => {
                        let profile_id = other.trim_start_matches("bridge_toggle_").to_string();
                        let state: State<ProcState> = app.state();
                        let running = state
                            .bridges
                            .lock()
                            .unwrap()
                            .contains_key(&profile_id);
                        if running {
                            let state: State<ProcState> = app.state();
                            let _ = stop_bridge_profile(profile_id, app.clone(), state);
                        } else {
                            let state: State<ProcState> = app.state();
                            let _ = start_bridge_profile(profile_id, app.clone(), state);
                        }
                    }
                    _ => {}
                })
                .build(app)?;

            // Auto-start the server on first launch, plus any bridge
            // profile that has auto_start=true. User can stop any of
            // them from the tray or UI if they don't want them running.
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state: State<ProcState> = app_handle.state();
                let _ = start_server(app_handle.clone(), state);

                // Give the server a moment to bind :3110 before auto-
                // starting any bridge profile that points at it (the
                // common 'localhost' case). Pure best-effort — the
                // bridge CLI reconnects on failure anyway.
                std::thread::sleep(std::time::Duration::from_millis(600));

                // Clean up orphaned bridge processes from a previous
                // launcher run (crash / force-quit) before starting
                // new ones. Without this, stale bridges squat on the
                // server connection and the new instances get 4001
                // ("device already connected").
                if let Ok(entry) = resource_payload_path(&app_handle, "bridge") {
                    kill_orphaned_bridges(&entry);
                }

                let profiles = load_bridge_config().profiles;
                for p in profiles {
                    if !p.auto_start {
                        continue;
                    }
                    let state: State<ProcState> = app_handle.state();
                    let _ = start_bridge_profile(p.id, app_handle.clone(), state);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            status,
            start_server,
            stop_server,
            open_web_ui,
            load_bridge_profiles,
            save_bridge_profiles,
            upsert_bridge_profile,
            delete_bridge_profile,
            bridge_status,
            start_bridge_profile,
            stop_bridge_profile,
            get_versions,
            server_log,
            bridge_log,
            read_log,
            read_logs_merged,
            list_logs,
            check_updates,
            update_payload,
            cancel_update,
            update_launcher,
            get_launcher_settings,
            set_launcher_settings,
            tts_status,
            install_tts,
            start_tts,
            stop_tts,
            tts_log,
            tts_install_log,
            decision_status,
            install_decision,
            start_decision,
            stop_decision,
            decision_log,
            decision_install_log,
            update_sidecars,
            sidecars_version,
            restart_launcher,
            set_update_badge
        ])
        .on_window_event(|window, event| {
            // Hide window on close instead of quitting; tray stays alive.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tianshu-launcher")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                // Kill every sidecar we spawned. Without this, setsid
                // (Unix) / CREATE_NEW_PROCESS_GROUP (Windows) means
                // Node sidecars survive the launcher's exit and keep
                // holding port 3110 forever.
                let state: State<ProcState> = app.state();
                {
                    let mut server = state.server.lock().unwrap();
                    kill_child(&mut server);
                }
                {
                    let mut bridges = state.bridges.lock().unwrap();
                    for (_, child) in bridges.iter_mut() {
                        kill_child_ref(child);
                    }
                    bridges.clear();
                }
            }
        });
}


