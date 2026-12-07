// SPDX-License-Identifier: GPL-3.0-or-later
// The authenticator screens after the password: the 6-digit code, the set-up (QR code drawn by
// the launcher itself) and the recovery codes shown once. Nothing here is stored.

const { invoke } = window.__TAURI__.core;

const element = (id) => document.getElementById(id);
/** Digits of an authenticator code. */
const CODE_LENGTH = 6;

let showError = () => {};
/** Whether the code screen takes a recovery code instead of the app code. */
let useRecovery = false;
/** The step shown last, so a new step (or a new QR code) starts with empty fields. */
let shownKey = "";
let busy = false;

function call(command, args = {}) {
  return invoke(command, args).catch(showError);
}

/** The digits of `input`, at most six; sends them once all six are there. */
function codeInput(input) {
  input.addEventListener("input", () => {
    const digits = input.value.replace(/\D/g, "").slice(0, CODE_LENGTH);
    if (input.value !== digits) input.value = digits;
    if (digits.length === CODE_LENGTH && !busy) send(digits, input);
  });
}

function send(code, input) {
  call("submit_code", { code });
  input.value = "";
}

function note(text) {
  const line = element("recovery-note");
  line.textContent = text;
  line.hidden = !text;
}

async function copyCodes(codes) {
  const text = codes.join("\r\n");
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Older WebView without clipboard access: copy through a hidden text field.
    const area = document.createElement("textarea");
    area.value = text;
    document.body.append(area);
    area.select();
    document.execCommand("copy");
    area.remove();
  }
  note("Copied. Paste them somewhere safe.");
}

/** Shows the app code or the recovery code field, with matching texts. */
function showMode() {
  element("code").hidden = useRecovery;
  element("recovery-code").hidden = !useRecovery;
  element("use-recovery").textContent = useRecovery ? "Use the app code instead" : "Use a recovery code";
  element("code-hint").textContent = useRecovery
    ? "Enter one of your recovery codes. Each one works once."
    : "Open your authenticator app and enter the 6-digit code for Project Undying.";
}

/** Shows the step of `view` (or none); returns whether one is shown. */
export function renderStep(view) {
  const step = view.authStep;
  busy = view.busy;
  const kind = step?.kind ?? "";
  const key = kind === "enrol" ? `enrol:${step.qr}` : kind;
  element("email-step").hidden = kind !== "email";
  element("code-step").hidden = kind !== "code";
  element("enrol-step").hidden = kind !== "enrol";
  element("recovery-step").hidden = kind !== "recovery";
  for (const id of ["email-submit", "email-cancel", "code-submit", "enrol-submit", "code-cancel", "enrol-cancel"]) {
    element(id).disabled = view.busy;
  }
  if (key !== shownKey) {
    shownKey = key;
    useRecovery = false;
    for (const id of ["add-email", "code", "recovery-code", "enrol-code"]) element(id).value = "";
    if (kind === "email") element("add-email").focus();
    element("recovery-ack").checked = false;
    element("recovery-done").disabled = true;
    note("");
    if (kind === "enrol") {
      element("enrol-qr").src = step.qr;
      element("enrol-secret").textContent = step.secret;
      element("enrol-account").textContent = `The app shows it as ${step.issuer}: ${step.accountName}.`;
      element("enrol-code").focus();
    }
    if (kind === "recovery") {
      element("recovery-list").replaceChildren(
        ...step.codes.map((code) => {
          const item = document.createElement("li");
          item.textContent = code;
          return item;
        }),
      );
    }
    if (kind !== "recovery") element("recovery-list").replaceChildren();
    if (kind !== "enrol") {
      element("enrol-qr").removeAttribute("src");
      element("enrol-secret").textContent = "";
    }
  }
  showMode();
  if (kind === "code" && !view.busy) element(useRecovery ? "recovery-code" : "code").focus();
  return kind !== "";
}

/** Wires the controls; `onError` shows a failed command. */
export function setUpSecondFactor(onError) {
  showError = onError;
  codeInput(element("code"));
  codeInput(element("enrol-code"));
  element("code-step").addEventListener("submit", (event) => {
    event.preventDefault();
    const input = element(useRecovery ? "recovery-code" : "code");
    send(input.value, input);
  });
  element("enrol-step").addEventListener("submit", (event) => {
    event.preventDefault();
    send(element("enrol-code").value, element("enrol-code"));
  });
  element("use-recovery").addEventListener("click", () => {
    useRecovery = !useRecovery;
    element("code").value = "";
    element("recovery-code").value = "";
    showMode();
    element(useRecovery ? "recovery-code" : "code").focus();
  });
  element("email-step").addEventListener("submit", (event) => {
    event.preventDefault();
    // The field keeps its text, so a refused address can be fixed.
    if (!busy) call("submit_email", { email: element("add-email").value });
  });
  for (const id of ["email-cancel", "code-cancel", "enrol-cancel"]) {
    element(id).addEventListener("click", () => call("cancel_second_factor"));
  }
  element("recovery-copy").addEventListener("click", () => {
    const codes = [...element("recovery-list").children].map((item) => item.textContent);
    copyCodes(codes).catch(() => note("Copying did not work. Use Save to file, or write them down."));
  });
  element("recovery-file").addEventListener("click", () => {
    invoke("save_recovery_codes")
      .then((saved) => {
        if (saved) note("Saved. Keep that file somewhere safe.");
      })
      .catch((error) => note(String(error)));
  });
  element("recovery-ack").addEventListener("change", (event) => {
    element("recovery-done").disabled = !event.target.checked;
  });
  element("recovery-done").addEventListener("click", () => {
    if (element("recovery-ack").checked) call("recovery_saved");
  });
}
