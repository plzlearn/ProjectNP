// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying(T259): the GM command `!mark`: a game master stands at a place and marks it for a
//! table (spawn points, quest spots, gather nodes, ...). Each mark is one JSON line in
//! `<[marks] folder>/<table>.jsonl`: the table, the label, the place, the facing, the level,
//! the territories (zone) the player stands in, the game master and the time.
//!
//! - `!mark <table> <label...>`: appends a mark (table: letters, digits, `_` and `-`, at most
//!   40, any case read as lower case);
//! - `!mark undo`: removes this game master's newest mark of any table;
//! - `!mark list`: the tables and their mark counts.
//!
//! Without `[marks] folder` the command answers that marks are off and writes nothing.

use std::io::Write;
use std::path::Path;

use bevy_ecs::entity::Entity;
use serde::{Deserialize, Serialize};

use super::super::{Body, Player, SimWorld};
use super::{Command, NOT_HERE};

/// The answer when the config names no mark folder.
pub(super) const MARKS_OFF: &str = "Marks are off: set [marks] folder in the sim config.";
/// The answer to `!mark undo` with no mark of this game master.
const NOTHING_TO_UNDO: &str = "No mark of yours to undo.";
/// The answer to `!mark list` with no mark file.
const NO_MARKS: &str = "No marks yet.";
/// The longest table name.
const TABLE_MAX: usize = 40;
/// The extension of a table file.
const EXTENSION: &str = "jsonl";
const UNDO: &str = "undo";
const LIST: &str = "list";

/// What `!mark` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MarkCommand {
    /// A mark of `label` for `table`.
    Add { table: String, label: String },
    /// The game master's newest mark goes.
    Undo,
    /// The tables and their counts.
    List,
}

/// One mark: one line of a table file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Mark {
    pub table: String,
    pub label: String,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// Where the game master faced, degrees (`None`: not known yet).
    pub yaw_deg: Option<f32>,
    /// The level folder (`newworld_vitaeeterna`).
    pub level: String,
    /// The territories the game master stood in.
    pub territories: Vec<u16>,
    /// The game master's character name.
    pub gm: String,
    /// Unix time, ms.
    pub unix_ms: u64,
}

/// Whether `table` names a table file.
fn table_name_ok(table: &str) -> bool {
    !table.is_empty()
        && table.len() <= TABLE_MAX
        && table
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !table.eq_ignore_ascii_case(UNDO)
        && !table.eq_ignore_ascii_case(LIST)
}

/// The `!mark` command of the words after `!mark`.
pub(super) fn read(words: &[&str]) -> Option<Command> {
    let command = match words {
        [word] if word.eq_ignore_ascii_case(UNDO) => MarkCommand::Undo,
        [word] if word.eq_ignore_ascii_case(LIST) => MarkCommand::List,
        [table, label @ ..] if !label.is_empty() && table_name_ok(table) => MarkCommand::Add {
            table: table.to_ascii_lowercase(),
            label: label.join(" "),
        },
        _ => return None,
    };
    Some(Command::Mark(command))
}

/// The file of `table` in `folder`.
fn table_file(folder: &Path, table: &str) -> std::path::PathBuf {
    folder.join(format!("{table}.{EXTENSION}"))
}

/// Appends `mark` to its table file (the folder is made when missing); the table's mark count.
pub(super) fn append(folder: &Path, mark: &Mark) -> std::io::Result<usize> {
    std::fs::create_dir_all(folder)?;
    let path = table_file(folder, &mark.table);
    let mut line = serde_json::to_string(mark).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(std::fs::read_to_string(&path)?.lines().count())
}

/// The table files of `folder`, by table name.
fn table_files(folder: &Path) -> std::io::Result<Vec<(String, std::path::PathBuf)>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some(EXTENSION)
            && let Some(table) = path.file_stem().and_then(|stem| stem.to_str())
        {
            files.push((table.to_owned(), path.clone()));
        }
    }
    files.sort();
    Ok(files)
}

/// Removes the newest mark of game master `gm` (any table): that mark, or `None`.
pub(super) fn undo(folder: &Path, gm: &str) -> std::io::Result<Option<Mark>> {
    let mut newest: Option<(u64, std::path::PathBuf, usize, Mark)> = None;
    for (_, path) in table_files(folder)? {
        let text = std::fs::read_to_string(&path)?;
        for (index, line) in text.lines().enumerate() {
            let Ok(mark) = serde_json::from_str::<Mark>(line) else {
                continue;
            };
            if mark.gm.eq_ignore_ascii_case(gm)
                && newest
                    .as_ref()
                    .is_none_or(|(unix_ms, ..)| mark.unix_ms >= *unix_ms)
            {
                newest = Some((mark.unix_ms, path.clone(), index, mark));
            }
        }
    }
    let Some((_, path, index, mark)) = newest else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path)?;
    let kept: String = text
        .lines()
        .enumerate()
        .filter(|(at, _)| *at != index)
        .map(|(_, line)| format!("{line}\n"))
        .collect();
    let temporary = path.with_extension(format!("{EXTENSION}.tmp"));
    std::fs::write(&temporary, kept)?;
    std::fs::rename(&temporary, &path)?;
    Ok(Some(mark))
}

/// The tables of `folder` and their mark counts.
pub(super) fn list(folder: &Path) -> std::io::Result<Vec<(String, usize)>> {
    table_files(folder)?
        .into_iter()
        .map(|(table, path)| {
            let count = std::fs::read_to_string(&path)?
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            Ok((table, count))
        })
        .collect()
}

impl SimWorld {
    /// Runs `!mark` for game master `sender`.
    pub(super) fn gm_mark(&mut self, sender: Entity, command: MarkCommand) -> Vec<String> {
        let Some(folder) = self.settings.mark_folder else {
            return vec![MARKS_OFF.to_owned()];
        };
        let Some((gm, yaw, territories)) = self
            .world
            .get::<Player>(sender)
            .map(|player| (player.name.clone(), player.facing, player.territories.clone()))
        else {
            return vec![NOT_HERE.to_owned()];
        };
        match command {
            MarkCommand::Add { table, label } => {
                let Some(at) = self
                    .world
                    .get::<Body>(sender)
                    .map(|body| body.motion.position())
                else {
                    return vec![NOT_HERE.to_owned()];
                };
                let mark = Mark {
                    table,
                    label,
                    x: at.x,
                    y: at.y,
                    z: at.z,
                    yaw_deg: yaw.map(f32::to_degrees),
                    level: self.settings.level.folder.to_owned(),
                    territories,
                    gm,
                    unix_ms: self.unix_ms(),
                };
                match append(folder, &mark) {
                    Ok(count) => vec![format!(
                        "Marked {} #{count}: {} at {:.1} {:.1} {:.1}",
                        mark.table, mark.label, mark.x, mark.y, mark.z
                    )],
                    Err(error) => {
                        tracing::warn!(%error, folder = %folder.display(), "mark not written");
                        vec![format!("Mark not written: {error}")]
                    }
                }
            }
            MarkCommand::Undo => match undo(folder, &gm) {
                Ok(Some(mark)) => vec![format!("Removed from {}: {}", mark.table, mark.label)],
                Ok(None) => vec![NOTHING_TO_UNDO.to_owned()],
                Err(error) => vec![format!("Undo failed: {error}")],
            },
            MarkCommand::List => match list(folder) {
                Ok(tables) if tables.is_empty() => vec![NO_MARKS.to_owned()],
                Ok(tables) => tables
                    .into_iter()
                    .map(|(table, count)| format!("{table}: {count} marks"))
                    .collect(),
                Err(error) => vec![format!("List failed: {error}")],
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(table: &str, label: &str, gm: &str, unix_ms: u64) -> Mark {
        Mark {
            table: table.to_owned(),
            label: label.to_owned(),
            x: 100.0,
            y: 200.0,
            z: 30.0,
            yaw_deg: Some(90.0),
            level: "newworld_vitaeeterna".to_owned(),
            territories: vec![4],
            gm: gm.to_owned(),
            unix_ms,
        }
    }

    #[test]
    fn mark_reads_a_table_and_a_label_of_many_words_undo_and_list() {
        assert_eq!(
            read(&["Spawns", "boar", "den", "north"]),
            Some(Command::Mark(MarkCommand::Add {
                table: "spawns".to_owned(),
                label: "boar den north".to_owned(),
            }))
        );
        assert_eq!(read(&["UNDO"]), Some(Command::Mark(MarkCommand::Undo)));
        assert_eq!(read(&["list"]), Some(Command::Mark(MarkCommand::List)));
        assert_eq!(read(&["spawns"]), None, "a label is needed");
        assert_eq!(read(&["../etc", "x"]), None, "no path in a table name");
        assert_eq!(read(&["undo", "x"]), None, "undo is no table");
        assert_eq!(read(&[]), None);
    }

    #[test]
    fn marks_append_per_table_list_and_undo_takes_the_own_newest() {
        let dir = std::env::temp_dir().join(format!("sim-marks-{}", uuid::Uuid::new_v4()));
        let folder = dir.join("marks");
        assert_eq!(list(&folder).expect("list"), Vec::new(), "no folder yet");
        assert_eq!(append(&folder, &mark("spawns", "a", "Gm", 1)).expect("a"), 1);
        assert_eq!(append(&folder, &mark("spawns", "b", "Gm", 3)).expect("b"), 2);
        assert_eq!(append(&folder, &mark("nodes", "c", "Other", 5)).expect("c"), 1);
        assert_eq!(
            list(&folder).expect("list"),
            vec![("nodes".to_owned(), 1), ("spawns".to_owned(), 2)]
        );
        let line = std::fs::read_to_string(folder.join("spawns.jsonl")).expect("file");
        let first: Mark = serde_json::from_str(line.lines().next().expect("line")).expect("json");
        assert_eq!(first, mark("spawns", "a", "Gm", 1));
        let undone = undo(&folder, "gm").expect("undo").expect("a mark");
        assert_eq!(undone.label, "b", "the newest of this game master, not Other's");
        assert_eq!(
            list(&folder).expect("list"),
            vec![("nodes".to_owned(), 1), ("spawns".to_owned(), 1)]
        );
        assert_eq!(undo(&folder, "gm").expect("undo").map(|m| m.label), Some("a".to_owned()));
        assert_eq!(undo(&folder, "gm").expect("undo"), None);
        std::fs::remove_dir_all(&dir).expect("clean");
    }
}
