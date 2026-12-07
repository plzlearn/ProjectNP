// SPDX-License-Identifier: AGPL-3.0-or-later
//! `content-tool emote-texts`: the emote text file ([`nw_content::emote_lines::EmoteTexts`])
//! from the game paks: the `javelindata_emotedefinitions.loc.xml` of every client language
//! besides English, so the sim reads an emote line in the sender's language.

use std::path::PathBuf;

use nw_content::emote_lines::{EMOTE_TEXT_FILE, EmoteTexts};
use nw_content::layout::{ContentLayout, EMOTE_TEXTS};
use nw_formats::loc::parse_loc_xml;

use crate::error::ToolError;
use crate::source::{GameSource, SourceError};

/// What `emote-texts` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoteTextsReport {
    /// The file.
    pub path: PathBuf,
    /// The languages in it.
    pub languages: usize,
    /// The texts over all languages.
    pub texts: usize,
}

/// Writes the emote text file of `layout` from `source`. The first text of a key is kept.
///
/// # Errors
///
/// Returns [`ToolError`] when the paks cannot be read, a text file does not parse, or the file
/// cannot be written.
pub fn build_emote_texts(
    source: &GameSource,
    layout: &ContentLayout,
) -> Result<EmoteTextsReport, ToolError> {
    let mut texts = EmoteTexts::default();
    source.for_each_entry(
        |path| path.ends_with(EMOTE_TEXT_FILE) && EmoteTexts::language_of(path).is_some(),
        |path, bytes| {
            let file = parse_loc_xml(&bytes).map_err(|source| SourceError::Loc {
                path: path.to_owned(),
                source,
            })?;
            if let Some(language) = EmoteTexts::language_of(path) {
                let language = texts.languages.entry(language.to_owned()).or_default();
                for (key, text) in file.entries {
                    language.entry(key).or_insert(text);
                }
            }
            Ok::<(), ToolError>(())
        },
    )?;
    let path = layout.file(EMOTE_TEXTS);
    texts.write(&path)?;
    Ok(EmoteTextsReport {
        path,
        languages: texts.languages.len(),
        texts: texts.len(),
    })
}
