const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let store = {
  games: [],
  settings: { blocklist: [], blocklist_off: [], boost_power_plan: true },
  scan_folders: [],
};
let debugLogging = false;
function setDebugLogging(on) {
  debugLogging = !!on;
  try { invoke("debug_log", { level: "set", message: "debug_logging=" + debugLogging }); } catch (_) {}
}

// ---------- frontend debug logging ----------
function jslog(level, message) {
  if (!debugLogging) return;
  try {
    invoke("debug_log", { level, message: String(message) });
  } catch (_) {}
}
window.addEventListener("error", (e) => {
  jslog("error", `window.onerror: ${e.message} @ ${e.filename}:${e.lineno}:${e.colno}`);
});
window.addEventListener("unhandledrejection", (e) => {
  jslog("error", `unhandledrejection: ${e.reason}`);
});
const origLog = console.log;
const origInfo = console.info;
const origWarn = console.warn;
const origError = console.error;
console.log = (...a) => { origLog(...a); jslog("log", a.map((x) => typeof x === "string" ? x : JSON.stringify(x)).join(" ")); };
console.info = (...a) => { origInfo(...a); jslog("info", a.map((x) => typeof x === "string" ? x : JSON.stringify(x)).join(" ")); };
console.warn = (...a) => { origWarn(...a); jslog("warn", a.map((x) => typeof x === "string" ? x : JSON.stringify(x)).join(" ")); };
console.error = (...a) => { origError(...a); jslog("error", a.map((x) => typeof x === "string" ? x : JSON.stringify(x)).join(" ")); };

jslog("info", "frontend boot: main.js loaded");

// ---------- modals: close helpers ----------
function closeModals() {
  document.querySelectorAll(".modal").forEach((m) => {
    m.hidden = true;
  });
}
document.querySelectorAll(".modal").forEach((m) => {
  m.addEventListener("pointerdown", (e) => {
    if (e.target === m) m.hidden = true;
  });
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") closeModals();
  const isF12 = e.key === "F12";
  const isQuote = e.key === "`" && (e.ctrlKey || e.metaKey);
  if (isF12 || isQuote) {
    e.preventDefault();
    invoke("toggle_toa").catch(() => {});
  }
});
document.addEventListener("contextmenu", (e) => e.preventDefault());

let status = {
  running: [],
  boosted: false,
  closed_processes: [],
  basic_active: false,
};

// ---------- themes ----------
const THEMES = [
  { id: "slipstream", label: "Slipstream" },
  { id: "steam", label: "Steam" },
  { id: "epic", label: "Epic" },
  { id: "gog", label: "GOG" },
  { id: "xbox", label: "Xbox" },
  { id: "origin", label: "Origin" },
];

function currentTheme() {
  const t = store.settings.theme;
  return THEMES.some((x) => x.id === t) ? t : "steam";
}

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme || "steam";
}

function renderThemeGrid() {
  const grid = document.getElementById("themeGrid");
  grid.innerHTML = "";
  const cur = currentTheme();
  for (const t of THEMES) {
    const card = document.createElement("div");
    card.className = "theme-card" + (t.id === cur ? " selected" : "");
    card.dataset.theme = t.id;
    card.innerHTML = `
      <div class="theme-swatch"><span class="t-bar"></span></div>
      <div class="theme-name">${escapeHtml(t.label)}</div>
      <span class="theme-check">Active</span>
    `;
    card.addEventListener("click", async () => {
      store.settings.theme = t.id;
      applyTheme(t.id);
      renderThemeGrid();
      try {
        store = await invoke("save_settings", { settings: store.settings });
        jslog("info", `theme set to ${t.id} and saved`);
      } catch (err) {
        jslog("error", `theme save failed: ${err}`);
      }
    });
    grid.appendChild(card);
  }
}

// ---------- tabs ----------
document.querySelectorAll(".tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((t) => {
      t.classList.remove("active");
      t.setAttribute("aria-selected", "false");
    });
    tab.classList.add("active");
    tab.setAttribute("aria-selected", "true");
    document.querySelectorAll(".panel").forEach((p) => p.classList.remove("active"));
    document.getElementById(`panel-${tab.dataset.tab}`).classList.add("active");
    // Detection is on-demand: re-check only when the user actually looks at
    // the Games tab (never from a background timer).
    if (tab.dataset.tab === "games") refreshDetect().catch(() => {});
  });
});

// ---------- settings sub-tabs ----------
document.querySelectorAll(".sub-tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    document.querySelectorAll(".sub-tab").forEach((t) => {
      t.classList.remove("active");
      t.setAttribute("aria-selected", "false");
    });
    tab.classList.add("active");
    tab.setAttribute("aria-selected", "true");
    document.querySelectorAll(".sub-panel").forEach((p) => p.classList.remove("active"));
    document.getElementById(`sub-${tab.dataset.sub}`).classList.add("active");
    // Current system state lives in "Changes Windows" and runs its read-only
    // probes only when that group is opened.
    if (tab.dataset.sub === "windows") refreshCurrentState().catch(() => {});
  });
});

// ---------- basic / advanced mode ----------
let uiMode = "basic";
let basicDetected = [];
let basicSelected = null; // exe_path of the game chosen for the Run button
let basicRunning = false; // a boost is active (mirrors basic_active in Rust)
let homeSig = null; // signature of the last rendered home list (skip no-op re-renders)
let basicBoostWasRunning = false; // boosted exe was detected running at boost time
let basicAskDone = new Set(); // exes the user answered Yes/No to this session

// Insertion-ordered bounded Set: session-long "already handled" sets would
// otherwise grow for the whole run on a machine that launches many games.
function addBounded(set, value, max) {
  if (set.has(value)) return;
  set.add(value);
  if (set.size > max) {
    const oldest = set.values().next().value;
    if (oldest !== undefined) set.delete(oldest);
  }
}

const gameAskToast = document.getElementById("gameAskToast");
let gameAskTarget = null; // current DetectedGame being confirmed

function maybeAskAbout(game) {
  if (!game || basicAskDone.has(game.exe_path.toLowerCase())) return;
  // Only prompt for games not already in the library.
  const known = (store.games || []).some(
    (g) => g.exe_path.toLowerCase() === game.exe_path.toLowerCase()
  );
  if (known) return;
  gameAskTarget = game;
  document.getElementById("gameAskName").textContent = game.name;
  gameAskToast.hidden = false;
}

function hideAskToast() {
  gameAskToast.hidden = true;
  gameAskTarget = null;
}

document.getElementById("gameAskYes").addEventListener("click", async () => {
  const game = gameAskTarget;
  if (!game) return hideAskToast();
  addBounded(basicAskDone, game.exe_path.toLowerCase(), 500);
  basicSelected = game.exe_path.toLowerCase();
  hideAskToast();
  renderHome();
});

document.getElementById("gameAskNo").addEventListener("click", () => {
  const game = gameAskTarget;
  if (game) {
    addBounded(basicAskDone, game.exe_path.toLowerCase(), 500);
    const name = game.exe_path.split(/[\\/]/).pop() || game.name;
    if (!store.settings.dismissed_games.some((n) => n.toLowerCase() === name.toLowerCase())) {
      store.settings.dismissed_games.push(name);
      invoke("save_settings", { settings: store.settings }).then(
        () => jslog("info", `dismissed ${name}`),
        (e) => jslog("error", `dismiss save failed: ${e}`)
      );
    }
  }
  hideAskToast();
  renderHome();
});

function applyMode() {
  const basic = uiMode === "basic";
  // Drives the shell layout: Basic has no nav rail and lets the panel take the
  // full width, including in storefront themes whose .tabs is a left rail.
  document.body.dataset.mode = basic ? "basic" : "advanced";
  document.querySelectorAll(".mode-btn").forEach((b) => {
    const on = b.dataset.mode === uiMode;
    b.classList.toggle("active", on);
    b.setAttribute("aria-selected", String(on));
  });
  const tabs = document.querySelector(".tabs");
  if (tabs) tabs.style.display = basic ? "none" : "";
  // The switch itself is optional: pick a mode once, hide the switch, and the
  // other mode stays reachable from Settings → Look.
  const modeSwitch = document.getElementById("modeSwitch");
  if (modeSwitch) modeSwitch.hidden = !!store.settings.hide_mode_switch;
  const showSwitch = document.getElementById("toggleModeSwitch");
  if (showSwitch) showSwitch.checked = !store.settings.hide_mode_switch;
  const home = document.getElementById("panel-home");
  document.querySelectorAll(".panel").forEach((p) => {
    if (p.id !== "panel-home") p.classList.remove("active");
  });
  if (basic) {
    home.classList.add("active");
  } else {
    home.classList.remove("active");
    const activeTab = document.querySelector(".tab.active");
    if (activeTab) {
      document.getElementById(`panel-${activeTab.dataset.tab}`).classList.add("active");
    }
  }
  // Keep the two standby-RAM switches (Basic Run + Advanced boost) in sync —
  // they both control the same setting.
  const purgeOn = !!store.settings.purge_standby;
  document.getElementById("togglePurgeStandby").checked = purgeOn;
  document.getElementById("togglePurgeAuto").checked = purgeOn;
  renderHome();
}

async function setMode(mode) {
  uiMode = mode;
  applyMode();
  try {
    store.settings.ui_mode = uiMode;
    store = await invoke("save_settings", { settings: store.settings });
    jslog("info", `ui_mode set to ${uiMode} and saved`);
  } catch (e) {
    jslog("error", `ui_mode save failed: ${e}`);
  }
}

document.querySelectorAll(".mode-btn").forEach((btn) => {
  btn.addEventListener("click", () => setMode(btn.dataset.mode));
});

async function refreshHome() {
  try {
    const detected = await invoke("detect_running_games");
    basicDetected = detected;
    // If our boosted game exited on its own, stop the boost. Only auto-stop
    // when the boosted game was actually detected as running at boost time.
    if (basicRunning && basicSelected && basicBoostWasRunning) {
      const stillUp = detected.some(
        (g) => g.exe_path.toLowerCase() === basicSelected.toLowerCase()
      );
      if (!stillUp) {
        jslog("info", "basic: boosted game exited, auto-stopping");
        await invoke("stop_basic_boost");
        basicRunning = false;
        basicBoostWasRunning = false;
      }
    }
    renderHome();
    // Prompt for a freshly detected game that the user hasn't confirmed yet.
    const unknown = detected.filter(
      (g) =>
        !basicAskDone.has(g.exe_path.toLowerCase()) &&
        !(store.settings.dismissed_games || []).some(
          (n) => n.toLowerCase() === g.exe_path.toLowerCase()
        )
    );
    if (gameAskToast.hidden && unknown.length) {
      maybeAskAbout(unknown[0]);
    }
  } catch (e) {
    jslog("error", `refreshHome failed: ${e}`);
  }
}

function renderHome() {
  if (uiMode !== "basic") return;
  const runBtn = document.getElementById("basicRunBtn");
  const runIcon = document.getElementById("basicRunIcon");
  const runLabel = document.getElementById("basicRunLabel");
  const list = document.getElementById("homeGameList");
  const title = document.getElementById("homeGamesTitle");
  const hint = document.getElementById("homeGamesHint");
  const statusEl = document.getElementById("basicStatus");
  const stateTag = document.getElementById("basicStateTag");
  const runSub = document.getElementById("basicRunSub");

  runBtn.classList.toggle("boosting", basicRunning);
  runIcon.textContent = basicRunning ? "■" : "▶";
  runLabel.textContent = basicRunning ? "Stop" : "Boost";
  runSub.textContent = basicRunning
    ? "Click to put everything back"
    : "Boost this PC now";
  stateTag.textContent = basicRunning ? "Boosting" : "Idle";
  stateTag.classList.toggle("on", basicRunning);
  renderHomeEffects();

  if (basicRunning) {
    statusEl.hidden = false;
    statusEl.textContent =
      `Boosting — everything reverts when you click Stop or the game closes.`;
  } else {
    statusEl.hidden = true;
  }

  // Merge detected running games with the known library so the home screen
  // always has something selectable. Running games come first, pinned by a
  // "Running" tag; the rest are the games the user already added.
  const detectedPaths = new Set(basicDetected.map((g) => g.exe_path.toLowerCase()));
  const library = (store.games || []).filter(
    (g) => !detectedPaths.has(g.exe_path.toLowerCase())
  );
  const all = [
    ...basicDetected.map((g) => ({ ...g, running: true })),
    ...library.map((g) => ({
      name: g.name,
      exe_path: g.exe_path,
      custom_icon: g.custom_icon || "",
      running: false,
    })),
  ];

  // This runs from a 2s poller. Rebuilding the list (and re-resolving every
  // icon) when nothing visible changed is pure busy work, so bail out unless
  // the set of games / selection / boost state actually differs.
  const sig = JSON.stringify([
    basicRunning,
    basicSelected,
    all.map((g) => [g.exe_path.toLowerCase(), g.name, !!g.running, g.custom_icon || ""]),
  ]);
  if (sig === homeSig) return;
  homeSig = sig;

  list.innerHTML = "";
  if (!all.length) {
    title.textContent = "No games yet";
    hint.hidden = false;
    return;
  }
  title.textContent =
    basicDetected.length > 0
      ? `${basicDetected.length} game${basicDetected.length > 1 ? "s" : ""} running — ${library.length} in library`
      : `${all.length} game${all.length > 1 ? "s" : ""} in library`;
  hint.hidden = true;
  for (const g of all) {
    const key = g.exe_path.toLowerCase();
    const item = document.createElement("div");
    item.className = "home-game" + (key === basicSelected ? " selected" : "");
    item.innerHTML = `
      <span class="hg-icon"><img data-exe="${escapeHtml(key)}" alt="" /></span>
      <span class="hg-info">
        <span class="hg-name">${escapeHtml(g.name)}${g.running ? ' <span class="hg-tag">Running</span>' : ""}</span>
        <span class="hg-path">${escapeHtml(g.exe_path)}</span>
      </span>
      <span class="hg-check">${key === basicSelected ? "✓" : ""}</span>
    `;
    item.querySelector(".hg-icon img").dataset.exe = key;
    if (g.custom_icon) item.querySelector(".hg-icon img").dataset.icon = g.custom_icon;
    item.addEventListener("click", () => {
      basicSelected = key;
      renderHome();
    });
    list.appendChild(item);
  }
  loadHomeIcons();
}

// "What Boost will do", read from the saved settings so the Basic screen never
// promises a tweak that is switched off.
function renderHomeEffects() {
  const el = document.getElementById("basicEffects");
  if (!el) return;
  const s = store.settings || {};
  const items = [];
  if (s.safe_mode) {
    items.push("Safe mode — only the power plan and background apps are touched");
  } else if (s.boost_power_plan) {
    items.push("Switches Windows to the High performance power plan");
  }
  if (s.close_background) {
    const n = (s.blocklist || []).length;
    items.push(
      n
        ? `Closes ${n} background app${n === 1 ? "" : "s"} while you play`
        : "Closes background apps — add some in Settings"
    );
  }
  if (s.purge_standby) items.push("Frees standby RAM once, at the start");
  if (!items.length) {
    items.push("Nothing extra is on right now — Boost just watches for games");
  }
  const html = items.map((t) => `<li>${escapeHtml(t)}</li>`).join("");
  if (el.innerHTML !== html) el.innerHTML = html;
}

function loadHomeIcons() {
  document.querySelectorAll(".hg-icon img[data-exe]").forEach((img) => {
    const exe = img.dataset.exe;
    const icon = img.dataset.icon || "";
    delete img.dataset.exe;
    if (img.dataset.icon) delete img.dataset.icon;
    const key = icon ? exe + "\u0001" + icon : exe;
    if (gameIconCache.has(key)) {
      img.src = gameIconCache.get(key) || "";
      return;
    }
    invoke("get_game_icon", { exePath: exe, iconPath: icon || null })
      .then((url) => {
        gameIconCache.set(key, url || "");
        img.src = url || "";
      })
      .catch(() => {
        gameIconCache.set(key, "");
        img.src = "";
      });
  });
}

// Escape hatch from the Basic screen: open the full UI on its Settings tab, even
// when the top-bar mode switch is hidden.
document.getElementById("basicSettingsBtn").addEventListener("click", async () => {
  const tab = document.querySelector('.tab[data-tab="settings"]');
  if (tab) tab.click();
  await setMode("advanced");
});

// ---------- one manual boost, two screens ----------
// Basic's big button and the Games strip drive the same Rust session
// (`start_basic_boost` / `stop_basic_boost`), so whichever screen you are on,
// the boost state and the button agree.
function setBoostRunning(running) {
  basicRunning = running;
  if (!running) basicBoostWasRunning = false;
  renderHome();
  renderBoostStrip();
}

function pickBoostTarget() {
  if (uiMode === "basic") {
    return (
      basicDetected.find((g) => g.exe_path.toLowerCase() === basicSelected) ||
      basicDetected[0] ||
      (store.games || []).find((g) => g.exe_path.toLowerCase() === basicSelected) ||
      null
    );
  }
  // Advanced has no "selected" game concept; prefer a watched game the backend
  // already sees running, and fall back to a generic boost.
  const ids = status.running || [];
  return (store.games || []).find((g) => ids.includes(g.id)) || null;
}

async function toggleManualBoost() {
  try {
    if (basicRunning) {
      // Optimistic: flip the button before the backend finishes restoring.
      setBoostRunning(false);
      await invoke("stop_basic_boost");
      hideAskToast();
    } else {
      const game = pickBoostTarget();
      if (game && !basicSelected) basicSelected = game.exe_path.toLowerCase();
      // Only auto-stop when boosting a game that was detected running when we
      // started. A generic boost stays until the user clicks Stop.
      basicBoostWasRunning =
        uiMode === "basic" &&
        !!game &&
        basicDetected.some((g) => g.exe_path.toLowerCase() === basicSelected.toLowerCase());
      // Optimistic: flip the button immediately, then engage the backend.
      setBoostRunning(true);
      await invoke("start_basic_boost", { exePath: game ? game.exe_path : null });
      hideAskToast();
    }
    const st = await invoke("get_status").catch(() => null);
    if (st) {
      status = { ...status, ...st };
      setStatus();
      renderGames();
    }
  } catch (e) {
    jslog("error", `boost toggle failed: ${e}`);
    setBoostRunning(false);
  }
}

document.getElementById("basicRunBtn").addEventListener("click", toggleManualBoost);
document.getElementById("boostStripBtn").addEventListener("click", toggleManualBoost);

function renderBoostStrip() {
  const strip = document.getElementById("boostStrip");
  if (!strip) return;
  const title = document.getElementById("boostStripTitle");
  const sub = document.getElementById("boostStripSub");
  const btn = document.getElementById("boostStripBtn");
  strip.classList.toggle("boosting", basicRunning);
  if (basicRunning) {
    const closed = status.closed_processes || [];
    title.textContent = "Boosting";
    sub.textContent = closed.length
      ? `Reverts on Stop · closed: ${closed.join(", ")}`
      : "Reverts on Stop: power plan, priority and Windows tweaks.";
    btn.textContent = "Stop boost";
    btn.classList.remove("primary");
  } else {
    title.textContent = "Not boosting";
    sub.textContent = status.boosted
      ? "A watched game is boosting. Boost now replaces it with a manual boost you stop yourself."
      : "Boost now applies your settings immediately — no need to wait for a watched game.";
    btn.textContent = "Boost now";
    btn.classList.add("primary");
  }
}

document.getElementById("homeRescanBtn").addEventListener("click", () => {
  refreshHome().catch((e) => jslog("error", `home rescan failed: ${e}`));
});

// ---------- status ----------
function setStatus() {
  const pill = document.getElementById("statusPill");
  const text = document.getElementById("statusText");
  pill.classList.toggle("active", status.boosted);
  text.textContent = status.boosted ? "Boosting" : "Idle";

  const strip = document.getElementById("actionStrip");
  const stripText = document.getElementById("actionStripText");
  // While a manual boost is on, #boostStrip already reports it and carries the
  // Stop button — don't stack two "active" bars.
  if (status.boosted && !basicRunning) {
    strip.hidden = false;
    const closed = status.closed_processes || [];
    stripText.textContent =
      closed.length > 0
        ? `Game mode active — closed: ${closed.join(", ")}`
        : "Game mode active";
    stripText.style.color = "var(--ok)";
  } else {
    strip.hidden = true;
  }
  renderBoostStrip();
}

// ---------- window controls ----------
function wireWindowControls() {
  const appWin = window.__TAURI__ && window.__TAURI__.window && window.__TAURI__.window.getCurrentWindow();
  if (!appWin) return;
  document.getElementById("winMin").addEventListener("click", () => appWin.minimize());
  document.getElementById("winMax").addEventListener("click", () => appWin.toggleMaximize());
  document.getElementById("winClose").addEventListener("click", () => appWin.close());
}

// ---------- games ----------
function isRunning(id) {
  return status.running.includes(id);
}

function folderLabel(folder) {
  const parts = folder.replace(/[\\/]+$/, "").split(/[\\/]/);
  return parts[parts.length - 1] || folder;
}

function folderGameCount(folder) {
  const root = folder.replace(/[\\/]+$/, "").toLowerCase();
  return store.games.filter((g) => {
    const p = g.exe_path.replace(/[\\/]+$/, "").toLowerCase();
    return p === root || p.startsWith(root + "\\") || p.startsWith(root + "/");
  }).length;
}

function renderFolders() {
  const list = store.scan_folders || [];

  // Quick chips in the Games tab.
  const wrap = document.getElementById("scanFolderChips");
  if (!list.length) {
    wrap.hidden = true;
  } else {
    wrap.hidden = false;
    wrap.innerHTML = "";
    for (const folder of store.scan_folders) {
      const chip = document.createElement("div");
      chip.className = "chip";
      chip.innerHTML = `<span>${escapeHtml(folderLabel(folder))}</span>`;
      const rm = document.createElement("button");
      rm.textContent = "✕";
      rm.addEventListener("click", () => removeFolder(folder));
      chip.appendChild(rm);
      wrap.appendChild(chip);
    }
  }

  // Full overview in Settings.
  const grid = document.getElementById("folderGrid");
  const emptyHint = document.getElementById("folderEmptyHint");
  emptyHint.hidden = list.length > 0;
  grid.innerHTML = "";
  for (const folder of store.scan_folders) {
    const card = document.createElement("div");
    card.className = "folder-card";

    const drive = document.createElement("div");
    drive.className = "folder-drive";
    drive.textContent = driveLetter(folder) || "•";
    drive.title = folder;

    const info = document.createElement("div");
    info.className = "folder-info";
    info.innerHTML = `
      <div class="folder-name">${escapeHtml(folderLabel(folder))}</div>
      <div class="folder-path">${escapeHtml(folder)}</div>
      <div class="folder-count">${folderGameCount(folder)} ${folderGameCount(folder) === 1 ? "game" : "games"} found</div>
    `;

    const actions = document.createElement("div");
    actions.className = "folder-actions";

    const foldBtn = document.createElement("button");
    foldBtn.className = "btn ghost small";
    foldBtn.textContent = "Scan again";
    foldBtn.title = "Re-scan this folder for games";
    foldBtn.addEventListener("click", () => scanFolderForGames(folder));
    actions.appendChild(foldBtn);

    const rmBtn = document.createElement("button");
    rmBtn.className = "game-remove";
    rmBtn.textContent = "✕";
    rmBtn.title = "Remove this folder from the list";
    rmBtn.addEventListener("click", () => removeFolder(folder));
    actions.appendChild(rmBtn);

    card.appendChild(drive);
    card.appendChild(info);
    card.appendChild(actions);
    grid.appendChild(card);
  }
}

async function removeFolder(folder) {
  store = await invoke("remove_scan_folder", { folder });
  renderFolders();
}

function driveLetter(folder) {
  const m = folder.match(/^([A-Za-z]):/);
  return m ? m[1].toUpperCase() : "";
}

async function scanFolderForGames(folder) {
  try {
    const results = await invoke("scan_folder", { folder });
    jslog("info", `scan_folder(${folder}) -> ${results.length} candidates`);
    if (results.length) {
      showScanResults(results);
    } else {
      alert("No game executables found in that folder.");
    }
  } catch (err) {
    jslog("error", `scan_folder failed: ${err}`);
    alert(err);
  }
}

function renderGames() {
  const list = document.getElementById("gameList");
  const empty = document.getElementById("emptyState");
  list.innerHTML = "";
  empty.hidden = store.games.length > 0;

  for (const game of store.games) {
    const running = isRunning(game.id);

    const card = document.createElement("div");
    card.className = "game-card" + (running ? " running" : "");

    const iconBox = document.createElement("div");
    iconBox.className = "game-icon" + (running ? " running" : "");
    const img = document.createElement("img");
    img.alt = "";
    img.dataset.exe = game.exe_path;
    if (game.custom_icon) img.dataset.icon = game.custom_icon;
    iconBox.appendChild(img);

    const info = document.createElement("div");
    info.className = "game-info";
    info.innerHTML = `
      <div class="game-name">${escapeHtml(game.name)}</div>
      <div class="game-path">${escapeHtml(game.exe_path)}</div>
      <span class="game-source">${escapeHtml(game.source)}</span>
    `;

    const toggles = document.createElement("div");
    toggles.className = "quick-toggles";
    const toggleDefs = [
      { field: "boost_power", label: "Power plan", off: "Use default" },
      { field: "close_background", label: "Close apps", off: "Use default" },
      { field: "boost_priority", label: "High priority", off: "Off" },
    ];
    for (const t of toggleDefs) {
      const btn = document.createElement("button");
      btn.className = "qt-btn";
      btn.dataset.field = t.field;
      btn.textContent = t.label;
      btn.title = t.off;
      btn.addEventListener("click", async () => {
        const cur = game[t.field];
        const next = cur === true ? false : true;
        game[t.field] = next;
        renderGames();
        try {
          store = await invoke("set_game_override", {
            id: game.id,
            field: t.field,
            value: next,
          });
        } catch (err) {
          jslog("error", `set_game_override failed: ${err}`);
        }
      });
      toggles.appendChild(btn);
    }
    const qts = toggles.querySelectorAll(".qt-btn");
    qts.forEach((b) => {
      b.classList.toggle("on", game[b.dataset.field] === true);
      b.classList.toggle("off", game[b.dataset.field] === false);
    });
    info.appendChild(toggles);

    const actions = document.createElement("div");
    actions.className = "game-actions";

    const watchBtn = document.createElement("button");
    watchBtn.className = "btn watch-btn" + (game.watched ? " on" : "") + (running ? " running" : "");
    watchBtn.textContent = running ? "● Running" : game.watched ? "Watching" : "Watch";
    watchBtn.title = game.watched
      ? "Boost applies while this game is running"
      : "Start watching this game";
    watchBtn.addEventListener("click", async () => {
      store = await invoke("set_watched", { id: game.id, watched: !game.watched });
      renderGames();
    });
    actions.appendChild(watchBtn);

    const optionsBtn = document.createElement("button");
    optionsBtn.className = "btn ghost small";
    optionsBtn.textContent = "Options";
    optionsBtn.title = "Per-game boost settings";
    optionsBtn.addEventListener("click", () => openGameOptions(game));
    actions.appendChild(optionsBtn);

    const removeBtn = document.createElement("button");
    removeBtn.className = "game-remove";
    removeBtn.textContent = "✕";
    removeBtn.title = "Remove";
    removeBtn.addEventListener("click", async () => {
      store = await invoke("remove_game", { id: game.id });
      renderGames();
    });
    actions.appendChild(removeBtn);

    if (running) {
      const live = document.createElement("span");
      live.className = "live-tag";
      live.textContent = "running";
      info.appendChild(live);
    }

    card.appendChild(iconBox);
    card.appendChild(info);
    card.appendChild(actions);
    list.appendChild(card);
  }
  loadGameIcons();
}

const gameIconCache = new Map();
const GAME_ICON_CACHE_MAX = 300;
function cacheGameIcon(key, url) {
  if (!gameIconCache.has(key) && gameIconCache.size >= GAME_ICON_CACHE_MAX) {
    const oldest = gameIconCache.keys().next().value;
    if (oldest !== undefined) gameIconCache.delete(oldest);
  }
  gameIconCache.set(key, url);
}
function loadGameIcons() {
  document.querySelectorAll(".game-icon img[data-exe]").forEach((img) => {
    const exe = img.dataset.exe;
    const icon = img.dataset.icon || "";
    delete img.dataset.exe;
    if (img.dataset.icon) delete img.dataset.icon;
    const key = icon ? exe + "\u0001" + icon : exe;
    if (gameIconCache.has(key)) {
      img.src = gameIconCache.get(key) || "";
      return;
    }
    invoke("get_game_icon", { exePath: exe, iconPath: icon || null })
      .then((url) => {
        cacheGameIcon(key, url || "");
        img.src = url || "";
      })
      .catch(() => {
        cacheGameIcon(key, "");
        img.src = "";
      });
  });
}

function escapeHtml(str) {
  const d = document.createElement("div");
  d.textContent = str;
  return d.innerHTML;
}

// Toggle item factory shared by the settings blocklist and the per-game
// keep-open list. `onChange(name, checked)` mutates state; the badge text
// (labelOn/labelOff) flips live as the slider moves.
function makeToggleItem(name, checked, labelOn, labelOff, onChange) {
  const label = document.createElement("label");
  label.className = "tlist-item" + (checked ? " on" : "");
  const box = document.createElement("input");
  box.type = "checkbox";
  box.checked = checked;
  const s = document.createElement("span");
  s.className = "switch";
  s.setAttribute("aria-hidden", "true");
  const nm = document.createElement("span");
  nm.className = "tlist-name";
  nm.title = name;
  nm.textContent = name;
  const st = document.createElement("span");
  st.className = "tlist-state";
  st.textContent = checked ? labelOn : labelOff;
  const refresh = () => {
    label.classList.toggle("on", box.checked);
    st.textContent = box.checked ? labelOn : labelOff;
  };
  box.addEventListener("change", () => {
    refresh();
    if (onChange) onChange(name, box.checked);
  });
  label.appendChild(box);
  label.appendChild(s);
  label.appendChild(nm);
  label.appendChild(st);
  return label;
}

// ---------- per-game options ----------
let activeGameId = null;
const gameOptionsModal = document.getElementById("gameOptionsModal");

function previewIcon() {
  const path = document.getElementById("optIconPath").value.trim();
  const img = document.getElementById("optIconPreview");
  if (!path) {
    img.hidden = true;
    img.removeAttribute("src");
    return;
  }
  invoke("get_game_icon", { exePath: "", iconPath: path })
    .then((url) => {
      if (url && path === document.getElementById("optIconPath").value.trim()) {
        img.src = url;
        img.hidden = false;
      }
    })
    .catch(() => { img.hidden = true; });
}

document.getElementById("optIconPick").addEventListener("click", async () => {
  const p = await invoke("pick_icon");
  if (!p) return;
  document.getElementById("optIconPath").value = p;
  previewIcon();
});

document.getElementById("optIconClear").addEventListener("click", () => {
  document.getElementById("optIconPath").value = "";
  previewIcon();
});

function openGameOptions(game) {
  try {
    activeGameId = game.id;
    document.getElementById("gameOptionsTitle").textContent = `${game.name} — boost options`;
    const nameInput = document.getElementById("optName");
    if (nameInput) nameInput.value = game.name;
    document.getElementById("optIconPath").value = game.custom_icon || "";
    previewIcon();
    const map = {
      boost_power: game.boost_power,
      boost_priority: game.boost_priority,
      close_background: game.close_background,
    };
    for (const [field, val] of Object.entries(map)) {
      const sel = document.querySelector(`#gameOptionsModal [data-field="${field}"]`);
      if (sel) sel.value = val === null || val === undefined ? "" : val ? "1" : "0";
    }
    const watcher = document.querySelector('#gameOptionsModal [data-field="watched"]');
    if (watcher) watcher.value = "keep";

    const keep = new Set((game.keep_open || []).map((k) => k.toLowerCase()));
    const keepList = document.getElementById("keepOpenList");
    keepList.innerHTML = "";
    for (const proc of [...new Set(store.settings.blocklist)]) {
      keepList.appendChild(makeToggleItem(
        proc,
        keep.has(proc.toLowerCase()),
        "Kept open",
        "Will close"
      ));
    }

    gameOptionsModal.hidden = false;
    jslog("info", `openGameOptions(${game.id}) modal hidden=${gameOptionsModal.hidden}`);
  } catch (err) {
    jslog("error", `openGameOptions threw: ${err}`);
  }
}

document.getElementById("gameOptionsClose").addEventListener("click", () => {
  jslog("info", "gameOptionsClose clicked, setting hidden=true");
  gameOptionsModal.hidden = true;
});

document.getElementById("gameOptionsSave").addEventListener("click", async () => {
  try {
    jslog("info", `gameOptionsSave clicked for id=${activeGameId}`);
    const keepOpen = [];
    document.querySelectorAll("#keepOpenList .tlist-item input:checked").forEach((el) => {
      const name = el.closest(".tlist-item").querySelector(".tlist-name").textContent;
      keepOpen.push(name);
    });
    store = await invoke("set_game_options", {
      id: activeGameId,
      name: document.getElementById("optName").value.trim(),
      watched: selValue(document.querySelector('#gameOptionsModal [data-field="watched"]')),
      boostPower: selValue(document.querySelector('#gameOptionsModal [data-field="boost_power"]')),
      boostPriority: selValue(document.querySelector('#gameOptionsModal [data-field="boost_priority"]')),
      closeBackground: selValue(document.querySelector('#gameOptionsModal [data-field="close_background"]')),
      keepOpen,
      customIcon: document.getElementById("optIconPath").value.trim(),
    });
    jslog("info", `set_game_options returned OK, keep_open=${JSON.stringify(keepOpen)}`);
    gameOptionsModal.hidden = true;
    renderGames();
    renderFolders();
  } catch (err) {
    jslog("error", `set_game_options failed: ${err}`);
    alert(err);
  }
});

function selValue(sel) {
  if (!sel) return null;
  const v = sel.value;
  if (v === "" || v === "keep") return null;
  return v === "1";
}

// ---------- steam picker ----------
const steamSelect = document.getElementById("steamSelect");

async function refreshSteamPicker() {
  const found = await invoke("scan_steam_games");
  const candidates = found.filter(
    (g) => !store.games.some(
      (existing) => existing.exe_path.toLowerCase() === g.exe_path.toLowerCase()
    )
  );
  window.__steamCandidates = candidates;

  steamSelect.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  if (found.length === 0) {
    placeholder.textContent = "No Steam games detected";
    placeholder.disabled = true;
  } else if (candidates.length === 0) {
    placeholder.textContent = "All detected Steam games are already added";
    placeholder.disabled = true;
  } else {
    placeholder.textContent = `Add a Steam game (${candidates.length})…`;
    placeholder.disabled = true;
  }
  placeholder.selected = true;
  steamSelect.appendChild(placeholder);

  for (const g of candidates) {
    const opt = document.createElement("option");
    opt.value = g.exe_path;
    opt.textContent = g.name;
    steamSelect.appendChild(opt);
  }
}

steamSelect.addEventListener("change", async () => {
  const hit = window.__steamCandidates.find(
    (g) => g.exe_path === steamSelect.value
  );
  if (!hit) return;
  store = await invoke("save_game", { game: hit });
  renderGames();
  await refreshSteamPicker();
});

document.getElementById("refreshSteamBtn").addEventListener("click", () => {
  steamSelect.innerHTML = '<option value="" disabled>Detecting…</option>';
  refreshSteamPicker();
});

// ---------- folder scanning ----------
const scanResultsModal = document.getElementById("scanResultsModal");

document.getElementById("scanFolderBtn").addEventListener("click", async () => {
  const folder = await invoke("pick_folder");
  if (!folder) return;
  store = await invoke("add_scan_folder", { folder });
  renderFolders();
  await scanFolderForGames(folder);
});

document.getElementById("addFolderBtn").addEventListener("click", async () => {
  const folder = await invoke("pick_folder");
  if (!folder) return;
  store = await invoke("add_scan_folder", { folder });
  renderFolders();
  jslog("info", `library folder added: ${folder}`);
});

function showScanResults(games) {
  const list = document.getElementById("scanResultsList");
  list.innerHTML = "";
  for (const g of games) {
    const hit = store.games.some(
      (existing) => existing.exe_path.toLowerCase() === g.exe_path.toLowerCase()
    );
    if (hit) continue;
    const item = document.createElement("div");
    item.className = "picker-item scan-item";
    item.innerHTML = `<span><strong>${escapeHtml(g.name)}</strong><br><span class="scan-exe">${escapeHtml(g.exe_path)}</span></span><button class="btn ghost small">Add</button>`;
    item.querySelector("button").addEventListener("click", async () => {
      store = await invoke("save_game", { game: g });
      renderGames();
      renderFolders();
      item.querySelector("button").textContent = "Added";
      item.querySelector("button").disabled = true;
    });
    list.appendChild(item);
  }
  if (!list.children.length) {
    const none = document.createElement("div");
    none.className = "picker-item";
    none.textContent = "Everything in this folder is already added.";
    list.appendChild(none);
  }
  scanResultsModal.hidden = false;
}

document.getElementById("scanResultsClose").addEventListener("click", () => {
  scanResultsModal.hidden = true;
});

// ---------- add game modal ----------
const addGameModal = document.getElementById("addGameModal");
document.getElementById("addCustomBtn").addEventListener("click", () => {
  document.getElementById("gameNameInput").value = "";
  document.getElementById("gameExeInput").value = "";
  document.getElementById("gameArgsInput").value = "";
  addGameModal.hidden = false;
});
document.getElementById("cancelAddGame").addEventListener("click", () => {
  addGameModal.hidden = true;
});
document.getElementById("browseExeBtn").addEventListener("click", async () => {
  const path = await invoke("pick_exe");
  if (path) {
    document.getElementById("gameExeInput").value = path;
    if (!document.getElementById("gameNameInput").value) {
      const base = path.split(/[\\/]/).pop().replace(/\.exe$/i, "");
      document.getElementById("gameNameInput").value = base;
    }
  }
});
document.getElementById("confirmAddGame").addEventListener("click", async () => {
  const name = document.getElementById("gameNameInput").value.trim();
  const exe = document.getElementById("gameExeInput").value.trim();
  const args = document.getElementById("gameArgsInput").value.trim();
  if (!name || !exe) {
    alert("Name and executable are both required.");
    return;
  }
  store = await invoke("save_game", {
    game: {
      id: "", name, exe_path: exe, args, source: "custom",
      watched: false, boost_power: null, boost_priority: null, close_background: null,
    },
  });
  addGameModal.hidden = true;
  renderGames();
});

// ---------- settings ----------
function saveBlocklistState() {
  store = invoke("save_settings", { settings: store.settings })
    .then((s) => { store = s; })
    .catch((e) => jslog("error", `blocklist toggle save failed: ${e}`));
}

function renderBlocklist() {
  const wrap = document.getElementById("blocklist");
  const suspended = new Set((store.settings.blocklist_off || []).map((s) => s.toLowerCase()));
  wrap.innerHTML = "";
  const all = [...new Set([
    ...(store.settings.blocklist || []),
    ...(store.settings.blocklist_off || []),
  ])].sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));

  const setProcState = (proc, closeIt) => {
    const procLow = proc.toLowerCase();
    const on = store.settings.blocklist.filter((p) => p.toLowerCase() !== procLow);
    const off = (store.settings.blocklist_off || []).filter((p) => p.toLowerCase() !== procLow);
    if (closeIt) {
      on.push(proc);
    } else {
      off.push(proc);
    }
    store.settings.blocklist = on;
    store.settings.blocklist_off = off;
    saveBlocklistState();
    renderBlocklist();
  };

  for (const proc of all) {
    const enabled = !suspended.has(proc.toLowerCase());
    const item = makeToggleItem(
      proc,
      enabled,
      "Will close",
      "Kept open",
      (_n, checked) => setProcState(proc, checked)
    );
    const tier = document.createElement("span");
    tier.className = "tweak-tier tier-low";
    tier.title = "Low risk — reversible per-process";
    const nameSpan = item.querySelector(".tlist-name");
    if (nameSpan) item.insertBefore(tier, nameSpan);
    wrap.appendChild(item);
  }
}

document.getElementById("addProcessBtn").addEventListener("click", () => {
  const input = document.getElementById("newProcessInput");
  const val = input.value.trim();
  if (!val) return;
  const normalized = val.toLowerCase().endsWith(".exe") ? val : `${val}.exe`;
  if (!store.settings.blocklist.some((p) => p.toLowerCase() === normalized.toLowerCase())) {
    store.settings.blocklist.push(normalized);
  }
  input.value = "";
  renderBlocklist();
});

const pickerModal = document.getElementById("pickerModal");
let pickerProcs = [];
document.getElementById("pickRunningBtn").addEventListener("click", async () => {
  pickerProcs = await invoke("list_running_processes");
  document.getElementById("pickerFilter").value = "";
  renderPicker(pickerProcs);
  pickerModal.hidden = false;
});
document.getElementById("pickerClose").addEventListener("click", () => {
  pickerModal.hidden = true;
});
document.getElementById("pickerFilter").addEventListener("input", (e) => {
  const q = e.target.value.toLowerCase();
  renderPicker(pickerProcs.filter((p) => p.toLowerCase().includes(q)));
});

function renderPicker(procs) {
  const list = document.getElementById("pickerList");
  list.innerHTML = "";
  for (const p of procs) {
    const item = document.createElement("div");
    item.className = "picker-item";
    item.textContent = p;
    item.addEventListener("click", () => {
      if (!store.settings.blocklist.some((b) => b.toLowerCase() === p.toLowerCase())) {
        store.settings.blocklist.push(p);
        renderBlocklist();
      }
      pickerModal.hidden = true;
    });
    list.appendChild(item);
  }
}

document.getElementById("saveSettingsBtn").addEventListener("click", async () => {
  store.settings.boost_power_plan = document.getElementById("togglePowerPlan").checked;
  store.settings.boost_priority = document.getElementById("togglePriority").checked;
  store.settings.close_background = document.getElementById("toggleClose").checked;
  store.settings.purge_standby = document.getElementById("togglePurgeAuto").checked;
  setDebugLogging(document.getElementById("toggleDebugLogging").checked);
  store.settings.debug_logging = debugLogging;
  store = await invoke("save_settings", { settings: store.settings });
  renderBlocklist();
});

// Basic mode: keep the standby-RAM toggle in sync immediately (no Save press).
// The same setting also lives in Settings → Safe (#togglePurgeAuto); the two
// controls mirror each other so they can never disagree.
document.getElementById("togglePurgeStandby").addEventListener("change", async () => {
  const on = document.getElementById("togglePurgeStandby").checked;
  document.getElementById("togglePurgeAuto").checked = on;
  store.settings.purge_standby = on;
  try {
    store = await invoke("save_settings", { settings: store.settings });
  } catch (e) {
    jslog("error", `save purge toggle failed: ${e}`);
  }
});

document.getElementById("togglePurgeAuto").addEventListener("change", async () => {
  const on = document.getElementById("togglePurgeAuto").checked;
  document.getElementById("togglePurgeStandby").checked = on;
  store.settings.purge_standby = on;
  try {
    store = await invoke("save_settings", { settings: store.settings });
  } catch (e) {
    jslog("error", `save purge toggle failed: ${e}`);
  }
});
// Advanced mode: manual one-shot standby RAM flush.
document.getElementById("purgeRamBtn").addEventListener("click", async () => {
  const msg = document.getElementById("purgeRamMsg");
  try {
    await invoke("purge_standby_memory");
    msg.hidden = false;
    msg.textContent = "Standby RAM flushed.";
  } catch (e) {
    msg.hidden = false;
    msg.textContent = String(e);
  }
  setTimeout(() => { msg.hidden = true; }, 4000);
});

// One-click GPU driver restart (Win+Ctrl+Shift+B equivalent). First tap arms
// the button (red "Restart now?"), second tap fires — the screen will flicker.
let gpuArmed = false;
let gpuArmTimer = null;
document.getElementById("restartGpuBtn").addEventListener("click", async () => {
  const btn = document.getElementById("restartGpuBtn");
  const msg = document.getElementById("restartGpuMsg");
  if (!gpuArmed) {
    gpuArmed = true;
    btn.classList.add("armed");
    btn.textContent = "Restart now?";
    gpuArmTimer = setTimeout(() => {
      gpuArmed = false;
      btn.classList.remove("armed");
      btn.textContent = "⟳ Restart GPU";
    }, 3000);
    return;
  }
  gpuArmed = false;
  clearTimeout(gpuArmTimer);
  btn.classList.remove("armed");
  btn.textContent = "⟳ Restart GPU";
  try {
    const r = await invoke("restart_gpu_driver");
    msg.hidden = false;
    msg.textContent = r;
  } catch (e) {
    msg.hidden = false;
    msg.textContent = String(e);
  }
  setTimeout(() => { msg.hidden = true; }, 5000);
});

document.getElementById("copyLogPathBtn").addEventListener("click", async () => {
  const path = await invoke("get_debug_log_path");
  await navigator.clipboard.writeText(path);
  document.getElementById("copyLogPathBtn").textContent = "Copied";
  setTimeout(() => {
    document.getElementById("copyLogPathBtn").textContent = "Copy log path";
  }, 1500);
});

document.getElementById("restoreDefaultsBtn").addEventListener("click", async () => {
  try {
    const defaults = await invoke("default_blocklist");
    store.settings.blocklist_off = (store.settings.blocklist_off || []).filter(
      (p) => !defaults.some((d) => d.toLowerCase() === p.toLowerCase())
    );
    for (const proc of defaults) {
      if (!store.settings.blocklist.some((p) => p.toLowerCase() === proc.toLowerCase())) {
        store.settings.blocklist.push(proc);
      }
    }
    renderBlocklist();
    jslog("info", `restore defaults: blocklist now ${JSON.stringify(store.settings.blocklist)}`);
  } catch (err) {
    jslog("error", `restore defaults failed: ${err}`);
    alert(err);
  }
});

// ---------- windows tweaks ----------
let tweakCache = { tweaks: [], elevated: false };

function renderTweaks() {
  const { tweaks, elevated } = tweakCache;
  const boostList = document.getElementById("boostTweakList");
  const permList = document.getElementById("permanentTweakList");
  boostList.innerHTML = "";
  permList.innerHTML = "";

  const boostTweaks = tweaks.filter((t) => t.group === "boost");
  const permTweaks = tweaks.filter((t) => t.group === "permanent");

  for (const t of boostTweaks) {
    const row = makeToggleItem(t.label, t.appliedOrOn, "On", "Off", async (_n, on) => {
      if (t.admin && !elevated) {
        await requestElevation();
        renderTweaks();
        return;
      }
      try {
        tweakCache.tweaks = await invoke("set_boost_tweak", { id: t.id, on });
      } catch (err) {
        jslog("error", `set_boost_tweak(${t.id}) failed: ${err}`);
        await refreshTweaksData();
      }
      renderTweaks();
    });
    row.classList.add("tweak-row");
    if (t.admin) {
      row.classList.add("admin");
      if (!elevated) {
        row.classList.add("needs-admin");
        row.title = "Requires admin — toggle to request elevation";
      } else {
        row.title = "Requires admin — applied because Slipstream is elevated";
      }
    }
    // Tier dot (insert before the name span)
    const tierDot = document.createElement("span");
    tierDot.className = "tweak-tier tier-" + t.tier;
    tierDot.title = t.tier === "high" ? "High risk — may break things" : t.tier === "medium" ? "Medium risk — test after enabling" : "Low risk — safe to toggle";
    const nameSpan = row.querySelector(".tlist-name");
    row.insertBefore(tierDot, nameSpan);
    // Downfalls tooltip
    if (t.downfalls) {
      const tip = document.createElement("span");
      tip.className = "tweak-info";
      tip.textContent = "?";
      tip.setAttribute("role", "button");
      tip.setAttribute("aria-label", "Downsides");
      tip.dataset.tip = t.downfalls;
      row.appendChild(tip);
    }
    const help = document.createElement("span");
    help.className = "tweak-help";
    help.textContent = t.help;
    const wrap = document.createElement("div");
    wrap.className = "tweak-wrap";
    wrap.appendChild(row);
    wrap.appendChild(help);
    if (t.effectiveness) {
      const eff = document.createElement("span");
      eff.className = "tweak-eff";
      eff.textContent = "Effectiveness: " + t.effectiveness;
      wrap.appendChild(eff);
    }
    boostList.appendChild(wrap);
  }

  if (!boostTweaks.length) {
    boostList.innerHTML = '<p class="section-hint" style="margin:0">No boost tweaks.</p>';
  }

  for (const t of permTweaks) {
    const row = document.createElement("div");
    row.className = "tweak-perm" + (t.admin ? " admin" : "");
    const head = document.createElement("div");
    head.className = "tweak-head";

    const label = document.createElement("div");
    label.className = "tweak-title";
    label.innerHTML = `
      <span class="tweak-tier tier-${t.tier}" title="${t.tier === "high" ? "High risk — may break things" : t.tier === "medium" ? "Medium risk — test after enabling" : "Low risk — safe to toggle"}"></span>
      ${escapeHtml(t.label)}
      ${t.admin ? '<span class="admin-tag" title="Needs Slipstream running as admin">admin</span>' : ""}
      ${t.reboot ? '<span class="reboot-chip">reboot</span>' : ""}
    `;
    const downfallsText = [t.downfalls, t.tip].filter(Boolean).join("\n\n");
    if (downfallsText) {
      const tip = document.createElement("span");
      tip.className = "tweak-info";
      tip.textContent = "?";
      tip.setAttribute("role", "button");
      tip.setAttribute("aria-label", "Downsides");
      tip.dataset.tip = downfallsText;
      label.appendChild(tip);
    }

    const status = document.createElement("span");
    status.className = "tweak-state" + (t.appliedOrOn ? " applied" : "");
    status.textContent = t.appliedOrOn ? "Applied" : "Not applied";

    const act = document.createElement("div");
    act.className = "tweak-actions";
    const btn = document.createElement("button");
    btn.className = "btn small " + (t.appliedOrOn ? "ghost" : "primary");
    btn.textContent = t.appliedOrOn ? "Revert" : "Apply";
    if (t.admin && !elevated) {
      row.classList.add("needs-admin");
      row.title = "Requires admin — apply will prompt for elevation";
    }
    btn.addEventListener("click", async () => {
      // Before the first permanent change, offer a System Restore point.
      if (!t.appliedOrOn && !store.settings.restore_point_offered) {
        pendingPermanent = { t, btn, act, row };
        document.getElementById("restorePointModal").hidden = false;
        return;
      }
      await togglePermanent(t, btn, act, row);
    });
    act.appendChild(btn);
    head.appendChild(label);
    head.appendChild(status);
    head.appendChild(act);

    const help = document.createElement("div");
    help.className = "tweak-help";
    help.textContent = t.help;

    row.appendChild(head);
    row.appendChild(help);
    if (t.effectiveness) {
      const eff = document.createElement("div");
      eff.className = "tweak-eff";
      eff.textContent = "Effectiveness: " + t.effectiveness;
      row.appendChild(eff);
    }
    permList.appendChild(row);
  }
  jslog("info", `renderTweaks: ${boostTweaks.length} boost, ${permTweaks.length} permanent, elevated=${elevated}`);
}

async function requestElevation() {
  const shouldExit = await invoke("request_elevation");
  if (shouldExit) {
    try {
      window.close();
    } catch (_) {
      /* relaunched copy already owns the window title */
    }
  }
  return !shouldExit;
}

async function refreshTweaksData() {
  try {
    const [tweaks, elevated] = await invoke("get_tweaks");
    tweakCache = { tweaks, elevated };
  } catch (err) {
    jslog("error", `get_tweaks failed: ${err}`);
  }
  return tweakCache;
}

async function refreshTweaks() {
  await refreshTweaksData();
  renderTweaks();
}

// Pending permanent change waiting on the restore-point prompt.
let pendingPermanent = null;

async function togglePermanent(t, btn, act, row) {
  const original = btn.textContent;
  btn.disabled = true;
  btn.textContent = "Working…";
  try {
    if (t.appliedOrOn) {
      tweakCache.tweaks = await invoke("revert_permanent_tweak", { id: t.id });
    } else {
      tweakCache.tweaks = await invoke("apply_permanent_tweak", { id: t.id });
    }
  } catch (err) {
    jslog("error", `permanent tweak ${t.id} failed: ${err}`);
    alert(`Could not ${t.appliedOrOn ? "revert" : "apply"} "${t.label}". Reason: ${err}`);
    await refreshTweaksData();
  }
  void act; void row;
  renderTweaks();
  void original;
}

async function markRestorePointOffered() {
  store.settings.restore_point_offered = true;
  try {
    await invoke("mark_restore_point_offered", { offered: true });
  } catch (e) {
    jslog("error", `mark_restore_point_offered failed: ${e}`);
  }
}

document.getElementById("restorePointCreate").addEventListener("click", async () => {
  const btn = document.getElementById("restorePointCreate");
  btn.disabled = true;
  btn.textContent = "Creating…";
  try {
    await invoke("create_restore_point");
  } catch (e) {
    alert(`Restore point not created: ${e}\n\nContinuing without one.`);
  }
  btn.disabled = false;
  btn.textContent = "Create restore point";
  document.getElementById("restorePointModal").hidden = true;
  await markRestorePointOffered();
  const p = pendingPermanent;
  pendingPermanent = null;
  if (p) await togglePermanent(p.t, p.btn, p.act, p.row);
});

document.getElementById("restorePointSkip").addEventListener("click", async () => {
  document.getElementById("restorePointModal").hidden = true;
  await markRestorePointOffered();
  const p = pendingPermanent;
  pendingPermanent = null;
  if (p) await togglePermanent(p.t, p.btn, p.act, p.row);
});

// ---------- current system state (read-only) ----------
function stateClass(state) {
  if (state === "applied") return "applied";
  if (state === "default") return "default";
  return "modified";
}

function renderCurrentState(states) {
  const list = document.getElementById("currentStateList");
  list.innerHTML = "";
  for (const s of states) {
    const def = tweakCache.tweaks.find((t) => t.id === s.id) || {};
    const row = document.createElement("div");
    row.className = "state-row";
    const label = def.label || s.id;
    row.innerHTML = `
      <div class="state-main">
        <span class="state-name">${escapeHtml(label)}</span>
        <span class="state-detail">${escapeHtml(s.detail || "")}</span>
      </div>
      <span class="state-chip ${stateClass(s.state)}">${escapeHtml(s.state)}</span>
    `;
    list.appendChild(row);
  }
  if (!states.length) {
    list.innerHTML = '<p class="section-hint" style="margin:0">Nothing to report.</p>';
  }
}

async function refreshCurrentState() {
  const list = document.getElementById("currentStateList");
  list.innerHTML = '<p class="section-hint" style="margin:0">Reading system state…</p>';
  if (!tweakCache.tweaks.length) await refreshTweaksData();
  try {
    const states = await invoke("get_current_state");
    renderCurrentState(states);
  } catch (e) {
    jslog("error", `get_current_state failed: ${e}`);
    list.innerHTML = '<p class="section-hint" style="margin:0">Could not read system state.</p>';
  }
}
const detectBanner = document.getElementById("detectBanner");
let detectCandidates = [];
let detectSuppressed = new Set();

// The banner shows the detected process's own icon (same cache the library
// uses), so it reads as "this program" rather than a generic game glyph.
function setDetectIcon(exePath) {
  const img = document.getElementById("detectIcon");
  if (!img || !exePath) return;
  if (img.dataset.exe === exePath) return;
  img.dataset.exe = exePath;
  img.hidden = true;
  img.removeAttribute("src");
  const cached = gameIconCache.get(exePath);
  if (cached !== undefined) {
    img.src = cached;
    img.hidden = !cached;
    return;
  }
  invoke("get_game_icon", { exePath, iconPath: null })
    .then((url) => {
      cacheGameIcon(exePath, url || "");
      if (img.dataset.exe !== exePath) return;
      img.src = url || "";
      img.hidden = !url;
    })
    .catch(() => cacheGameIcon(exePath, ""));
}

async function refreshDetect() {
  try {
    const candidates = await invoke("detect_game_processes");
    const fresh = candidates.filter(
      (c) => !detectSuppressed.has(c.exe_path.toLowerCase()) &&
             !store.games.some((g) => g.exe_path.toLowerCase() === c.exe_path.toLowerCase())
    );
    detectCandidates = fresh;
    if (fresh.length) {
      const first = fresh[0];
      document.getElementById("detectTitle").textContent = "Looks like a game is running";
      const stem = first.name.replace(/\.exe$/i, "");
      document.getElementById("detectSub").textContent = `${stem} — turn on game mode?`;
      setDetectIcon(first.exe_path);
      detectBanner.hidden = false;
    } else {
      detectBanner.hidden = true;
    }
  } catch (err) {
    jslog("error", `refreshDetect failed: ${err}`);
  }
}

document.getElementById("detectAddBtn").addEventListener("click", async () => {
  const game = detectCandidates[0];
  if (!game) {
    detectBanner.hidden = true;
    return;
  }
  try {
    const entry = {
      ...game,
      watched: true,
      boost_power: true,
      close_background: true,
    };
    store = await invoke("save_game", { game: entry });
    addBounded(detectSuppressed, game.exe_path.toLowerCase(), 500);
    detectBanner.hidden = true;
    renderGames();
    refreshDetect();
    jslog("info", `game mode enabled for ${game.name}`);
  } catch (err) {
    jslog("error", `detectAdd failed: ${err}`);
    alert(err);
  }
});

document.getElementById("detectDismissBtn").addEventListener("click", () => {
  if (detectCandidates[0]) {
    addBounded(detectSuppressed, detectCandidates[0].exe_path.toLowerCase(), 500);
    const name = detectCandidates[0].name;
    if (!store.settings.dismissed_games.some((n) => n.toLowerCase() === name.toLowerCase())) {
      store.settings.dismissed_games.push(name);
      invoke("save_settings", { settings: store.settings }).then(
        () => jslog("info", `dismissed ${name}`),
        (e) => jslog("error", `dismiss save failed: ${e}`)
      );
    }
  }
  detectBanner.hidden = true;
  refreshDetect().catch(() => {});
});

// ---------- safety & recovery controls ----------
function syncSettingsControls() {
  document.getElementById("toggleDebugLogging").checked = !!store.settings.debug_logging;
  document.getElementById("toggleCheckUpdates").checked = !!store.settings.check_updates;
  setDebugLogging(store.settings.debug_logging);
  document.getElementById("togglePowerPlan").checked = !!store.settings.boost_power_plan;
  document.getElementById("togglePriority").checked = !!store.settings.boost_priority;
  document.getElementById("toggleClose").checked = !!store.settings.close_background;
  const purgeOn = !!store.settings.purge_standby;
  document.getElementById("togglePurgeStandby").checked = purgeOn;
  document.getElementById("togglePurgeAuto").checked = purgeOn;
  document.getElementById("toggleSafeMode").checked = !!store.settings.safe_mode;
  const wm = document.getElementById("watcherModeSelect");
  wm.value = ["auto", "window_open", "off"].includes(store.settings.watcher_mode)
    ? store.settings.watcher_mode
    : "auto";
}

function wireSafetyControls() {
  const safeToggle = document.getElementById("toggleSafeMode");
  safeToggle.addEventListener("change", async () => {
    store.settings.safe_mode = safeToggle.checked;
    try {
      await invoke("set_safe_mode", { on: safeToggle.checked });
    } catch (e) {
      jslog("error", `set_safe_mode failed: ${e}`);
    }
  });

  const wm = document.getElementById("watcherModeSelect");
  wm.addEventListener("change", async () => {
    store.settings.watcher_mode = wm.value;
    try {
      await invoke("set_watcher_mode", { mode: wm.value });
    } catch (e) {
      jslog("error", `set_watcher_mode failed: ${e}`);
    }
  });

  const modeToggle = document.getElementById("toggleModeSwitch");
  modeToggle.addEventListener("change", async () => {
    store.settings.hide_mode_switch = !modeToggle.checked;
    applyMode();
    try {
      store = await invoke("save_settings", { settings: store.settings });
    } catch (e) {
      jslog("error", `hide_mode_switch save failed: ${e}`);
    }
  });

  document.getElementById("stateRefreshBtn").addEventListener("click", () => refreshCurrentState());

  document.getElementById("resetAllBtn").addEventListener("click", async () => {
    if (!confirm("Reset every known tweak to Windows defaults? This reverts registry, service, power and bcdedit tweaks now.")) return;
    const msg = document.getElementById("resetAllMsg");
    msg.hidden = false;
    msg.textContent = "Resetting…";
    try {
      const states = await invoke("reset_all_defaults");
      renderCurrentState(states);
      await refreshTweaks();
      msg.textContent = "All tweaks reset to Windows defaults.";
    } catch (e) {
      msg.textContent = String(e);
    }
    setTimeout(() => { msg.hidden = true; }, 4000);
  });

  document.getElementById("restorePointBtn").addEventListener("click", async () => {
    const msg = document.getElementById("restorePointMsg");
    const btn = document.getElementById("restorePointBtn");
    btn.disabled = true;
    btn.textContent = "Creating…";
    try {
      await invoke("create_restore_point");
      msg.hidden = false;
      msg.textContent = "Restore point created.";
      await markRestorePointOffered();
    } catch (e) {
      msg.hidden = false;
      msg.textContent = String(e);
    }
    btn.disabled = false;
    btn.textContent = "Create now";
    setTimeout(() => { msg.hidden = true; }, 6000);
  });

  document.getElementById("exportSettingsBtn").addEventListener("click", async () => {
    const msg = document.getElementById("ioMsg");
    try {
      const p = await invoke("export_settings");
      msg.hidden = false;
      msg.textContent = p ? `Exported to ${p}` : "Export cancelled.";
    } catch (e) {
      msg.hidden = false;
      msg.textContent = String(e);
    }
    setTimeout(() => { msg.hidden = true; }, 6000);
  });

  document.getElementById("importSettingsBtn").addEventListener("click", async () => {
    const msg = document.getElementById("ioMsg");
    try {
      const res = await invoke("import_settings");
      if (res) {
        store = res;
        applyTheme(currentTheme());
        renderBlocklist();
        renderFolders();
        renderGames();
        renderThemeGrid();
        syncSettingsControls();
        await refreshTweaks();
        msg.hidden = false;
        msg.textContent = "Settings imported.";
      } else {
        msg.hidden = false;
        msg.textContent = "Import cancelled.";
      }
    } catch (e) {
      msg.hidden = false;
      msg.textContent = String(e);
    }
    setTimeout(() => { msg.hidden = true; }, 6000);
  });

  document.getElementById("copyChangeLogBtn").addEventListener("click", async () => {
    const msg = document.getElementById("changeLogMsg");
    try {
      const path = await invoke("get_change_log_path");
      try { await navigator.clipboard.writeText(path); } catch (_) {}
      msg.hidden = false;
      msg.textContent = path;
    } catch (e) {
      msg.hidden = false;
      msg.textContent = String(e);
    }
    setTimeout(() => { msg.hidden = true; }, 5000);
  });
}

function showNotice(text) {
  const t = document.getElementById("noticeToast");
  if (!t) return;
  t.textContent = text;
  t.hidden = false;
  clearTimeout(showNotice._t);
  showNotice._t = setTimeout(() => { t.hidden = true; }, 8000);
}

// ---------- boot ----------

// UI pollers that go quiet while the window is hidden/minimized. The backend
// watcher keeps running (it must still boost games launched while minimized),
// but there is no point burning WebView timers + IPC round-trips repainting a
// window nobody can see.
const pollers = [];
function addPoller(fn, intervalMs) {
  pollers.push(setInterval(() => {
    if (document.hidden) return;
    try { fn(); } catch (e) { jslog("error", `poll failed: ${e}`); }
  }, intervalMs));
}
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  // Catch up immediately when the window comes back.
  if (uiMode === "basic") refreshHome().catch(() => {});
  refreshDetect().catch(() => {});
});

async function boot() {
  store = await invoke("get_store");
  uiMode = store.settings.ui_mode === "advanced" ? "advanced" : "basic";
  syncSettingsControls();
  renderBlocklist();
  renderFolders();
  renderGames();
  renderThemeGrid();
  applyTheme(currentTheme());
  setStatus();
  wireWindowControls();
  wireSafetyControls();
  refreshTweaks();
  applyMode();

  // Basic mode: probe for running games + auto-stop on exit. Poll fast so
  // start/stop feels immediate (the button flips optimistically anyway).
  refreshHome().catch((e) => jslog("error", `refreshHome at boot failed: ${e}`));
  addPoller(() => {
    if (uiMode === "basic") {
      refreshHome().catch((e) => jslog("error", `refreshHome poll failed: ${e}`));
    }
  }, 2000);

  document.getElementById("toaBtn").addEventListener("click", () => {
    invoke("toggle_toa").catch((e) => jslog("error", `toggle_toa failed: ${e}`));
  });

  invoke("get_debug_log_path").then(
    (p) => { document.getElementById("logPath").textContent = p; },
    () => {}
  );

  // Known Issues: probe for affected drivers.
  checkInpoutx64().catch((e) => jslog("error", `checkInpoutx64 failed: ${e}`));

  refreshSteamPicker().catch((e) => jslog("error", `refreshSteamPicker failed: ${e}`));
  refreshDetect().catch((e) => jslog("error", `refreshDetect at boot failed: ${e}`));
  try {
    const v = await window.__TAURI__.app.getVersion();
    if (v) APP_VERSION = v;
  } catch (_) {}
  // Opt-in update check: one request at start, only when the user turned it on.
  if (store.settings.check_updates) {
    checkForUpdates(false).then((rel) => { if (rel) showUpdateNotice(rel); }).catch(() => {});
  }
  // No background detect timer: detection re-runs on demand (Games tab opened,
  // window shown, rescan button) — never on a poll.

  try {
    const initial = await invoke("get_status");
    status = { ...status, ...initial };
    // A boost outlives the window (close → tray → reopen), so take the backend's
    // word for whether one is running instead of assuming Idle.
    basicRunning = !!status.basic_active;
    setStatus();
    renderGames();
    renderHome();
  } catch (e) {
    jslog("error", `get_status failed at boot: ${e}`);
  }
}

const unlisteners = [];
listen("slipstream://status", (event) => {
  status = { ...status, ...event.payload };
  // A manual boost can start or end without this window's last click: the game
  // exited, or it was started from the other screen. Keep both UIs honest.
  const active = !!status.basic_active;
  if (active !== basicRunning) {
    basicRunning = active;
    if (!active) basicBoostWasRunning = false;
    renderHome();
  }
  setStatus();
  renderGames();
}).then((un) => unlisteners.push(un)).catch((e) => jslog("error", `status listen failed: ${e}`));

listen("slipstream://notice", (event) => {
  showNotice(String(event.payload));
}).then((un) => unlisteners.push(un)).catch((e) => jslog("error", `notice listen failed: ${e}`));

// Detach Tauri event subscriptions when the webview tears down so we don't
// leave listeners (or their backing ids) alive across a reload/close path.
window.addEventListener("beforeunload", () => {
  for (const un of unlisteners) {
    try { un(); } catch (_) {}
  }
  unlisteners.length = 0;
});

// ---------- known issues ----------

async function checkInpoutx64() {
  try {
    const [present, disabled] = await invoke("get_inpoutx64_state");
    if (!present || disabled) return;
    const modal = document.getElementById("inpoutx64Modal");
    modal.hidden = false;
    document.getElementById("inpoutx64Dismiss").onclick = () => { modal.hidden = true; };
    document.getElementById("inpoutx64Disable").onclick = async () => {
      try {
        await invoke("set_inpoutx64_state", { disable: true });
        store.settings.inpoutx64_disabled = true;
        store = await invoke("save_settings", { settings: store.settings });
      } catch (e) {
        jslog("error", `set_inpoutx64_state failed: ${e}`);
      }
      modal.hidden = true;
    };
  } catch (e) {
    jslog("error", `checkInpoutx64 failed: ${e}`);
  }
}

// ---------- updates (opt-in, no telemetry) ----------
// Fallback only: boot() replaces this with the real app version, so a
// release bump never leaves a stale number here.
let APP_VERSION = "0.4.3";
const RELEASES_API = "https://api.github.com/repos/ChaosCodify/slipstream/releases/latest";

function compareVersions(a, b) {
  const pa = String(a).replace(/^v/, "").split(".").map(Number);
  const pb = String(b).replace(/^v/, "").split(".").map(Number);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const diff = (pa[i] || 0) - (pb[i] || 0);
    if (diff) return diff;
  }
  return 0;
}

async function fetchLatestRelease() {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 12000);
  try {
    const res = await fetch(RELEASES_API, {
      headers: { Accept: "application/vnd.github+json" },
      signal: ctl.signal,
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const data = await res.json();
    const version = String(data.tag_name || "").replace(/^v/, "");
    const url = String(data.html_url || "");
    if (!version || !url.startsWith("https://github.com/ChaosCodify/slipstream/releases/")) {
      throw new Error("Bad release data");
    }
    return { version, url };
  } finally {
    clearTimeout(timer);
  }
}

async function openReleasePage(url) {
  try {
    await invoke("plugin:shell|open", { path: url });
  } catch (_) {
    try { window.open(url, "_blank", "noopener"); } catch (_) {}
  }
}

function appendReleaseLink(el, version, url) {
  el.textContent = "";
  const a = document.createElement("a");
  a.href = url;
  a.textContent = "open release page";
  a.target = "_blank";
  a.rel = "noopener noreferrer";
  a.addEventListener("click", (e) => {
    e.preventDefault();
    openReleasePage(url);
  });
  el.append(`Update ${version} available — `, a);
}

async function checkForUpdates(manual) {
  const statusEl = document.getElementById("updateStatus");
  if (manual && statusEl) statusEl.textContent = "Checking…";
  try {
    const rel = await fetchLatestRelease();
    if (compareVersions(rel.version, APP_VERSION) > 0) {
      if (manual && statusEl) appendReleaseLink(statusEl, rel.version, rel.url);
      return rel;
    }
    if (manual && statusEl) statusEl.textContent = `Slipstream ${APP_VERSION} is up to date.`;
  } catch (e) {
    jslog("error", `update check failed: ${e}`);
    if (manual && statusEl) statusEl.textContent = "Could not check for updates. Check your connection and try again.";
  }
  return null;
}

function showUpdateNotice(rel) {
  const toast = document.getElementById("noticeToast");
  if (!toast) return;
  appendReleaseLink(toast, rel.version, rel.url);
  toast.hidden = false;
  clearTimeout(showNotice._t);
  showNotice._t = setTimeout(() => { toast.hidden = true; }, 12000);
}

const checkUpdatesCb = document.getElementById("toggleCheckUpdates");
if (checkUpdatesCb) {
  checkUpdatesCb.addEventListener("change", async () => {
    store.settings.check_updates = checkUpdatesCb.checked;
    try {
      store = await invoke("save_settings", { settings: store.settings });
    } catch (e) {
      jslog("error", `save check_updates failed: ${e}`);
    }
  });
}
const checkUpdatesBtn = document.getElementById("checkUpdatesBtn");
if (checkUpdatesBtn) {
  checkUpdatesBtn.addEventListener("click", async () => {
    checkUpdatesBtn.disabled = true;
    await checkForUpdates(true);
    checkUpdatesBtn.disabled = false;
  });
}

// ---------- support and bug report links ----------
for (const id of ["supportLink", "bugLink"]) {
  const link = document.getElementById(id);
  if (!link) continue;
  link.addEventListener("click", (e) => {
    e.preventDefault();
    openReleasePage(link.href);
  });
}

boot();