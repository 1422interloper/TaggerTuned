//! JSON shapes shared by everything the core saves to disk (the undo journal, the
//! library cache).

use std::collections::BTreeMap;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::field::Field;
use crate::tags::TagSet;

/// A path as JSON: a string when it's valid UTF-8, otherwise its bytes in hex (Linux file
/// names are arbitrary bytes).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct EncodedPath {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path_hex: Option<String>,
}

impl EncodedPath {
    pub(crate) fn new(path: &Path) -> Self {
        match path.to_str() {
            Some(s) => Self {
                path: Some(s.to_owned()),
                path_hex: None,
            },
            None => Self {
                path: None,
                path_hex: Some(path.as_os_str().as_bytes().iter().fold(
                    String::new(),
                    |mut hex, b| {
                        use std::fmt::Write as _;
                        let _ = write!(hex, "{b:02x}");
                        hex
                    },
                )),
            },
        }
    }

    pub(crate) fn decode(self) -> Result<PathBuf, String> {
        if let Some(path) = self.path {
            return Ok(PathBuf::from(path));
        }
        let hex = self.path_hex.ok_or("record has no path")?;
        if hex.len() % 2 != 0 {
            return Err("odd-length path_hex".into());
        }
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .map_err(|e| format!("bad path_hex: {e}"))?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
}

pub(crate) fn encode_tags(tags: &TagSet) -> BTreeMap<String, Vec<String>> {
    tags.iter()
        .map(|(field, values)| (field.name().to_owned(), values.to_vec()))
        .collect()
}

pub(crate) fn decode_tags(tags: BTreeMap<String, Vec<String>>) -> Result<TagSet, String> {
    let mut set = TagSet::new();
    for (name, values) in tags {
        set.set(parse_field(&name)?, values);
    }
    Ok(set)
}

/// A field by canonical name, or by alias so saved data survives a field being renamed.
pub(crate) fn parse_field(name: &str) -> Result<Field, String> {
    Field::from_str(name)
        .ok()
        .or_else(|| Field::from_key(name))
        .ok_or_else(|| format!("unknown field {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_utf8_paths_survive() {
        let path = PathBuf::from(std::ffi::OsString::from_vec(
            b"/music/caf\xe9.flac".to_vec(),
        ));
        let encoded = EncodedPath::new(&path);
        assert_eq!(
            encoded.path_hex.as_deref(),
            Some("2f6d757369632f636166e92e666c6163")
        );
        assert_eq!(encoded.decode().unwrap(), path);
        assert_eq!(
            EncodedPath::new(Path::new("/a/b.flac")).decode().unwrap(),
            Path::new("/a/b.flac")
        );
    }
}
