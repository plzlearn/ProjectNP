// SPDX-License-Identifier: GPL-3.0-or-later
// The launcher page. It keeps no state of its own besides the open tab, the open account form
// and the text being typed: Rust sends the whole View (session.rs) at each change, and every
// button calls one command (commands.rs).

import { forgetPictures, renderNews } from "./news.js";
import { setGame, setPrepare } from "./prepare.js";
import { renderStep, setUpSecondFactor } from "./second-factor.js";
import { setGameRunning, setUpdate } from "./update.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const element = (id) => document.getElementById(id);
/** The heading of the server row before the server answers. */
const NO_SERVER = "Project Undying";
/** Shortest password the server takes. */
const PASSWORD_MIN = 8;
/** Longest password the server takes. */
const PASSWORD_MAX = 128;
/** User names the server takes (it stores them in lower case). */
const USERNAME_PATTERN = /^[A-Za-z0-9_]{3,32}$/;
/** A valid-looking email address. */
const EMAIL_PATTERN = /^[^\s@]+@[^\s@.]+(\.[^\s@.]+)+$/;
/** The launcher this one is based on (the notice at the bottom of the left column). */
const UPSTREAM_URL = "https://github.com/BlightedEmu/blighted-emu";

let view = null;
/** Whether the sign-up form shows instead of the login form. */
let signingUp = false;

/** The state word with a capital first letter. */
function capitalized(word) {
  return word ? word[0].toUpperCase() + word.slice(1) : "";
}

/** Shows a failed command in the status line until the next view. */
function showError(message) {
  element("status").dataset.tone = "fault";
  element("status-word").textContent = "Error";
  element("status-detail").textContent = String(message);
}

/** Runs a command; its error shows in the status line. */
function call(command, args = {}) {
  return invoke(command, args).catch(showError);
}

/** Sets the value of an input unless the player is typing in it. */
function setValue(input, value) {
  if (document.activeElement !== input && input.value !== value) input.value = value;
}

/** Sends the options with `change` applied. */
function saveOptions(change) {
  call("set_options", { options: { ...view.options, ...change } });
}

/** Why the sign-up form cannot be sent yet, or null. */
function signUpProblem() {
  const email = element("sign-up-email").value.trim();
  const username = element("sign-up-username").value.trim();
  const password = element("sign-up-password").value;
  if (!EMAIL_PATTERN.test(email)) return "Enter a valid email address.";
  if (!USERNAME_PATTERN.test(username)) return "User names are 3 to 32 letters, digits or _.";
  if (password.length < PASSWORD_MIN) return `Passwords need at least ${PASSWORD_MIN} characters.`;
  if (password.length > PASSWORD_MAX) return `Passwords have at most ${PASSWORD_MAX} characters.`;
  if (password !== element("sign-up-confirm").value) return "The two passwords are not the same.";
  return null;
}

function showSignUpProblem(text) {
  const error = element("sign-up-error");
  error.textContent = text ?? "";
  error.hidden = !text;
}

/** Empties the password fields and hides what they held. */
function clearPasswords() {
  for (const id of ["password", "sign-up-password", "sign-up-confirm"]) {
    element(id).value = "";
    element(id).type = "password";
  }
  document.querySelectorAll(".reveal").forEach((button) => {
    button.textContent = "Show";
  });
}

function renderAccount() {
  const connected = view.authMode !== null;
  // The authenticator screens replace the forms and Play while they show.
  const inStep = connected && renderStep(view);
  if (!connected) renderStep({ ...view, authStep: null });
  const password = connected && !inStep && !view.loggedIn && view.authMode === "password";
  if (!view.allowRegistration || view.loggedIn) signingUp = false;
  element("no-server").hidden = connected;
  element("no-server").textContent = view.busy ? "Connecting to the server." : "The server did not answer.";
  element("reconnect").hidden = connected || view.busy;
  element("logged-in").hidden = !connected || inStep || !view.loggedIn;
  element("password-login").hidden = !password || signingUp;
  element("sign-up").hidden = !password || !signingUp;
  element("discord-login").hidden = !connected || inStep || view.loggedIn || view.authMode !== "discord";
  element("to-sign-up-row").hidden = !view.allowRegistration;
  for (const id of ["log-in", "sign-up-submit", "discord-log-in", "log-out", "reconnect"]) {
    element(id).disabled = view.busy;
  }
  // Play stays off until the patched game copy exists (prepare.js shows why).
  element("play").disabled =
    view.busy || view.gameRunning || view.updating || view.preparing || !view.gameReady;
}

function renderSide() {
  element("server-name").textContent = view.serverName ?? NO_SERVER;
  const status = element("status");
  status.dataset.tone = view.status.tone;
  element("status-word").textContent = capitalized(view.status.word);
  element("status-detail").textContent = view.status.detail;
  element("facts").hidden = view.facts === null;
  if (view.facts) {
    element("fact-login").textContent = view.facts.login;
    element("fact-sign-up").textContent = view.facts.signUp ?? "";
    element("fact-sign-up").hidden = view.facts.signUp === null;
    element("fact-sign-up-label").hidden = view.facts.signUp === null;
  }
  renderAccount();
  element("version").textContent = `Launcher ${view.version}`;
}

function pathRow(path) {
  const row = document.createElement("div");
  row.className = "path-row";
  row.dataset.field = path.field;
  const label = document.createElement("label");
  label.className = "field-label";
  label.htmlFor = `path-${path.field}`;
  label.textContent = path.label;
  const input = document.createElement("input");
  input.className = "field";
  input.id = `path-${path.field}`;
  input.spellcheck = false;
  input.autocomplete = "off";
  const save = () => {
    if (input.value !== view.options[path.field]) saveOptions({ [path.field]: input.value });
  };
  input.addEventListener("change", save);
  const state = document.createElement("span");
  state.className = "path-state";
  row.append(label, input, state);
  return row;
}

function renderOptions() {
  const rows = element("path-rows");
  const fields = view.paths.map((path) => path.field).join(",");
  if (rows.dataset.fields !== fields) {
    rows.dataset.fields = fields;
    rows.replaceChildren(...view.paths.map(pathRow));
  }
  for (const path of view.paths) {
    const row = rows.querySelector(`[data-field="${path.field}"]`);
    const input = row.querySelector("input");
    input.placeholder = path.hint;
    setValue(input, view.options[path.field]);
    const state = row.querySelector(".path-state");
    state.dataset.tone = path.tone;
    state.textContent = path.word;
  }

  const pick = element("proton-pick");
  element("proton-pick-row").hidden = !view.usesProton || view.protonBuilds.length === 0;
  const builds = view.protonBuilds.map((build) => `${build.name}\u0000${build.program}`).join("\n");
  if (pick.dataset.builds !== builds) {
    pick.dataset.builds = builds;
    const none = new Option("Pick a Proton build", "");
    none.disabled = true;
    pick.replaceChildren(none, ...view.protonBuilds.map((build) => new Option(build.name, build.program)));
  }
  const picked = view.protonBuilds.some((build) => build.program === view.options.proton);
  pick.value = picked ? view.options.proton : "";

  const switches = element("switches");
  switches.hidden = !view.usesProton;
  switches.querySelectorAll("label").forEach((label) => label.remove());
  for (const option of view.protonSwitches) {
    const label = document.createElement("label");
    const box = document.createElement("input");
    box.type = "checkbox";
    box.checked = option.on;
    box.addEventListener("change", () => {
      const on = new Set(view.options.proton_switches);
      if (box.checked) on.add(option.key);
      else on.delete(option.key);
      saveOptions({ proton_switches: [...on] });
    });
    label.append(box, document.createTextNode(option.label));
    switches.append(label);
  }
  setValue(element("environment"), view.options.environment);
}

function renderSettings() {
  document.documentElement.dataset.theme = view.theme;
  document.querySelectorAll("[data-theme-choice]").forEach((button) => {
    button.setAttribute("aria-pressed", String(button.dataset.themeChoice === view.theme));
  });
  element("settings-file").textContent = view.settingsFile;
}

function render(next) {
  view = next;
  renderSide();
  renderOptions();
  renderSettings();
  setGameRunning(view.gameRunning);
  setGame({
    canPrepare: view.canPrepare,
    gameReady: view.gameReady,
    preparing: view.preparing,
    busy: view.busy,
    gameRunning: view.gameRunning,
  });
}

function showTab(name) {
  document.querySelectorAll(".tab").forEach((tab) => {
    tab.setAttribute("aria-selected", String(tab.dataset.tab === name));
  });
  document.querySelectorAll(".page").forEach((page) => {
    page.hidden = page.dataset.page !== name;
  });
}

function showNews(news) {
  renderNews(news, element("news-status"), element("news-posts"), showError);
}

// Controls.
document.querySelectorAll(".tab").forEach((tab) => {
  tab.addEventListener("click", () => showTab(tab.dataset.tab));
});
element("reconnect").addEventListener("click", () => call("reconnect"));
element("password-login").addEventListener("submit", (event) => {
  event.preventDefault();
  call("log_in", { username: element("username").value.trim(), password: element("password").value });
  clearPasswords();
});
element("sign-up").addEventListener("submit", (event) => {
  event.preventDefault();
  const problem = signUpProblem();
  showSignUpProblem(problem);
  if (problem) return;
  const username = element("sign-up-username").value.trim();
  call("sign_up", {
    email: element("sign-up-email").value.trim(),
    username,
    password: element("sign-up-password").value,
  });
  clearPasswords();
  element("username").value = username;
});
element("sign-up").addEventListener("input", () => {
  if (!element("sign-up-error").hidden) showSignUpProblem(signUpProblem());
});
element("to-sign-up").addEventListener("click", () => {
  signingUp = true;
  showSignUpProblem(null);
  renderAccount();
});
element("to-log-in").addEventListener("click", () => {
  signingUp = false;
  renderAccount();
});
document.querySelectorAll(".reveal").forEach((button) => {
  button.addEventListener("click", () => {
    const input = element(button.dataset.reveal);
    const show = input.type === "password";
    input.type = show ? "text" : "password";
    button.textContent = show ? "Hide" : "Show";
  });
});
element("discord-log-in").addEventListener("click", () => call("discord_log_in"));
element("play").addEventListener("click", () => call("play"));
element("log-out").addEventListener("click", () => call("log_out"));
element("proton-pick").addEventListener("change", (event) => saveOptions({ proton: event.target.value }));
element("environment").addEventListener("change", (event) => saveOptions({ environment: event.target.value }));
element("find-paths").addEventListener("click", () => call("find_paths"));
element("upstream-link").addEventListener("click", () => call("open_link", { url: UPSTREAM_URL }));
document.querySelectorAll("[data-theme-choice]").forEach((button) => {
  button.addEventListener("click", () => call("set_theme", { theme: button.dataset.themeChoice }));
});

// State from Rust.
/** The quiet interface update line under the status. */
function showPatch(line) {
  element("patch-line").textContent = line ?? "";
  element("patch-line").hidden = !line;
}

setUpSecondFactor(showError);
element("remove-update").addEventListener("click", () => {
  const result = element("remove-update-result");
  element("remove-update").disabled = true;
  invoke("remove_interface_update")
    .then((text) => {
      result.textContent = text;
    })
    .catch((error) => {
      result.textContent = String(error);
    })
    .finally(() => {
      result.hidden = false;
      element("remove-update").disabled = false;
    });
});

listen("view", ({ payload }) => render(payload));
listen("patch", ({ payload }) => showPatch(payload));
listen("news", ({ payload }) => {
  forgetPictures();
  showNews(payload);
});
listen("update", ({ payload }) => setUpdate(payload));
listen("prepare", ({ payload }) => setPrepare(payload));

showTab("news");
invoke("view").then(render);
invoke("prepare_view").then(setPrepare);
invoke("news_view").then(showNews);
invoke("update_view").then(setUpdate);
invoke("patch_view").then(showPatch);
