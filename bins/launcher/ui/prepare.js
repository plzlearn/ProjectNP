// SPDX-License-Identifier: GPL-3.0-or-later
// Game preparation (prepare.rs): the three steps in the left column, the "Prepare game" button
// in Options and the line under Play. On Windows the launcher makes the patched game copy
// itself; Rust sends the state as the "prepare" event at each line the patch script prints.

const { invoke } = window.__TAURI__.core;

/** The steps in page order, as the data-step values of index.html. */
const STEPS = ["found", "preparing", "ready"];
/** How many steps are finished, by the step of a running preparation (PrepareStep). */
const FINISHED = { starting: 0, found: 1, preparing: 1 };
/** Width of the progress bar, by the step of a running preparation. */
const FILL = { starting: "8%", found: "34%", preparing: "67%" };
const FILL_DONE = "100%";
/** The line under Play while it is off for the game copy. */
const PREPARING_TEXT = "Preparing the game.";
const NOT_PREPARED_TEXT = "The game is not prepared yet. Choose Prepare game in Options.";
const NO_GAME_TEXT = "Set the Game path in Options first.";

const element = (id) => document.getElementById(id);
const section = element("prepare");
const fill = element("prepare-fill");
const lineText = element("prepare-line");
const errorLine = element("prepare-error");
const help = element("prepare-help");
const retry = element("prepare-retry");
const prepareGame = element("prepare-game");
const playHint = element("play-hint");

let prepare = { state: "idle" };
/** What the View (session.rs) says about the game copy. */
let game = { canPrepare: false, gameReady: false, preparing: false, busy: false, gameRunning: false };

/** The tone of step number `index`: finished, running, failed or still to come. */
function stepTone(index) {
  if (prepare.state === "done") return "ready";
  const finished = FINISHED[prepare.step] ?? 0;
  if (index < finished) return "ready";
  if (index > finished) return "idle";
  return prepare.state === "failed" ? "fault" : "busy";
}

function render() {
  const running = prepare.state === "running";
  const failed = prepare.state === "failed";
  section.hidden = prepare.state === "idle";
  section.querySelectorAll("[data-step]").forEach((item) => {
    item.dataset.tone = stepTone(STEPS.indexOf(item.dataset.step));
  });
  fill.style.width = prepare.state === "done" ? FILL_DONE : (FILL[prepare.step] ?? "0");
  lineText.hidden = !running || !prepare.line;
  lineText.textContent = running ? prepare.line : "";
  errorLine.hidden = !failed;
  errorLine.textContent = failed ? prepare.error : "";
  help.hidden = !failed || !game.canPrepare;
  retry.hidden = !failed || !game.canPrepare;
  retry.disabled = game.preparing || game.busy || game.gameRunning;

  prepareGame.hidden = !game.canPrepare;
  element("prepare-game-hint").hidden = !game.canPrepare;
  prepareGame.disabled = game.preparing || game.busy || game.gameRunning;

  playHint.hidden = game.gameReady && !game.preparing;
  if (game.preparing) playHint.textContent = PREPARING_TEXT;
  else playHint.textContent = game.canPrepare ? NOT_PREPARED_TEXT : NO_GAME_TEXT;
}

/** Shows a new preparation state (the PrepareView of prepare.rs). */
export function setPrepare(next) {
  // A failure keeps the step it stopped at, so the page shows where.
  prepare = next.state === "failed" ? { ...next, step: prepare.step } : next;
  render();
}

/** Takes what the View says about the game copy. */
export function setGame(view) {
  game = view;
  render();
}

/** Starts the preparation; a refusal shows as its error. */
function start() {
  invoke("prepare_game").catch((message) => setPrepare({ state: "failed", error: String(message) }));
}

retry.addEventListener("click", start);
prepareGame.addEventListener("click", start);
