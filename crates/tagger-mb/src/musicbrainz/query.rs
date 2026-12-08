//! Building MusicBrainz search queries (Lucene syntax) from plain values, so a title such
//! as `AC/DC: Live (1992)` or `Rock AND Roll` is searched for as text, never read as
//! query syntax.

use std::fmt;

/// What to look for in a release search. The title and artist must match; the other
/// fields only raise a release's score, so a bonus-track edition with a different track
/// count is still found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseQuery {
    /// The release title.
    pub title: Option<String>,
    /// The credited release artist.
    pub artist: Option<String>,
    /// The number of tracks over all media.
    pub tracks: Option<u32>,
    /// The barcode.
    pub barcode: Option<String>,
    /// The catalogue number.
    pub catalog_number: Option<String>,
}

impl ReleaseQuery {
    /// Whether the query has nothing to search for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.to_string().is_empty()
    }
}

/// The Lucene query MusicBrainz is sent.
impl fmt::Display for ReleaseQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let required = [("release", &self.title), ("artist", &self.artist)];
        let optional = [("barcode", &self.barcode), ("catno", &self.catalog_number)];
        let mut first = true;
        let mut term = |f: &mut fmt::Formatter<'_>, join: &str, field: &str, text: &str| {
            let sep = if first { "" } else { join };
            first = false;
            write!(f, "{sep}{field}:({text})")
        };
        for (field, value) in required {
            if let Some(text) = value.as_deref().map(escape).filter(|t| !t.is_empty()) {
                term(f, " AND ", field, &text)?;
            }
        }
        if let Some(tracks) = self.tracks {
            term(f, " ", "tracks", &tracks.to_string())?;
        }
        for (field, value) in optional {
            if let Some(text) = value.as_deref().map(escape).filter(|t| !t.is_empty()) {
                term(f, " ", field, &text)?;
            }
        }
        Ok(())
    }
}

/// `text` as words Lucene matches literally: special characters are escaped with a
/// backslash, and the text is lower-cased so `AND`, `OR` and `NOT` are words, not
/// operators. MusicBrainz search ignores case anyway.
#[must_use]
pub fn escape(text: &str) -> String {
    const SPECIAL: &[char] = &[
        '+', '-', '&', '|', '!', '(', ')', '{', '}', '[', ']', '^', '"', '~', '*', '?', ':', '\\',
        '/',
    ];
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for c in word.chars().flat_map(char::to_lowercase) {
            if SPECIAL.contains(&c) {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_syntax_and_operators() {
        assert_eq!(escape("AC/DC"), r"ac\/dc");
        assert_eq!(escape("Rock AND Roll"), "rock and roll");
        assert_eq!(
            escape(r#"What? "Live" (1992) [x] a:b \ ~*"#),
            r#"what\? \"live\" \(1992\) \[x\] a\:b \\ \~\*"#
        );
        assert_eq!(escape("  spaced\tout \n "), "spaced out");
        assert_eq!(escape("Sigur Rós"), "sigur rós");
    }

    #[test]
    fn title_and_artist_required_rest_optional() {
        let query = ReleaseQuery {
            title: Some("Back in Black".into()),
            artist: Some("AC/DC".into()),
            tracks: Some(10),
            barcode: Some("696998020726".into()),
            catalog_number: Some("EK 80207".into()),
        };
        assert_eq!(
            query.to_string(),
            r"release:(back in black) AND artist:(ac\/dc) tracks:(10) barcode:(696998020726) catno:(ek 80207)"
        );
    }

    #[test]
    fn missing_and_blank_fields_are_left_out() {
        let query = ReleaseQuery {
            title: Some("   ".into()),
            artist: Some("Björk".into()),
            ..ReleaseQuery::default()
        };
        assert_eq!(query.to_string(), "artist:(björk)");
        assert!(ReleaseQuery::default().is_empty());
        let barcode_only = ReleaseQuery {
            barcode: Some("123".into()),
            ..ReleaseQuery::default()
        };
        assert_eq!(barcode_only.to_string(), "barcode:(123)");
    }
}
