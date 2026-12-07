// The window's logic. It only calls the app's own commands; all text from
// the system (repo paths, branch names, errors) is set as text, never as HTML.
const { invoke } = window.__TAURI__.core;
const pickFolder = window.__TAURI__.dialog.open;
const $ = (id) => document.getElementById(id);

let current = { unlocked: false, firewall: true, needs_password: true, boxes: [], requirements: [], notices: [] };
// The setup list as last drawn, so a refresh does not rebuild it (and move
// keyboard focus) when nothing changed.
let drawnRequirements = null;
// "settings" while the settings view is open, otherwise null.
let view = null;
// The settings as last read or saved, to tell which hosts are new.
let savedSettings = null;
let selected = null;
// At start, unlocking runs by itself when it needs no prompt: the firewall
// service is on (or the app runs with --no-firewall) and every key is in the
// Keychain. "pending" until the first status says whether it can.
let autoUnlock = "pending";
// The window-wide command that runs: { kind } or null. The window is inert
// meanwhile. Commands for one box do not set it: see `boxBusy`.
let busy = null;
// Commands that run for one box, by box name: { kind, text }. Other boxes
// and views stay usable meanwhile.
const boxBusy = {};
// Folders of new boxes whose first start runs; they have no record yet.
const newStarts = new Set();
// The box tab shown ("work" or "settings") and the settings tab.
let boxTab = "work";
let settingsTab = "vendors";
// The settings form has edits that are not saved.
let settingsDirty = false;
// What GitHub said when merging was set, by box: lines to show.
const mergeNotes = {};
// The box whose deletion waits for a confirmation, or null.
let confirming = null;
// What the last review of a push request showed: { box, branch, text } or null.
let reviewed = null;
// Which unlock step runs (1 to 3), from the app; 0 before the first report.
let unlockStep = 0;
// The last error of a background refresh, so it is not shown again and again.
let refreshError = null;
// Set once the first state arrived; until then the start screen shows.
let loaded = false;

const folderName = (path) => path.split("/").filter(Boolean).pop() || path;

// Errors stay pinned until dismissed, or until the next command for the same
// box (or, without a box, the next window-wide command). An error that
// belongs to a box carries its folder, so it is clear which box failed even
// after switching to another one.
let errors = [];
let errorIds = 0;
function showError(title, error, repo = null) {
  errors = errors.filter((e) => !(e.repo === repo && e.title === title));
  errors.push({ id: ++errorIds, title, detail: error instanceof Error ? error.message : String(error), repo });
  drawnErrors = "";
  renderErrors();
}

function clearErrors(repo) {
  const before = errors.length;
  errors = errors.filter((e) => e.repo !== repo);
  if (errors.length !== before) { drawnErrors = ""; renderErrors(); }
}

const repoOf = (name) => (current.boxes.find((b) => b.name === name) || {}).repo || null;

// Redrawn only on change, so a Dismiss button keeps its focus.
let drawnErrors = "";
function renderErrors() {
  const shown = (repo) => {
    const box = current.boxes.find((b) => b.repo === repo);
    return Boolean(box) && view === null && selected === box.name;
  };
  const drawn = JSON.stringify(errors.map((e) => [e.id, e.repo && shown(e.repo)]));
  if (drawn === drawnErrors) return;
  drawnErrors = drawn;
  $("errors").replaceChildren(...errors.map((e) => {
    const item = document.createElement("li");
    item.setAttribute("role", "alert");
    const text = document.createElement("div");
    if (e.repo) {
      const tag = document.createElement("span");
      tag.className = "error-box";
      tag.textContent = folderName(e.repo);
      tag.title = e.repo;
      text.append(tag);
    }
    const title = document.createElement("p");
    title.className = "error-title";
    title.textContent = e.title;
    const detail = document.createElement("p");
    detail.className = "error-detail";
    detail.textContent = e.detail;
    text.append(title, detail);
    const actions = document.createElement("div");
    actions.className = "error-actions";
    const box = e.repo && current.boxes.find((b) => b.repo === e.repo);
    if (box && !shown(e.repo)) {
      const show = document.createElement("button");
      show.textContent = "Show box";
      show.addEventListener("click", () => selectBox(box.name));
      actions.append(show);
    }
    const close = document.createElement("button");
    close.textContent = "Dismiss";
    close.setAttribute("aria-label", e.repo ? `Dismiss the error for ${folderName(e.repo)}` : "Dismiss the error");
    close.addEventListener("click", () => {
      errors = errors.filter((other) => other.id !== e.id);
      drawnErrors = "";
      renderErrors();
      render();
    });
    actions.append(close);
    item.append(text, actions);
    return item;
  }));
}

// A short confirmation near the bottom of the window that fades by itself.
// Errors never go here: they stay pinned until dismissed.
function toast(text) {
  const item = document.createElement("div");
  item.className = "toast";
  item.textContent = text;
  $("toasts").append(item);
  setTimeout(() => item.remove(), 5000);
}

function addNotices(notices) {
  for (const notice of notices) {
    const item = document.createElement("li");
    const text = document.createElement("span");
    text.textContent = notice;
    const close = document.createElement("button");
    close.textContent = "Dismiss";
    close.addEventListener("click", () => item.remove());
    item.append(text, close);
    $("notices").append(item);
  }
}

// Run one command. `what` says what is shown while it runs and if it fails:
// { busy, failed, kind, box }. With `box`, only that box waits: its row and
// header show `busy`, everything else stays usable. Returns whether it
// succeeded.
async function run(what, action) {
  if (what.box) return runForBox(what, action);
  if (busy) return false;
  busy = { kind: what.kind, box: null };
  clearErrors(null);
  $("busy-text").textContent = what.busy;
  $("busy").hidden = false;
  render();
  // The app reports what a long command is waiting for.
  const poll = setInterval(async () => {
    try {
      const progress = await invoke("progress");
      if (!busy) return;
      if (progress.text) $("busy-text").textContent = progress.text;
      if (busy.kind === "unlock" && progress.step !== unlockStep) {
        unlockStep = progress.step;
        render();
      }
    } catch (_) { /* the fixed text stays */ }
  }, 400);
  let ok = true;
  try {
    await action();
  } catch (error) {
    ok = false;
    showError(what.failed, error);
  }
  clearInterval(poll);
  unlockStep = 0;
  busy = null;
  $("busy").hidden = true;
  await refresh();
  return ok;
}

async function runForBox(what, action) {
  if (busy || boxBusy[what.box]) return false;
  boxBusy[what.box] = { kind: what.kind, text: what.busy };
  const repo = repoOf(what.box);
  clearErrors(repo);
  render();
  let ok = true;
  try {
    await action();
  } catch (error) {
    ok = false;
    showError(what.failed, error, repo);
  }
  delete boxBusy[what.box];
  await refresh();
  return ok;
}

// What a box is doing, for its row and header: a start's stage from the app,
// or the command this window runs for it.
function boxActivity(box) {
  const stage = current.starting && current.starting[box.name];
  if (stage) return `Starting: ${stage.charAt(0).toLowerCase()}${stage.slice(1)}`;
  return boxBusy[box.name] ? boxBusy[box.name].text : null;
}

// The agent's login steps while it runs in Terminal: done ones ticked, the
// current one with what to do, later ones quiet. Redrawn only on change.
let drawnLoginSteps = "";
function renderLoginSteps(box) {
  const steps = box.needs_login ? box.login_steps : [];
  $("login-steps").hidden = steps.length === 0;
  const drawn = JSON.stringify([box.name, steps, box.login_done]);
  if (drawn === drawnLoginSteps) return;
  drawnLoginSteps = drawn;
  $("login-steps").replaceChildren(...steps.map((step, index) => {
    const state = index < box.login_done ? "done" : index === box.login_done ? "todo" : "later";
    const item = document.createElement("li");
    item.className = state;
    const mark = document.createElement("span");
    mark.className = "mark";
    mark.setAttribute("aria-hidden", "true");
    mark.textContent = state === "done" ? "✓" : String(index + 1);
    const text = document.createElement("div");
    const title = document.createElement("strong");
    title.textContent = step.title;
    text.append(title);
    if (state === "todo") {
      const hint = document.createElement("span");
      hint.className = "hint";
      hint.textContent = step.hint;
      text.append(hint);
    }
    item.append(mark, text);
    return item;
  }));
}

async function refresh() {
  if (busy) return;
  try {
    current = await invoke("status");
    loaded = true;
    refreshError = null;
    addNotices(current.notices);
  } catch (error) {
    const message = String(error);
    loaded = true;
    if (message !== refreshError) showError("Could not read sandcastle's state", error);
    refreshError = message;
  }
  render();
}

function boxRow(box) {
  const row = document.createElement("div");
  const activity = boxActivity(box);
  row.className = "box" + (box.running ? " running" : "") + (activity ? " busy" : "");
  row.setAttribute("aria-current", String(box.name === selected && view === null));

  const select = document.createElement("button");
  select.className = "select";
  const dot = document.createElement("span");
  dot.className = "dot";
  dot.setAttribute("aria-hidden", "true");
  const label = document.createElement("span");
  const name = document.createElement("span");
  name.className = "name";
  name.textContent = folderName(box.repo);
  const state = document.createElement("span");
  state.className = "state";
  state.textContent = activity ? `${activity}…` : box.running ? "Running" : "Stopped";
  if (!activity && box.agent !== "opencode") state.textContent += ` · ${box.agent_title}`;
  if (box.needs_login && !activity) {
    state.textContent += " · log in";
    state.classList.add("attention");
  }
  label.append(name, state);
  select.append(dot, label);
  if (errors.some((e) => e.repo === box.repo)) {
    const mark = document.createElement("span");
    mark.className = "badge error-mark";
    mark.textContent = "!";
    mark.title = "Failed: see the message above";
    select.append(mark);
  }
  if (box.requests.length > 0) {
    const badge = document.createElement("span");
    badge.className = "badge";
    badge.textContent = String(box.requests.length);
    badge.title = `${box.requests.length} waiting for you`;
    select.append(badge);
  }
  select.addEventListener("click", () => selectBox(box.name));
  row.append(select);

  if (box.placeholder) return row;
  const toggle = document.createElement("button");
  toggle.className = "toggle";
  toggle.textContent = box.running ? "Stop" : "Start";
  toggle.setAttribute("aria-label", `${box.running ? "Stop" : "Start"} the box for ${folderName(box.repo)}`);
  toggle.disabled = Boolean(busy) || Boolean(activity) || !current.unlocked;
  if (!current.unlocked) toggle.title = "Unlock sandcastle first";
  toggle.addEventListener("click", () => {
    if (box.running) stopBox(box);
    else startBox(box.repo, box.name);
  });
  row.append(toggle);
  return row;
}

function stopBox(box) {
  return run({ busy: "Stopping", failed: `Could not stop the box for ${folderName(box.repo)}`, kind: "stop", box: box.name },
    async () => {
      await invoke("stop_box", { name: box.name });
      toast(`${folderName(box.repo)} stopped.`);
    });
}

// Boxes as listed: the app's, plus new ones whose first start runs.
function listedBoxes() {
  const known = new Set(current.boxes.map((box) => box.repo));
  const pending = [...newStarts].filter((path) => !known.has(path)).map((path) => ({
    name: `new:${path}`, repo: path, running: false, placeholder: true, requests: [], agent: "opencode", agent_title: "",
  }));
  return [...current.boxes, ...pending];
}

// The window opens hidden and is shown once the first state is drawn.
let shown = false;
function showWindow() {
  if (shown) return;
  shown = true;
  try { window.__TAURI__.window.getCurrentWindow().show(); } catch (_) { /* the app shows it after a moment */ }
}

function render() {
  const boxes = listedBoxes();
  const box = current.boxes.find((b) => b.name === selected) || current.boxes[0] || null;
  if (!boxes.some((b) => b.name === selected)) selected = box ? box.name : null;
  const working = Boolean(busy);
  const unlocking = working && busy.kind === "unlock";

  $("boot").hidden = loaded;
  $("scroll").hidden = !loaded;
  $("boxes").replaceChildren(...boxes.map(boxRow));
  renderErrors();

  $("version").textContent = current.version || "";
  $("session-state").textContent = current.unlocked ? "Unlocked" : "Locked";
  $("firewall-state").textContent = !current.firewall
    ? "WARNING: started with --no-firewall. Boxes can reach other services on this Mac."
    : current.unlocked
      ? (current.service === "on" ? "Firewall on, through the service" : "Firewall on")
      : "";
  $("firewall-state").className = current.firewall ? "hint" : "problem";
  const settingsOpen = view === "settings";
  // Settings or the new-box form take the place of the rest.
  const elsewhere = view !== null;
  $("new-box").hidden = view !== "new-box";
  renderVendorFailures(working);
  $("settings").hidden = !settingsOpen;
  $("settings-head").hidden = !settingsOpen;
  for (const part of document.querySelectorAll("[data-settings-tab]")) {
    if (part.tagName === "FIELDSET") part.hidden = part.dataset.settingsTab !== settingsTab;
    else part.setAttribute("aria-selected", String(part.dataset.settingsTab === settingsTab));
  }
  $("open-settings").setAttribute("aria-pressed", String(settingsOpen));
  $("open-settings").disabled = working;
  $("lock").hidden = !current.unlocked;
  $("lock").disabled = working;
  $("add").disabled = working || !current.unlocked;

  // Locked: either what must be set up first, or the unlock form. The form
  // stays visible while unlocking, so it is clear that something happens.
  const blocked = !current.unlocked && current.requirements.some((r) => !r.met);
  $("setup").hidden = !loaded || !blocked || elsewhere;
  const requirements = JSON.stringify(current.requirements);
  if (requirements !== drawnRequirements) {
    $("requirements").replaceChildren(...current.requirements.map(requirementItem));
    drawnRequirements = requirements;
  }
  $("unlock").hidden = !loaded || current.unlocked || blocked || elsewhere;
  // Starting by itself: no form, only what happens.
  const starting = autoUnlock !== "done";
  $("unlock-title").textContent = starting ? "Starting sandcastle" : "Unlock sandcastle";
  $("unlock-intro").hidden = starting;
  $("unlock-button").hidden = starting;
  $("password-row").hidden = !current.needs_password || starting;
  const serviceOn = current.service === "on";
  $("sudo-hint").hidden = !current.firewall || unlocking || serviceOn || starting;
  $("service-hint").hidden = !current.firewall || unlocking || serviceOn || current.service === "unavailable" || starting;
  $("step-2-title").textContent = serviceOn ? "Firewall: the firewall service, no prompt" : "Firewall: Touch ID or macOS password";
  $("step-3-title").textContent = current.needs_password ? "Vault: read the LLM keys" : "LLM keys from the macOS Keychain";
  renderService(working);
  $("password").disabled = working;
  $("unlock-button").disabled = working;
  $("unlock-button").textContent = unlocking ? "Unlocking…" : "Unlock";
  // The steps of unlocking: done, current, to come.
  $("steps").hidden = !unlocking;
  $("step-2").hidden = !current.firewall;
  for (const number of [1, 2, 3]) {
    $(`step-${number}`).className = number < unlockStep ? "done" : number === unlockStep ? "current" : "";
  }

  const placeholder = boxes.find((b) => b.name === selected && b.placeholder);
  const showDetail = current.unlocked && box !== null && !elsewhere && !placeholder;
  $("box-head").hidden = !showDetail && !(placeholder && !elsewhere);
  $("work-panel").hidden = !showDetail || boxTab !== "work";
  $("box-settings-panel").hidden = !showDetail || boxTab !== "settings";
  $("empty").hidden = !(current.unlocked && boxes.length === 0) || working || elsewhere;
  if (placeholder && !elsewhere) renderPlaceholderHead(placeholder);
  if (showDetail) renderBox(box, working);
  renderSavebar(showDetail ? box : null, working);
  if (loaded) showWindow();
}

function renderPlaceholderHead(box) {
  $("box-name").textContent = folderName(box.repo);
  $("box-repo").textContent = box.repo;
  $("box-state").textContent = `${boxActivity(box) || "Starting"}…`;
  for (const id of ["chat", "box-start", "claude-login", "claude-terminal"]) $(id).hidden = true;
  document.querySelector("#box-head .tabs").hidden = true;
}

function renderBox(box, working) {
  const activity = boxActivity(box);
  const mine = Boolean(activity);
  document.querySelector("#box-head .tabs").hidden = false;
  $("box-name").textContent = folderName(box.repo);
  $("box-repo").textContent = box.repo;
  $("box-state").textContent = activity ? `${activity}…`
    : box.needs_login ? "Running. Log in to Claude once for this box: the button opens Terminal, and the steps below follow along."
    : box.running && box.remote_url ? `Running ${box.agent_title}. Talk to it in the Claude app (Remote Control).`
    : box.running ? `Running ${box.agent_title}` : "Stopped";
  $("tab-work").setAttribute("aria-selected", String(boxTab === "work"));
  $("tab-box-settings").setAttribute("aria-selected", String(boxTab === "settings"));
  $("tab-work-badge").hidden = box.requests.length === 0;
  $("tab-work-badge").textContent = String(box.requests.length);
  $("tab-settings-mark").hidden = !(box.running && box.hosts_pending);

  $("box-start").hidden = box.running;
  $("box-start").disabled = working || mine;
  // While a Claude box waits for its login, only the login button shows.
  $("chat").hidden = !box.running || box.needs_login;
  $("chat").disabled = working || mine || box.needs_login;
  $("chat").textContent = box.remote_url ? "Open in Claude app" : "Open chat";
  $("claude-login").hidden = !box.needs_login;
  $("claude-login").disabled = working;
  $("claude-terminal").hidden = !box.has_terminal || !box.running || box.needs_login;
  $("claude-terminal").disabled = working || mine || box.needs_login;

  // Work.
  if (terminalNote.box !== box.name) terminalNote = { box: null, text: "" };
  $("terminal-note").hidden = terminalNote.text === "";
  $("terminal-note").textContent = terminalNote.text;
  renderLoginSteps(box);
  renderRequests(box, working || mine);
  $("fetch").disabled = working || mine || !box.running;
  renderRefused(box);

  // Settings.
  renderPublishing(box, working);
  renderBoxSettings(box, working || mine);
  if (confirming !== box.name) confirming = null;
  $("delete-rest").hidden = confirming !== null;
  $("danger").classList.toggle("confirming", confirming !== null);
  $("delete").disabled = working || mine;
  $("confirm-delete").hidden = confirming === null;
  $("confirm-title").textContent = `Delete the box for ${box.repo}?`
    + (box.running ? " It is running and will be stopped first." : "");
  $("delete-yes").disabled = working || mine;
  $("delete-no").disabled = working;
}

function renderRefused(box) {
  const refused = box.refused || [];
  $("refused-empty").hidden = refused.length > 0;
  $("refused-hint").hidden = refused.length === 0;
  $("refused").replaceChildren(...refused.map(([host, why]) => {
    const item = document.createElement("li");
    const name = document.createElement("span");
    name.className = "mono";
    name.textContent = host;
    const reason = document.createElement("span");
    reason.className = "hint";
    reason.textContent = why;
    item.append(name, reason);
    return item;
  }));
}

// One step of the setup list: done or to do, what was found, and for a step
// to do the ways to fix it. All text is set as text.
function requirementItem(requirement) {
  const item = document.createElement("li");
  item.className = requirement.met ? "done" : "todo";
  const mark = document.createElement("span");
  mark.className = "mark";
  mark.setAttribute("aria-hidden", "true");
  mark.textContent = requirement.met ? "✓" : "";
  const body = document.createElement("div");
  const title = document.createElement("strong");
  title.textContent = requirement.title;
  const state = document.createElement("span");
  state.className = "visually-hidden";
  state.textContent = requirement.met ? " (done)" : " (to do)";
  title.append(state);
  const detail = document.createElement("p");
  detail.className = "hint";
  detail.textContent = requirement.detail;
  body.append(title, detail);
  if (!requirement.met) body.append(...requirement.fixes.map(fixRow));
  item.append(mark, body);
  return item;
}

function plainButton(text, onClick) {
  const button = document.createElement("button");
  button.textContent = text;
  button.addEventListener("click", onClick);
  return button;
}

// A spinner line next to a button deep in the setup list, where the busy
// line is not next to the button. `during` runs while it shows.
function inlineStatus() {
  const line = document.createElement("p");
  line.className = "busy-inline";
  line.setAttribute("role", "status");
  line.hidden = true;
  const spinner = document.createElement("span");
  spinner.className = "spinner";
  spinner.setAttribute("aria-hidden", "true");
  const text = document.createElement("span");
  line.append(spinner, text);
  return {
    line,
    async during(message, controls, action) {
      text.textContent = message;
      line.hidden = false;
      for (const control of controls) control.disabled = true;
      let ok = false;
      try {
        ok = await action();
      } finally {
        line.hidden = true;
        for (const control of controls) control.disabled = false;
      }
      return ok;
    },
  };
}

// Quick actions: no busy state, an error is pinned, with its box's folder
// when `repo` is given.
async function quick(failed, action, repo = null) {
  try {
    await action();
  } catch (error) {
    showError(failed, error, repo);
  }
}

function fixRow(fix) {
  const row = document.createElement("div");
  row.className = "fix";
  if (fix.kind === "command") {
    const code = document.createElement("code");
    code.className = "mono";
    code.textContent = fix.value;
    const copy = plainButton("Copy", () => quick("Could not copy the command", async () => {
      await invoke("copy_command", { command: fix.value });
      copy.textContent = "Copied";
      setTimeout(() => { copy.textContent = "Copy"; }, 2000);
    }));
    copy.setAttribute("aria-label", `Copy ${fix.value}`);
    // Copies as well, so pasting is all that is left.
    const terminal = plainButton("Copy and open Terminal", () => quick("Could not open Terminal", async () => {
      await invoke("copy_command", { command: fix.value });
      await invoke("open_terminal");
    }));
    row.append(code, copy, terminal);
  } else if (fix.kind === "installer") {
    row.classList.add("installer");
    const where = document.createElement("p");
    where.className = "hint";
    where.append("Downloads from ");
    const url = document.createElement("span");
    url.className = "mono";
    url.textContent = fix.value.url;
    where.append(url, " and checks SHA-256 ");
    const sum = document.createElement("span");
    sum.className = "mono";
    sum.textContent = fix.value.sha256;
    where.append(sum, ".");
    const status = inlineStatus();
    const install = plainButton("Download and install", () => status.during(
      "Downloading Apple container (about 170 MB) and checking it.", [install],
      () => run(
        { busy: "Downloading Apple container (about 170 MB) and checking it.", failed: "Could not download Apple container", kind: "installer" },
        async () => {
          await invoke("download_installer", { url: fix.value.url });
          addNotices(["macOS Installer is open. Finish it there; the setup list updates by itself."]);
        },
      ),
    ));
    install.className = "primary";
    row.append(install, status.line, where);
  } else if (fix.kind === "link") {
    const url = document.createElement("span");
    url.className = "mono";
    url.textContent = fix.value;
    row.append(url, plainButton("Open download page", () => quick("Could not open the page", () => invoke("open_link", { url: fix.value }))));
  } else if (fix.kind === "edit_config") {
    row.append(plainButton("Open config file", () => quick("Could not open the config file", () => invoke("open_config"))));
  } else if (fix.kind === "settings") {
    const open = plainButton("Open settings", openSettings);
    open.className = "primary";
    row.append(open);
  } else if (fix.kind === "run" && fix.value === "build_image") {
    row.append(plainButton("Build image", () => quick("Could not start the build", async () => {
      await invoke("build_image");
      await refresh();
    })));
  } else if (fix.kind === "run" && fix.value === "secrets_login") {
    row.append(loginForm());
  }
  return row;
}

// The Bitwarden login form. Built once and moved into the list on each
// redraw, so what is typed survives a refresh.
let login = null;

function loginForm() {
  if (login) return login.form;
  const make = (tag, props = {}) => Object.assign(document.createElement(tag), props);
  const field = (label, input, hint) => {
    const wrap = make("div");
    const id = `login-${label.toLowerCase().replace(/[^a-z]+/g, "-")}`;
    input.id = id;
    wrap.append(make("label", { textContent: label, htmlFor: id }), input);
    if (hint) wrap.append(make("p", { className: "hint", textContent: hint }));
    return wrap;
  };
  const segments = (label, options, onPick) => {
    const group = make("div", { className: "segments" });
    group.setAttribute("role", "group");
    group.setAttribute("aria-label", label);
    const buttons = options.map(([value, text]) => {
      const b = make("button", { type: "button", textContent: text });
      b.dataset.value = value;
      b.addEventListener("click", () => pick(value));
      return b;
    });
    const pick = (value) => {
      for (const b of buttons) b.setAttribute("aria-pressed", String(b.dataset.value === value));
      onPick(value);
    };
    group.append(...buttons);
    return { group, pick };
  };

  const form = make("form", { className: "login", noValidate: true });
  const serverUrl = make("input", { autocomplete: "off", spellcheck: false, placeholder: "https://<bitwarden-host>" });
  const selfHosted = field("Server URL", serverUrl);
  let server = "https://vault.bitwarden.com";
  const servers = segments("Bitwarden server", [
    ["https://vault.bitwarden.com", "bitwarden.com (US)"],
    ["https://vault.bitwarden.eu", "bitwarden.eu (EU)"],
    ["self", "Self-hosted"],
  ], (value) => { server = value; selfHosted.hidden = value !== "self"; });

  const email = make("input", { type: "email", autocomplete: "username", spellcheck: false });
  const password = make("input", { type: "password", autocomplete: "off" });
  const method = make("select");
  for (const [value, text] of [["0", "Authenticator app"], ["1", "Email"], ["3", "YubiKey"]]) method.append(make("option", { value, textContent: text }));
  const code = make("input", { autocomplete: "one-time-code", spellcheck: false, inputMode: "numeric" });
  const codeRow = make("div", { className: "pair" });
  codeRow.append(field("Two-step method", method), field("Code", code));
  const codeHint = make("p", { className: "warning", textContent:
    "Bitwarden asks for a code: from your authenticator app, or the one it just emailed you. "
    + "If the email is a new-device verification, the Bitwarden CLI takes that code only in Terminal: run bw login there "
    + "(the server is already set) and click Check again." });
  const codeBlock = make("div");
  codeBlock.append(codeRow, codeHint);
  codeBlock.hidden = true;
  const withPassword = make("div");
  withPassword.append(field("Email", email), field("Master password", password, "Sent to the Bitwarden CLI once and not kept."), codeBlock);


  const submit = make("button", { type: "submit", className: "primary", textContent: "Log in" });
  const status = inlineStatus();
  const actions = make("div", { className: "actions" });
  actions.append(submit, status.line);
  form.append(field("Server", servers.group), selfHosted, withPassword, actions);
  servers.pick(server);
  // Start from the server the CLI is set to.
  invoke("secrets_server").then((current) => {
    if (current === "https://vault.bitwarden.com" || current === "https://vault.bitwarden.eu") servers.pick(current);
    else { serverUrl.value = current; servers.pick("self"); }
  }).catch(() => {});

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const target = server === "self" ? serverUrl.value.trim() : server;
    const loginForm = { email: email.value, password: password.value, method: Number(method.value), code: codeBlock.hidden ? null : code.value };
    let outcome = null;
    const host = target.replace(/^https:\/\//, "");
    const controls = [...form.querySelectorAll("input, select, button")];
    submit.textContent = "Logging in…";
    const ok = await status.during(`Logging in to ${host}. This can take a few seconds.`, controls, () =>
      run({ busy: "Logging in to Bitwarden.", failed: "Could not log in to Bitwarden", kind: "login" },
        async () => { outcome = await invoke("secrets_login", { server: target, form: loginForm }); }));
    submit.textContent = "Log in";
    if (!ok) return;
    if (outcome === "code_required") {
      codeBlock.hidden = false;
      code.value = "";
      code.focus();
      return;
    }
    password.value = "";
    code.value = "";
    toast("The Bitwarden CLI is logged in. Your vault stays locked until you unlock sandcastle.");
    await run({ busy: "Checking the setup.", failed: "Could not check the setup", kind: "check" }, () => invoke("check_again"));
  });
  login = { form };
  return form;
}

// Host names as the app saves them: trimmed, lower case, no empty lines.
const hostLines = (text) => text.split("\n").map((line) => line.trim().toLowerCase()).filter(Boolean);

// A warning under a host list for the lines that are not saved yet.
function warnNew(field, warning, saved, text) {
  const added = hostLines($(field).value).filter((host) => !saved.includes(host));
  $(warning).hidden = added.length === 0;
  $(warning).textContent = added.length === 0 ? "" : `New: ${added.join(", ")}. ${text}`;
}

const PRIVATE_WARNING = "The agent can reach these devices on your network and send data to them, for example your code. Add only devices you would trust with it.";

function showNewHosts() {
  warnNew("egress", "egress-warning", savedSettings ? savedSettings.egress_allow : [],
    "Every box can send data to these hosts, for example your code. Add only hosts you would trust with it.");
  warnNew("egress-private", "egress-private-warning", savedSettings ? savedSettings.egress_private || [] : [],
    "Every box can reach these devices on your network and send data to them, for example your code. Add only devices you would trust with it.");
}

// The firewall service and the stored keys, in the settings view. These act
// at once; they are not part of Save.
function renderService(working) {
  const state = current.service;
  $("service-state").textContent = {
    on: "Firewall service: on. Unlocking needs no admin prompt.",
    needs_approval: "Firewall service: waiting for you. Allow sandcastle in System Settings, General, Login Items & Extensions.",
    off: "Firewall service: off. Each unlock asks for Touch ID or your macOS password.",
    unavailable: "Firewall service: not in this copy of the app (a development build). Each unlock asks for Touch ID or your macOS password.",
  }[state] || "";
  $("service-on").hidden = state !== "off";
  $("service-settings").hidden = state !== "needs_approval";
  $("service-off").hidden = state !== "on" && state !== "needs_approval";
  for (const id of ["service-on", "service-settings", "service-off"]) $(id).disabled = working;
  const keys = current.saved_keys || 0;
  $("saved-keys").textContent = keys === 0
    ? "Saved keys: none. The next unlock asks for your Bitwarden master password and saves the keys it reads."
    : `Saved keys: ${keys} from your Bitwarden vault, in the macOS Keychain.`;
  $("forget-keys").disabled = working || keys === 0;
  // Only for keys in Bitwarden: Keychain keys have no copies to remove.
  const usesVault = Boolean(savedSettings) && savedSettings.vendors.some((v) => v.api_key.startsWith("bitwarden://"));
  $("saved-keys").parentElement.hidden = keys === 0 && !usesVault;
}

for (const [id, action, busyText] of [
  ["service-on", "on", "Turning on the firewall service."],
  ["service-settings", "settings", "Opening System Settings."],
  ["service-off", "off", "Turning off the firewall service."],
]) {
  $(id).addEventListener("click", () => run(
    { busy: busyText, failed: "Could not change the firewall service", kind: "service" },
    async () => {
      const state = await invoke("firewall_service", { action });
      if (action === "on" && state === "needs_approval") {
        addNotices(["macOS asks you to allow the firewall service: in System Settings, General, Login Items & Extensions, turn on sandcastle. It is used from the next unlock."]);
      }
    },
  ));
}

$("forget-keys").addEventListener("click", () => run(
  { busy: "Removing the saved keys.", failed: "Could not remove the saved keys", kind: "keys" },
  async () => {
    const count = await invoke("forget_keys");
    toast(count === 0
      ? "No keys were saved in the macOS Keychain."
      : `Removed ${count} saved key${count === 1 ? "" : "s"} from the macOS Keychain. Your vault is unchanged; the next unlock asks for the master password once.`);
  },
));

async function openSettings() {
  try {
    savedSettings = await invoke("get_settings");
  } catch (error) {
    showError("Could not read the settings", error);
    return;
  }
  fillSettings();
  view = "settings";
  render();
}

// The form as saved; drops unsaved edits.
function fillSettings() {
  for (const radio of document.querySelectorAll('input[name="default-store"]')) {
    radio.checked = radio.value === savedSettings.default_store;
  }
  $("vendors").replaceChildren(...savedSettings.vendors.map(vendorRow));
  if (savedSettings.vendors.length === 0) $("vendors").append(vendorRow(newVendor()));
  $("egress").value = savedSettings.egress_allow.join("\n");
  $("egress-private").value = (savedSettings.egress_private || []).join("\n");
  $("cpus").value = String(savedSettings.cpus);
  $("memory").value = savedSettings.memory;
  showNewHosts();
  settingsDirty = false;
  render();
}

function markSettingsDirty() {
  if (settingsDirty) return;
  settingsDirty = true;
  render();
}

// The default store as chosen in the form right now.
const defaultStore = () => (document.querySelector('input[name="default-store"]:checked') || {}).value || "keychain";
const newVendor = () => ({ name: "", base_url: "", api_key: defaultStore() === "keychain" ? "keychain://" : "", key_stored: false });

// Where a vendor's key is: from its reference.
const storeOf = (reference) => reference.startsWith("keychain://") ? "keychain"
  : reference === "" || reference.startsWith("bitwarden://") ? "bitwarden" : "other";

// One vendor in the settings form: name, gateway URL, and its key: pasted
// into the Keychain, or a reference into Bitwarden (or env:// by hand).
let vendorRows = 0;
function vendorRow(vendor) {
  const row = document.createElement("div");
  row.className = "vendor";
  const number = ++vendorRows;
  const field = (label, key, placeholder, hint) => {
    const wrap = document.createElement("div");
    const id = `vendor-${number}-${key}`;
    const name = document.createElement("label");
    name.htmlFor = id;
    name.textContent = label;
    const input = document.createElement("input");
    input.id = id;
    input.dataset.key = key;
    input.autocomplete = "off";
    input.spellcheck = false;
    input.placeholder = placeholder;
    input.value = vendor[key];
    wrap.append(name, input);
    if (hint) {
      const text = document.createElement("p");
      text.className = "hint";
      text.textContent = hint;
      wrap.append(text);
    }
    return wrap;
  };
  const remove = document.createElement("button");
  remove.type = "button";
  remove.textContent = "Remove";
  remove.addEventListener("click", () => {
    row.remove();
    markSettingsDirty();
    $("add-vendor").focus();
  });
  const head = document.createElement("div");
  head.className = "head";
  head.append(field("Name", "name", "work", null), remove);

  // The key: where it is kept, then the pasted key or the reference.
  const storeId = `vendor-${number}-store`;
  const storeWrap = document.createElement("div");
  const storeLabel = document.createElement("label");
  storeLabel.htmlFor = storeId;
  storeLabel.textContent = "Key kept in";
  const store = document.createElement("select");
  store.id = storeId;
  store.dataset.role = "store";
  const options = [["keychain", "macOS Keychain"], ["bitwarden", "Bitwarden"]];
  if (storeOf(vendor.api_key) === "other") options.push(["other", "Other reference"]);
  for (const [value, label] of options) {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    store.append(option);
  }
  store.value = storeOf(vendor.api_key);
  storeWrap.append(storeLabel, store);

  const keyId = `vendor-${number}-key`;
  const keyWrap = document.createElement("div");
  const keyLabel = document.createElement("label");
  keyLabel.htmlFor = keyId;
  const key = document.createElement("input");
  key.id = keyId;
  key.dataset.role = "key";
  key.autocomplete = "off";
  key.spellcheck = false;
  const keyHint = document.createElement("p");
  keyHint.className = "hint";
  keyWrap.append(keyLabel, key, keyHint);
  // What the reference field held before switching to the Keychain and back.
  let reference = store.value === "keychain" ? "" : vendor.api_key;
  const show = () => {
    if (store.value === "keychain") {
      keyLabel.textContent = "Key";
      key.type = "password";
      key.value = "";
      key.placeholder = vendor.key_stored ? "Stored. Paste a new key to replace it" : "Paste the key";
      keyHint.textContent = "Kept in the macOS Keychain, never in the config file.";
    } else {
      keyLabel.textContent = "Key reference";
      key.type = "text";
      key.value = reference;
      key.placeholder = "bitwarden://<item name>/password";
      keyHint.textContent = "Where the key is in your vault, never the key itself. The gateway URL can be a reference too, such as bitwarden://<item>/uri.";
    }
  };
  store.addEventListener("change", () => {
    if (key.type === "text") reference = key.value;
    show();
  });
  show();

  row.append(
    head,
    field("Gateway URL", "base_url", "https://<gateway-host>", "Starts with https://. With or without /v1."),
    storeWrap,
    keyWrap,
  );
  return row;
}

$("add-vendor").addEventListener("click", () => {
  const row = vendorRow(newVendor());
  $("vendors").append(row);
  markSettingsDirty();
  row.querySelector("input").focus();
});

// The vendors as the app expects them. A Keychain key's reference is its
// vendor's name; a pasted key travels once, as new_key.
const formVendors = () => [...$("vendors").querySelectorAll(".vendor")].map((row) => {
  const name = row.querySelector('input[data-key="name"]').value;
  const base_url = row.querySelector('input[data-key="base_url"]').value;
  const store = row.querySelector('select[data-role="store"]').value;
  const key = row.querySelector('input[data-role="key"]').value;
  return store === "keychain"
    ? { name, base_url, api_key: `keychain://${name.trim().toLowerCase()}`, new_key: key.trim() ? key : null }
    : { name, base_url, api_key: key, new_key: null };
}).filter((vendor) => vendor.name.trim() || vendor.base_url.trim() || vendor.new_key || !vendor.api_key.startsWith("keychain://") && vendor.api_key.trim());

// Leaving unsaved edits (Settings, or the selected box's hosts) asks first:
// the save bar turns into the question, and `leaving` waits for the answer.
// Keep editing drops it; Discard or Save goes on.
let leaving = null;
function unsavedHere() {
  if (view === "settings") return settingsDirty;
  const box = current.boxes.find((b) => b.name === selected);
  return view === null && Boolean(box) && !box.placeholder && hostsEdited(box);
}

function leave(then) {
  if (!unsavedHere()) { leaving = null; then(); return; }
  leaving = then;
  render();
  $("savebar-save").focus();
}

function goOn() {
  const then = leaving;
  leaving = null;
  if (then) then();
  else render();
}

function selectBox(name) {
  if (selected === name && view === null) return;
  leave(() => {
    if (selected !== name) { confirming = null; $("branches").replaceChildren(); }
    if (view === "settings") settingsDirty = false;
    selected = name;
    view = null;
    render();
  });
}

function closeSettings() {
  leave(() => {
    view = null;
    settingsDirty = false;
    render();
    $("open-settings").focus();
  });
}

$("open-settings").addEventListener("click", () => (view === "settings" ? closeSettings() : leave(openSettings)));
$("settings-close").addEventListener("click", closeSettings);
$("egress").addEventListener("input", showNewHosts);
$("egress-private").addEventListener("input", showNewHosts);
$("settings").addEventListener("input", markSettingsDirty);
$("settings").addEventListener("submit", (event) => { event.preventDefault(); saveSettings(); });

async function saveSettings() {
  const settings = {
    default_store: defaultStore(),
    vendors: formVendors(),
    egress_allow: hostLines($("egress").value),
    egress_private: hostLines($("egress-private").value),
    cpus: Math.max(0, Number.parseInt($("cpus").value, 10) || 0),
    memory: $("memory").value,
  };
  const ok = await run({ busy: "Saving the settings.", failed: "Could not save the settings", kind: "settings" },
    () => invoke("save_settings", { settings }));
  if (!ok) return false;
  try {
    savedSettings = await invoke("get_settings");
    fillSettings();
  } catch (_) {
    settingsDirty = false;
  }
  toast("Saved. Boxes started from now on use it; running boxes offer a restart.");
  render();
  return true;
}

$("check-again").addEventListener("click", () => run(
  { busy: "Checking the setup.", failed: "Could not check the setup", kind: "check" },
  () => invoke("check_again"),
));

// Choices from safest (top) to least safe (bottom), each with a level for
// the bar beside it: 1 lets nothing out, 4 lets everything through.
const PUSH_LEVELS = [
  { value: "off", level: 1, title: "Never", tag: "Safest",
    text: "Pushes are refused. You take the agent's commits with Fetch." },
  { value: "ask", level: 2, title: "Ask me",
    text: "Each push waits here until you publish or drop it. This Mac publishes it as sandcastle/<branch>." },
  { value: "always", level: 3, title: "Publish at once, hold back risky pushes",
    text: "Published at once as sandcastle/<branch>. Pushes that change CI configuration or rewrite a published branch wait for you.",
    warn: "Without review, CI that runs on pushes runs the agent's code with the secrets its workflows have." },
  { value: "all", level: 4, title: "Publish everything at once", tag: "Least safe",
    text: "Every push is published at once, CI changes and rewrites included. For repositories where nothing the agent does matters.",
    warn: "The agent can change CI workflows, and CI runs them with their secrets. A rewrite replaces what was published." },
];
const MERGE_LEVELS = [
  { value: "off", level: 1, title: "Leave the branch", tag: "Safest",
    text: "The branch stays as sandcastle/<branch>; you open a pull request yourself." },
  { value: "checks", level: 3, title: "Pull request, merge when checks pass",
    text: "This Mac opens a pull request to the default branch and turns on GitHub's auto-merge. Without required checks it waits for you.",
    warn: "The agent's code reaches the default branch without your review; the required checks are the only gate." },
  { value: "always", level: 4, title: "Pull request, merge at once", tag: "Least safe",
    text: "This Mac opens a pull request and merges it right away, checks or not. Works without GitHub Pro.",
    warn: "The agent's code reaches the default branch at once, with no review and no checks." },
];

// One scale: a radio group of buttons. `onPick` runs for a new choice.
function renderScale(group, levels, chosen, disabled, onPick) {
  group.replaceChildren(...levels.map((option) => {
    const button = document.createElement("button");
    button.type = "button";
    button.setAttribute("role", "radio");
    button.setAttribute("aria-checked", String(option.value === chosen));
    button.disabled = disabled;
    const bar = document.createElement("span");
    bar.className = `level l${option.level}`;
    bar.setAttribute("aria-hidden", "true");
    for (let i = 0; i < 4; i++) bar.append(document.createElement("span"));
    const text = document.createElement("span");
    text.className = "text";
    const title = document.createElement("span");
    title.className = "title";
    title.textContent = option.title;
    if (option.tag) {
      const tag = document.createElement("span");
      tag.className = "tag";
      tag.textContent = option.tag;
      title.append(tag);
    }
    const detail = document.createElement("span");
    detail.className = "hint";
    detail.textContent = option.text;
    text.append(title, detail);
    if (option.warn && option.value === chosen) {
      const warn = document.createElement("span");
      warn.className = "warn";
      warn.textContent = option.warn;
      text.append(warn);
    }
    button.append(bar, text);
    button.addEventListener("click", () => { if (option.value !== chosen) onPick(option.value); });
    return button;
  }));
}

function renderPublishing(box, working) {
  renderScale($("push-scale"), PUSH_LEVELS, box.push_mode, working, (mode) => run(
    { busy: "Saving", failed: "Could not change the setting", kind: "mode", box: box.name },
    async () => {
      await invoke("set_push_mode", { name: box.name, mode });
      toast("Saved. It applies to the next push.");
    },
  ));
  $("merge-part").hidden = box.push_mode === "off";
  renderScale($("merge-scale"), MERGE_LEVELS, box.merge, working, (mode) => run(
    { busy: "Asking GitHub", failed: "Could not change the setting", kind: "mode", box: box.name },
    async () => {
      mergeNotes[box.name] = await invoke("set_box_merge", { name: box.name, mode });
      toast("Saved.");
    },
  ));
  // What GitHub said when this was set: whether merging can work here.
  const notes = box.merge === "off" ? [] : mergeNotes[box.name] || [];
  $("merge-note").hidden = notes.length === 0;
  $("merge-note").classList.toggle("waits", notes.some((line) => !line.includes("Ready")));
  $("merge-note").replaceChildren(...notes.map((line) => {
    const item = document.createElement("li");
    item.textContent = line;
    return item;
  }));
}

function renderRequests(box, working) {
  $("waiting").hidden = box.requests.length === 0;
  $("requests").replaceChildren(...box.requests.map((request) => {
    const item = document.createElement("li");
    const row = document.createElement("div");
    row.className = "row";
    const label = document.createElement("span");
    // In a box whose folder holds several repos, each request names its repo.
    const repo = request.repo ?? null;
    const what = repo ? `${repo}: ${request.branch}` : request.branch;
    const branch = document.createElement("span");
    branch.className = "mono";
    branch.textContent = what;
    label.append(branch);
    if (request.reason) {
      const reason = document.createElement("span");
      reason.className = "reason";
      reason.textContent = request.reason.charAt(0).toUpperCase() + request.reason.slice(1);
      label.append(reason);
    }
    const shown = reviewed !== null && reviewed.box === box.name && reviewed.repo === repo && reviewed.branch === request.branch;
    const actions = document.createElement("span");
    actions.className = "actions";
    const button = (text, className, onClick) => {
      const b = document.createElement("button");
      b.textContent = text;
      b.className = className;
      // Reading the box's branches needs the running box.
      b.disabled = working || (!box.running && text !== "Drop");
      b.addEventListener("click", onClick);
      return b;
    };
    const review = button("Review", "", () => run(
      { busy: `Fetching ${what} from the box.`, failed: `Could not review ${what}`, kind: "review" },
      async () => {
        const summary = await invoke("review_push", { name: box.name, repo, branch: request.branch });
        const lines = summary.commits.length
          ? [`${summary.commits.length} new commit(s) on ${summary.branch}:`, ...summary.commits.map((c) => `  ${c}`), "", summary.stat]
          : [`Nothing new on ${summary.branch}: every commit is already in your repository or on its remote.`];
        if (summary.touches_ci) lines.push("", "WARNING: these commits change CI configuration. CI may run them with its secrets once published.");
        if (summary.drops > 0) lines.unshift(`REWRITE: publishing replaces sandcastle/${summary.branch} on your remote and drops ${summary.drops} commit(s) published there before, including any you reviewed.`, "");
        const where = repo ? ` in ${repo}` : "";
        lines.push("", `Read the changes in a terminal${where}: git log -p sandcastle/${summary.branch} --not --branches --remotes`);
        reviewed = { box: box.name, repo, branch: request.branch, text: lines.join("\n") };
      },
    ));
    review.setAttribute("aria-pressed", String(shown));
    actions.append(
      review,
      button("Publish", "publish", () => run(
        { busy: `Publishing ${what}`, failed: `Could not publish ${what}`, kind: "publish", box: box.name },
        async () => {
          toast(await invoke("approve_push", { name: box.name, repo, branch: request.branch }));
          reviewed = null;
        },
      )),
      button("Drop", "", () => run(
        { busy: "Dropping the request", failed: `Could not drop the request for ${what}`, kind: "deny", box: box.name },
        async () => {
          await invoke("deny_push", { name: box.name, repo, branch: request.branch });
          toast(`Dropped ${what}. Nothing was published.`);
          reviewed = null;
        },
      )),
    );
    row.append(label, actions);
    item.append(row);
    if (shown) {
      const text = document.createElement("pre");
      text.textContent = reviewed.text;
      item.append(text);
    }
    return item;
  }));
}

// Starts run in the app's background: only this box waits, and its row and
// header show the stage the start is in. `name` is null for a new box.
async function startBox(path, name, vendor = null, agent = null) {
  const failed = `Could not start the box for ${folderName(path)}`;
  if (name) {
    const ok = await run({ busy: "Starting", failed, kind: "start", box: name }, () => invoke("start_box", { path, vendor, agent }));
    if (ok) toast(`${folderName(path)} is ready.`);
    return ok;
  }
  newStarts.add(path);
  selected = `new:${path}`;
  clearErrors(path);
  render();
  let ok = true;
  try {
    await invoke("start_box", { path, vendor, agent });
  } catch (error) {
    ok = false;
    showError(failed, error, path);
  }
  newStarts.delete(path);
  await refresh();
  const started = current.boxes.find((box) => box.repo === path);
  if (started) selected = started.name;
  render();
  if (ok) toast(`${folderName(path)} is ready.`);
  return ok;
}

// What the Terminal buttons copied, shown under the header of that box.
let terminalNote = { box: null, text: "" };

for (const [id, purpose, what] of [["claude-login", "login", "log in"], ["claude-terminal", "terminal", "open Claude Code"]]) {
  $(id).addEventListener("click", () => {
    const name = selected;
    quick("Could not open Terminal", async () => {
      const command = await invoke("box_terminal", { name, purpose });
      terminalNote = { box: name, text: `A new Terminal window runs it, to ${what}: ${command}` };
      render();
    }, repoOf(name));
  });
}

// A new box: which vendor, or Claude Code with the subscription, before it starts.
let newBox = null;
const CLAUDE_CHOICE = "Claude (subscription)";

function segmentButtons(group, values, pressed, onPick) {
  group.replaceChildren(...values.map((value) => {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = value;
    button.setAttribute("aria-pressed", String(value === pressed));
    button.addEventListener("click", () => onPick(value));
    return button;
  }));
}

function chooseNewBoxVendor(vendor) {
  newBox.vendor = vendor;
  segmentButtons($("new-box-vendors"), [...current.vendors, CLAUDE_CHOICE], vendor, chooseNewBoxVendor);
  const none = current.vendors.length === 0
    ? " For OpenCode boxes, add a vendor (an LLM gateway and its key) in Settings first." : "";
  $("new-box-hint").textContent = (vendor === CLAUDE_CHOICE
    ? "Claude Code with your Claude subscription, driven from the Claude app through Remote Control. You log in once in Terminal after the box starts. The login stays in this box; it cannot use a vendor."
    : "A vendor: OpenCode, chat in your browser. You can change the vendor later while the box is stopped.") + none;
}

function openNewBox(path) {
  newBox = { path, vendor: null };
  $("new-box-folder").textContent = path;
  // The vendor named "default" if there is one, else the first; without
  // vendors only Claude (subscription) can start (owner answer 72).
  chooseNewBoxVendor(current.vendors.includes("default") ? "default" : current.vendors[0] || CLAUDE_CHOICE);
  view = "new-box";
  render();
  $("new-box").querySelector("button[type=submit]").focus();
}

function closeNewBox() {
  newBox = null;
  view = null;
  render();
}

$("new-box-cancel").addEventListener("click", closeNewBox);
$("new-box").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (!newBox.vendor) {
    showError("Choose what the box runs with", "Pick a vendor for OpenCode, or Claude with your subscription.");
    return;
  }
  const { path, vendor } = newBox;
  closeNewBox();
  if (vendor === CLAUDE_CHOICE) await startBox(path, null, null, "claude-code");
  else await startBox(path, null, vendor);
});

// The box's vendor and its own hosts, in the detail pane.
let hostsShown = null;
let hostsDirty = false;

function renderBoxSettings(box, working) {
  $("box-vendor-part").hidden = !box.uses_vendor;
  const effective = box.vendor || (current.vendors.length === 1 ? current.vendors[0] : null);
  segmentButtons($("box-vendor"), current.vendors, effective, (vendor) => {
    if (vendor === effective) return;
    run({ busy: "Saving.", failed: "Could not change the vendor", kind: "vendor" },
      () => invoke("set_box_vendor", { name: box.name, vendor }));
  });
  for (const button of $("box-vendor").querySelectorAll("button")) button.disabled = working || box.running;
  const missing = box.vendor && !current.vendors.includes(box.vendor);
  $("box-vendor-text").textContent = box.running ? "Stop the box to change its vendor."
    : missing ? `Its vendor ${box.vendor} is no longer in Settings. Choose another one before starting.`
    : effective ? "Applies when the box starts next."
    : "Choose a vendor before starting the box.";

  // Not overwritten while being edited; the list refreshes every few seconds.
  const shown = `${box.name}\n${box.extra_hosts.join("\n")}\n--\n${box.private_hosts.join("\n")}`;
  if (hostsShown === null || !hostsShown.startsWith(`${box.name}\n`)) hostsDirty = false;
  if (shown !== hostsShown && !hostsDirty) {
    $("box-hosts").value = box.extra_hosts.join("\n");
    $("box-private").value = box.private_hosts.join("\n");
    hostsShown = shown;
    showNewBoxHosts();
  }
  $("box-hosts").disabled = working;
  $("box-private").disabled = working;
  renderHostsNote(box);
}

// Hosts apply at the next start. For a running box that means a restart:
// unsaved edits offer Save and "Save and restart"; saved but not applied
// ones (here or in Settings) leave only "Restart box", in amber.
function hostsEdited(box) {
  const same = (a, b) => a.length === b.length && a.every((host, i) => host === b[i]);
  return !same(hostLines($("box-hosts").value), box.extra_hosts) || !same(hostLines($("box-private").value), box.private_hosts);
}

function renderHostsNote(box) {
  const edited = hostsEdited(box);
  const pending = box.running && !edited && box.hosts_pending;
  $("box-hosts-note").className = pending ? "warning" : "hint";
  $("box-hosts-note").textContent = !box.running ? "Applies when the box starts next."
    : edited ? "The running box keeps its current hosts until it restarts."
    : pending ? "Saved, but the running box still uses its old hosts. Restart it to apply them; the chat and the box's files stay."
    : "Changes apply when the box restarts.";
}

// The bar at the bottom: unsaved text fields (box hosts, or the settings
// form), or saved hosts a running box does not use yet.
let savebarFor = null;
function renderSavebar(box, working) {
  let mode = null;
  if (view === "settings" && settingsDirty) mode = "settings";
  else if (box && view === null && boxTab === "settings") {
    if (hostsEdited(box)) mode = "hosts";
    else if (box.running && box.hosts_pending) mode = "restart";
  }
  savebarFor = mode && box ? { mode, box: box.name } : mode ? { mode } : null;
  // The question is only for unsaved edits: once they are gone (saved, or
  // typed back), it is dropped and the owner clicks where they wanted again.
  if (leaving && mode !== "settings" && mode !== "hosts") leaving = null;
  const asking = Boolean(leaving);
  $("savebar").hidden = mode === null;
  $("savebar").classList.toggle("asking", asking);
  if (mode === null) return;
  const mine = box && Boolean(boxActivity(box));
  $("savebar-text").textContent = asking
    ? (mode === "settings" ? "Leave Settings? Your changes are not saved yet." : "Leave this box? Its hosts are not saved yet.")
    : mode === "settings" ? "Unsaved changes"
    : mode === "hosts" ? "Unsaved changes to this box's hosts"
    : "Restart the box to use its new hosts";
  $("savebar-stay").hidden = !asking;
  $("savebar-discard").hidden = mode === "restart";
  $("savebar-discard").textContent = asking ? "Discard and leave" : "Discard";
  $("savebar-save").hidden = mode === "restart";
  $("savebar-save").textContent = asking ? "Save and leave" : "Save";
  $("savebar-save").className = mode === "settings" || asking ? "primary" : "";
  $("savebar-restart").hidden = asking || mode === "settings" || !(box && box.running);
  $("savebar-restart").textContent = mode === "hosts" ? "Save and restart" : "Restart box";
  for (const id of ["savebar-stay", "savebar-discard", "savebar-save", "savebar-restart"]) $(id).disabled = working || mine;
}

function showNewBoxHosts() {
  const box = current.boxes.find((b) => b.name === selected);
  warnNew("box-hosts", "box-hosts-warning", box ? box.extra_hosts : [],
    "This box can send data to these hosts, for example your code. Add only hosts you would trust with it.");
  warnNew("box-private", "box-private-warning", box ? box.private_hosts : [], PRIVATE_WARNING);
}

for (const id of ["box-hosts", "box-private"]) {
  $(id).addEventListener("input", () => {
    hostsDirty = true;
    showNewBoxHosts();
    const box = current.boxes.find((b) => b.name === selected);
    if (box) { renderHostsNote(box); renderSavebar(box, Boolean(busy)); }
  });
}

async function restartBox(box) {
  const stopped = await run({ busy: "Stopping", failed: `Could not stop the box for ${folderName(box.repo)}`, kind: "stop", box: box.name },
    () => invoke("stop_box", { name: box.name }));
  if (stopped) await startBox(box.repo, box.name);
}

async function saveBoxHosts() {
  const name = selected;
  const box = current.boxes.find((b) => b.name === name);
  const ok = await run({ busy: "Saving the hosts", failed: "Could not save the hosts", kind: "hosts", box: name },
    () => invoke("set_box_hosts", { name, hosts: hostLines($("box-hosts").value), private: hostLines($("box-private").value) }));
  if (ok) {
    hostsDirty = false;
    hostsShown = null;
    toast(box && box.running ? "Saved. Restart the box to use the new hosts." : "Saved. Used at the next start.");
    render();
  }
  return ok;
}

$("savebar-save").addEventListener("click", async () => {
  if (!savebarFor) return;
  // Saving redraws the bar, which drops the question; keep where to go.
  const then = leaving;
  const ok = savebarFor.mode === "settings" ? await saveSettings() : await saveBoxHosts();
  // A failed save stays here, with its error pinned above.
  if (ok && then) { leaving = then; goOn(); }
});
$("savebar-discard").addEventListener("click", () => {
  if (!savebarFor) return;
  const then = leaving;
  if (savebarFor.mode === "settings") fillSettings();
  else {
    hostsDirty = false;
    hostsShown = null;
  }
  leaving = then;
  goOn();
});
$("savebar-stay").addEventListener("click", () => {
  leaving = null;
  render();
});
$("savebar-restart").addEventListener("click", async () => {
  const box = current.boxes.find((b) => b.name === selected);
  if (!box || !savebarFor) return;
  if (savebarFor.mode === "hosts" && !(await saveBoxHosts())) return;
  await restartBox(box);
});

$("tab-work").addEventListener("click", () => { boxTab = "work"; render(); });
$("tab-box-settings").addEventListener("click", () => { boxTab = "settings"; render(); });
for (const tab of document.querySelectorAll("#settings-head [data-settings-tab]")) {
  tab.addEventListener("click", () => { settingsTab = tab.dataset.settingsTab; render(); });
}
$("box-start").addEventListener("click", () => {
  const box = current.boxes.find((b) => b.name === selected);
  if (box) startBox(box.repo, box.name);
});

// Vendors whose key failed at unlock. Continue hides the list until it changes.
let failuresDismissed = null;

function renderVendorFailures(working) {
  const failures = current.unlocked ? current.vendor_failures : [];
  const key = JSON.stringify(failures);
  const show = failures.length > 0 && failuresDismissed !== key && view === null;
  $("vendor-failures").hidden = !show;
  if (!show) return;
  $("vendor-failure-list").replaceChildren(...failures.map((failure) => {
    const item = document.createElement("li");
    const name = document.createElement("strong");
    name.textContent = failure.name;
    item.append(name, `: ${failure.error}`);
    return item;
  }));
  $("retry-password-row").hidden = !current.needs_password;
  $("retry-password").disabled = working;
  $("vendor-retry").disabled = working;
  $("vendor-continue").disabled = working;
}

$("vendor-continue").addEventListener("click", () => {
  failuresDismissed = JSON.stringify(current.vendor_failures);
  render();
});
$("vendor-retry").addEventListener("click", async () => {
  const field = $("retry-password");
  const password = field.value;
  if (current.needs_password && password === "") {
    field.focus();
    return;
  }
  field.value = "";
  await run({ busy: "Reading the vendors and keys again.", failed: "Could not read the vendors again", kind: "retry" },
    () => invoke("retry_vendors", { password }));
});


$("unlock").addEventListener("submit", async (event) => {
  event.preventDefault();
  const field = $("password");
  const password = field.value;
  const missing = current.needs_password && password === "";
  $("password-problem").hidden = !missing;
  if (missing) {
    field.focus();
    return;
  }
  field.value = "";
  const ok = await run({ busy: "Unlocking.", failed: "Could not unlock", kind: "unlock" }, () => invoke("unlock", { password }));
  if (!ok) field.focus();
});

$("empty-add").addEventListener("click", () => $("add").click());
$("lock").addEventListener("click", () => run({ busy: "Stopping all boxes and locking.", failed: "Locking had a problem", kind: "lock" }, () => invoke("lock")));

$("add").addEventListener("click", async () => {
  let path = null;
  try {
    path = await pickFolder({ directory: true, title: "Choose a folder" });
  } catch (error) {
    showError("Could not open the folder picker", error);
  }
  if (!path) return;
  // There is always a choice: a vendor, or Claude with the subscription.
  leave(() => openNewBox(path));
});

$("delete").addEventListener("click", () => { confirming = selected; render(); $("delete-no").focus(); });
$("delete-no").addEventListener("click", () => { confirming = null; render(); });
$("delete-yes").addEventListener("click", async () => {
  const box = current.boxes.find((b) => b.name === confirming);
  if (!box) return;
  const ok = await run(
    { busy: "Deleting", failed: `Could not delete the box for ${folderName(box.repo)}`, kind: "delete", box: box.name },
    () => invoke("delete_box", { name: box.name }),
  );
  if (ok) {
    confirming = null;
    boxTab = "work";
    $("branches").replaceChildren();
    toast(`Deleted the box for ${folderName(box.repo)}. Your folder is untouched.`);
    render();
  }
});

$("chat").addEventListener("click", () => quick("Could not open the chat", async () => {
  await invoke("open_chat", { name: selected });
  toast("Opened in your browser.");
}, repoOf(selected)));

$("fetch").addEventListener("click", () => run(
  { busy: "Fetching the agent's commits", failed: "Could not fetch the agent's commits", kind: "fetch", box: selected },
  async () => {
    const branches = await invoke("fetch", { name: selected });
    toast(branches.length ? `Fetched ${branches.length} branch${branches.length === 1 ? "" : "es"} into sandcastle/*.` : "The box has no branches yet.");
    const lines = branches.length ? branches : ["The box has no branches yet."];
    $("branches").replaceChildren(...lines.map((line) => {
      const item = document.createElement("li");
      item.textContent = line;
      return item;
    }));
  },
));

async function start() {
  await refresh();
  const noPrompt = !current.unlocked
    && current.requirements.every((requirement) => requirement.met)
    && !current.needs_password
    && (current.service === "on" || !current.firewall);
  if (noPrompt) {
    autoUnlock = "running";
    await run({ busy: "Starting.", failed: "Could not unlock", kind: "unlock" }, () => invoke("unlock", { password: "" }));
  }
  autoUnlock = "done";
  render();
}

// Refresh every 5 seconds, every second while a box starts or stops, so its
// stage shows as it changes.
async function loop() {
  await refresh();
  const active = Object.keys(boxBusy).length > 0 || newStarts.size > 0 || Object.keys(current.starting || {}).length > 0;
  setTimeout(loop, active ? 1000 : 5000);
}

start().then(() => setTimeout(loop, 1000));
