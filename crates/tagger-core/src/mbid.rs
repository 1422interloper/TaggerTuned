//! MusicBrainz identifiers.

use std::fmt;
use std::str::FromStr;

/// A MusicBrainz identifier (MBID): a UUID in its canonical lower-case, hyphenated form.
///
/// Implemented without a UUID crate: MBIDs only need validating and comparing, never
/// generating.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Mbid(String);

impl Mbid {
    /// The canonical text form, e.g. `5b11f4ce-a62d-471e-81fc-a69a8278c7da`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text isn't a UUID in 8-4-4-4-12 hexadecimal form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidMbid;

impl fmt::Display for InvalidMbid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected a MusicBrainz ID (8-4-4-4-12 hexadecimal digits)")
    }
}

impl std::error::Error for InvalidMbid {}

impl FromStr for Mbid {
    type Err = InvalidMbid;

    /// Parse an MBID, ignoring surrounding whitespace and letter case.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let groups: Vec<&str> = s.split('-').collect();
        let well_formed = groups.len() == 5
            && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, len)| {
                group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit())
            });
        if well_formed {
            Ok(Self(s.to_ascii_lowercase()))
        } else {
            Err(InvalidMbid)
        }
    }
}

impl fmt::Display for Mbid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_and_normalises() {
        let id: Mbid = " 5B11F4CE-A62D-471E-81FC-A69A8278C7DA ".parse().unwrap();
        assert_eq!(id.as_str(), "5b11f4ce-a62d-471e-81fc-a69a8278c7da");
    }

    #[test]
    fn rejects_malformed() {
        for s in [
            "",
            "5b11f4ce-a62d-471e-81fc",
            "5b11f4cea62d471e81fca69a8278c7da",
            "5b11f4ce-a62d-471e-81fc-a69a8278c7dz",
            "5b11f4ce-a62d-471e-81fc-a69a8278c7da-0",
        ] {
            assert_eq!(s.parse::<Mbid>(), Err(InvalidMbid), "{s:?}");
        }
    }
}
