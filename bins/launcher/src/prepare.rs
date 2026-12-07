// SPDX-License-Identifier: GPL-3.0-or-later
//! Game preparation on Windows: the launcher makes the patched game copy
//! ([`PATCHED_EXE_NAME`]) itself, so the player needs no script and no Python. It runs the patch
//! script `resources/Undying-Patch.ps1` (built into the launcher) with Windows PowerShell, without
//! a console window, and reads the lines it prints. Each line goes to the page as the `prepare`
//! event ([`PrepareView`]), which drives the three steps "Found New World on Steam", "Preparing
//! your copy" and "Ready". The script never changes the official `NewWorld.exe`.
//!
//! The lines this file knows are the ones the script prints: `found the game folder: <Bin64>`,
//! `reading <file> (not changed)`, `patched copy: OK` and `error: <text>`. Keep them in sync with
//! `resources/Undying-Patch.ps1`.
//!
//! [`crate::commands`] starts a preparation when the patched copy is missing at the start of the
//! launcher, or when the player presses "Prepare game". On other systems the launcher cannot
//! prepare the game: [`run`] gives [`PrepareError::NotWindows`].

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::game::PATCHED_EXE_NAME;

/// Event with the [`PrepareView`], sent at each line of the patch script and at its end.
pub const PREPARE_EVENT: &str = "prepare";

/// The patch script, built into the launcher.
#[cfg(windows)]
const PATCH_SCRIPT: &str = include_str!("../resources/Undying-Patch.ps1");
/// Start and end of the script's file name in the temporary folder; the launcher's process id
/// is between them.
#[cfg(windows)]
const SCRIPT_FILE_START: &str = "undying-patch-";
#[cfg(windows)]
const SCRIPT_FILE_END: &str = ".ps1";
/// The Windows folder variable, and Windows PowerShell under it.
#[cfg(windows)]
const SYSTEM_ROOT_ENV: &str = "SystemRoot";
#[cfg(windows)]
const POWERSHELL_PATH: [&str; 4] = ["System32", "WindowsPowerShell", "v1.0", "powershell.exe"];
/// Windows PowerShell by name, when it is not under the Windows folder.
#[cfg(windows)]
const POWERSHELL_PROGRAM: &str = "powershell.exe";
/// The arguments before the script file.
#[cfg(windows)]
const POWERSHELL_ARGUMENTS: [&str; 5] = [
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-File",
];
/// The script argument that names the game's `Bin64` folder.
#[cfg(windows)]
const BIN64_ARGUMENT: &str = "-Bin64";
/// Process creation flag `CREATE_NO_WINDOW`: no console window opens for PowerShell.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// The end of a line of the script's output.
#[cfg(windows)]
const LINE_END: u8 = b'\n';

/// Start of the line that names the game folder the script found in the Steam libraries.
const FOUND_PREFIX: &str = "found the game folder: ";
/// Start of the line the script prints when it starts to read the official game executable.
const READING_PREFIX: &str = "reading ";
/// Start of a line with the reason the script stopped.
const ERROR_PREFIX: &str = "error: ";
/// The last line of a script run that wrote and checked the patched copy.
const DONE_LINE: &str = "patched copy: OK";

/// How far a running preparation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PrepareStep {
    /// The script started and looks for the game.
    Starting,
    /// The script found the game in a Steam library.
    Found,
    /// The script reads the official game executable and writes the patched copy.
    Preparing,
}

/// The preparation state the page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum PrepareView {
    /// No preparation ran in this launch.
    Idle,
    /// The patch script runs.
    Running {
        /// How far it is.
        step: PrepareStep,
        /// The last line the script printed.
        line: String,
    },
    /// The patched copy is written and checked; Play works.
    Done,
    /// The preparation failed.
    Failed {
        /// The script's error text, or why the script did not run.
        error: String,
    },
}

/// The game could not be prepared.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// The launcher prepares the game on Windows only.
    #[error(
        "this launcher prepares the game on Windows only; on other systems make the patched \
         {PATCHED_EXE_NAME} with scripts/patch-client.py"
    )]
    NotWindows,
    /// The script file could not be written to the temporary folder.
    #[error("could not write the patch script {}: {source}", .path.display())]
    Script {
        /// The script file.
        path: PathBuf,
        /// The write error.
        #[source]
        source: std::io::Error,
    },
    /// Windows PowerShell could not be started, or its end could not be read.
    #[error("could not run Windows PowerShell: {source}")]
    Start {
        /// The start error.
        #[source]
        source: std::io::Error,
    },
    /// The script stopped with this error text.
    #[error("{0}")]
    Failed(String),
    /// The script ended without a result and without an error text.
    #[error("the patch script stopped without a result")]
    Stopped,
    /// The script reported success, but the patched copy is not where it should be.
    #[error("the patch script ended, but the patched {PATCHED_EXE_NAME} was not found")]
    NoCopy,
}

/// What the lines of one script run say so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptOutput {
    /// The game's `Bin64` folder: the one given to the script, or the one it found.
    folder: Option<PathBuf>,
    step: PrepareStep,
    /// Whether the script printed [`DONE_LINE`].
    done: bool,
    /// The last error text the script printed.
    error: Option<String>,
}

impl ScriptOutput {
    /// The state before the first line. `bin64` is the folder given to the script, if any.
    pub fn new(bin64: Option<&Path>) -> Self {
        Self {
            folder: bin64.map(Path::to_path_buf),
            step: PrepareStep::Starting,
            done: false,
            error: None,
        }
    }

    /// Takes one line of the script's output. Returns the step to show with it, or `None` for
    /// an empty line.
    pub fn take_line(&mut self, line: &str) -> Option<PrepareStep> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        if let Some(folder) = line.strip_prefix(FOUND_PREFIX) {
            self.folder = Some(PathBuf::from(folder));
            self.step = PrepareStep::Found;
        } else if line.starts_with(READING_PREFIX) {
            self.step = PrepareStep::Preparing;
        } else if let Some(error) = line.strip_prefix(ERROR_PREFIX) {
            self.error = Some(error.to_owned());
        } else if line == DONE_LINE {
            self.done = true;
        }
        Some(self.step)
    }

    /// The result of the run: the patched copy, or why there is none. `success` is whether the
    /// script's process ended well, and `errors` is what it wrote to standard error.
    ///
    /// # Errors
    /// The script's own error text when it printed one, else its standard error, else
    /// [`PrepareError::Stopped`]; [`PrepareError::NoCopy`] when it reported success and the
    /// patched copy is not in the game folder.
    pub fn finish(self, success: bool, errors: &str) -> Result<PathBuf, PrepareError> {
        if self.done && success {
            return self
                .folder
                .map(|folder| folder.join(PATCHED_EXE_NAME))
                .filter(|exe| exe.is_file())
                .ok_or(PrepareError::NoCopy);
        }
        let errors = errors.trim();
        match self.error {
            Some(error) => Err(PrepareError::Failed(error)),
            None if errors.is_empty() => Err(PrepareError::Stopped),
            None => Err(PrepareError::Failed(errors.to_owned())),
        }
    }
}

/// Windows PowerShell under the Windows folder, else by name.
#[cfg(windows)]
fn powershell_program() -> PathBuf {
    std::env::var_os(SYSTEM_ROOT_ENV)
        .map(|root| {
            POWERSHELL_PATH
                .iter()
                .fold(PathBuf::from(root), |path, part| path.join(part))
        })
        .filter(|program| program.is_file())
        .unwrap_or_else(|| PathBuf::from(POWERSHELL_PROGRAM))
}

/// Runs the script file `script` and reads its output to the end.
#[cfg(windows)]
fn run_script(
    script: &Path,
    bin64: Option<&Path>,
    progress: &mut impl FnMut(PrepareStep, &str),
) -> Result<PathBuf, PrepareError> {
    use std::io::{BufRead, BufReader, Read};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut command = Command::new(powershell_program());
    command.args(POWERSHELL_ARGUMENTS).arg(script);
    if let Some(folder) = bin64 {
        command.arg(BIN64_ARGUMENT).arg(folder);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|source| PrepareError::Start { source })?;

    // Standard error is read on its own thread, so a script that writes much there cannot block.
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let mut output = ScriptOutput::new(bin64);
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            // PowerShell writes in the console code page, so a line may not be UTF-8.
            match reader.read_until(LINE_END, &mut bytes) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim();
            if let Some(step) = output.take_line(line) {
                progress(step, line);
            }
        }
    }
    let status = child
        .wait()
        .map_err(|source| PrepareError::Start { source })?;
    let errors = errors.join().unwrap_or_default();
    output.finish(status.success(), &errors)
}

/// Makes the patched game copy with the built-in patch script and returns its path. `bin64` is
/// the game's `Bin64` folder; with `None` the script looks for the game in the Steam libraries.
/// `progress` gets each line the script prints, with the step it belongs to. This call blocks
/// until the script ends (some seconds), so run it off the window thread.
///
/// # Errors
/// The script could not be written or started, or it stopped with an error
/// ([`ScriptOutput::finish`]).
#[cfg(windows)]
pub fn run(
    bin64: Option<&Path>,
    mut progress: impl FnMut(PrepareStep, &str),
) -> Result<PathBuf, PrepareError> {
    let script = std::env::temp_dir().join(format!(
        "{SCRIPT_FILE_START}{}{SCRIPT_FILE_END}",
        std::process::id()
    ));
    std::fs::write(&script, PATCH_SCRIPT).map_err(|source| PrepareError::Script {
        path: script.clone(),
        source,
    })?;
    let result = run_script(&script, bin64, &mut progress);
    // The script file is only needed for the run; a file that stays is harmless.
    let _ = std::fs::remove_file(&script);
    result
}

/// The launcher cannot prepare the game on this system.
///
/// # Errors
/// Always [`PrepareError::NotWindows`].
#[cfg(not(windows))]
pub fn run(
    _bin64: Option<&Path>,
    _progress: impl FnMut(PrepareStep, &str),
) -> Result<PathBuf, PrepareError> {
    Err(PrepareError::NotWindows)
}

/// The preparation state of the running launcher.
pub struct PrepareState {
    view: Mutex<PrepareView>,
}

impl Default for PrepareState {
    fn default() -> Self {
        Self {
            view: Mutex::new(PrepareView::Idle),
        }
    }
}

impl PrepareState {
    /// The state the page shows now.
    pub fn view(&self) -> PrepareView {
        self.view
            .lock()
            .map(|view| view.clone())
            .unwrap_or(PrepareView::Idle)
    }

    /// Sets the state and tells the page.
    pub fn show(&self, app: &AppHandle, view: PrepareView) {
        if let Ok(mut shown) = self.view.lock() {
            shown.clone_from(&view);
        }
        // A closed window has nobody to tell.
        let _ = app.emit(PREPARE_EVENT, view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `lines` to a new [`ScriptOutput`] and returns it with the steps shown.
    fn read(bin64: Option<&Path>, lines: &[&str]) -> (ScriptOutput, Vec<PrepareStep>) {
        let mut output = ScriptOutput::new(bin64);
        let steps = lines
            .iter()
            .filter_map(|line| output.take_line(line))
            .collect();
        (output, steps)
    }

    #[test]
    fn the_script_lines_drive_the_steps() {
        let dir = tempfile::tempdir().expect("dir");
        let patched = dir.path().join(PATCHED_EXE_NAME);
        std::fs::write(&patched, b"patched").expect("patched exe");
        let found = format!("found the game folder: {}", dir.path().display());
        let (output, steps) = read(
            None,
            &[
                found.as_str(),
                "",
                "reading C:\\Games\\NewWorld.exe (not changed)\r\n",
                "searching 100 bytes for the patch sites...",
                "patched copy: OK",
            ],
        );
        assert_eq!(
            steps,
            [
                PrepareStep::Found,
                PrepareStep::Preparing,
                PrepareStep::Preparing,
                PrepareStep::Preparing,
            ],
            "the empty line shows nothing"
        );
        assert_eq!(output.finish(true, "").expect("patched copy"), patched);
    }

    #[test]
    fn a_given_folder_needs_no_found_line() {
        let dir = tempfile::tempdir().expect("dir");
        let (output, steps) = read(
            Some(dir.path()),
            &["reading NewWorld.exe (not changed)", "patched copy: OK"],
        );
        assert_eq!(steps, [PrepareStep::Preparing, PrepareStep::Preparing]);
        assert!(
            matches!(output.finish(true, ""), Err(PrepareError::NoCopy)),
            "success without the file is still a failure"
        );
    }

    #[test]
    fn the_error_text_of_the_script_is_the_failure() {
        let (output, steps) = read(None, &["error: not found: C:\\x\\NewWorld.exe"]);
        assert_eq!(steps, [PrepareStep::Starting]);
        assert_eq!(
            output
                .finish(false, "ignored")
                .expect_err("failure")
                .to_string(),
            "not found: C:\\x\\NewWorld.exe"
        );

        let (output, _) = read(None, &[]);
        assert_eq!(
            output
                .finish(false, " PowerShell said no \r\n")
                .expect_err("failure")
                .to_string(),
            "PowerShell said no"
        );

        let (output, _) = read(None, &["patched copy: OK"]);
        assert!(
            matches!(output.finish(false, ""), Err(PrepareError::Stopped)),
            "a failed process is never a success"
        );
    }

    #[test]
    fn the_view_names_its_state_and_step() {
        assert_eq!(
            serde_json::to_value(PrepareView::Running {
                step: PrepareStep::Found,
                line: "found".to_owned(),
            })
            .expect("json"),
            serde_json::json!({ "state": "running", "step": "found", "line": "found" })
        );
        assert_eq!(
            serde_json::to_value(PrepareView::Failed {
                error: "no".to_owned(),
            })
            .expect("json"),
            serde_json::json!({ "state": "failed", "error": "no" })
        );
        assert_eq!(PrepareState::default().view(), PrepareView::Idle);
    }

    #[cfg(not(windows))]
    #[test]
    fn only_windows_prepares_the_game() {
        assert!(matches!(
            run(None, |_, _| {}),
            Err(PrepareError::NotWindows)
        ));
    }
}
