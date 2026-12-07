// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: which emote a line of the emote chat channel names. The retail client sends an emote
//! as a chat line of channel 6 (1291) that holds the emote's `ChatBoxText` filled in
//! (`{playerName} waves`), and nothing else: no input record and no other call names it
//! (`1565680885385138217_Emotes`, 145 emotes). The retail server started the emote's sequence
//! 31 to 52 ms after each line, so it reads the emote from the line. Retail read it in every
//! client language (298 of 302 remote lines in 66 ledgers: en-us, de-de, es-mx, pl-pl, fr-fr,
//! es-es, it-it; `reports/recordings/emotes.md`): the English text comes from the content
//! bundle, the other languages' from the emote text file ([`EmoteTexts`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::bundle::english;
use crate::generated::Tables;
use crate::layout::{ContentLayout, EMOTE_TEXTS, write_atomic};

/// The localization file of the emote texts in each language's pak folder
/// (`localization/<language>/`).
pub const EMOTE_TEXT_FILE: &str = "javelindata_emotedefinitions.loc.xml";
/// The pak folder of the localization files.
pub const LOCALIZATION_FOLDER: &str = "localization/";
/// The language the content bundle holds.
pub const BUNDLE_LANGUAGE: &str = "en-us";

/// Why the emote text file cannot be read or written.
#[derive(Debug, thiserror::Error)]
pub enum EmoteTextError {
    /// The file cannot be read or written.
    #[error("emote text file {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// The file is not the texts' JSON.
    #[error("emote text file {path}: {source}")]
    Json {
        /// The file.
        path: PathBuf,
        /// Why.
        source: serde_json::Error,
    },
}

/// The emote texts of the client languages besides the bundle's (`content-tool emote-texts`):
/// by language (`de-de`), the [`EMOTE_TEXT_FILE`] text by localization key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteTexts {
    /// By language, text by key.
    pub languages: BTreeMap<String, BTreeMap<String, String>>,
}

impl EmoteTexts {
    /// The language of the pak path of an [`EMOTE_TEXT_FILE`] (`localization/de-de/...`), when
    /// it is one besides the bundle's.
    pub fn language_of(path: &str) -> Option<&str> {
        let language = path
            .strip_prefix(LOCALIZATION_FOLDER)?
            .strip_suffix(EMOTE_TEXT_FILE)?
            .strip_suffix('/')?;
        (!language.is_empty() && !language.contains('/') && language != BUNDLE_LANGUAGE)
            .then_some(language)
    }

    /// Texts over all languages.
    pub fn len(&self) -> usize {
        self.languages.values().map(BTreeMap::len).sum()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Writes the file to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`EmoteTextError`] when the file cannot be written.
    pub fn write(&self, path: &Path) -> Result<(), EmoteTextError> {
        let text = serde_json::to_string(self).map_err(|source| EmoteTextError::Json {
            path: path.to_path_buf(),
            source,
        })?;
        write_atomic(path, text.as_bytes()).map_err(|source| EmoteTextError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// The file of `layout`.
    ///
    /// # Errors
    ///
    /// Returns [`EmoteTextError`] when the file cannot be read or is not the texts.
    pub fn load(layout: &ContentLayout) -> Result<Self, EmoteTextError> {
        let path = layout.file(EMOTE_TEXTS);
        let text = std::fs::read_to_string(&path).map_err(|source| EmoteTextError::Io {
            path: path.clone(),
            source,
        })?;
        serde_json::from_str(&text).map_err(|source| EmoteTextError::Json { path, source })
    }
}

/// The forms of an emote's text for the other genders (`emote_chestpound_SHE`).
const GENDER_SUFFIXES: [&str; 3] = ["", "_SHE", "_THEY"];
/// Characters a line may end with besides the text (the client adds a full stop).
const LINE_ENDS: [char; 3] = ['.', '!', ' '];

/// One text form of one emote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EmoteLine {
    /// The emote's `UniqueTagID`.
    emote: String,
    /// The lowercase text around its parameters (`{playerName}`): one more than parameters.
    pieces: Vec<String>,
}

impl EmoteLine {
    fn of(emote: &str, text: &str) -> Self {
        let text = text.trim().trim_end_matches(LINE_ENDS).to_lowercase();
        let mut pieces = Vec::new();
        let mut rest = text.as_str();
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                break;
            };
            pieces.push(rest[..open].to_owned());
            rest = &rest[open + close + 1..];
        }
        pieces.push(rest.to_owned());
        Self {
            emote: emote.to_owned(),
            pieces,
        }
    }

    /// The length of the text this form matches in `line` (lowercase, ends trimmed), when it
    /// does: each parameter stands for at least one character.
    fn matches(&self, line: &str) -> Option<usize> {
        let (first, rest) = self.pieces.split_first()?;
        let Some((last, middle)) = rest.split_last() else {
            return (line == first).then_some(first.len());
        };
        let end = line.len().checked_sub(last.len())?;
        if !line.starts_with(first.as_str()) || !line.ends_with(last.as_str()) {
            return None;
        }
        let mut at = first.len();
        for piece in middle {
            let found = line.get(at..end)?.find(piece.as_str())?;
            if found == 0 {
                return None;
            }
            at += found + piece.len();
        }
        (end > at).then(|| self.pieces.iter().map(String::len).sum())
    }
}

/// The text forms of the enabled emotes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EmoteLines {
    lines: Vec<EmoteLine>,
}

impl EmoteLines {
    /// The English text forms of the enabled emotes of `tables` (`EmoteData` `ChatBoxText`,
    /// with its gender forms), from `text`.
    pub fn of(tables: &Tables, text: &BTreeMap<String, String>) -> Self {
        Self::of_languages(tables, text, &EmoteTexts::default())
    }

    /// As [`EmoteLines::of`], with the forms of every language of `others` after the English
    /// one of each text.
    pub fn of_languages(
        tables: &Tables,
        text: &BTreeMap<String, String>,
        others: &EmoteTexts,
    ) -> Self {
        let languages: Vec<&BTreeMap<String, String>> =
            std::iter::once(text).chain(others.languages.values()).collect();
        let languages = &languages;
        Self::of_texts(
            tables
                .emote_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| row.is_enabled != 0)
                .flat_map(|row| {
                    GENDER_SUFFIXES.iter().flat_map(move |suffix| {
                        let key = format!("{}{suffix}", row.chat_box_text);
                        languages.iter().filter_map(move |language| {
                            english(language, &key)
                                .map(|text| (row.unique_tag_id.clone(), text.to_owned()))
                        })
                    })
                }),
        )
    }

    /// The forms `texts` (emote, text), in the table's order; a form its emote already has is
    /// left out.
    pub fn of_texts(texts: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut seen = BTreeSet::new();
        Self {
            lines: texts
                .into_iter()
                .filter(|(_, text)| text.contains('{'))
                .map(|(emote, text)| EmoteLine::of(&emote, &text))
                .filter(|line| seen.insert((line.emote.clone(), line.pieces.clone())))
                .collect(),
        }
    }

    /// The emote whose text `line` is: the form with the most text that matches, the first in
    /// the table's order of equal ones (`{playerName} gives the thumbs up` is the text of
    /// `Emote_2ThumbsUp` and of `Emote_ThumbsUp`).
    pub fn emote(&self, line: &str) -> Option<&str> {
        let line = line.trim().trim_end_matches(LINE_ENDS).to_lowercase();
        let mut best: Option<(usize, &str)> = None;
        for form in &self.lines {
            if let Some(length) = form.matches(&line)
                && best.is_none_or(|(most, _)| length > most)
            {
                best = Some((length, form.emote.as_str()));
            }
        }
        best.map(|(_, emote)| emote)
    }

    /// The number of text forms.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> EmoteLines {
        EmoteLines::of_texts(
            [
                ("Emote_Sit", "{playerName} sits"),
                ("Emote_2ThumbsUp", "{playerName} gives the thumbs up"),
                ("Emote_ThumbsUp", "{playerName} gives the thumbs up"),
                ("Emote_ThumbsDown", "{playerName} gives the thumbs down"),
                ("Emote_Wave", "{playerName} waves"),
                ("Emote_DiceRoll", "{playerName} rolls a {diceResult}"),
                ("Emote_ChestPound", "{playerName} pounds her chest in a display of dominance"),
                ("Emote_Flex1", "No parameter"),
            ]
            .map(|(emote, text)| (emote.to_owned(), text.to_owned())),
        )
    }

    #[test]
    fn a_filled_in_line_names_its_emote() {
        let lines = lines();
        assert_eq!(lines.len(), 7, "a text without a parameter is no line");
        assert_eq!(lines.emote("Ayla waves."), Some("Emote_Wave"));
        assert_eq!(lines.emote("Ayla Two waves"), Some("Emote_Wave"));
        assert_eq!(lines.emote("AYLA SITS."), Some("Emote_Sit"));
        assert_eq!(lines.emote("Ayla rolls a 17."), Some("Emote_DiceRoll"));
        assert_eq!(
            lines.emote("Ayla pounds her chest in a display of dominance."),
            Some("Emote_ChestPound")
        );
        assert_eq!(lines.emote("Ayla gives the thumbs down"), Some("Emote_ThumbsDown"));
        // Equal texts: the first in the table's order.
        assert_eq!(lines.emote("Ayla gives the thumbs up."), Some("Emote_2ThumbsUp"));
    }

    #[test]
    fn a_line_of_another_client_language_names_its_emote() {
        // The client's en-us, de-de, fr-fr, pl-pl, es-es and pt-br texts of these emotes.
        let lines = EmoteLines::of_texts(
            [
                ("Emote_Sit", "{playerName} sits"),
                ("Emote_Sit", "{playerName} sitzt."),
                ("Emote_Sit", "{playerName} sits"),
                ("Emote_2ThumbsUp", "{playerName} señala con el pulgar hacia arriba"),
                ("Emote_ThumbsUp", "{playerName} da el visto bueno"),
                ("Emote_Wave", "{playerName} waves"),
                ("Emote_Wave", "{playerName} winkt."),
                ("Emote_Wave", "{playerName} fait signe de la main."),
                ("Emote_Wave", "{playerName} macha"),
                ("Emote_Wave", "{playerName} acena"),
            ]
            .map(|(emote, text)| (emote.to_owned(), text.to_owned())),
        );
        assert_eq!(lines.len(), 9, "the same form twice is kept once");
        assert_eq!(lines.emote("Ayla winkt."), Some("Emote_Wave"));
        assert_eq!(lines.emote("Ayla fait signe de la main."), Some("Emote_Wave"));
        assert_eq!(lines.emote("Łucja macha"), Some("Emote_Wave"));
        assert_eq!(lines.emote("ÉLODIE ACENA"), Some("Emote_Wave"));
        assert_eq!(lines.emote("Ayla sitzt."), Some("Emote_Sit"));
        assert_eq!(
            lines.emote("Ayla señala con el pulgar hacia arriba"),
            Some("Emote_2ThumbsUp")
        );
        assert_eq!(lines.emote("Ayla da el visto bueno"), Some("Emote_ThumbsUp"));
        assert_eq!(lines.emote("Ayla winkt nicht"), None);
    }

    #[test]
    fn the_emote_text_file_keeps_the_languages_besides_english() {
        assert_eq!(
            EmoteTexts::language_of("localization/de-de/javelindata_emotedefinitions.loc.xml"),
            Some("de-de")
        );
        assert_eq!(
            EmoteTexts::language_of("localization/en-us/javelindata_emotedefinitions.loc.xml"),
            None,
            "the bundle holds English"
        );
        assert_eq!(
            EmoteTexts::language_of("localization/de-de/javelindata_ui.loc.xml"),
            None
        );
        let dir = tempfile::tempdir().expect("dir");
        let layout = ContentLayout::new(dir.path(), "1");
        let mut texts = EmoteTexts::default();
        texts
            .languages
            .entry("pl-pl".to_owned())
            .or_default()
            .insert("emote_wave".to_owned(), "{playerName} macha".to_owned());
        texts.write(&layout.file(EMOTE_TEXTS)).expect("write");
        let read = EmoteTexts::load(&layout).expect("load");
        assert_eq!(read, texts);
        assert_eq!(read.len(), 1);
    }

    #[test]
    fn a_line_of_other_text_names_none() {
        let lines = lines();
        assert_eq!(lines.emote("waves"), None, "the name is needed");
        assert_eq!(lines.emote("Ayla waves at the crowd"), None);
        assert_eq!(lines.emote("Ayla rolls a "), None);
        assert_eq!(lines.emote(""), None);
    }
}
