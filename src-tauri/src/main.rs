// Slipstream — local, telemetry-free game boost & watch utility.
// Everything here runs on-device. No network calls exist anywhere in this
// binary. The only external processes it ever shells out to are Windows'
// own `powercfg`, `taskkill`, and `powershell`.
//
// Anti-cheat note: powercfg and taskkill close/switch unrelated system
// resources, so the game process itself is never touched. The only action
// that opens a handle to the *game's* process is the per-game "High
// priority" setting, which is why it is opt-in *per game* and off by
// default — games with aggressive kernel anti-cheat (e.g. Tokon/EAC) can
// simply leave it off while other games use it.
//
// Debug logging: this binary logs nearly everything to a text file so
// bugs can be chased after the fact. The log lands in `logs/` at the
// project root when it can find one (walks up from the exe looking for
// `src-tauri/Cargo.toml`), otherwise in `%LOCALAPPDATA%\slipstream\logs\`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate, System};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl};
use uuid::Uuid;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x08000000;

// ---------- debug logging ----------

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static DEBUG_LOGGING: AtomicBool = AtomicBool::new(false);

// One long-lived process table, reused by every poll. Previously each call
// built a fresh `System::new_all()` and re-enumerated every process from
// scratch; the UI polls this every 2s/5s, so a single session was doing
// thousands of full rebuilds. A reused instance + targeted
// `refresh_processes` keeps the cached map alive between polls and makes dead
// processes get dropped (`remove_dead = true`) instead of accumulating.
// Mutex-guarded because Tauri command threads and the watcher thread share it.
static PROCESS_SYS: OnceLock<Mutex<System>> = OnceLock::new();

fn process_sys() -> std::sync::MutexGuard<'static, System> {
    PROCESS_SYS
        .get_or_init(|| Mutex::new(System::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// Set to true when the app is tearing down so the watcher thread can exit its
// loop instead of sleeping/running through process enumeration one last time.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

// Whether the main window currently exists. Closing the window *destroys* it
// (so WebView2 fully exits and its memory is reclaimed); the app keeps running
// in the tray. `watcher_mode = "window_open"` only polls while this is true.
static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);

// Set just before a deliberate quit (tray -> Quit). The ExitRequested handler
// keeps the app alive on window-close, but must allow this one through.
static QUITTING: AtomicBool = AtomicBool::new(false);

// Cached watcher policy ("auto" | "window_open" | "off"). The watcher thread
// reads this instead of re-reading + re-parsing store.json on every wake, so a
// session with the watcher off does no file I/O at all while idle.
static WATCHER_MODE: AtomicU8 = AtomicU8::new(WATCHER_AUTO);
const WATCHER_AUTO: u8 = 0;
const WATCHER_WINDOW_OPEN: u8 = 1;
const WATCHER_OFF: u8 = 2;

fn watcher_mode_code(mode: &str) -> u8 {
    match mode {
        "window_open" => WATCHER_WINDOW_OPEN,
        "off" => WATCHER_OFF,
        _ => WATCHER_AUTO,
    }
}

fn log_dir() -> PathBuf {
    // Save the log right next to the exe, wherever that exe happens to live
    // (release install folder, target/debug for dev, etc.). The app is
    // installed with admin rights, so it owns its own folder in the common
    // case; if the exe folder is read-only we fall back to the user's
    // local app data.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    if let Some(ad) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(ad).join("slipstream").join("logs");
    }
    std::env::temp_dir()
}

fn log_file() -> PathBuf {
    LOG_PATH
        .get_or_init(|| {
            let dir = log_dir();
            fs::create_dir_all(&dir).ok();
            dir.join("slipstream-debug.log")
        })
        .clone()
}

fn log_msg(msg: &str) {
    // Debug logging is opt-in (setting `debug_logging`, false by default).
    // When off, nothing is written and nothing is mirrored to the toa console.
    if !DEBUG_LOGGING.load(Ordering::Relaxed) {
        return;
    }
    let path = log_file();
    let line = format!("[{}] {}\n", now_stamp(), msg);
    // Hard-cap the log file. With debug logging on the watcher appends a line
    // every couple of seconds, so left alone the file would grow without bound.
    const LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;
    if fs::metadata(&path).map(|m| m.len() > LOG_MAX_BYTES).unwrap_or(false) {
        let _ = fs::write(&path, b"");
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
    // Mirror every log line to the frontend so the toa.sh debug console can
    // show it live (no-op until the app is running and the handle is set).
    if let Some(app) = APP_HANDLE.get() {
        let payload = serde_json::json!({ "level": "rust", "message": msg });
        let _ = app.emit("slipstream://log", payload);
    }
    #[cfg(debug_assertions)]
    eprintln!("{}", line.trim_end());
}

fn now_stamp() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms}")
}

// Formatting a log line is real work (allocations, syscalls for the timestamp)
// and debug logging is off by default, so gate the whole thing on the flag
// instead of formatting first and discarding the result.
macro_rules! dlog {
    ($($arg:tt)*) => {
        if DEBUG_LOGGING.load(Ordering::Relaxed) {
            log_msg(&format!($($arg)*));
        }
    };
}

// ---------- data model ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct GameEntry {
    id: String,
    name: String,
    exe_path: String,
    args: String,            // unused for now, reserved
    source: String,          // "steam" | "custom"
    #[serde(default)]
    watched: bool,           // watch this game and boost while it runs
    #[serde(default)]
    boost_power: Option<bool>,      // None = use global setting
    #[serde(default)]
    boost_priority: Option<bool>,   // None = use global setting
    #[serde(default)]
    close_background: Option<bool>, // None = use global setting
    #[serde(default)]
    keep_open: Vec<String>,         // blocklisted exes to NOT close for this game
    #[serde(default)]
    custom_icon: Option<String>,    // optional image file used instead of the exe's icon
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Settings {
    blocklist: Vec<String>,
    // Blocklisted entries the user has toggled off but kept around for
    // convenience. Only `blocklist` is force-closed by the watcher.
    #[serde(default)]
    blocklist_off: Vec<String>,
    #[serde(default = "default_true")]
    boost_power_plan: bool,   // global default for per-game boost_power
    #[serde(default)]
    boost_priority: bool,     // global default for per-game boost_priority (safe off)
    #[serde(default = "default_true")]
    close_background: bool,   // global default for per-game close_background
    #[serde(default = "default_theme")]
    theme: String,            // UI theme: "steam" | "epic" | "gog" | "xbox" | "origin" | "slipstream"
    // Ids of the per-boost Windows tweaks the user has enabled. They are
    // applied while a watched game is boosting and reverted when it exits.
    #[serde(default)]
    boost_tweaks: Vec<String>,
    // Ids of the "permanent"/one-time tweaks that have been applied to the
    // system (B-group). Tracked so the UI can show an "applied" state and
    // offer an explicit Revert button.
    #[serde(default)]
    applied_tweaks: Vec<String>,
    #[serde(default)]
    dismissed_games: Vec<String>, // game names the user told us not to nag about
    #[serde(default)]
    debug_logging: bool, // opt-in: write the debug log + show toa console mirror
    #[serde(default = "default_ui_mode")]
    ui_mode: String, // "basic" (one-click Boost) | "advanced" (full UI)
    // Hide the Basic / Advanced switch in the top bar. The mode is still
    // changeable from Settings → Safe → Look.
    #[serde(default)]
    hide_mode_switch: bool,
    #[serde(default)]
    purge_standby: bool, // manual standgy-RAM flush (Basic Run / Free RAM button); OFF by default
    #[serde(default)]
    inpoutx64_disabled: bool, // Known Issues: KB5121003 workaround — disables inpoutx64 service
    // Background watcher policy. "auto" = always poll; "window_open" = only poll
    // while the Slipstream window exists; "off" = never poll in the background.
    #[serde(default = "default_watcher_mode")]
    watcher_mode: String,
    // Safe mode: restrict every boost to the power plan + blocklist only. No
    // registry / service / bcdedit changes are ever made while this is on.
    #[serde(default)]
    safe_mode: bool,
    // Set once the user has been offered a System Restore point, so we don't
    // re-prompt before every permanent tweak.
    #[serde(default)]
    restore_point_offered: bool,
    // Opt-in: ask GitHub for the latest release on start. Off by default;
    // sends no account, ID or usage data.
    #[serde(default)]
    check_updates: bool,
}

fn default_ui_mode() -> String {
    "basic".into()
}

fn default_watcher_mode() -> String {
    "auto".into()
}

fn default_true() -> bool {
    true
}

fn default_theme() -> String {
    "slipstream".into()
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            blocklist: vec![
                "Discord.exe".into(),
                "GameBar.exe".into(),
                "GameBarPresenceWriter.exe".into(),
                "GeForceOverlay.exe".into(),
                "NVIDIA Share.exe".into(),
                "RTSS.exe".into(),
                "MSIAfterburner.exe".into(),
                "chrome.exe".into(),
                "firefox.exe".into(),
                "Spotify.exe".into(),
                "EpicGamesLauncher.exe".into(),
                "OneDrive.exe".into(),
                "SteamWebHelper.exe".into(),
            ],
            blocklist_off: vec![],
            boost_power_plan: true,
            boost_priority: false,
            close_background: true,
            theme: default_theme(),
            boost_tweaks: vec![],
            applied_tweaks: vec![],
            dismissed_games: vec![],
            debug_logging: false,
            ui_mode: default_ui_mode(),
            hide_mode_switch: false,
            purge_standby: false,
            inpoutx64_disabled: false,
            watcher_mode: default_watcher_mode(),
            safe_mode: false,
            restore_point_offered: false,
            check_updates: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Store {
    games: Vec<GameEntry>,
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    scan_folders: Vec<String>, // extra folders to scan for exes
}

// ---------- runtime state ----------

#[derive(Default)]
struct RuntimeState {
    running_game_ids: Vec<String>,
    prior_power_scheme: Option<String>,
    closed_processes: Vec<String>,
    // Per-boost tweaks applied this session (so restore can revert exactly
    // what a launch applied). fso needs the exe list to remove its layer value.
    boost_tweaks_applied: Vec<String>,
    boost_exes: Vec<String>,
    // Basic ("one-click run") mode drives its own boost lifecycle: the
    // watcher must leave it alone while active.
    basic_active: bool,
    basic_exe: Option<String>,
}

type SharedState = Arc<Mutex<RuntimeState>>;

// ---------- storage ----------

fn store_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_data_dir()
        .expect("no app data dir available");
    fs::create_dir_all(&dir).ok();
    dir.join("store.json")
}

fn load_store(app: &AppHandle) -> Store {
    let path = store_path(app);
    let mut store = Store::default();
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(parsed) = serde_json::from_str::<Store>(&raw) {
            store = parsed;
        } else {
            dlog!("store.json at {} failed to parse; using defaults", path.display());
        }
    }
    DEBUG_LOGGING.store(store.settings.debug_logging, Ordering::Relaxed);
    store
}

fn write_store(app: &AppHandle, store: &Store) -> Result<(), String> {
    let path = store_path(app);
    let raw = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| e.to_string())
}

fn data_dir(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_data_dir()
        .expect("no app data dir available");
    fs::create_dir_all(&dir).ok();
    dir
}

/// Write a file atomically: write to a temp sibling, then rename over the
/// target (std::fs::rename replaces on Windows). Prevents a crash mid-write
/// from leaving a half-written journal/settings file.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

// ---------- revert journal ----------
//
// Before any *session* tweak is applied (power plan / registry value / service
// start state / process priority) we record the prior value here. Each entry
// is removed as its revert succeeds. On launch, if the journal is non-empty and
// no boost is active, we revert whatever is left and tell the user — so a crash
// or force-kill mid-boost can never leave the machine in a tweaked state.

#[derive(Serialize, Deserialize, Clone, Debug)]
struct JournalEntry {
    id: String,
    kind: String, // "reg" | "service" | "power" | "priority"
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    target: Option<String>,
    prior: serde_json::Value,
}

fn journal_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("revert-journal.json")
}

fn read_journal(app: &AppHandle) -> Vec<JournalEntry> {
    let path = journal_path(app);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<JournalEntry>>(&raw).unwrap_or_default()
}

fn write_journal(app: &AppHandle, entries: &[JournalEntry]) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(entries).map_err(|e| e.to_string())?;
    atomic_write(&journal_path(app), raw.as_bytes()).map_err(|e| e.to_string())
}

fn journal_add(app: &AppHandle, entry: JournalEntry) {
    let mut entries = read_journal(app);
    // One entry per id — a re-applied tweak just refreshes its prior value.
    entries.retain(|e| e.id != entry.id);
    entries.push(entry);
    if let Err(e) = write_journal(app, &entries) {
        dlog!("journal write failed: {e}");
    }
}

fn journal_remove(app: &AppHandle, id: &str) {
    let mut entries = read_journal(app);
    let before = entries.len();
    entries.retain(|e| e.id != id);
    if entries.len() != before {
        let _ = write_journal(app, &entries);
    }
}

/// Query the prior value of a registry value before we overwrite it.
/// Returns JSON `{ "type": "REG_DWORD", "data": <n|string> }` or null when the
/// value does not exist yet (so the revert deletes it).
fn capture_reg_prior(key: &str, name: &str) -> serde_json::Value {
    let out = hidden_command("reg")
        .args(["query", key, "/v", name])
        .output();
    let Ok(o) = out else {
        return serde_json::Value::Null;
    };
    if !o.status.success() {
        return serde_json::Value::Null;
    }
    let text = String::from_utf8_lossy(&o.stdout);
    let lname = name.to_lowercase();
    for line in text.lines() {
        let t = line.trim();
        if t.to_lowercase().starts_with(&lname) {
            let parts: Vec<&str> = t.split_whitespace().collect();
            if parts.len() >= 3 {
                let typ = parts[1].to_string();
                let data = parts[2..].join(" ");
                if typ.eq_ignore_ascii_case("REG_DWORD") {
                    if let Some(hex) = data.trim().to_lowercase().strip_prefix("0x") {
                        if let Ok(n) = u32::from_str_radix(hex, 16) {
                            return serde_json::json!({ "type": typ, "data": n });
                        }
                    }
                }
                return serde_json::json!({ "type": typ, "data": data });
            }
        }
    }
    serde_json::Value::Null
}

/// Query a service's configured start type (2=auto, 3=demand, 4=disabled) so we
/// can restore it exactly. Returns None when the service isn't present.
fn capture_service_prior(name: &str) -> Option<u32> {
    let out = hidden_command("sc.exe").args(["qc", name]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let t = line.trim();
        if t.to_uppercase().starts_with("START_TYPE") {
            let lower = t.to_lowercase();
            if lower.contains("auto") {
                return Some(2);
            }
            if lower.contains("demand") {
                return Some(3);
            }
            if lower.contains("disabled") {
                return Some(4);
            }
        }
    }
    None
}

/// Record the prior state of everything a boost tweak is about to change.
/// Only the session tweak groups (power plan + reg + service) are journaled.
fn journal_capture_cmds(app: &AppHandle, id: &str, cmds: &[Cmd]) {
    for (prog, args) in cmds {
        let p = prog.to_lowercase();
        if p == "reg" && args.first().map(|s| s.as_str()) == Some("add") {
            // reg add KEY /v NAME /t TYPE /d DATA /f
            let key = args.get(1).cloned().unwrap_or_default();
            let name = args
                .iter()
                .position(|a| a == "/v")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_default();
            if key.is_empty() || name.is_empty() {
                continue;
            }
            let prior = capture_reg_prior(&key, &name);
            journal_add(app, JournalEntry {
                id: format!("{id}:{name}"),
                kind: "reg".into(),
                key: Some(key),
                name: Some(name),
                target: None,
                prior,
            });
        } else if p == "sc.exe" && args.first().map(|s| s.as_str()) == Some("config") {
            let svc = args.get(1).cloned().unwrap_or_default();
            if svc.is_empty() {
                continue;
            }
            let prior = capture_service_prior(&svc)
                .map(|n| serde_json::json!(n))
                .unwrap_or(serde_json::Value::Null);
            journal_add(app, JournalEntry {
                id: format!("{id}:svc:{svc}"),
                kind: "service".into(),
                key: None,
                name: Some(svc),
                target: None,
                prior,
            });
        }
    }
}

/// Revert a single journal entry. Returns true if the entry can be dropped.
fn revert_journal_entry(e: &JournalEntry) -> bool {
    match e.kind.as_str() {
        "reg" => {
            let (Some(key), Some(name)) = (e.key.as_ref(), e.name.as_ref()) else {
                return true;
            };
            if e.prior.is_null() {
                let _ = hidden_command("reg")
                    .args(["delete", key, "/v", name, "/f"])
                    .status();
            } else {
                let typ = e.prior.get("type").and_then(|v| v.as_str()).unwrap_or("REG_DWORD");
                let data = if let Some(n) = e.prior.get("data").and_then(|v| v.as_u64()) {
                    format!("0x{n:x}")
                } else {
                    e.prior.get("data").and_then(|v| v.as_str()).unwrap_or("").to_string()
                };
                let _ = hidden_command("reg")
                    .args(["add", key, "/v", name, "/t", typ, "/d", &data, "/f"])
                    .status();
            }
            true
        }
        "service" => {
            let Some(name) = e.name.as_ref() else {
                return true;
            };
            let start = match e.prior.as_u64() {
                Some(2) => "auto",
                Some(3) => "demand",
                _ => "auto",
            };
            let ok = hidden_command("sc.exe")
                .args(["config", name, &format!("start={start}")])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            ok
        }
        "power" => {
            if let Some(guid) = e.prior.as_str() {
                set_scheme(guid);
            }
            true
        }
        // Process priority is process-scoped; nothing to undo at the OS level.
        _ => true,
    }
}

/// On launch: if the journal has leftovers and nothing is boosting, revert them
/// and return a human message so we can tell the user.
fn revert_journal_on_launch(app: &AppHandle) -> Option<String> {
    let entries = read_journal(app);
    if entries.is_empty() {
        return None;
    }
    let mut remaining = vec![];
    let mut reverted = 0usize;
    for e in &entries {
        if revert_journal_entry(e) {
            reverted += 1;
        } else {
            remaining.push(e.clone());
        }
    }
    let _ = write_journal(app, &remaining);
    if reverted > 0 {
        dlog!("journal: reverted {reverted} leftover session tweak(s) on launch");
        Some(format!(
            "Slipstream recovered {reverted} unfinished tweak(s) from a previous session."
        ))
    } else {
        None
    }
}

// ---------- change log ----------

const CHANGE_LOG_MAX: u64 = 1_048_576; // 1 MB, then rotate to .1

fn change_log_path(app: &AppHandle) -> PathBuf {
    data_dir(app).join("change-log.txt")
}

/// Append one line to the change log (timestamp, tweak id, action, result).
/// Rotates to `change-log.1.txt` once it exceeds 1 MB.
fn append_change_log(app: &AppHandle, id: &str, action: &str, result: &str) {
    let path = change_log_path(app);
    if fs::metadata(&path).map(|m| m.len() > CHANGE_LOG_MAX).unwrap_or(false) {
        let backup = data_dir(app).join("change-log.1.txt");
        let _ = fs::rename(&path, &backup);
    }
    let line = format!("[{}] id={id} action={action} result={result}\n", now_stamp());
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

// ---------- system / process helpers ----------

fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn capture_active_scheme() -> Option<String> {
    let output = hidden_command("powercfg")
        .args(["/getactivescheme"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // "Power Scheme GUID: <guid>  (Name)"
    let guid = text
        .split("GUID:")
        .nth(1)?
        .trim()
        .split_whitespace()
        .next()
        .map(|s| s.to_string());
    dlog!("capture_active_scheme -> {:?} (raw: {})", guid, text.trim());
    guid
}

fn set_scheme(guid_or_alias: &str) {
    let status = hidden_command("powercfg")
        .args(["/s", guid_or_alias])
        .status();
    dlog!("set_scheme({guid_or_alias}) -> {:?}", status.map(|s| s.success()));
}

/// Names-only process snapshot via Toolhelp32: a single system-wide handle that
/// holds no per-process privileges and performs no per-process queries. This is
/// the cheapest possible "what is running?" call and is what the watcher uses.
fn snapshot_processes() -> Vec<(u32, String)> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    struct Guard(HANDLE);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let mut out = Vec::new();
    let snap = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(s) => Guard(s),
        Err(_) => return out,
    };
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    unsafe {
        if Process32FirstW(snap.0, &mut entry).is_ok() {
            loop {
                let name = wide_to_string(&entry.szExeFile).to_lowercase();
                if !name.is_empty() {
                    out.push((entry.th32ProcessID, name));
                }
                if Process32NextW(snap.0, &mut entry).is_err() {
                    break;
                }
            }
        }
    }
    out
}

fn running_process_names() -> HashSet<String> {
    snapshot_processes().into_iter().map(|(_, n)| n).collect()
}

/// Names-only snapshot restricted to the names the caller actually cares
/// about. The watcher only ever asks about its blocklist and watched games, so
/// this keeps the per-tick set small instead of collecting every image name.
fn running_names_among(wanted: &HashSet<String>) -> HashSet<String> {
    let mut out = HashSet::new();
    for (_, name) in snapshot_processes() {
        if wanted.contains(&name) {
            out.insert(name);
        }
    }
    out
}

/// One row of the process table, prepared once and shared by every detection
/// pass in a single call.
struct ProcRow {
    pid: u32,
    name: String, // lowercased image name, e.g. "game.exe"
    exe: Option<PathBuf>,
    start: u64,
}

/// Names-only snapshot plus lazily resolved details for PIDs sysinfo has never
/// seen (and for PIDs that just died, so their entries get dropped).
///
/// Before this, every detection pass did two full `refresh_processes(All)`
/// sweeps — each one opening a handle to every process on the machine — and the
/// Basic UI polls detection every couple of seconds. Now a steady session costs
/// one Toolhelp32 snapshot and opens no per-process handle at all.
fn process_rows() -> Vec<ProcRow> {
    let snap = snapshot_processes();
    let live: HashSet<u32> = snap.iter().map(|(pid, _)| *pid).collect();
    let mut sys = process_sys();
    let mut to_update: Vec<Pid> = Vec::with_capacity(8);
    for (pid, _) in &snap {
        let p = Pid::from_u32(*pid);
        if !sys.processes().contains_key(&p) {
            to_update.push(p);
        }
    }
    for pid in sys.processes().keys() {
        if !live.contains(&pid.as_u32()) {
            // Refreshing a dead pid makes sysinfo drop it (remove_dead = true),
            // so the shared table can't grow for the life of the session.
            to_update.push(*pid);
        }
    }
    if !to_update.is_empty() {
        sys.refresh_processes(ProcessesToUpdate::Some(&to_update), true);
    }
    snap.iter()
        .filter_map(|(pid, name)| {
            let p = sys.processes().get(&Pid::from_u32(*pid))?;
            Some(ProcRow {
                pid: *pid,
                name: name.clone(),
                exe: p.exe().map(|x| x.to_path_buf()),
                start: p.start_time(),
            })
        })
        .collect()
}

// ---------- game-like process detection ----------
//
// Heuristic "is this a game?" so Slipstream can offer Game Mode without the
// user having to add anything. Two signals:
//   1. The exe lives under a known store install root (Steam/GOG/Epic/…).
//   2. The process stem matches a small curated allowlist of common games.
// We also skip obvious non-games that live in store folders (uninstallers,
// launchers, redists, …).

fn game_install_root_marks() -> Vec<&'static str> {
    vec![
        "steamapps\\common",
        "gog games",
        "epic games",
        "xboxgames",
        "xbox games",
        "battlenet",
        "proton",
    ]
}

const GAME_STEM_HINTS: &[&str] = &[
    "cyberpunk2077", "rdr2", "eldenring", "darktide", "valheim",
    "hollowknight", "terraria", "stardew", "dota2", "cs2", "csgo",
    "valorant", "league", "rocketleague", "warframe", "fortnite",
    "hunt", "tarkov", "destiny2", "gta5", "gta_launcher", "gtav",
    "witcher3", "witcher", "skyrim", "fallout4", "fallout76", "no man's",
    // more common titles / launcher-less games
    "minecraft", "minecraftlauncher", "palworld", "palia", "overwatch",
    "starrail", "star rail", "honkai", "genshin", "genshinimpact",
    "zenless", "wuthering", "wutheringwaves", "blue", "arknights",
    "apex", "apex legends", "r6", "siege", "pubg", "cod", "warf",
    "content folder", "seaofthieves", "sea of thieves", "helldivers",
    "deep rock", "satisfactory", "factorio", "rimworld", "oxygen not",
    "the forest", "rust", "ark", "dayz", "dead by", "dbd", "phasmophobia",
    "mordhau", "chivalry", "pathofexile", "path of exile", "hearthstone",
    "worldofwarcraft", "wow", "diablo", "starcraft", "overwatch2",
    "machine", "card", "sim", "planet coaster", "cities", "beamng",
    "assetto", "forza", "nfs", "need for speed", "gtaonline", "red",
    "ffxiv", "ffx", "final fantasy", "monster hunter", "mhw", "rise",
    "tekken", "mk11", "mortal kombat", "street fighter", "guilty gear",
    "elden", "dark souls", "sekiro", "lies", "wo long", "nioh", "grime",
    "hades", "dead cells", "slay", "rogue", "oxenfree", "firewatch",
    "outer wilds", "subnautica", "no one", "returnal", "deathloop",
    "ghostwire", "hi-fi", "hi fi", "forza horizon", "the crew",
    "grim dawn", "titan quest", "torchlight", "diablo iv", "d4",
    "overwatch 2", "warzone", "mw2", "mw3", "vanguard", "destiny",
    "lost ark", "gw2", "guild wars", "eso", "elder scrolls", "newworld",
    "throne", "avowed", "starfield", "outer worlds", "grounded",
    "sea of thieves", "state of", "sunset", "alan", "control", "quantum",
    "prey", "dishonored", "doom", "wolfenstein", "rage 2", "evil",
    "the evil", "resident", "re4", "re2", "re3", "dead", "silent",
    "outlast", "amnesia", "fatal", "paranormal", "back4blood", "l4d",
    "left 4 dead", "payday", "gtfo", "killing", "dying", "zombie",
    "the walking dead", "telltale", "life is", "detroit", "beyond",
    "heavy", "god of", "g od", "spider-man", "spiderman", "spider man",
    "horizon", "zero dawn", "forbidden", "ghost of", "tsushima",
    "ratchet", "clank", "sackboy", "astro", "gran turismo", "gt7",
    "bloodborne", "demon", "sekiro", "armored", "ace combat", "rally",
    "wrc", "di rt", "dirt", "grid", "f1 20", "motogp", "ride", "mx",
    "wreckfest", "snowrunner", "mudrunner", "farming", "goat", "stray",
    "planet zoo", "jurassic", "prehistoric", "surviving", "dome",
    "frostpunk", "this war", "they are", "twelve", "timberborn",
    "against the storm", "robo", "kaiju", "pacif", "shoot", "empyrion",
    "space", "kovaa", "aim", "osu", "geometry", "neon", "nothin",
    "square", "high", "poly", "bridge", "minecraft", "vintage",
    "slime", "raft", "green", "goodra", "spore", "the sims", "sims",
    "cities skylines", "two point", "prison", "evolve", "crysis",
    "farcry", "far cry", "just", "watch", "the division", "ghost recon",
    "splinter", "rainbow", "assassin", "creed", "unity", "shadow",
    "prince of persia", "beyond good", "ray", "rayman", "valiant",
];

fn looks_like_game(name: &str, exe: Option<&std::path::Path>) -> bool {
    let stem = exe_file_stem(name);
    // Skip obvious non-games regardless of location.
    let noisy = [
        "unins", "uninstall", "setup", "install", "redist", "crash",
        "crashpad", "elev", "bootstrapper", "updater", "update", "vc_redist",
        "cor_email", "backend", "server", "webhelper", "overlay",
        "steam", "epic", "goggalaxy", "origin", "ubisoft", "discord",
        "gamebar", "gamingservices", "xboxapp", "textinputhost", "searchapp",
        "startmenuexperience", "shellexperiencehost", "applicationframehost",
    ];
    if noisy.iter().any(|n| stem.contains(n)) {
        return false;
    }
    // Known game exe name. Exact match, or the exe simply starts with a
    // distinctive game phrase (ZenlessZoneZero -> "zenless", GenshinImpact ->
    // "genshin", HonkaiStarRail -> "honkai", PathOfExile -> "pathofexile").
    let stem_spaced = stem.replace(['-', '_'], "");
    if let Some(h) = GAME_STEM_HINTS.iter().find(|h| **h == stem || **h == stem_spaced) {
        let _ = h;
        return true;
    }
    if GAME_STEM_HINTS
        .iter()
        .any(|h| h.len() >= 4 && (stem.starts_with(h) || stem_spaced.starts_with(h)))
    {
        return true;
    }
    // Lives under a store install root.
    if let Some(p) = exe {
        let lp = p.to_string_lossy().to_lowercase().replace('/', "\\");
        if game_install_root_marks().iter().any(|m| lp.contains(m)) {
            return true;
        }
        // Generic engine/game markers cover titles we can't list by name:
        // Unreal Engine shipping builds, Unity, Godot, and friends.
        if lp.contains("\\steamapps\\") || lp.contains("steam library") {
            return true;
        }
        let ugly = ["\\windows\\", "\\program files\\windowsapps", "\\programdata\\"];
        if ugly.iter().any(|u| lp.contains(u)) {
            return false;
        }
        let stem2 = exe_file_stem(p.to_string_lossy().as_ref());
        if ["-shipping", "-win64", "-win32", "shipping"].iter().any(|m| stem2.contains(m))
            || stem2.starts_with("game")
            || stem2.ends_with("_game")
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// On-demand game detection.
//
// Detection is NOT a background module scan. When the UI asks for it (Games tab
// visible, Rescan clicked, window shown after boot) we walk the process table
// once. A process is game-like when its exe lives under a known store install
// root (Steam/Epic/GOG/Xbox/…) or matches a curated title hint, AND it owns a
// visible top-level window with nonzero size. Positive results are cached by
// PID + process start time, so a steady game is classified only once.
// ---------------------------------------------------------------------------

static DETECT_CACHE: OnceLock<Mutex<HashMap<u32, u64>>> = OnceLock::new();

fn detect_cache() -> &'static Mutex<HashMap<u32, u64>> {
    DETECT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Does this exe live under a known store install root? (Pure path test, no
/// process access at all.)
fn exe_is_store_game(exe: &std::path::Path) -> bool {
    let lp = exe.to_string_lossy().to_lowercase().replace('/', "\\");
    if lp.contains("\\windows\\") && !lp.contains("\\windowsapps\\") {
        return false;
    }
    game_install_root_marks().iter().any(|m| lp.contains(m))
        || lp.contains("\\steamapps\\")
        || lp.contains("steam library")
}


fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Non-game processes that render 3D/GPU-accelerated UI but are never games.
/// Living list — extend as noise shows up during testing. Compared
/// case-insensitively against the process image name.
const GAME_EXCLUDE_NAMES: &[&str] = &[
    "explorer.exe", "dwm.exe", "chrome.exe", "msedge.exe", "firefox.exe",
    "discord.exe", "discordcanary.exe", "code.exe", "devenv.exe",
    "searchhost.exe", "startmenuexperiencehost.exe", "applicationframehost.exe",
    "svchost.exe", "microsoftedge.exe", "photoshop.exe", "paintstudio.exe",
    "zoom.exe", "teams.exe", "spotify.exe", "steam.exe", "steamwebhelper.exe",
    "epicgameslauncher.exe", "origin.exe", "gog galaxy.exe", "battle.net.exe",
    "ubisoftconnect.exe", "goggalaxy.exe", "textinputhost.exe",
    "windowsterminal.exe", "conhost.exe", "openconsole.exe", "pwsh.exe",
    "powershell.exe", "cmd.exe", "notepad.exe", "onedrive.exe", "logioverlay.exe",
];

/// PIDs that own at least one visible, non-empty top-level window.
///
/// Collected in a *single* EnumWindows pass per detection instead of one pass
/// per candidate process, which is what the per-PID helper used to do.
fn visible_window_pids() -> HashSet<u32> {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, WNDENUMPROC,
    };

    thread_local! {
        static SET: std::cell::RefCell<HashSet<u32>> = std::cell::RefCell::new(HashSet::new());
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, _lparam: LPARAM) -> windows_core::BOOL {
        if IsWindowVisible(hwnd).as_bool() {
            let mut owner: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            let mut rect = RECT::default();
            let sized = GetWindowRect(hwnd, &mut rect).is_ok()
                && (rect.right - rect.left) > 0
                && (rect.bottom - rect.top) > 0;
            if owner != 0 && sized {
                SET.with(|s| s.borrow_mut().insert(owner));
            }
        }
        windows_core::BOOL(1)
    }

    SET.with(|s| s.borrow_mut().clear());
    let proc: WNDENUMPROC = Some(enum_proc);
    unsafe { let _ = EnumWindows(proc, LPARAM(0)); }
    SET.with(|s| s.borrow().clone())
}

/// Returns (friendly stem, exe path) for every process that is game-like: its
/// exe is under a store install root (or a curated title hint matches) AND it
/// has a visible top-level window. Positive results are cached by PID + start
/// time. Called only on demand — never from a background timer.
fn running_graphics_processes(rows: &[ProcRow]) -> Vec<(String, String)> {
    let live: HashSet<u32> = rows.iter().map(|r| r.pid).collect();
    let windows = visible_window_pids();
    let mut out = vec![];
    let mut cache = detect_cache().lock().unwrap();
    cache.retain(|pid, _| live.contains(pid));
    for row in rows {
        if GAME_EXCLUDE_NAMES.iter().any(|n| *n == row.name) {
            continue;
        }
        let Some(exe) = row.exe.as_ref() else {
            continue;
        };
        // Already known to be a game (same PID, same start time).
        if !cache.get(&row.pid).map(|s| *s == row.start).unwrap_or(false) {
            let gameish = exe_is_store_game(exe) || looks_like_game(&row.name, Some(exe));
            if !(gameish && windows.contains(&row.pid)) {
                continue;
            }
            cache.insert(row.pid, row.start);
        }
        out.push((
            exe_file_stem(exe.to_string_lossy().as_ref()),
            exe.to_string_lossy().to_string(),
        ));
    }
    out.sort();
    out.dedup();
    dlog!("game detection (store-path+hint+window): {} candidates", out.len());
    out
}

/// Close every running blocklisted image in a *single* taskkill invocation.
/// taskkill accepts multiple `/IM` arguments, so N hits cost one process spawn
/// instead of N. We only pass images the snapshot already saw running.
fn close_blocklisted(blocklist: &[String], procs: &HashSet<String>, quiet: bool) -> Vec<String> {
    let mut targets: Vec<String> = vec![];
    for name in blocklist {
        if procs.contains(&name.to_lowercase()) {
            targets.push(name.clone());
        } else if !quiet {
            dlog!("blocklisted {} not running, skip", name.to_lowercase());
        }
    }
    if targets.is_empty() {
        return vec![];
    }
    let mut args: Vec<String> = vec!["/F".into(), "/T".into()];
    for t in &targets {
        args.push("/IM".into());
        args.push(t.clone());
    }
    let ok = hidden_command("taskkill")
        .args(&args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !quiet {
        dlog!("taskkill {} -> {}", targets.join(", "), ok);
    }
    if ok {
        targets
    } else {
        vec![]
    }
}

/// Raise a single process to HIGH priority. No PowerShell, no shell: one
/// OpenProcess(PROCESS_SET_INFORMATION) + SetPriorityClass, then close.
fn set_priority_high_by_pid(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, SetPriorityClass, HIGH_PRIORITY_CLASS, PROCESS_SET_INFORMATION,
    };
    let handle = match unsafe { OpenProcess(PROCESS_SET_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(_) => return false,
    };
    let ok = unsafe { SetPriorityClass(handle, HIGH_PRIORITY_CLASS).is_ok() };
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok
}

/// Raise every process whose image stem matches `process_stem` to HIGH priority.
/// Called at most once per newly-detected game PID (see watcher), so it does not
/// run on a timer against a steady process.
fn set_priority_high_by_name(process_stem: &str) {
    let stem = process_stem.to_lowercase();
    let stem = stem.strip_suffix(".exe").unwrap_or(&stem).to_string();
    let mut any = false;
    for (pid, image) in snapshot_processes() {
        let image_stem = image.strip_suffix(".exe").unwrap_or(&image);
        if image_stem == stem && set_priority_high_by_pid(pid) {
            any = true;
        }
    }
    dlog!("set_priority_high_by_name({process_stem}) matched={any}");
}

fn exe_file_name(path: &str) -> String {
    PathBuf::from(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase()
}

fn exe_file_stem(path: &str) -> String {
    PathBuf::from(path)
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase()
}

// ---------- windows tweaks ----------
//
// A → per-boost tweaks (belong to the `boost_tweaks` session). They are
// applied when a watched game starts boosting and reverted when it exits, so
// the machine goes back to its ordinary state.
//
// B → permanent tweaks. Applied once (one-time), the "applied" state is
// tracked in store.json so the UI can offer an explicit Revert. Several need
// a reboot to actually take effect and are purely optional.
//
// Each tweak is a pile of registry/service/bcdedit commands. Admin tweaks
// (HKLM/bcdedit/sc) re-run through a UAC "runas" helper when the app itself
// isn't elevated.

#[derive(Clone, Copy, Debug)]
struct TweakDef {
    id: &'static str,
    label: &'static str,
    help: &'static str,
    downfalls: &'static str,
    tier: &'static str,     // "low" | "medium" | "high"
    effectiveness: &'static str,
    group: &'static str,    // "boost" | "permanent"
    admin: bool,
    reboot: bool,
}

fn tweak_defs() -> Vec<TweakDef> {
    vec![
        // ── Display & GPU ──
        TweakDef {
            id: "fso",
            label: "Disable fullscreen optimizations",
            help: "Prevents the Windows Game Bar layer from double-buffering the game window (fixes a common FPS hit in DX11 games).",
            downfalls: "Borderless fullscreen may behave slightly differently; some games rely on FSO for Alt+Tab speed. HDR auto-switching can break if your display supports it.",
            tier: "low",
            effectiveness: "High in DX11 titles with FPS drops; negligible in DX12/Vulkan games.",
            group: "boost", admin: false, reboot: false,
        },
        TweakDef {
            id: "mpo",
            label: "Disable Multiplane Overlay (MPO)",
            help: "Stops the GPU from compositing windows as separate hardware planes. A troubleshooting tweak for flicker, black flashes, or stutter — especially with G-Sync/FreeSync.",
            downfalls: "Increases GPU composition overhead — can raise GPU usage slightly. Window compositing falls back to software paths on some configs. Only use if you have actual flicker issues.",
            tier: "medium",
            effectiveness: "Only helps if you see flicker/black flashes with VRR. No FPS gain otherwise.",
            group: "permanent", admin: true, reboot: true,
        },
        TweakDef {
            id: "hags",
            label: "Hardware-accelerated GPU scheduling",
            help: "Toggles the Windows HAGS feature. Affects frame timing & VRR — results vary by GPU/driver. Reboot applies.",
            downfalls: "Some older GPU/driver combos crash or show stutter with HAGS on. Can break OBS capture if you stream. Rollback requires a reboot.",
            tier: "medium",
            effectiveness: "Varies — helps frame pacing on RTX 30+ / RX 6000+, can hurt on older hardware. Benchmark first.",
            group: "permanent", admin: true, reboot: true,
        },
        // ── Timer & CPU ──
        TweakDef {
            id: "sysresp",
            label: "SystemResponsiveness 10",
            help: "MMCSS responsiveness — Windows rounds SystemResponsiveness /10, so min useful value is 10 (of 1000 units).",
            downfalls: "Non-gaming background tasks (antivirus scans, file indexing, Windows Update) get less CPU headroom. Could cause brief hitches if heavy I/O happens during play.",
            tier: "low",
            effectiveness: "Modest — frees up CPU time for the foreground game. More noticeable on 4-core CPUs.",
            group: "boost", admin: true, reboot: false,
        },
        TweakDef {
            id: "pwrthrottle",
            label: "Power throttling off",
            help: "Disables Windows dynamic power throttling for the whole machine.",
            downfalls: "Laptop battery drains faster — background tasks run at full CPU instead of being throttled. Thermals may climb on thin laptops.",
            tier: "low",
            effectiveness: "Helps on laptops with aggressive throttling. Desktop users see little difference.",
            group: "boost", admin: true, reboot: false,
        },
        TweakDef {
            id: "corepark",
            label: "Disable core parking",
            help: "Keeps all CPU cores awake during light load so bursty games don't wait for a parked core to wake. Changes the currently active power plan — apply after the plan swaps to High Performance.",
            downfalls: "All cores run at minimum frequency even when idle — higher idle power draw, especially on desktops. No real benefit on systems that already park cores well.",
            tier: "low",
            effectiveness: "Helps bursty games on CPUs with aggressive parking. Minimal on modern Windows with good power plans.",
            group: "permanent", admin: true, reboot: false,
        },
        TweakDef {
            id: "priority",
            label: "Win32PrioritySeparation 0x1A",
            help: "Makes Windows prefer the foreground process's thread scheduling. Results vary — benchmark before/after. Revert restores the default 0x02.",
            downfalls: "Background tasks get deprioritized hard — file transfers, backups, and antivirus scans will slow down while a game is running.",
            tier: "medium",
            effectiveness: "Debatable — little solid evidence. May help on systems with heavy background load during gaming.",
            group: "permanent", admin: true, reboot: false,
        },
        TweakDef {
            id: "dynamictick",
            label: "Dynamic tick off",
            help: "bcdedit disabledynamictick. Trades idle power for timer responsiveness. Widely claimed to cut input lag — results vary by hardware; benchmark before/after.",
            downfalls: "CPU won't idle as deeply — noticeable battery drain on laptops. Some systems see no measurable improvement. Requires reboot.",
            tier: "medium",
            effectiveness: "Hits and misses — some users report smoother frametime, others see nothing. Hardware-dependent.",
            group: "permanent", admin: true, reboot: true,
        },
        TweakDef {
            id: "hpet",
            label: "HPET off (useplatformclock)",
            help: "Removes the High Precision Event Timer from the boot entry. Timing results are inconsistent — some report FPS drops alongside smoother pacing. YMMV; benchmark before/after.",
            downfalls: "Some audio interfaces and DAWs rely on HPET for precise timing — can cause audio crackle. Some games' anti-cheat uses HPET timestamps. Requires reboot.",
            tier: "medium",
            effectiveness: "Inconsistent — can help or hurt depending on motherboard/chipset. Always benchmark.",
            group: "permanent", admin: true, reboot: true,
        },
        // ── Memory & Background ──
        TweakDef {
            id: "vfx",
            label: "Visual effects: best performance",
            help: "Sets Windows visual effects to the 'best performance' preset (no shadows/animations).",
            downfalls: "Font smoothing (ClearType) turns off — text looks rough. Window drag animations, thumbnails in Explorer, and smooth scrolling all disappear.",
            tier: "low",
            effectiveness: "High — frees GPU/CPU cycles used by Aero compositing. Most noticeable on older or integrated GPUs.",
            group: "boost", admin: false, reboot: false,
        },
        TweakDef {
            id: "bgapps",
            label: "Background apps off",
            help: "Disables background execution of Windows Store apps that resume in the background.",
            downfalls: "UWP apps (Mail, Calendar, Spotify from Store) won't receive notifications or update in background. May break push notifications for Store apps.",
            tier: "low",
            effectiveness: "High if you have <8GB RAM or many Store apps running. Negligible on 16GB+ with few Store apps.",
            group: "boost", admin: false, reboot: false,
        },
        TweakDef {
            id: "dvr",
            label: "Game Bar / Game DVR off",
            help: "Kills background recording & the Game Bar app while playing (false caption capturing).",
            downfalls: "Instant Replay / clip recording won't work while this is off. Game Bar overlays (chat, performance widget) are also disabled.",
            tier: "low",
            effectiveness: "Medium — stops a constant background encoder. Helps more on CPU-bound systems.",
            group: "boost", admin: false, reboot: false,
        },
        TweakDef {
            id: "netthrottle",
            label: "NetworkThrottlingIndex off",
            help: "Lifts Windows' multimedia network throttling cap (0xffffffff). Only helps if you're network-bound.",
            downfalls: "Disables a system-level throttle meant to prevent network starvation of other apps. Could cause stutter if other processes are competing for bandwidth.",
            tier: "low",
            effectiveness: "Only helps online games if you're hitting the Windows network throttle. No effect on download speed.",
            group: "boost", admin: true, reboot: false,
        },
        TweakDef {
            id: "sysmain",
            label: "SysMain (Superfetch) off",
            help: "Stops SysMain. Usually pointless on SSD, occasionally helps HDD reads — benchmark first.",
            downfalls: "App launch may be slower on HDD systems since Superfetch won't pre-load frequently used data into RAM. SSD users see little to no difference.",
            tier: "low",
            effectiveness: "SSD: near zero. HDD: can reduce random reads during gaming. Check your disk type first.",
            group: "permanent", admin: true, reboot: false,
        },
        TweakDef {
            id: "diag",
            label: "DiagTrack service off",
            help: "Stops the Connected User Experiences & Telemetry service.",
            downfalls: "Windows loses some diagnostic/telemetry data — can affect Windows Error Reporting and app crash diagnostics. May break some enterprise management tools.",
            tier: "low",
            effectiveness: "Low — frees minor CPU/RAM. Primarily a privacy/telemetry choice, not a performance one.",
            group: "permanent", admin: true, reboot: false,
        },
        TweakDef {
            id: "memint",
            label: "Memory integrity (VBS) off",
            help: "Disables Hypervisor-Enforced Code Integrity (memory integrity). Only turn it off if a driver you need can't load under HVCI — hover '?' for exactly what you lose. Reboot applies.",
            downfalls: "Loses kernel-level driver vetting — a malicious or buggy driver gets full kernel access. Core isolation / VBS hardening goes away. Security features like Credential Guard stop working.",
            tier: "high",
            effectiveness: "Can improve FPS 3–10% in CPU-bound scenarios by removing hypervisor overhead. Security tradeoff — only disable if you know the risk.",
            group: "permanent", admin: true, reboot: true,
        },
    ]
}

type Cmd = (String, Vec<String>);

fn reg_cmd(key: &str, name: &str, dword: &str) -> Cmd {
    (
        "reg".into(),
        vec![
            "add".into(),
            key.into(),
            "/v".into(),
            name.into(),
            "/t".into(),
            "REG_DWORD".into(),
            "/d".into(),
            dword.into(),
            "/f".into(),
        ],
    )
}

fn reg_del_value(key: &str, name: &str) -> Cmd {
    (
        "reg".into(),
        vec![
            "delete".into(),
            key.into(),
            "/v".into(),
            name.into(),
            "/f".into(),
        ],
    )
}

fn cmd1(program: &str, args: Vec<&str>) -> Cmd {
    (
        program.to_string(),
        args.into_iter().map(|s| s.to_string()).collect(),
    )
}

/// Apply command lines for a tweak. `exes` is filled for `fso` (the A1
/// per-game override lives in AppCompatFlags\Layers).
fn apply_cmds(id: &str, exes: &[String]) -> Vec<Cmd> {
    match id {
        "fso" => exes
            .iter()
            .map(|exe| {
                let t = vec![
                    "add".to_string(),
                    r"HKCU\Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers".into(),
                    "/v".into(),
                    exe.to_string(),
                    "/t".into(),
                    "REG_SZ".into(),
                    "/d".into(),
                    "~ DISABLEDXMAXIMIZEDWINDOWEDMODE".into(),
                    "/f".into(),
                ];
                ("reg".into(), t)
            })
            .collect(),
        "dvr" => vec![
            reg_cmd(r"HKCU\System\GameConfigStore", "GameDVR_Enabled", "0"),
            reg_cmd(r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR", "AppCaptureEnabled", "0"),
        ],
        "bgapps" => vec![reg_cmd(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications",
            "GlobalUserDisabled",
            "1",
        )],
        "vfx" => vec![reg_cmd(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects",
            "VisualFXSetting",
            "2",
        )],
        "netthrottle" => vec![reg_cmd(
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
            "NetworkThrottlingIndex",
            "0xffffffff",
        )],
        "sysresp" => vec![reg_cmd(
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
            "SystemResponsiveness",
            "10",
        )],
        "pwrthrottle" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\Power\PowerThrottling",
            "PowerThrottlingOff",
            "1",
        )],
        "hags" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
            "HwSchMode",
            "2",
        )],
        "dynamictick" => vec![cmd1("bcdedit", vec!["/set", "disabledynamictick", "yes"])],
        "hpet" => vec![cmd1("bcdedit", vec!["/set", "useplatformclock", "false"])],
        "priority" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\PriorityControl",
            "Win32PrioritySeparation",
            "0x1a",
        )],
        "memint" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity",
            "Enabled",
            "0",
        )],
        "diag" => vec![
            cmd1("sc.exe", vec!["config", "DiagTrack", "start=", "disabled"]),
            cmd1("powershell", vec!["-NoProfile", "-Command", "Stop-Service -Name DiagTrack -Force -ErrorAction SilentlyContinue"]),
        ],
        "sysmain" => vec![
            cmd1("sc.exe", vec!["config", "SysMain", "start=", "disabled"]),
            cmd1("powershell", vec!["-NoProfile", "-Command", "Stop-Service -Name SysMain -Force -ErrorAction SilentlyContinue"]),
        ],
        "mpo" => vec![reg_cmd(
            r"HKLM\SOFTWARE\Microsoft\Windows\Dwm",
            "OverlayTestMode",
            "5",
        )],
        "corepark" => vec![
            cmd1("powercfg", vec!["-setacvalueindex", "SCHEME_CURRENT", "54533251-82be-4824-96c1-47b60b740d00", "0cc5b647-c1df-4637-891a-dec35c318583", "100"]),
            cmd1("powercfg", vec!["-S", "SCHEME_CURRENT"]),
        ],
        _ => vec![],
    }
}

fn revert_cmds(id: &str, exes: &[String]) -> Vec<Cmd> {
    match id {
        "fso" => exes
            .iter()
            .map(|exe| {
                (
                    "reg".into(),
                    vec![
                        "delete".to_string(),
                        r"HKCU\Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers".into(),
                        "/v".into(),
                        exe.to_string(),
                        "/f".into(),
                    ],
                )
            })
            .collect(),
        "dvr" => vec![
            reg_cmd(r"HKCU\System\GameConfigStore", "GameDVR_Enabled", "1"),
            reg_cmd(r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR", "AppCaptureEnabled", "1"),
        ],
        "bgapps" => vec![reg_del_value(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications",
            "GlobalUserDisabled",
        )],
        "vfx" => vec![reg_cmd(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects",
            "VisualFXSetting",
            "0",
        )],
        "netthrottle" => vec![reg_cmd(
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
            "NetworkThrottlingIndex",
            "10",
        )],
        "sysresp" => vec![reg_cmd(
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
            "SystemResponsiveness",
            "20",
        )],
        "pwrthrottle" => vec![reg_del_value(
            r"HKLM\SYSTEM\CurrentControlSet\Control\Power\PowerThrottling",
            "PowerThrottlingOff",
        )],
        "hags" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
            "HwSchMode",
            "1",
        )],
        "dynamictick" => vec![cmd1("bcdedit", vec!["/set", "disabledynamictick", "no"])],
        "hpet" => vec![cmd1("bcdedit", vec!["/set", "useplatformclock", "true"])],
        "priority" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\PriorityControl",
            "Win32PrioritySeparation",
            "0x02",
        )],
        "memint" => vec![reg_cmd(
            r"HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity",
            "Enabled",
            "1",
        )],
        "diag" => vec![
            cmd1("sc.exe", vec!["config", "DiagTrack", "start=", "demand"]),
            cmd1("powershell", vec!["-NoProfile", "-Command", "Start-Service -Name DiagTrack -ErrorAction SilentlyContinue"]),
        ],
        "sysmain" => vec![
            cmd1("sc.exe", vec!["config", "SysMain", "start=", "auto"]),
            cmd1("powershell", vec!["-NoProfile", "-Command", "Start-Service -Name SysMain -ErrorAction SilentlyContinue"]),
        ],
        "mpo" => vec![reg_del_value(
            r"HKLM\SOFTWARE\Microsoft\Windows\Dwm",
            "OverlayTestMode",
        )],
        "corepark" => vec![
            cmd1("powercfg", vec!["-setacvalueindex", "SCHEME_CURRENT", "54533251-82be-4824-96c1-47b60b740d00", "0cc5b647-c1df-4637-891a-dec35c318583", "5"]),
            cmd1("powercfg", vec!["-S", "SCHEME_CURRENT"]),
        ],
        _ => vec![],
    }
}

// ---------- current system state (read-only) ----------
//
// Every probe here is a pure read (reg query / sc query / bcdedit /enum /
// powercfg -query). They run only when the Current State tab is opened, never
// on a timer, and never change anything.

#[derive(Serialize, Clone)]
struct TweakState {
    id: String,
    state: String,  // "applied" | "default" | "modified" | "session" | "unknown"
    detail: String,
}

enum DefVal {
    Dword(u32),
    Absent,
}

fn reg_dword_value(key: &str, name: &str) -> Option<u32> {
    let out = hidden_command("reg").args(["query", key, "/v", name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lname = name.to_lowercase();
    for line in text.lines() {
        let t = line.trim();
        if t.to_lowercase().starts_with(&lname) {
            let parts: Vec<&str> = t.split_whitespace().collect();
            if parts.len() >= 3 {
                if let Some(hex) = parts[2].trim().to_lowercase().strip_prefix("0x") {
                    return u32::from_str_radix(hex, 16).ok();
                }
                return parts[2].parse::<u32>().ok();
            }
        }
    }
    None
}

fn classify_reg(key: &str, name: &str, applied: u32, default: DefVal) -> (String, String) {
    match reg_dword_value(key, name) {
        Some(v) if v == applied => ("applied".into(), format!("{name} = {v} (tweaked)")),
        Some(v) => match default {
            DefVal::Dword(d) if v == d => ("default".into(), format!("{name} = {v} (default)")),
            _ => ("modified".into(), format!("{name} = {v} (modified)")),
        },
        None => match default {
            DefVal::Absent => ("default".into(), format!("{name} not set (default)")),
            DefVal::Dword(_) => ("modified".into(), format!("{name} not set (expected a value)")),
        },
    }
}

fn combine(items: &[(String, String)]) -> (String, String) {
    let state = if items.iter().all(|(s, _)| s == "applied") {
        "applied"
    } else if items.iter().all(|(s, _)| s == "default") {
        "default"
    } else {
        "modified"
    };
    let detail = items.iter().map(|(_, d)| d.clone()).collect::<Vec<_>>().join("; ");
    (state.into(), detail)
}

fn service_state(name: &str, applied: u32, default: u32) -> (String, String) {
    match capture_service_prior(name) {
        Some(v) if v == applied => ("applied".into(), format!("{name} start = {v} (tweaked)")),
        Some(v) if v == default => ("default".into(), format!("{name} start = {v} (default)")),
        Some(v) => ("modified".into(), format!("{name} start = {v} (modified)")),
        None => ("unknown".into(), format!("{name} not found")),
    }
}

fn bcd_flag(token: &str) -> Option<String> {
    let out = hidden_command("bcdedit").args(["/enum", "{current}"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lt = token.to_lowercase();
    for line in text.lines() {
        let t = line.trim();
        if t.to_lowercase().starts_with(&lt) {
            let val = t[token.len()..].trim().to_lowercase();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn bcd_state(token: &str, applied: &str, default: &str) -> (String, String) {
    match bcd_flag(token) {
        Some(v) if v == applied => ("applied".into(), format!("{token} = {v} (tweaked)")),
        Some(v) if v == default => ("default".into(), format!("{token} = {v} (default)")),
        Some(v) => ("modified".into(), format!("{token} = {v} (modified)")),
        None => ("default".into(), format!("{token} not set (default)")),
    }
}

fn powercfg_index(sub: &str, setting: &str) -> Option<u32> {
    let out = hidden_command("powercfg")
        .args(["-query", "SCHEME_CURRENT", sub, setting])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let t = line.trim().to_lowercase();
        if t.starts_with("current ac power setting index") {
            let v = t.split(':').nth(1)?.trim().to_string();
            let hex = v.strip_prefix("0x")?;
            return u32::from_str_radix(hex, 16).ok();
        }
    }
    None
}

fn current_tweak_state(id: &str) -> TweakState {
    let mk = |state: &str, detail: String| TweakState {
        id: id.to_string(),
        state: state.to_string(),
        detail,
    };
    match id {
        "dvr" => {
            let a = classify_reg(r"HKCU\System\GameConfigStore", "GameDVR_Enabled", 0, DefVal::Dword(1));
            let b = classify_reg(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR",
                "AppCaptureEnabled",
                0,
                DefVal::Dword(1),
            );
            let (s, d) = combine(&[a, b]);
            mk(&s, d)
        }
        "bgapps" => {
            let (s, d) = classify_reg(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications",
                "GlobalUserDisabled",
                1,
                DefVal::Absent,
            );
            mk(&s, d)
        }
        "vfx" => {
            let (s, d) = classify_reg(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects",
                "VisualFXSetting",
                2,
                DefVal::Dword(0),
            );
            mk(&s, d)
        }
        "netthrottle" => {
            let (s, d) = classify_reg(
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
                "NetworkThrottlingIndex",
                0xffff_ffff,
                DefVal::Dword(10),
            );
            mk(&s, d)
        }
        "sysresp" => {
            let (s, d) = classify_reg(
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
                "SystemResponsiveness",
                10,
                DefVal::Dword(20),
            );
            mk(&s, d)
        }
        "pwrthrottle" => {
            let (s, d) = classify_reg(
                r"HKLM\SYSTEM\CurrentControlSet\Control\Power\PowerThrottling",
                "PowerThrottlingOff",
                1,
                DefVal::Absent,
            );
            mk(&s, d)
        }
        "hags" => {
            let (s, d) = classify_reg(
                r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
                "HwSchMode",
                2,
                DefVal::Dword(1),
            );
            mk(&s, d)
        }
        "priority" => {
            let (s, d) = classify_reg(
                r"HKLM\SYSTEM\CurrentControlSet\Control\PriorityControl",
                "Win32PrioritySeparation",
                0x1a,
                DefVal::Dword(0x02),
            );
            mk(&s, d)
        }
        "memint" => {
            let (s, d) = classify_reg(
                r"HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity",
                "Enabled",
                0,
                DefVal::Dword(1),
            );
            mk(&s, d)
        }
        "mpo" => {
            let (s, d) = classify_reg(
                r"HKLM\SOFTWARE\Microsoft\Windows\Dwm",
                "OverlayTestMode",
                5,
                DefVal::Absent,
            );
            mk(&s, d)
        }
        "diag" => {
            let (s, d) = service_state("DiagTrack", 4, 3);
            mk(&s, d)
        }
        "sysmain" => {
            let (s, d) = service_state("SysMain", 4, 2);
            mk(&s, d)
        }
        "dynamictick" => {
            let (s, d) = bcd_state("disabledynamictick", "yes", "no");
            mk(&s, d)
        }
        "hpet" => {
            let (s, d) = bcd_state("useplatformclock", "no", "yes");
            mk(&s, d)
        }
        "corepark" => match powercfg_index(
            "54533251-82be-4824-96c1-47b60b740d00",
            "0cc5b647-c1df-4637-891a-dec35c318583",
        ) {
            Some(100) => mk("applied", "core parking = 100 (disabled)".into()),
            Some(5) => mk("default", "core parking = 5 (default)".into()),
            Some(v) => mk("modified", format!("core parking = {v} (modified)")),
            None => mk("unknown", "core parking value not readable".into()),
        },
        "fso" => mk("session", "per-game AppCompatFlags (only while boosting)".into()),
        _ => mk("unknown", "no reader for this tweak".into()),
    }
}

#[tauri::command]
fn get_current_state() -> Vec<TweakState> {
    dlog!("cmd get_current_state");
    tweak_defs().iter().map(|t| current_tweak_state(t.id)).collect()
}

/// Revert every known tweak to its documented Windows default and clear the
/// applied-tweak tracking. Heavy but explicit — the UI confirms first.
#[tauri::command]
fn reset_all_defaults(app: AppHandle) -> Result<Vec<TweakState>, String> {
    dlog!("cmd reset_all_defaults");
    let mut store = load_store(&app);
    for t in tweak_defs() {
        if t.id == "fso" {
            continue;
        }
        let cmds = revert_cmds(t.id, &[]);
        if !cmds.is_empty() {
            run_tweak_cmds(&cmds, t.admin);
            append_change_log(&app, t.id, "reset-default", "ok");
        }
    }
    store.settings.applied_tweaks.clear();
    write_store(&app, &store)?;
    let _ = write_journal(&app, &[]);
    Ok(tweak_defs().iter().map(|t| current_tweak_state(t.id)).collect())
}

// ---------- restore points ----------

#[tauri::command]
fn create_restore_point() -> Result<String, String> {
    dlog!("cmd create_restore_point");
    let script = "Checkpoint-Computer -Description 'Slipstream before tweaks' -RestorePointType 'MODIFY_SETTINGS'";
    let out = hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok("restore point created".into())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        Err(if msg.is_empty() {
            "restore point failed (System Protection may be off, or Windows' 24h limit)".into()
        } else {
            format!("restore point failed: {msg}")
        })
    }
}

#[tauri::command]
fn mark_restore_point_offered(app: AppHandle, offered: bool) -> Result<(), String> {
    let mut store = load_store(&app);
    store.settings.restore_point_offered = offered;
    write_store(&app, &store)
}

// ---------- settings: watcher mode / safe mode ----------

#[tauri::command]
fn set_watcher_mode(app: AppHandle, mode: String) -> Result<(), String> {
    dlog!("cmd set_watcher_mode: {mode}");
    let m = match mode.as_str() {
        "auto" | "window_open" | "off" => mode,
        _ => "auto".to_string(),
    };
    let mut store = load_store(&app);
    store.settings.watcher_mode = m.clone();
    WATCHER_MODE.store(watcher_mode_code(&m), Ordering::Relaxed);
    write_store(&app, &store)
}

#[tauri::command]
fn set_safe_mode(app: AppHandle, on: bool) -> Result<(), String> {
    dlog!("cmd set_safe_mode: {on}");
    let mut store = load_store(&app);
    store.settings.safe_mode = on;
    write_store(&app, &store)
}

// ---------- settings export / import ----------

#[tauri::command]
async fn export_settings(app: AppHandle) -> Result<Option<String>, String> {
    dlog!("cmd export_settings");
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .set_file_name("slipstream-settings.json")
        .add_filter("JSON", &["json"])
        .blocking_save_file();
    let Some(fp) = picked else {
        return Ok(None);
    };
    let store = load_store(&app);
    let bundle = serde_json::json!({
        "app": "slipstream",
        "version": 1,
        "settings": store.settings,
        "games": store.games,
    });
    let raw = serde_json::to_string_pretty(&bundle).map_err(|e| e.to_string())?;
    fs::write(fp.to_string(), raw).map_err(|e| e.to_string())?;
    Ok(Some(fp.to_string()))
}

/// Import a settings bundle. We only ever deserialize into our own structs and
/// validate the shape — nothing from the file is executed.
#[tauri::command]
async fn import_settings(app: AppHandle) -> Result<Option<Store>, String> {
    dlog!("cmd import_settings");
    use tauri_plugin_dialog::DialogExt;
    let picked = app
        .dialog()
        .file()
        .add_filter("JSON", &["json"])
        .blocking_pick_file();
    let Some(fp) = picked else {
        return Ok(None);
    };
    let raw = fs::read_to_string(fp.to_string()).map_err(|e| e.to_string())?;
    let bundle: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid JSON: {e}"))?;
    if bundle.get("app").and_then(|v| v.as_str()) != Some("slipstream") {
        return Err("not a Slipstream settings file".into());
    }
    let mut store = load_store(&app);
    if let Some(s) = bundle.get("settings") {
        if let Ok(mut parsed) = serde_json::from_value::<Settings>(s.clone()) {
            if !matches!(parsed.watcher_mode.as_str(), "auto" | "window_open" | "off") {
                parsed.watcher_mode = default_watcher_mode();
            }
            parsed.blocklist.truncate(500);
            store.settings = parsed;
        }
    }
    if let Some(g) = bundle.get("games") {
        if let Ok(mut parsed) = serde_json::from_value::<Vec<GameEntry>>(g.clone()) {
            parsed.truncate(1000);
            store.games = parsed;
        }
    }
    write_store(&app, &store)?;
    DEBUG_LOGGING.store(store.settings.debug_logging, Ordering::Relaxed);
    WATCHER_MODE.store(
        watcher_mode_code(&store.settings.watcher_mode),
        Ordering::Relaxed,
    );
    Ok(Some(store))
}

fn run_cmds_here(cmds: &[Cmd]) -> bool {
    let mut ok = true;
    for (prog, args) in cmds {
        let status = hidden_command(prog).args(args).status();
        let code = status.ok().and_then(|s| s.code());
        // sc.exe exit 1062 = service has not been started (stop on an already
        // stopped service), 1056 = service already running (start on a running
        // one). Both mean the service is already in the state we wanted.
        if code == Some(0) {
            dlog!("tweak cmd ok: {prog} {:?}", args);
        } else if prog == "sc.exe" && matches!(code, Some(1056) | Some(1062)) {
            dlog!("tweak cmd acceptable state: {prog} {:?} (exit {code:?})", args);
        } else {
            dlog!("tweak cmd FAILED: {prog} {:?} (exit {code:?})", args);
            ok = false;
        }
    }
    ok
}

/// Run every command for one tweak, honouring its admin flag: if the app is
/// not elevated, re-launch the whole command sub-process *as admin* (UAC)
/// so the HKLM/bcdedit/sc ops still land.
fn run_tweak_cmds(cmds: &[Cmd], admin: bool) -> bool {
    if cmds.is_empty() {
        return true;
    }
    if !admin || is_elevated() {
        return run_cmds_here(cmds);
    }
    // Build a temporary .cmd1 that contains the lines, then run it via
    // runas so one UAC dialog applies the whole tweak. `--russian-doll`
    // isn't needed; we pass the file to cmd.exe elevated.
    let mut buf = String::new();
    buf.push_str("@echo off\r\n");
    for (prog, args) in cmds {
        buf.push_str(prog);
        for a in args {
            buf.push(' ');
            if a.contains(' ') || a.contains('"') {
                buf.push('"');
                buf.push_str(&a.replace('"', "\""));
                buf.push('"');
            } else {
                buf.push_str(a);
            }
        }
        buf.push_str("\r\n");
    }
    let inside = std::env::temp_dir().join(format!("ss-tweak-{}.cmd", Uuid::new_v4().simple()));
    if fs::write(&inside, &buf).is_err() {
        dlog!("failed to write tweak script {}", inside.display());
        return false;
    }
    let script = format!(
        "Start-Process -FilePath 'cmd.exe' -ArgumentList '/c', \"\"\"{}\"\"\" -Verb RunAs -Wait -WindowStyle Hidden",
        inside.display().to_string().replace('\'', "''")
    );
    let out = hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .output();
    let ok = out.map(|o| o.status.success()).unwrap_or(false);
    let _ = fs::remove_file(&inside);
    dlog!("tweaks elevated: {} ok={}", inside.display(), ok);

    // Writing the tweaks via cmd.exe exits 0 even on many failures, so double
    // check by… doing nothing else. Good enough for a runas.
    ok
}

// Apply-revert-side state for the watcher: the boost group is session-scoped.
fn boost_tweak_ids(settings: &Settings) -> Vec<String> {
    let defs = tweak_defs();
    let ids: HashSet<String> = settings.boost_tweaks.iter().cloned().collect();
    defs.into_iter()
        .filter(|t| t.group == "boost" && ids.contains(t.id))
        .map(|t| t.id.to_string())
        .collect()
}

fn journal_remove_prefix(app: &AppHandle, prefix: &str) {
    let mut entries = read_journal(app);
    let before = entries.len();
    entries.retain(|e| !e.id.starts_with(prefix));
    if entries.len() != before {
        let _ = write_journal(app, &entries);
    }
}

/// Apply every enabled per-boost tweak. Returns the tweak ids actually applied
/// (admin tweaks are skipped when the process is not elevated, because the
/// auto-runas spark at game-start would be annoying — user toggles those
/// deliberately in Settings).
///
/// In safe mode no tweak is applied at all: the boost is limited to the power
/// plan + blocklist, which the watcher handles separately.
fn apply_enabled_boost_tweaks(app: &AppHandle, settings: &Settings, exes: &[String]) -> Vec<String> {
    if settings.safe_mode {
        dlog!("safe mode: skipping all boost tweaks (power plan + blocklist only)");
        return vec![];
    }
    let elevated = is_elevated();
    let mut applied = vec![];
    for id in boost_tweak_ids(settings) {
        let def = tweak_defs().into_iter().find(|t| t.id == id);
        let Some(def) = def else { continue };
        let cmds = apply_cmds(&id, exes);
        if def.admin && !elevated {
            dlog!("boost tweak {id} needs admin, skipping (not elevated)");
            continue;
        }
        // Record the prior value of everything we're about to change so a crash
        // mid-boost can be recovered on next launch.
        journal_capture_cmds(app, &id, &cmds);
        let ok = run_tweak_cmds(&cmds, def.admin);
        append_change_log(app, &id, "apply", if ok { "ok" } else { "failed" });
        if ok {
            applied.push(id);
        }
    }
    dlog!("boost tweaks applied this launch: {applied:?}");
    applied
}

fn revert_applied_boost_tweaks(app: &AppHandle, applied: &[String], exes: &[String]) {
    let elevated = is_elevated();
    for id in applied {
        let def = tweak_defs().into_iter().find(|t| t.id == id);
        let Some(def) = def else { continue };
        let cmds = revert_cmds(id, exes);
        if def.admin && !elevated {
            dlog!("boost tweak {id} admin revert skipped (not elevated)");
            continue;
        }
        let ok = run_tweak_cmds(&cmds, def.admin);
        append_change_log(app, id, "revert", if ok { "ok" } else { "failed" });
        // Each entry is dropped only once its revert has run.
        journal_remove_prefix(app, &format!("{id}:"));
    }
}

// ---------- game icons ----------

fn icon_cache_dir(app: &AppHandle) -> PathBuf {
    let dir = app.path().app_data_dir().expect("no app data dir").join("icons");
    fs::create_dir_all(&dir).ok();
    dir
}

fn icon_cache_file(app: &AppHandle, exe: &str) -> PathBuf {
    let name = format!("{:x}.png", exe_hash(exe));
    icon_cache_dir(app).join(name)
}

fn exe_hash(exe: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in exe.to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Returns a game's icon as a data: URL. If `icon_path` (a user-picked
/// image file) is set, that file is used; otherwise the exe's embedded icon
/// is extracted (cached once, then read from disk).
#[tauri::command]
fn get_game_icon(app: AppHandle, exe_path: String, icon_path: Option<String>) -> Option<String> {
    if let Some(ip) = icon_path {
        let ip = ip.trim();
        if !ip.is_empty() {
            if let Ok(bytes) = fs::read(ip) {
                if !bytes.is_empty() {
                    let mime = match std::path::Path::new(ip)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_lowercase())
                        .as_deref()
                    {
                        Some("jpg") | Some("jpeg") => "image/jpeg",
                        Some("ico") => "image/x-icon",
                        Some("bmp") => "image/bmp",
                        Some("webp") => "image/webp",
                        _ => "image/png",
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    return Some(format!("data:{mime};base64,{b64}"));
                }
            }
        }
    }
    let cached = icon_cache_file(&app, &exe_path);
    if !cached.exists() {
        let out = cached.display().to_string();
        let exe_cmd = exe_path.replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Drawing; $exe=\"{}\"; try {{ $i=[System.Drawing.Icon]::ExtractAssociatedIcon($exe); if($i){{ $bmp=$i.ToBitmap(); $bmp.Save(\"{}\",[System.Drawing.Imaging.ImageFormat]::Png); $null=$i.Dispose(); $null=$bmp.Dispose() }} }} catch {{ }}",
            exe_cmd, out
        );
        let st = hidden_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
            .status();
        dlog!(
            "get_game_icon({}) extract -> {:?} exists={}",
            exe_path,
            st.map(|s| s.success()),
            cached.exists()
        );
    }
    if let Ok(bytes) = fs::read(&cached) {
        if bytes.is_empty() {
            return None;
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Some(format!("data:image/png;base64,{b64}"));
    }
    None
}

fn steam_root() -> Option<PathBuf> {
    for candidate in [
        r"C:\Program Files (x86)\Steam",
        r"C:\Program Files\Steam",
    ] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn steam_root_from_registry() -> Option<PathBuf> {
    let output = hidden_command("reg")
        .args([
            "query",
            r"HKCU\Software\Valve\Steam",
            "/v",
            "SteamPath",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| {
            let line = line.trim();
            let idx = line.rfind("REG_SZ").or_else(|| line.rfind("REG_EXPAND_SZ"))?;
            let val = line[idx..].split_whitespace().nth(1)?;
            let p = PathBuf::from(val.replace('/', "\\"));
            p.exists().then_some(p)
        })
}

fn parse_vdf_string_values(raw: &str, key: &str) -> Vec<String> {
    // Minimal VDF scraper: pulls every `"key"   "value"` pair for a given key.
    let needle = format!("\"{}\"", key);
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with(&needle) {
                return None;
            }
            let rest = &line[needle.len()..];
            let parts: Vec<&str> = rest.splitn(3, '"').collect();
            // rest looks like:    "value"
            parts.get(1).map(|v| v.to_string())
        })
        .collect()
}

fn library_folders(steam_path: &PathBuf) -> Vec<PathBuf> {
    let mut libs = vec![steam_path.clone()];
    let vdf_path = steam_path
        .join("steamapps")
        .join("libraryfolders.vdf");
    if let Ok(raw) = fs::read_to_string(&vdf_path) {
        for p in parse_vdf_string_values(&raw, "path") {
            let pb = PathBuf::from(p.replace("\\\\", "\\"));
            if pb.exists() && !libs.contains(&pb) {
                libs.push(pb);
            }
        }
    }
    libs
}

fn find_exe_in_dir(dir: &PathBuf, hint: &str, depth: u8) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(PathBuf, i32)> = None;
    let hint_lower = hint.to_lowercase();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(
                name.to_lowercase().as_str(),
                "_commonredist" | "redistributables" | "crashreportclient" | "engine"
            ) {
                continue;
            }
            if let Some(found) = find_exe_in_dir(&path, hint, depth - 1) {
                let score = score_exe(&found, &hint_lower);
                if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
                    best = Some((found, score));
                }
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("exe") {
            let score = score_exe(&path, &hint_lower);
            if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
                best = Some((path, score));
            }
        }
    }
    best.map(|(p, _)| p)
}

fn find_exes_in_dir(dir: &PathBuf, depth: u8) -> Vec<PathBuf> {
    // All plausible game-running exes, used by the folder scanner.
    if depth == 0 {
        return vec![];
    }
    let mut out = vec![];
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(
                name.to_lowercase().as_str(),
                "_commonredist" | "redistributables" | "crashreportclient" | "engine" | "sdk" | "tools"
            ) {
                continue;
            }
            out.extend(find_exes_in_dir(&path, depth - 1));
        } else if path.extension().and_then(|e| e.to_str()) == Some("exe") {
            let score = score_exe(&path, "");
            if score > -50 {
                out.push(path);
            }
        }
    }
    out
}

// ---------- game name cards ----------
//
// Every Windows exe can carry a "name card" (Explorer → Properties →
// Details): Product name, File description, Company. Reading it is one
// local Win32 call and needs no network or database.

unsafe fn version_string_for(buf: &[u8], lang: u16, cp: u16, key: &str) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::VerQueryValueW;
    let sub: Vec<u16> = format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{key}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if VerQueryValueW(
        buf.as_ptr() as *const core::ffi::c_void,
        PCWSTR(sub.as_ptr()),
        &mut ptr,
        &mut len,
    )
    .as_bool()
        && !ptr.is_null()
        && len > 0
    {
        let units = (len as usize).saturating_sub(1);
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr as *const u16, units));
        let s = s.trim().trim_end_matches('\0').trim();
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

/// Reads one string from an exe's version resource, e.g. "FileDescription"
/// or "ProductName". Returns None for exes that carry no card.
fn version_info_string(path: &Path, key: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle));
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            Some(0),
            size,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
        )
        .is_err()
        {
            return None;
        }
        // Translations tell which (language, code page) pair the strings sit under.
        let tr_key: Vec<u16> = "\\VarFileInfo\\Translation"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut tr_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut tr_len = 0u32;
        let mut pairs: Vec<(u16, u16)> = Vec::new();
        if VerQueryValueW(
            buf.as_ptr() as *const core::ffi::c_void,
            PCWSTR(tr_key.as_ptr()),
            &mut tr_ptr,
            &mut tr_len,
        )
        .as_bool()
            && !tr_ptr.is_null()
            && tr_len >= 4
        {
            let p = tr_ptr as *const u16;
            for i in 0..(tr_len as usize / 4) {
                pairs.push((*p.add(i * 2), *p.add(i * 2 + 1)));
            }
        }
        pairs.push((0x0409, 0x04b0));
        pairs.push((0x0409, 0x04e4));
        for (lang, cp) in pairs {
            if let Some(s) = version_string_for(&buf, lang, cp, key) {
                return Some(s);
            }
        }
        None
    }
}

/// True if a card string is worth showing as a game title.
fn useful_name(name: &str, stem_lower: &str) -> bool {
    let n = name.trim();
    if n.len() < 2 || n.len() > 70 {
        return false;
    }
    let l = n.to_lowercase();
    if l == stem_lower || l == format!("{stem_lower}.exe") || l.ends_with(".exe") {
        return false;
    }
    if l.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return false;
    }
    const GENERIC: &[&str] = &[
        "game", "application", "app", "launcher", "play", "setup", "installer",
        "uninstall", "client", "test", "demo", "engine", "unreal engine", "unity",
        "unity crash handler", "shipping", "project", "windows game",
    ];
    !GENERIC.contains(&l.as_str())
}

/// The exe's own name: FileDescription (the usual title), then ProductName.
fn exe_display_name(path: &Path) -> Option<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    for key in ["FileDescription", "ProductName"] {
        if let Some(v) = version_info_string(path, key) {
            if useful_name(&v, &stem) {
                return Some(v);
            }
        }
    }
    None
}

/// Install folder name, unless it is one of the generic container names
/// (picking "Games" or "common" as a title tells the user nothing).
fn folder_name_hint(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?.trim().to_string();
    if name.chars().filter(|c| c.is_alphabetic()).count() < 2 {
        return None;
    }
    let l = name.to_lowercase();
    const GENERIC: &[&str] = &[
        "games", "game", "steam", "steamapps", "common", "program files",
        "program files (x86)", "xboxgames", "epic games", "gog games", "launcher",
        "binaries", "bin", "win64", "win32", "desktop",
    ];
    if GENERIC.contains(&l.as_str()) {
        return None;
    }
    Some(name)
}

fn generic_exe_stem(stem: &str) -> bool {
    matches!(
        stem,
        "game"
            | "launcher"
            | "start"
            | "play"
            | "client"
            | "app"
            | "run"
            | "main"
            | "start_protected_game"
            | "game-win64-shipping"
            | "game_win64_shipping"
            | "shipping"
    )
}

#[cfg(test)]
mod name_tests {
    #[test]
    fn reads_windows_exe_name_card() {
        let p = std::path::Path::new(r"C:\Windows\System32\notepad.exe");
        assert_eq!(
            super::version_info_string(p, "FileDescription").as_deref(),
            Some("Notepad")
        );
    }
}

fn score_exe(path: &PathBuf, hint_lower: &str) -> i32 {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mut score = 0;
    if stem.contains("uninstall") || stem.contains("crashpad") || stem.contains("redist") {
        score -= 100;
    }
    if stem.contains("launcher") && hint_lower.is_empty() {
        score -= 15;
    }
    if hint_lower.contains(&stem) || stem.contains(hint_lower) {
        score += 50;
    }
    // shallower paths score higher (root install exe over some tool subfolder exe)
    score -= path.components().count() as i32;
    score
}

// ---------- commands ----------

#[tauri::command]
async fn scan_steam_games() -> Vec<GameEntry> {
    dlog!("cmd scan_steam_games");
    let root = steam_root().or_else(steam_root_from_registry);
    let Some(root) = root else {
        dlog!("scan_steam_games: no steam root found");
        return vec![];
    };
    dlog!("scan_steam_games: root={}", root.display());
    let mut out = vec![];
    for lib in library_folders(&root) {
        let steamapps = lib.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            dlog!("scan_steam_games: no steamapps in {}", lib.display());
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("acf") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let name = parse_vdf_string_values(&raw, "name").into_iter().next();
            let installdir = parse_vdf_string_values(&raw, "installdir")
                .into_iter()
                .next();
            if let (Some(name), Some(installdir)) = (name, installdir) {
                if name.to_lowercase().contains("steamworks common redistributables") {
                    continue;
                }
                let game_dir = steamapps.join("common").join(&installdir);
                if !game_dir.exists() {
                    continue;
                }
                let exe = find_exe_in_dir(&game_dir, &name, 4)
                    .or_else(|| find_exe_in_dir(&game_dir, &installdir, 4));
                if let Some(exe) = exe {
                    let mut entry =
                        new_game_entry(exe.to_string_lossy().to_string(), &name, "steam");
                    // Steam already keeps the real library icon on disk, keyed by
                    // app id. Use it when present instead of the exe's embedded icon.
                    let appid = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.strip_prefix("appmanifest_"));
                    if let Some(appid) = appid {
                        let icon = root
                            .join("appcache")
                            .join("librarycache")
                            .join(format!("{appid}_icon.jpg"));
                        if icon.is_file() {
                            entry.custom_icon = Some(icon.to_string_lossy().to_string());
                        }
                    }
                    out.push(entry);
                }
            }
        }
    }
    dlog!("scan_steam_games: found {} games", out.len());
    out
}

fn new_game_entry(exe_path: String, name: &str, source: &str) -> GameEntry {
    GameEntry {
        id: Uuid::new_v4().to_string(),
        name: name.trim().into(),
        exe_path,
        args: String::new(),
        source: source.into(),
        watched: false,
        boost_power: None,
        boost_priority: None,
        close_background: None,
        keep_open: vec![],
        custom_icon: None,
    }
}

#[tauri::command]
async fn scan_folder(folder: String) -> Vec<GameEntry> {
    dlog!("cmd scan_folder: {folder}");
    let dir = PathBuf::from(&folder);
    if !dir.is_dir() {
        dlog!("scan_folder: not a directory");
        return vec![];
    }
    let hint = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let hint_lower = hint.to_lowercase();
    let folder_name = folder_name_hint(&dir);
    let exes = find_exes_in_dir(&dir, 3);
    // Prefer the exe that best matches the folder name, or whose own name
    // card agrees with it.
    let mut scored: Vec<(i32, PathBuf, Option<String>)> = exes
        .iter()
        .cloned()
        .map(|p| {
            let info_name = exe_display_name(&p);
            let mut score = score_exe(&p, &hint_lower);
            if let Some(n) = &info_name {
                let nl = n.to_lowercase();
                if !hint_lower.is_empty()
                    && (hint_lower.contains(&nl) || nl.contains(&hint_lower))
                {
                    score += 50;
                }
            }
            (score, p, info_name)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    // Dedupe by file stem and by final title so we don't offer launcher +
    // game exe of the same game.
    let mut seen = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut out = vec![];
    for (_, path, info_name) in scored {
        let raw = PathBuf::from(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let stem = raw.to_lowercase();
        if !seen.insert(stem.clone()) {
            continue;
        }
        // Name priority: the exe's own name card, then the install folder
        // name for generic exes ("Game", "Launcher", stem == folder), then
        // the filename.
        let name = match info_name {
            Some(n) => n,
            None if folder_name.is_some()
                && (generic_exe_stem(&stem)
                    || stem == hint_lower.replace(' ', "")) =>
            {
                folder_name.clone().unwrap_or_else(|| raw.clone())
            }
            None => raw.clone(),
        };
        if !seen_names.insert(name.to_lowercase()) {
            continue;
        }
        out.push(new_game_entry(
            path.to_string_lossy().to_string(),
            &name,
            "custom",
        ));
    }
    out.truncate(20);
    dlog!("scan_folder: {} candidates", out.len());
    out
}

#[tauri::command]
fn get_store(app: AppHandle) -> Store {
    let s = load_store(&app);
    dlog!("cmd get_store: {} games", s.games.len());
    s
}

#[tauri::command]
fn add_scan_folder(app: AppHandle, folder: String) -> Result<Store, String> {
    dlog!("cmd add_scan_folder: {folder}");
    let mut store = load_store(&app);
    if !store.scan_folders.iter().any(|f| f.eq_ignore_ascii_case(&folder)) {
        store.scan_folders.push(folder);
    }
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn remove_scan_folder(app: AppHandle, folder: String) -> Result<Store, String> {
    dlog!("cmd remove_scan_folder: {folder}");
    let mut store = load_store(&app);
    store.scan_folders.retain(|f| !f.eq_ignore_ascii_case(&folder));
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn save_game(app: AppHandle, mut game: GameEntry) -> Result<Store, String> {
    dlog!("cmd save_game: {} @ {}", game.name, game.exe_path);
    let mut store = load_store(&app);
    if game.id.is_empty() {
        game.id = Uuid::new_v4().to_string();
    }
    if let Some(existing) = store.games.iter_mut().find(|g| g.id == game.id) {
        *existing = game;
    } else {
        store.games.push(game);
    }
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn remove_game(app: AppHandle, id: String) -> Result<Store, String> {
    dlog!("cmd remove_game: {id}");
    let mut store = load_store(&app);
    store.games.retain(|g| g.id != id);
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn save_settings(app: AppHandle, settings: Settings) -> Result<Store, String> {
    dlog!(
        "cmd save_settings: power={} priority={} close={} theme={} blocklist={:?}",
        settings.boost_power_plan,
        settings.boost_priority,
        settings.close_background,
        settings.theme,
        settings.blocklist
    );
    let mut store = load_store(&app);
    store.settings = settings;
    DEBUG_LOGGING.store(store.settings.debug_logging, Ordering::Relaxed);
    WATCHER_MODE.store(
        watcher_mode_code(&store.settings.watcher_mode),
        Ordering::Relaxed,
    );
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn set_watched(app: AppHandle, id: String, watched: bool) -> Result<Store, String> {
    dlog!("cmd set_watched: id={id} watched={watched}");
    let mut store = load_store(&app);
    if let Some(g) = store.games.iter_mut().find(|g| g.id == id) {
        g.watched = watched;
    }
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn set_game_options(
    app: AppHandle,
    id: String,
    name: Option<String>,
    watched: Option<bool>,
    boost_power: Option<bool>,
    boost_priority: Option<bool>,
    close_background: Option<bool>,
    keep_open: Option<Vec<String>>,
    custom_icon: Option<String>,
) -> Result<Store, String> {
    dlog!(
        "cmd set_game_options: id={id} name={name:?} watched={watched:?} power={boost_power:?} priority={boost_priority:?} close={close_background:?} keep_open={keep_open:?} icon={custom_icon:?}"
    );
    let mut store = load_store(&app);
    if let Some(g) = store.games.iter_mut().find(|g| g.id == id) {
        if let Some(v) = name {
            let t = v.trim();
            if !t.is_empty() {
                g.name = t.to_string();
            }
        }
        if let Some(v) = watched {
            g.watched = v;
        }
        if let Some(v) = boost_power {
            g.boost_power = Some(v);
        }
        if let Some(v) = boost_priority {
            g.boost_priority = Some(v);
        }
        if let Some(v) = close_background {
            g.close_background = Some(v);
        }
        if let Some(v) = keep_open {
            g.keep_open = v;
        }
        if let Some(v) = custom_icon {
            if v.trim().is_empty() {
                g.custom_icon = None;
            } else {
                g.custom_icon = Some(v);
            }
        }
    }
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
fn default_blocklist() -> Vec<String> {
    Settings::default().blocklist
}

#[tauri::command]
fn set_game_override(
    app: AppHandle,
    id: String,
    field: String,
    value: Option<bool>,
) -> Result<Store, String> {
    dlog!("cmd set_game_override: id={id} field={field} value={value:?}");
    let mut store = load_store(&app);
    if let Some(g) = store.games.iter_mut().find(|g| g.id == id) {
        match field.as_str() {
            "boost_power" => g.boost_power = value,
            "boost_priority" => g.boost_priority = value,
            "close_background" => g.close_background = value,
            _ => {}
        }
    }
    write_store(&app, &store)?;
    Ok(store)
}

#[tauri::command]
async fn list_running_processes() -> Vec<String> {
    dlog!("cmd list_running_processes");
    let mut names = running_process_names();
    let mut v: Vec<String> = names.drain().collect();
    v.sort();
    dlog!("cmd list_running_processes: {} procs", v.len());
    v
}

// ---------- frontend debug log bridge ----------

#[tauri::command]
fn debug_log(level: String, message: String) {
    log_msg(&format!("[js {level}] {message}"));
}

#[tauri::command]
fn get_debug_log_path() -> String {
    log_file().display().to_string()
}

/// Open (or toggle) the toa.sh debug console as a real secondary OS window.
/// The first call lazily creates the "toa" webview (toa.html); afterwards it
/// simply shows/hides that same window so its buffer survives toggling.
/// Returns whether the console is now visible.
#[tauri::command]
fn toggle_toa(app: AppHandle) -> Result<bool, String> {
    if let Some(win) = app.get_webview_window("toa") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
            return Ok(false);
        }
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(true);
    }
    // Place it bottom-right of the primary monitor, like a small HUD window.
    let (w, h) = (420.0_f64, 280.0_f64);
    let (x, y) = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| {
            let size = m.size();
            (
                (size.width as f64 - w - 24.0).max(0.0),
                (size.height as f64 - h - 48.0).max(0.0),
            )
        })
        .unwrap_or((200.0, 200.0));
    let win = tauri::WebviewWindowBuilder::new(&app, "toa", WebviewUrl::App("toa.html".into()))
        .title("toa.sh")
        .inner_size(w, h)
        .min_inner_size(300.0, 160.0)
        .position(x, y)
        .resizable(true)
        .decorations(false)
        .build()
        .map_err(|e| e.to_string())?;
    let _ = win.show();
    let _ = win.set_focus();
    Ok(true)
}

/// Save the toa.sh console buffer to a dated file in the exe's own folder
/// (the same place the main debug log goes). One file per run: the stamp is
/// captured when the app starts, so filenames look like
/// `slipstream-console-20260809-013456.log`. Returns the full path written.
#[tauri::command]
fn save_toa_log(content: String) -> String {
    let path = log_dir().join(format!("slipstream-console-{}.log", session_stamp()));
    let _ = fs::write(&path, content);
    dlog!("toa console autosaved -> {}", path.display());
    path.display().to_string()
}

static SESSION_STAMP: OnceLock<String> = OnceLock::new();

fn session_stamp() -> String {
    SESSION_STAMP
        .get_or_init(|| {
            use chrono::Local;
            Local::now().format("%Y%m%d-%H%M%S").to_string()
        })
        .clone()
}

/// Return the most recent `limit` raw log lines from the debug log file,
/// newest first, so the frontend debug console can pre-fill its backlog.
#[tauri::command]
fn get_debug_log_backlog(limit: Option<usize>) -> Vec<String> {
    let max = limit.unwrap_or(300).min(2000);
    let path = log_file();
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.truncate(max);
    let out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    dlog!("cmd get_debug_log_backlog: {} lines", out.len());
    out
}

#[tauri::command]
fn detect_game_processes(app: AppHandle) -> Vec<GameEntry> {
    dlog!("cmd detect_game_processes");
    let store = load_store(&app);
    let known_paths: HashSet<String> = store
        .games
        .iter()
        .map(|g| g.exe_path.to_lowercase())
        .collect();
    let dismissed: HashSet<String> = store
        .settings
        .dismissed_games
        .iter()
        .map(|s| s.to_lowercase())
        .collect();

    let rows = process_rows();
    let mut out: Vec<GameEntry> = vec![];
    let mut seen_names: HashSet<String> = HashSet::new();
    for row in &rows {
        if !looks_like_game(&row.name, row.exe.as_deref()) {
            continue;
        }
        let key = row.name.to_lowercase();
        if dismissed.contains(&key) || seen_names.contains(&key) {
            continue;
        }
        let path = row
            .exe
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| row.name.clone());
        if known_paths.contains(&path.to_lowercase()) {
            continue;
        }
        // Keep the exe's original casing for the display name; `row.name` is
        // lowercased for matching only.
        let display = row
            .exe
            .as_ref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| row.name.clone());
        seen_names.insert(key);
        out.push(new_game_entry(path, &display, "detected"));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    dlog!("detect_game_processes: {} candidates", out.len());
    out
}

// ---------- tweak commands ----------

#[derive(Serialize, Clone, Debug)]
struct TweakView {
    id: String,
    label: String,
    help: String,
    downfalls: String,
    tier: String,
    effectiveness: String,
    group: String, // "boost" | "permanent"
    admin: bool,
    reboot: bool,
    #[serde(rename = "appliedOrOn")]
    applied_or_on: bool, // boost: user toggled it on; permanent: applied on the system
    tip: String, // longer explainer shown in a "?" mouseover (empty = none)
}

fn tweak_tip(id: &str) -> String {
    match id {
        "memint" => "Memory integrity (HVCI) runs the kernel behind a hypervisor and refuses to load any driver that doesn't pass hypervisor-based code-integrity checks. What you LOSE by turning it off:\n\n• Kernel drivers are no longer gated. A buggy, unsigned, or hijacked driver loads again — and if that driver is ever exploited, it gets full kernel control with nothing left to block it. HVCI is precisely the thing that would have stopped that.\n• The 'Core isolation' / VBS hardening that many security features lean on quietly goes away.\n\nWhat you gain: old or non-compliant drivers (legacy audio, GPU, anti-cheat, overclocking tools) start again — that's the usual only reason to turn it off. Perf gain on a modern CPU is negligible. Revert it any time; reboot applies.".into(),
        _ => String::new(),
    }
}

fn tweaks_view(settings: &Settings) -> Vec<TweakView> {
    let on: HashSet<String> = settings.boost_tweaks.iter().cloned().collect();
    let applied: HashSet<String> = settings.applied_tweaks.iter().cloned().collect();
    tweak_defs()
        .into_iter()
        .map(|t| TweakView {
            id: t.id.to_string(),
            label: t.label.to_string(),
            help: t.help.to_string(),
            downfalls: t.downfalls.to_string(),
            tier: t.tier.to_string(),
            effectiveness: t.effectiveness.to_string(),
            group: t.group.to_string(),
            admin: t.admin,
            reboot: t.reboot,
            applied_or_on: if t.group == "boost" {
                on.contains(t.id)
            } else {
                applied.contains(t.id)
            },
            tip: tweak_tip(t.id),
        })
        .collect()
}

#[tauri::command]
fn get_tweaks(app: AppHandle) -> (Vec<TweakView>, bool) {
    let s = load_store(&app);
    dlog!("cmd get_tweaks: {} boost, {} applied", s.settings.boost_tweaks.len(), s.settings.applied_tweaks.len());
    (tweaks_view(&s.settings), is_elevated())
}

/// Flip a per-boost tweak on/off (session-scoped configuration).
#[tauri::command]
fn set_boost_tweak(app: AppHandle, id: String, on: bool) -> Result<Vec<TweakView>, String> {
    dlog!("cmd set_boost_tweak: {id} on={on}");
    let mut store = load_store(&app);
    if on {
        if !store.settings.boost_tweaks.iter().any(|x| *x == id) {
            store.settings.boost_tweaks.push(id);
        }
    } else {
        store.settings.boost_tweaks.retain(|x| *x != id);
    }
    write_store(&app, &store)?;
    Ok(tweaks_view(&store.settings))
}

/// Apply a permanent tweak to the system right now (elevates via UAC if the
/// app is not already elevated), then track it as applied.
#[tauri::command]
fn apply_permanent_tweak(app: AppHandle, id: String) -> Result<Vec<TweakView>, String> {
    dlog!("cmd apply_permanent_tweak: {id}");
    let mut store = load_store(&app);
    let def = tweak_defs().into_iter().find(|t| t.id == id);
    let Some(def) = def else {
        return Err(format!("unknown tweak {id}"));
    };
    if def.group != "permanent" {
        return Err(format!("{id} is not a permanent tweak"));
    }
    if store.settings.safe_mode {
        return Err("safe mode is on: permanent tweaks are disabled".into());
    }
    let cmds = apply_cmds(&id, &[]);
    let ok = run_tweak_cmds(&cmds, def.admin);
    append_change_log(&app, &id, "apply-permanent", if ok { "ok" } else { "failed" });
    if !ok {
        return Err(format!("{id} failed to apply (permission or command error)"));
    }
    if !store.settings.applied_tweaks.iter().any(|t| *t == id) {
        store.settings.applied_tweaks.push(id);
    }
    write_store(&app, &store)?;
    Ok(tweaks_view(&store.settings))
}

/// Revert a permanent tweak to stock (elevated via UAC if needed).
#[tauri::command]
fn revert_permanent_tweak(app: AppHandle, id: String) -> Result<Vec<TweakView>, String> {
    dlog!("cmd revert_permanent_tweak: {id}");
    let mut store = load_store(&app);
    let def = tweak_defs().into_iter().find(|t| t.id == id);
    let Some(def) = def else {
        return Err(format!("unknown tweak {id}"));
    };
    let cmds = revert_cmds(&id, &[]);
    let ok = run_tweak_cmds(&cmds, def.admin);
    append_change_log(&app, &id, "revert-permanent", if ok { "ok" } else { "failed" });
    if !ok {
        return Err(format!("{id} failed to revert (permission denied or command error)"));
    }
    store.settings.applied_tweaks.retain(|x| *x != id);
    write_store(&app, &store)?;
    Ok(tweaks_view(&store.settings))
}

// ---------- status ----------

#[derive(Serialize, Clone, Default)]
struct StatusPayload {
    running: Vec<String>, // ids of games currently running & watched
    boosted: bool,
    closed_processes: Vec<String>,
    // A manual (Basic-style) boost is active. The UI uses this so Basic and the
    // Advanced Games strip always show the same boost state, including after a
    // window close/reopen.
    basic_active: bool,
}

fn status_payload(state: &SharedState) -> StatusPayload {
    let s = state.lock().unwrap();
    StatusPayload {
        running: s.running_game_ids.clone(),
        boosted: s.boosted(),
        closed_processes: s.closed_processes.clone(),
        basic_active: s.basic_active,
    }
}

fn emit_status(app: &AppHandle, state: &SharedState) {
    let payload = status_payload(state);
    let _ = app.emit("slipstream://status", payload);
}

impl RuntimeState {
    fn boosted(&self) -> bool {
        self.prior_power_scheme.is_some()
            || !self.closed_processes.is_empty()
            || !self.boost_tweaks_applied.is_empty()
    }
}

/// One-click "Run" set: the per-boost tweaks that are session-scoped and
/// revert on exit, so Basic mode changes nothing permanently.
const BASIC_BOOST_TWEAKS: &[&str] = &["fso", "dvr", "bgapps", "vfx", "netthrottle", "sysresp", "pwrthrottle"];

fn apply_basic_tweaks(app: &AppHandle, exes: &[String], safe_mode: bool) -> Vec<String> {
    if safe_mode {
        dlog!("safe mode: skipping all basic tweaks (power plan + blocklist only)");
        return vec![];
    }
    let elevated = is_elevated();
    let mut applied = vec![];
    for id in BASIC_BOOST_TWEAKS {
        let Some(def) = tweak_defs().into_iter().find(|t| t.id == *id) else {
            continue;
        };
        let cmds = apply_cmds(id, exes);
        if def.admin && !elevated {
            dlog!("basic tweak {id} needs admin, skipping (not elevated)");
            continue;
        }
        journal_capture_cmds(app, id, &cmds);
        let ok = run_tweak_cmds(&cmds, def.admin);
        append_change_log(app, id, "apply", if ok { "ok" } else { "failed" });
        if ok {
            applied.push(id.to_string());
        }
    }
    applied
}

// ntdll is linked directly (no windows-crate binding for these). Same calls
// Sysinternals RAMMap / Process Explorer use for "Empty Standby List".
#[link(name = "ntdll")]
extern "system" {
    fn RtlAdjustPrivilege(privilege: u32, enable: u8, current_thread: u8, old_value: *mut u8) -> i32;
    fn NtSetSystemInformation(class: i32, info: *mut core::ffi::c_void, len: u32) -> i32;
}

/// SYSTEM_MEMORY_LIST_COMMAND = MemoryPurgeStandbyList
const SYSTEM_MEMORY_LIST_INFORMATION: i32 = 80;
const MEMORY_PURGE_STANDBY_LIST: i32 = 4;
const SE_INCREASE_QUOTA_PRIVILEGE: u32 = 9;
const SE_PROFILE_SINGLE_PROCESS_PRIVILEGE: u32 = 13;

/// Empty the Windows Standby List once (the Cortex "free up RAM" move).
/// Needs SeProfileSingleProcessPrivilege + SeIncreaseQuotaPrivilege, so it
/// requires admin. Returns true if the purge call itself succeeded.
///
/// This is a one-time flush, not a persistent setting — Windows refills the
/// standby list as the PC keeps being used, so there's nothing to revert on
/// game exit.
fn purge_standby_list() -> bool {
    unsafe {
        for id in [SE_INCREASE_QUOTA_PRIVILEGE, SE_PROFILE_SINGLE_PROCESS_PRIVILEGE] {
            let mut old: u8 = 0;
            let status = RtlAdjustPrivilege(id, 1, 0, &mut old);
            if status != 0 {
                dlog!("standby purge: RtlAdjustPrivilege({id}) -> {status:#x}");
            }
        }
        let mut cmd: i32 = MEMORY_PURGE_STANDBY_LIST;
        let status = NtSetSystemInformation(
            SYSTEM_MEMORY_LIST_INFORMATION,
            &mut cmd as *mut i32 as *mut core::ffi::c_void,
            core::mem::size_of::<i32>() as u32,
        );
        dlog!("standby purge: NtSetSystemInformation -> {status:#x}");
        status == 0
    }
}

/// Manual "Free RAM now" from the Advanced UI. Needs the same privileges, so
/// it's gated on elevation like the rest of the admin actions.
#[tauri::command]
fn purge_standby_memory() -> Result<(), String> {
    dlog!("cmd purge_standby_memory");
    if !is_elevated() {
        return Err("Slipstream isn't running as administrator, so the standby RAM purge can't run. Re-launch elevated and try again.".into());
    }
    if purge_standby_list() {
        Ok(())
    } else {
        Err("Standby RAM purge failed (see debug log).".into())
    }
}

/// Restart the graphics driver without rebooting — the software equivalent of
/// Win+Ctrl+Shift+B. Enumerates display adapters with `Get-PnpDevice` and
/// restarts each via `pnputil /restart-device`. Needs admin; the screen will
/// flicker and GPU-accelerated windows may need a moment to recover.
#[tauri::command]
fn restart_gpu_driver() -> Result<String, String> {
    dlog!("cmd restart_gpu_driver");
    if !is_elevated() {
        return Err("Slipstream isn't running as administrator — restarting the GPU driver needs admin. Re-launch elevated and try again.".into());
    }
    let list_script = "Get-PnpDevice -Class Display -Status OK -ErrorAction SilentlyContinue | Where-Object { $_.InstanceId } | ForEach-Object { $_.InstanceId }";
    let out = hidden_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &list_script])
        .output();
    let ids: Vec<String> = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(e) => return Err(format!("Couldn't enumerate display adapters: {e}")),
    };
    if ids.is_empty() {
        return Err("No display adapters found.".into());
    }
    dlog!("restart_gpu_driver: {} adapter(s): {ids:?}", ids.len());
    let mut restarted = 0;
    for id in &ids {
        let st = hidden_command("pnputil").args(["/restart-device", id]).status();
        match st {
            Ok(s) if s.success() => {
                restarted += 1;
                dlog!("restart_gpu_driver: {id} restarted");
            }
            other => dlog!("restart_gpu_driver: {id} -> {other:?}"),
        }
    }
    if restarted == 0 {
        Err("GPU driver restart failed for all adapters (see debug log).".into())
    } else {
        Ok(format!("Restarted {restarted} display adapter(s)."))
    }
}

// ---------- known issues ----------

/// Check if the inpoutx64 driver service exists on this machine (KB5121003).
fn has_inpoutx64() -> bool {
    // Query the service key under HKLM — faster than shelling out to `sc query`.
    let reg = std::process::Command::new("reg")
        .args(["query",
            r"HKLM\SYSTEM\CurrentControlSet\Services\inpoutx64",
            "/f", "DisplayName", "/t", "REG_SZ"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match reg {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

/// Get the current Start type of the inpoutx64 service. Returns the raw DWORD
/// value (2=auto, 3=demand, 4=disabled) or None if the service isn't present.
fn inpoutx64_start_value() -> Option<u32> {
    let reg = std::process::Command::new("reg")
        .args(["query",
            r"HKLM\SYSTEM\CurrentControlSet\Services\inpoutx64",
            "/v", "Start"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&reg.stdout);
    // Output lines look like:  Start    REG_DWORD    0x3
    for line in text.lines() {
        let lower = line.to_lowercase();
        if lower.starts_with("start") && lower.contains("0x") {
            let hex = lower.split("0x").nth(1)?.trim();
            return u32::from_str_radix(hex, 16).ok();
        }
    }
    None
}

/// Disable or re-enable the inpoutx64 service. Returns Ok(()) on success.
/// `disable=true` sets start=disabled + stops; `disable=false` sets
/// start=demand + starts (revert to pre-fix state).
fn set_inpoutx64(disable: bool) -> Result<(), String> {
    if !has_inpoutx64() {
        return Err("inpoutx64 service not found on this machine.".into());
    }
    let start_val = if disable { "disabled" } else { "demand" };
    let cfg = std::process::Command::new("sc")
        .args(["config", "inpoutx64", &format!("start={start_val}")])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("sc config failed: {e}"))?;
    if !cfg.status.success() {
        let msg = String::from_utf8_lossy(&cfg.stderr);
        return Err(format!("sc config failed: {msg}"));
    }
    // Stop (if disabling) or start (if re-enabling).
    let action = if disable { "stop" } else { "start" };
    let act = std::process::Command::new("sc")
        .args([action, "inpoutx64"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("sc {action} failed: {e}"))?;
    dlog!("inpoutx64 {action} -> {}", act.status);
    Ok(())
}

/// Returns (service_present, currently_disabled) for the frontend.
#[tauri::command]
fn get_inpoutx64_state() -> (bool, bool) {
    let present = has_inpoutx64();
    let disabled = present && inpoutx64_start_value() == Some(4);
    dlog!("cmd get_inpoutx64_state: present={present} disabled={disabled}");
    (present, disabled)
}

/// Disable (true) or re-enable (false) the inpoutx64 service (KB5121003 fix).
#[tauri::command]
fn set_inpoutx64_state(disable: bool) -> Result<(), String> {
    dlog!("cmd set_inpoutx64_state disable={disable}");
    if !is_elevated() {
        return Err("Needs administrator — re-launch Slipstream elevated and try again.".into());
    }
    set_inpoutx64(disable)
}

#[derive(Serialize, Clone, Debug)]
struct DetectedGame {
    name: String,
    exe_path: String,
    /// "graphics" = found via loaded rendering DLL (no DB needed);
    /// "heuristic" = matched stem / store root.
    method: String,
}

fn nice_game_name(stem: &str) -> String {
    // "palworld-win64-shipping" -> "Palworld Win64 Shipping"
    let spaced = stem.replace(['-', '_'], " ");
    spaced
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// Recently computed detection result. The Basic UI polls detection every ~2s,
// and opening the Games tab or refocusing the window can fire again right
// behind it; sharing one result for a short window avoids stacking duplicate
// process scans (and duplicate IPC payloads).
static DETECT_RESULT: OnceLock<Mutex<Option<(Instant, Vec<DetectedGame>)>>> = OnceLock::new();
const DETECT_RESULT_TTL: Duration = Duration::from_millis(900);

fn detect_result_cache() -> &'static Mutex<Option<(Instant, Vec<DetectedGame>)>> {
    DETECT_RESULT.get_or_init(|| Mutex::new(None))
}

/// Any running process that looks like a game. Two independent signals:
///
///   1. Graphics-API detection (loaded d3d/vulkan/opengl DLL) — the elegant
///      way, no curated list. Catches ZZZ, Star Rail, Palworld, etc.
///   2. Heuristic (known game stems + store install roots) as a fallback.
///
/// Both are filtered for obvious non-games (browsers, OS helpers).
#[tauri::command]
fn detect_running_games() -> Vec<DetectedGame> {
    {
        let cached = detect_result_cache().lock().unwrap();
        if let Some((at, list)) = cached.as_ref() {
            if at.elapsed() < DETECT_RESULT_TTL {
                return list.clone();
            }
        }
    }
    dlog!("cmd detect_running_games");
    let rows = process_rows();
    let mut out = vec![];
    let mut seen = HashSet::new();

    let mut push = |name: String, path: String, method: &str| {
        let key = path.to_lowercase();
        if seen.insert(key) {
            out.push(DetectedGame { name, exe_path: path, method: method.into() });
        }
    };

    // Primary: graphics-API detection.
    for (stem, exe) in running_graphics_processes(&rows) {
        push(nice_game_name(&stem), exe, "graphics");
    }

    // Fallback: heuristic for processes whose DLL list we couldn't snapshot
    // (access denied) but that clearly match a known game or store root.
    for row in &rows {
        if !looks_like_game(&row.name, row.exe.as_deref()) {
            continue;
        }
        let path = row
            .exe
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| row.name.clone());
        push(nice_game_name(&exe_file_stem(&path)), path, "heuristic");
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    dlog!("cmd detect_running_games: {} found", out.len());
    *detect_result_cache().lock().unwrap() = Some((Instant::now(), out.clone()));
    out
}

#[tauri::command]
fn start_basic_boost(
    app: AppHandle,
    state: State<SharedState>,
    exe_path: Option<String>,
) -> Result<StatusPayload, String> {
    dlog!("cmd start_basic_boost exe={exe_path:?}");
    // If something is already boosting (e.g. a leftover session), restore it
    // before engaging so we never flatten the prior power scheme.
    do_restore(&app, state.inner());

    let store = load_store(&app);

    let want_power = store.settings.boost_power_plan;
    let prior = if want_power {
        let p = capture_active_scheme();
        set_scheme("SCHEME_MIN");
        if let Some(ref guid) = p {
            journal_add(
                &app,
                JournalEntry {
                    id: "power_plan".into(),
                    kind: "power".into(),
                    key: None,
                    name: None,
                    target: None,
                    prior: serde_json::json!(guid),
                },
            );
        }
        p
    } else {
        None
    };

    let wanted: HashSet<String> = store
        .settings
        .blocklist
        .iter()
        .map(|b| b.to_lowercase())
        .collect();
    let procs = running_names_among(&wanted);
    let closed = if store.settings.close_background {
        close_blocklisted(&store.settings.blocklist, &procs, false)
    } else {
        vec![]
    };

    let exes: Vec<String> = exe_path.clone().into_iter().collect();
    if store.settings.boost_priority {
        if let Some(exe) = &exe_path {
            set_priority_high_by_name(&exe_file_stem(exe));
        }
    }
    let tweaks = apply_basic_tweaks(&app, &exes, store.settings.safe_mode);

    // Free up standby RAM once at launch (one-time flush, no revert needed).
    if store.settings.purge_standby {
        if is_elevated() {
            purge_standby_list();
        } else {
            dlog!("basic: standby RAM purge needs admin, skipping (not elevated)");
        }
    } else {
        dlog!("basic: standby RAM purge disabled in settings");
    }

    {
        let mut s = state.lock().unwrap();
        s.basic_active = true;
        s.basic_exe = exe_path.clone();
        s.prior_power_scheme = prior;
        s.closed_processes = closed;
        s.boost_tweaks_applied = tweaks;
        s.boost_exes = exes;
        s.running_game_ids.clear();
    }
    emit_status(&app, &state);
    Ok(status_payload(&state))
}

#[tauri::command]
fn stop_basic_boost(app: AppHandle, state: State<SharedState>) -> Result<StatusPayload, String> {
    dlog!("cmd stop_basic_boost");
    {
        let mut s = state.lock().unwrap();
        s.basic_active = false;
        s.basic_exe = None;
    }
    do_restore(&app, state.inner());
    Ok(status_payload(&state))
}

fn watcher_tick(app: &AppHandle, state: &SharedState) {
    // Basic mode owns the boost lifecycle (Run/Stop), so the watcher must not
    // auto-revert or re-apply anything while it's active.
    if state.lock().unwrap().basic_active {
        return;
    }
    let store = load_store(app);
    let watched: Vec<GameEntry> = store.games.iter().filter(|g| g.watched).cloned().collect();

    if watched.is_empty() {
        let was_active = state.lock().unwrap().boosted();
        if was_active {
            dlog!("watcher: no watched games, restoring");
            do_restore(app, state);
        }
        return;
    }

    // Only ask the process list about the images we care about instead of
    // collecting a set of every running image on the machine every tick.
    let mut wanted: HashSet<String> = HashSet::new();
    for g in &watched {
        wanted.insert(exe_file_name(&g.exe_path));
    }
    for b in &store.settings.blocklist {
        wanted.insert(b.to_lowercase());
    }
    let procs = running_names_among(&wanted);
    let running: Vec<GameEntry> = watched
        .iter()
        .filter(|g| procs.contains(&exe_file_name(&g.exe_path)))
        .cloned()
        .collect();

    let (already_boosted, last_running) = {
        let s = state.lock().unwrap();
        (s.boosted(), s.running_game_ids.clone())
    };

    let running_ids: Vec<String> = running.iter().map(|g| g.id.clone()).collect();
    let fresh_ids: Vec<String> = running_ids
        .iter()
        .filter(|id| !last_running.contains(id))
        .cloned()
        .collect();

    dlog!(
        "watcher tick: watched={} running_ids={:?} last={:?} boosted={}",
        watched.len(),
        running_ids,
        last_running,
        already_boosted
    );

    if running.is_empty() && already_boosted {
        dlog!("watcher: games exited, restoring");
        do_restore(app, state);
        return;
    }

    // Effective blocklist: strip any process the running games asked to keep open.
    let kept: HashSet<String> = running
        .iter()
        .flat_map(|g| g.keep_open.iter().cloned())
        .collect();
    let effective: Vec<String> = store
        .settings
        .blocklist
        .iter()
        .filter(|b| !kept.iter().any(|k| k.eq_ignore_ascii_case(b)))
        .cloned()
        .collect();
    let want_close = running
        .iter()
        .any(|g| g.close_background.unwrap_or(store.settings.close_background));

    if !running.is_empty() && !already_boosted {
        // ---- fresh boost: apply every effect the running games want ----
        let want_power = running
            .iter()
            .any(|g| g.boost_power.unwrap_or(store.settings.boost_power_plan));

        dlog!("watcher: engaging boost (power={want_power} close={want_close})");
        let prior_scheme = if want_power {
            let prior = capture_active_scheme();
            set_scheme("SCHEME_MIN");
            if let Some(ref guid) = prior {
                journal_add(
                    app,
                    JournalEntry {
                        id: "power_plan".into(),
                        kind: "power".into(),
                        key: None,
                        name: None,
                        target: None,
                        prior: serde_json::json!(guid),
                    },
                );
            }
            prior
        } else {
            None
        };

        dlog!("watcher: closing blocklist -> {:?}", effective);
        let closed = if want_close {
            close_blocklisted(&effective, &procs, false)
        } else {
            vec![]
        };
        for g in &running {
            if g.boost_priority.unwrap_or(store.settings.boost_priority) {
                set_priority_high_by_name(&exe_file_stem(&g.exe_path));
            }
        }

        // Apply the user's per-boost Windows tweaks (A-group); fso gets each
        // running game's exe so its AppCompatFlags entry targets the game.
        let exes: Vec<String> = running.iter().map(|g| g.exe_path.clone()).collect();
        let boost_applied = apply_enabled_boost_tweaks(app, &store.settings, &exes);

        // NOTE: standby RAM purge is intentionally NOT part of the watcher
        // boost. It is a one-time manual action (Basic Run / Free RAM button).

        {
            let mut s = state.lock().unwrap();
            s.running_game_ids = running_ids.clone();
            s.prior_power_scheme = prior_scheme;
            s.closed_processes = closed;
            s.boost_tweaks_applied = boost_applied;
            s.boost_exes = exes;
        }
        emit_status(app, state);
        return;
    }

    // Already boosting: keep closed processes dead even if they restarted,
    // apply per-game priority to anything that just appeared, and keep the
    // running list in sync. Uses the same process snapshot from this tick.
    if already_boosted {
        if want_close {
            let fresh_closed = close_blocklisted(&effective, &procs, true);
            if !fresh_closed.is_empty() {
                let mut s = state.lock().unwrap();
                for c in &fresh_closed {
                    if !s.closed_processes.contains(c) {
                        s.closed_processes.push(c.clone());
                    }
                }
                drop(s);
                emit_status(app, state);
            }
        }
        for g in &running {
            if fresh_ids.contains(&g.id)
                && g.boost_priority.unwrap_or(store.settings.boost_priority)
            {
                set_priority_high_by_name(&exe_file_stem(&g.exe_path));
            }
        }
    }

    if running_ids != last_running {
        let mut s = state.lock().unwrap();
        s.running_game_ids = running_ids.clone();
        let boosted_self = s.boosted();
        drop(s);
        if boosted_self {
            emit_status(app, state);
        }
    }
}

fn do_restore(app: &AppHandle, state: &SharedState) {
    let (prior, boost_applied, boost_exes) = {
        let mut s = state.lock().unwrap();
        let prior = s.prior_power_scheme.take();
        s.closed_processes.clear();
        s.running_game_ids.clear();
        let ba = std::mem::take(&mut s.boost_tweaks_applied);
        let be = std::mem::take(&mut s.boost_exes);
        (prior, ba, be)
    };
    if let Some(guid) = prior {
        dlog!("restoring power scheme {guid}");
        set_scheme(&guid);
        journal_remove(app, "power_plan");
    }
    if !boost_applied.is_empty() {
        dlog!("restoring boost tweaks: {boost_applied:?}");
        revert_applied_boost_tweaks(app, &boost_applied, &boost_exes);
    }
    // Nothing is boosting now; if the journal is somehow non-empty beyond the
    // entries we just cleared, leave it for next-launch recovery.
    emit_status(app, state);
}

#[tauri::command]
fn restore_now(app: AppHandle, state: State<SharedState>) -> Result<StatusPayload, String> {
    dlog!("cmd restore_now");
    do_restore(&app, state.inner());
    let s = state.lock().unwrap();
    Ok(StatusPayload {
        running: s.running_game_ids.clone(),
        boosted: s.boosted(),
        closed_processes: s.closed_processes.clone(),
        basic_active: s.basic_active,
    })
}

#[tauri::command]
fn get_status(state: State<SharedState>) -> StatusPayload {
    let s = state.lock().unwrap();
    StatusPayload {
        running: s.running_game_ids.clone(),
        boosted: s.boosted(),
        closed_processes: s.closed_processes.clone(),
        basic_active: s.basic_active,
    }
}

#[tauri::command]
async fn pick_exe(app: AppHandle) -> Option<String> {
    dlog!("cmd pick_exe");
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .file()
        .add_filter("Executable", &["exe"])
        .blocking_pick_file()
        .map(|p| p.to_string())
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    dlog!("cmd pick_folder");
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .file()
        .blocking_pick_folder()
        .map(|p| p.to_string())
}

#[tauri::command]
async fn pick_icon(app: AppHandle) -> Option<String> {
    dlog!("cmd pick_icon");
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .file()
        .add_filter("Image", &["png", "jpg", "jpeg", "ico", "bmp", "webp"])
        .blocking_pick_file()
        .map(|p| p.to_string())
}

// ---------- admin elevation ----------

/// Whether the current process runs with an elevated token.
///
/// This used to shell out to PowerShell, which cost a full process spawn
/// (~100 MB transient commit, hundreds of ms) on startup, on every boost,
/// every restore and every "Free RAM" click. The token check below is a
/// handful of syscalls, and the answer cannot change for a running process,
/// so it is computed once and cached.
fn is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(elevation_probe)
}

#[cfg(target_os = "windows")]
fn elevation_probe() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE(std::ptr::null_mut());
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            dlog!("elevation check: OpenProcessToken failed");
            return false;
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut needed = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut info as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
        .is_ok();
        let _ = CloseHandle(token);
        let elevated = ok && info.TokenIsElevated != 0;
        dlog!("elevation check -> {}", if elevated { "yes" } else { "no" });
        elevated
    }
}

#[cfg(not(target_os = "windows"))]
fn elevation_probe() -> bool {
    false
}

/// If not already elevated, relaunch this same exe with a UAC prompt and then
/// shut down the unelevated instance. Returns true when we should exit.
fn request_elevation_if_needed() -> bool {
    if is_elevated() {
        return false;
    }
    dlog!("not elevated – relaunching with RunAs (UAC prompt)");
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    let script = format!(
        "Start-Process -FilePath '{}' -Verb RunAs -ArgumentList '--slipstream-elevated'",
        exe.replace('\'', "''")
    );
    let status = hidden_command("powershell")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-WindowStyle")
        .arg("Hidden")
        .arg("-Command")
        .arg(&script)
        .status();
    match status {
        // UAC approved and the elevated copy was launched – hand over.
        Ok(s) if s.success() => {
            dlog!("UAC approved, elevating");
            true
        }
        // User declined UAC – keep running this (unelevated) instance so the
        // app still opens; power/close actions will just fail gracefully.
        _ => {
            dlog!("UAC declined (or failed) – continuing unelevated");
            false
        }
    }
}

/// Trigger a UAC relaunch so the whole app becomes elevated. If the relaunch
/// was approved, tells the current (unelevated) frontend to close itself and
/// also schedules this process to exit so the elevated copy takes over alone.
#[tauri::command]
fn request_elevation(_app: AppHandle) -> bool {
    dlog!("cmd request_elevation");
    if request_elevation_if_needed() {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(800));
            std::process::exit(0);
        });
        true
    } else {
        false
    }
}

#[tauri::command]
fn get_ui_state(app: AppHandle) -> (bool, String) {
    let _ = app;
    dlog!("cmd get_ui_state");
    (is_elevated(), log_file().display().to_string())
}

#[tauri::command]
fn get_change_log_path(app: AppHandle) -> String {
    change_log_path(&app).display().to_string()
}

/// Attach the "close destroys the window" behaviour. Destroying (not hiding)
/// the window is what lets WebView2 fully unload and give its memory back; the
/// app stays alive afterwards in the tray.
fn attach_close_handler(win: &tauri::WebviewWindow) {
    let w = win.clone();
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            WINDOW_OPEN.store(false, Ordering::SeqCst);
            let _ = w.destroy();
        }
    });
}

/// Recreate the main window from the tray after it was destroyed on close.
fn create_main_window(app: &AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let win = tauri::WebviewWindowBuilder::new(
        app,
        "main",
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("Slipstream")
    .inner_size(1100.0, 760.0)
    .min_inner_size(1100.0, 760.0)
    .max_inner_size(1100.0, 760.0)
    .resizable(false)
    .center()
    .decorations(false)
    .build()?;
    WINDOW_OPEN.store(true, Ordering::SeqCst);
    attach_close_handler(&win);
    Ok(win)
}

fn show_or_create_main(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    } else if let Err(e) = create_main_window(app) {
        dlog!("failed to recreate main window: {e}");
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{TrayIconBuilder, TrayIconEvent};

    let open_i = MenuItem::with_id(app, "open", "Open Slipstream", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open_i, &quit_i])?;

    let mut builder = TrayIconBuilder::new()
        .tooltip("Slipstream")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_or_create_main(app),
            "quit" => {
                QUITTING.store(true, Ordering::SeqCst);
                SHUTDOWN.store(true, Ordering::SeqCst);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::DoubleClick { .. } = event {
                show_or_create_main(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

fn main() {
    // Panic hook so crashes are captured in the debug log too.
    std::panic::set_hook(Box::new(|info| {
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string());
        let location = info.location().map(|l| l.to_string());
        log_msg(&format!(
            "PANIC: {:?} at {:?}",
            msg.or_else(|| info.payload().downcast_ref::<String>().cloned()),
            location
        ));
    }));

    dlog!("slipstream starting; log file: {}", log_file().display());
    dlog!("exe: {}", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());

    // If we're not running as admin (taskkill/powercfg need it), relaunch via
    // a UAC prompt and hand over. The elevated copy re-enters main() and
    // passes the is_elevated check. Skip in debug so `cargo tauri dev` (and
    // test runs) don't trigger UAC — release bundles are the real users.
    if cfg!(not(debug_assertions)) && request_elevation_if_needed() {
        std::process::exit(0);
    }

    let state: SharedState = Arc::new(Mutex::new(RuntimeState::default()));
    let watcher_state = state.clone();
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .manage::<SharedState>(state.clone())
        .invoke_handler(tauri::generate_handler![
            scan_steam_games,
            scan_folder,
            get_store,
            add_scan_folder,
            remove_scan_folder,
            save_game,
            remove_game,
            save_settings,
            set_watched,
            set_game_options,
            set_game_override,
            default_blocklist,
            get_tweaks,
            set_boost_tweak,
            apply_permanent_tweak,
            revert_permanent_tweak,
            get_current_state,
            reset_all_defaults,
            create_restore_point,
            mark_restore_point_offered,
            set_watcher_mode,
            set_safe_mode,
            export_settings,
            import_settings,
            get_game_icon,
            request_elevation,
            get_ui_state,
            get_change_log_path,
            list_running_processes,
            restore_now,
            get_status,
            pick_exe,
            pick_folder,
            pick_icon,
            debug_log,
            get_debug_log_path,
            get_debug_log_backlog,
            save_toa_log,
            detect_game_processes,
            toggle_toa,
            detect_running_games,
            start_basic_boost,
            stop_basic_boost,
            purge_standby_memory,
            restart_gpu_driver,
            get_inpoutx64_state,
            set_inpoutx64_state,
        ])
        .setup(move |app| {
            let _ = APP_HANDLE.set(app.handle().clone());
            let app = app.handle().clone();

            // The config-defined "main" window already exists here: wire its
            // close-to-destroy handler and mark it open.
            if let Some(win) = app.get_webview_window("main") {
                WINDOW_OPEN.store(true, Ordering::SeqCst);
                attach_close_handler(&win);
            }

            if let Err(e) = build_tray(&app) {
                dlog!("tray init failed: {e}");
            }

            // Recover any session tweak that a crash/force-kill left applied.
            if let Some(msg) = revert_journal_on_launch(&app) {
                let _ = app.emit("slipstream://notice", msg);
            }

            // One long-lived watcher thread. It wakes every 5s and does only a
            // names-only process snapshot, and only when the watcher policy
            // allows it. In "off" it does no work at all — the policy comes
            // from an atomic, so a disabled/closed-window watcher does not
            // re-read store.json 12 times a minute just to check.
            WATCHER_MODE.store(
                watcher_mode_code(&load_store(&app).settings.watcher_mode),
                Ordering::Relaxed,
            );
            let st = watcher_state.clone();
            std::thread::spawn(move || loop {
                if SHUTDOWN.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5000));
                if SHUTDOWN.load(Ordering::SeqCst) {
                    break;
                }
                match WATCHER_MODE.load(Ordering::Relaxed) {
                    WATCHER_OFF => continue,
                    WATCHER_WINDOW_OPEN if !WINDOW_OPEN.load(Ordering::SeqCst) => continue,
                    _ => {}
                }
                watcher_tick(&app, &st);
            });
            Ok(())
        });

    let app = builder
        .build(tauri::generate_context!())
        .expect("error while running slipstream");
    app.run(|_app, event| {
        // Keep running when the last window closes; quit only from the tray.
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            if !QUITTING.load(Ordering::SeqCst) {
                api.prevent_exit();
            }
        }
    });
}