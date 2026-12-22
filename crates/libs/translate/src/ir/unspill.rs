//! Port of `ir/input/unspill-lazy.ts`: reads the spilled texts a target has to
//! look into.

use floway_json::{Text, UnspillError, Unspiller};
use floway_platform::FileStore;

use super::input::{ClientItem, DocumentPartContent, DocumentSource, Media, Part, ToolOutput};
use crate::compose::Piece;
use crate::shared::data_url::needs_unspill;

/// The texts a target looks into.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Unspill {
    /// Data URLs whose bytes are not the ones in the file.
    pub data_urls: bool,
    pub tool_results: bool,
}

pub(crate) fn unspill(pieces: &mut [Piece], files: &FileStore, targets: Unspill) -> Result<(), UnspillError> {
    let mut unspiller = Unspiller::new(files);
    for piece in pieces {
        let Piece::Client(items) = piece else { continue };
        for item in items {
            match item {
                ClientItem::User(parts) => unspill_parts(parts, targets.data_urls, &mut unspiller)?,
                ClientItem::ToolResult(result) => match &mut result.output {
                    ToolOutput::Text(text) if targets.tool_results => unspill_text(text, &mut unspiller)?,
                    ToolOutput::Text(_) => {}
                    ToolOutput::Parts(parts) => {
                        unspill_parts(parts, targets.data_urls, &mut unspiller)?;
                        for part in parts {
                            if let (Part::Text(text), true) = (part, targets.tool_results) {
                                unspill_text(text, &mut unspiller)?;
                            }
                        }
                    }
                },
                ClientItem::Instruction(_) | ClientItem::System { .. } => {}
            }
        }
    }
    Ok(())
}

fn unspill_text(text: &mut Text, unspiller: &mut Unspiller<'_>) -> Result<(), UnspillError> {
    if matches!(text, Text::Lazy(_)) {
        *text = Text::Inline(unspiller.text(text)?);
    }
    Ok(())
}

fn unspill_parts(parts: &mut [Part], data_urls: bool, unspiller: &mut Unspiller<'_>) -> Result<(), UnspillError> {
    if !data_urls {
        return Ok(());
    }
    let mut unspill_media = |media: &mut Media| match media {
        Media::Url { url: text, .. } | Media::Data(text) if needs_unspill(text) => unspill_text(text, unspiller),
        _ => Ok(()),
    };
    for part in parts {
        match part {
            Part::Image { image: media, .. } | Part::File { file: media, .. } => unspill_media(media)?,
            Part::Document(document) => match &mut document.source {
                DocumentSource::Media(media) => unspill_media(media)?,
                DocumentSource::Content(parts) => {
                    for part in parts {
                        if let DocumentPartContent::Image { image, .. } = &mut part.content {
                            unspill_media(image)?;
                        }
                    }
                }
                DocumentSource::Text { .. } => {}
            },
            Part::Text(_) | Part::Audio { .. } => {}
        }
    }
    Ok(())
}
