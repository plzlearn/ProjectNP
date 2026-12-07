// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: the commit the sim is built from, for `!stats` (`SIM_GIT_HASH`; `unknown` without
//! git). A build may also name its number in `UNDYING_BUILD`.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    let hash = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=SIM_GIT_HASH={hash}");
    // A commit moves HEAD's log; a checkout moves HEAD.
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    println!("cargo:rerun-if-env-changed=UNDYING_BUILD");
}
