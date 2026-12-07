//! Naming templates such as `%albumartist%/%album%/%track% %title%`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use super::sanitize::{self, MAX_NAME_BYTES, NameRules};
use crate::field::{Field, FieldKind};
use crate::store::FileTags;
use crate::tags::{CustomKey, TagKey};

/// A pattern that names files from their tags, or reads tags from their names.
///
/// `%name%` stands for a tag; `%%` for a literal `%`. A name is a canonical field
/// (`albumartist`), any key the field is read from (`tracknumber`, `TPE1`), one of the
/// original Tagger's names (`year`, `publishingdate`, `beatsperminute`, `publisher`), or
/// otherwise a custom tag (`description`, `QBZ:TID`). Names ignore case.
///
/// `/` separates folders. A template without one names files within their current
/// folder; one with folders gives a path from the library root. The file's extension is
/// never part of the template.
///
/// `%year%` is the year of `date`. Track and disc numbers and totals are written with two
/// digits (`01`), as the original Tagger did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    source: String,
    components: Vec<Vec<Segment>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Literal(String),
    Slot(Slot),
}

/// What a placeholder stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Slot {
    Key(TagKey),
    /// The year of `date`.
    Year,
}

impl Slot {
    /// The tag a value read for this slot goes to.
    pub(crate) fn key(&self) -> TagKey {
        match self {
            Slot::Key(key) => key.clone(),
            Slot::Year => TagKey::Field(Field::Date),
        }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Slot::Key(key) => key.fmt(f),
            Slot::Year => f.write_str("year"),
        }
    }
}

/// A template that can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TemplateError {
    /// No placeholder at all, so every file would get the same name.
    NoPlaceholder,
    /// A `%` with no closing `%`, at this byte offset.
    Unclosed(usize),
    /// A placeholder names nothing usable: not a field, and not a valid custom tag name.
    BadName {
        /// The name as written.
        name: String,
        /// Why it's refused.
        reason: String,
    },
    /// An empty folder level (`a//b`, or a leading or trailing `/`), or one that is just
    /// `.` or `..`.
    BadFolder,
    /// Two placeholders with nothing between them (`%artist%%title%`): reading a name
    /// can't tell where one ends. Only refused when reading.
    Adjacent(String, String),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlaceholder => f.write_str("the template has no %placeholder%"),
            Self::Unclosed(at) => write!(f, "the % at position {} is never closed", at + 1),
            Self::BadName { name, reason } => write!(f, "%{name}%: {reason}"),
            Self::BadFolder => f.write_str("the template has an empty, `.` or `..` folder"),
            Self::Adjacent(a, b) => write!(
                f,
                "%{a}% and %{b}% need text between them to be read from a file name"
            ),
        }
    }
}

impl std::error::Error for TemplateError {}

/// A file the template can't name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenderError {
    /// These placeholders have no value in the file.
    Missing(Vec<String>),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(names) => {
                let names: Vec<String> = names.iter().map(|n| format!("%{n}%")).collect();
                write!(f, "no value for {}", names.join(", "))
            }
        }
    }
}

impl std::error::Error for RenderError {}

/// A file name the template doesn't match.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadError {
    /// The path has fewer folder levels than the template.
    TooShort,
    /// A path component isn't valid UTF-8.
    NotUtf8,
    /// The text around the placeholders doesn't match.
    NoMatch,
    /// One placeholder appears twice with different values.
    Inconsistent {
        /// The placeholder.
        name: String,
        /// The first value read.
        first: String,
        /// The other value read.
        second: String,
    },
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => f.write_str("the path has fewer folders than the template"),
            Self::NotUtf8 => f.write_str("the path isn't valid UTF-8"),
            Self::NoMatch => f.write_str("the name doesn't match the template"),
            Self::Inconsistent {
                name,
                first,
                second,
            } => write!(f, "%{name}% reads as both \"{first}\" and \"{second}\""),
        }
    }
}

impl std::error::Error for ReadError {}

/// Names from the original Tagger that aren't keys of any field.
const LEGACY_NAMES: &[(&str, Field)] = &[
    ("beatsperminute", Field::Bpm),
    ("publishingdate", Field::ReleaseDate),
];

/// Fields written with at least two digits, as the original Tagger did.
const PADDED: &[Field] = &[
    Field::Track,
    Field::TrackTotal,
    Field::Disc,
    Field::DiscTotal,
];

/// How several values of one field are joined, as Picard joins them.
const JOIN: &str = "; ";

fn resolve(name: &str) -> Result<Slot, TemplateError> {
    if name.eq_ignore_ascii_case("year") {
        return Ok(Slot::Year);
    }
    if let Ok(field) = name.parse::<Field>() {
        return Ok(Slot::Key(field.into()));
    }
    if let Some(field) = Field::from_key(name) {
        return Ok(Slot::Key(field.into()));
    }
    if let Some((_, field)) = LEGACY_NAMES
        .iter()
        .find(|(legacy, _)| name.eq_ignore_ascii_case(legacy))
    {
        return Ok(Slot::Key((*field).into()));
    }
    CustomKey::new(name)
        .map(|key| Slot::Key(key.into()))
        .map_err(|e| TemplateError::BadName {
            name: name.to_owned(),
            reason: e.to_string(),
        })
}

impl FromStr for Template {
    type Err = TemplateError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let mut components = vec![Vec::new()];
        let mut literal = String::new();
        let mut rest = source.char_indices().peekable();
        let flush = |literal: &mut String, segments: &mut Vec<Segment>| {
            if !literal.is_empty() {
                segments.push(Segment::Literal(std::mem::take(literal)));
            }
        };
        while let Some((at, c)) = rest.next() {
            match c {
                '%' if rest.peek().is_some_and(|&(_, n)| n == '%') => {
                    rest.next();
                    literal.push('%');
                }
                '%' => {
                    let start = at + 1;
                    let end = source[start..]
                        .find('%')
                        .map(|i| start + i)
                        .ok_or(TemplateError::Unclosed(at))?;
                    let name = &source[start..end];
                    if name.contains('/') {
                        return Err(TemplateError::Unclosed(at));
                    }
                    let slot = resolve(name)?;
                    let segments = components.last_mut().expect("never empty");
                    flush(&mut literal, segments);
                    segments.push(Segment::Slot(slot));
                    while rest.peek().is_some_and(|&(i, _)| i <= end) {
                        rest.next();
                    }
                }
                '/' => {
                    flush(&mut literal, components.last_mut().expect("never empty"));
                    components.push(Vec::new());
                }
                c => literal.push(c),
            }
        }
        flush(&mut literal, components.last_mut().expect("never empty"));

        for segments in &components {
            let bad = match segments.as_slice() {
                [] => true,
                [Segment::Literal(text)] => matches!(text.trim(), "" | "." | ".."),
                _ => false,
            };
            if bad {
                return Err(TemplateError::BadFolder);
            }
        }
        let template = Self {
            source: source.to_owned(),
            components,
        };
        if template.slots().next().is_none() {
            return Err(TemplateError::NoPlaceholder);
        }
        Ok(template)
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

impl Template {
    /// Whether the template has folders, and so names paths from the library root rather
    /// than within each file's folder.
    #[must_use]
    pub fn has_folders(&self) -> bool {
        self.components.len() > 1
    }

    fn slots(&self) -> impl Iterator<Item = &Slot> {
        self.components.iter().flatten().filter_map(|s| match s {
            Segment::Slot(slot) => Some(slot),
            Segment::Literal(_) => None,
        })
    }

    /// Check the template can read names: no two placeholders side by side.
    ///
    /// # Errors
    /// [`TemplateError::Adjacent`].
    pub fn check_readable(&self) -> Result<(), TemplateError> {
        for segments in &self.components {
            for pair in segments.windows(2) {
                if let [Segment::Slot(a), Segment::Slot(b)] = pair {
                    return Err(TemplateError::Adjacent(a.to_string(), b.to_string()));
                }
            }
        }
        Ok(())
    }

    /// The file's name under this template: a relative path (from the library root if
    /// [`Template::has_folders`], else from the file's folder), ending in `extension`.
    ///
    /// Every value is made path-safe first, so a tag can never add or climb a folder
    /// level, then each component is cleaned by `rules` and cut to 255 bytes.
    ///
    /// # Errors
    /// [`RenderError::Missing`] naming the placeholders the file has no value for.
    pub fn render(
        &self,
        tags: &FileTags,
        extension: Option<&OsStr>,
        rules: NameRules,
    ) -> Result<PathBuf, RenderError> {
        let custom = tags.custom();
        let mut missing = Vec::new();
        let mut path = PathBuf::new();
        let last = self.components.len() - 1;
        for (i, segments) in self.components.iter().enumerate() {
            let mut text = String::new();
            for segment in segments {
                match segment {
                    Segment::Literal(literal) => text.push_str(literal),
                    Segment::Slot(slot) => match slot_value(slot, tags, &custom) {
                        Some(value) => text.push_str(&sanitize::value(&value)),
                        None => missing.push(slot.to_string()),
                    },
                }
            }
            if i < last {
                path.push(sanitize::component(&text, rules, MAX_NAME_BYTES));
                continue;
            }
            let ext_len = extension.map_or(0, |e| e.as_bytes().len() + 1);
            let room = MAX_NAME_BYTES.saturating_sub(ext_len).max(1);
            let mut name = OsString::from(sanitize::component(&text, rules, room));
            if let Some(extension) = extension {
                name.push(".");
                name.push(extension);
            }
            path.push(name);
        }
        if missing.is_empty() {
            Ok(path)
        } else {
            missing.dedup();
            Err(RenderError::Missing(missing))
        }
    }

    /// Read tag values from a path's last components (one per folder level of the
    /// template, then the file name without its extension). Values are trimmed; empty ones
    /// are left out. `%year%` reads into `date`.
    ///
    /// Each placeholder takes the text up to the first occurrence of what follows it, as
    /// the original Tagger did: with `%artist% - %title%`, `A - B - C` reads as artist `A`
    /// and title `B - C`.
    ///
    /// # Errors
    /// A [`ReadError`] if the path doesn't fit the template. Call
    /// [`Template::check_readable`] first: side-by-side placeholders read as nothing.
    pub fn read(&self, path: &Path) -> Result<Vec<(TagKey, String)>, ReadError> {
        Ok(self
            .read_slots(path)?
            .into_iter()
            .map(|(slot, value)| (slot.key(), value))
            .collect())
    }

    pub(crate) fn read_slots(&self, path: &Path) -> Result<Vec<(Slot, String)>, ReadError> {
        let names: Vec<&OsStr> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        let Some(start) = names.len().checked_sub(self.components.len()) else {
            return Err(ReadError::TooShort);
        };
        let mut found: BTreeMap<String, (Slot, String)> = BTreeMap::new();
        let mut order = Vec::new();
        let last = self.components.len() - 1;
        for (i, segments) in self.components.iter().enumerate() {
            let name = names[start + i];
            let name = if i == last {
                Path::new(name).file_stem().unwrap_or(name)
            } else {
                name
            };
            let text = name.to_str().ok_or(ReadError::NotUtf8)?;
            for (slot, value) in match_component(segments, text)? {
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                let name = slot.to_string();
                match found.get(&name) {
                    Some((_, first)) if first != value => {
                        return Err(ReadError::Inconsistent {
                            name,
                            first: first.clone(),
                            second: value.to_owned(),
                        });
                    }
                    Some(_) => {}
                    None => {
                        order.push(name.clone());
                        found.insert(name, (slot.clone(), value.to_owned()));
                    }
                }
            }
        }
        Ok(order
            .into_iter()
            .filter_map(|name| found.remove(&name))
            .collect())
    }
}

/// Match one component's segments against `text`, returning each placeholder's text.
fn match_component<'a>(
    segments: &'a [Segment],
    text: &'a str,
) -> Result<Vec<(&'a Slot, &'a str)>, ReadError> {
    let mut values = Vec::new();
    let mut pos = 0;
    for (i, segment) in segments.iter().enumerate() {
        match segment {
            Segment::Literal(literal) => {
                if !text[pos..].starts_with(literal.as_str()) {
                    return Err(ReadError::NoMatch);
                }
                pos += literal.len();
            }
            Segment::Slot(slot) => {
                let end = match segments.get(i + 1) {
                    Some(Segment::Literal(next)) => {
                        pos + text[pos..].find(next.as_str()).ok_or(ReadError::NoMatch)?
                    }
                    // Side by side with another placeholder: refused by check_readable.
                    Some(Segment::Slot(_)) => pos,
                    None => text.len(),
                };
                values.push((slot, &text[pos..end]));
                pos = end;
            }
        }
    }
    if pos == text.len() {
        Ok(values)
    } else {
        Err(ReadError::NoMatch)
    }
}

/// The text a placeholder renders as, if the file has a value for it.
fn slot_value(
    slot: &Slot,
    tags: &FileTags,
    custom: &BTreeMap<CustomKey, Vec<String>>,
) -> Option<String> {
    let non_empty = |values: &[String]| -> Option<String> {
        let values: Vec<&str> = values
            .iter()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .collect();
        (!values.is_empty()).then(|| values.join(JOIN))
    };
    match slot {
        Slot::Year => tags
            .tags
            .date(Field::Date)
            .map(|d| format!("{:04}", d.get_year())),
        Slot::Key(TagKey::Field(field)) if field.kind() == FieldKind::Number => {
            let raw = tags.tags.first(*field)?.trim();
            match (tags.tags.number(*field), PADDED.contains(field)) {
                (Some(n), true) => Some(format!("{n:02}")),
                (Some(n), false) => Some(n.to_string()),
                (None, _) => (!raw.is_empty()).then(|| raw.to_owned()),
            }
        }
        Slot::Key(TagKey::Field(field)) => non_empty(tags.tags.get(*field)),
        Slot::Key(TagKey::Custom(key)) => custom.get(key).and_then(|v| non_empty(v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AudioFormat, Container};
    use crate::tags::TagSet;

    fn template(s: &str) -> Template {
        s.parse().unwrap()
    }

    fn file(fields: &[(Field, &str)], custom: &[(&str, &str)]) -> FileTags {
        let mut tags = TagSet::new();
        for (field, value) in fields {
            tags.set(*field, [*value]);
        }
        FileTags {
            format: AudioFormat::Flac,
            containers: vec![Container::VorbisComments],
            source: Some(Container::VorbisComments),
            tags,
            unmapped: custom
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            pictures: Vec::new(),
            partial: false,
        }
    }

    fn flac() -> &'static OsStr {
        OsStr::new("flac")
    }

    #[test]
    fn parses_names_of_every_kind() {
        let t = template("%Artist% - %tracknumber% %year% %publishingdate% %%%description%");
        let slots: Vec<String> = t.slots().map(ToString::to_string).collect();
        assert_eq!(
            slots,
            ["artist", "track", "year", "releasedate", "description"]
        );
        assert_eq!(
            t.components[0].get(7),
            Some(&Segment::Literal(" %".to_owned()))
        );
        assert!(!t.has_folders());
        assert!(template("%albumartist%/%album%/%title%").has_folders());
    }

    #[test]
    fn refuses_unusable_templates() {
        let err = |s: &str| s.parse::<Template>().unwrap_err();
        assert_eq!(err("plain"), TemplateError::NoPlaceholder);
        assert_eq!(err("%title"), TemplateError::Unclosed(0));
        assert_eq!(err("%a/b%"), TemplateError::Unclosed(0));
        assert!(matches!(err("%x%"), TemplateError::BadName { .. }));
        assert!(matches!(err("%%"), TemplateError::NoPlaceholder));
        for bad in [
            "/%title%",
            "%album%/",
            "%album%//%title%",
            "../%title%",
            "%a% /./%title%",
        ] {
            assert!(
                matches!(
                    bad.parse::<Template>(),
                    Err(TemplateError::BadFolder | TemplateError::BadName { .. })
                ),
                "{bad}"
            );
        }
        assert_eq!(err("../%title%"), TemplateError::BadFolder);
        assert_eq!(
            template("%artist%%title%").check_readable(),
            Err(TemplateError::Adjacent("artist".into(), "title".into()))
        );
    }

    #[test]
    fn renders_paths_from_tags() {
        let tags = file(
            &[
                (Field::AlbumArtist, "AC/DC"),
                (Field::Album, "Back in Black"),
                (Field::Track, "6"),
                (Field::Title, "Back in Black"),
                (Field::Date, "1980-07-25"),
            ],
            &[("DESCRIPTION", "remaster")],
        );
        let t = template("%albumartist%/%year% - %album%/%track% %title% (%description%)");
        assert_eq!(
            t.render(&tags, Some(flac()), NameRules::default()).unwrap(),
            Path::new("AC_DC/1980 - Back in Black/06 Back in Black (remaster).flac")
        );
        let err = template("%disc%-%track% %title%")
            .render(&tags, Some(flac()), NameRules::default())
            .unwrap_err();
        assert_eq!(err, RenderError::Missing(vec!["disc".into()]));
    }

    #[test]
    fn rendered_values_cannot_escape() {
        let tags = file(
            &[(Field::Album, ".."), (Field::Title, "../../etc/passwd")],
            &[],
        );
        let path = template("%album%/%title%")
            .render(&tags, Some(flac()), NameRules::default())
            .unwrap();
        assert_eq!(path, Path::new("_/_._.._etc_passwd.flac"));
        assert!(path.components().all(|c| matches!(c, Component::Normal(_))));
    }

    #[test]
    fn multiple_values_join_and_numbers_pad() {
        let mut tags = file(&[(Field::Bpm, "7"), (Field::Disc, "x")], &[]);
        tags.tags.set(Field::Artists, ["A", " ", "B"]);
        let t = template("%artists% %bpm% %disc%");
        assert_eq!(
            t.render(&tags, None, NameRules::default()).unwrap(),
            Path::new("A; B 7 x")
        );
    }

    #[test]
    fn long_names_keep_their_extension() {
        let tags = file(&[(Field::Title, &"t".repeat(300))], &[]);
        let path = template("%title%")
            .render(&tags, Some(flac()), NameRules::default())
            .unwrap();
        let name = path.to_str().unwrap();
        assert_eq!(name.len(), MAX_NAME_BYTES);
        assert!(name.ends_with("t.flac"));
    }

    #[test]
    fn reads_tags_from_names() {
        let t = template("%albumartist%/%album%/%track% - %title%");
        let read = t
            .read(Path::new(
                "/music/AC_DC/Back in Black/06 - Shoot - to Thrill.flac",
            ))
            .unwrap();
        assert_eq!(
            read,
            [
                (Field::AlbumArtist.into(), "AC_DC".to_owned()),
                (Field::Album.into(), "Back in Black".to_owned()),
                (Field::Track.into(), "06".to_owned()),
                (Field::Title.into(), "Shoot - to Thrill".to_owned()),
            ]
        );
        assert_eq!(t.read(Path::new("06 - x.flac")), Err(ReadError::TooShort));
        let t = template("%track%. %title% [%year%]");
        assert_eq!(t.read(Path::new("01. Song.flac")), Err(ReadError::NoMatch));
        assert_eq!(
            t.read(Path::new("01. Song [1999] x.flac")),
            Err(ReadError::NoMatch)
        );
        let read = t.read(Path::new("01.  Song [1999].flac")).unwrap();
        assert_eq!(read[2], (Field::Date.into(), "1999".to_owned()));
    }

    #[test]
    fn reading_skips_empty_values_and_spots_contradictions() {
        let t = template("%album%/%album% - %title%");
        assert_eq!(t.read(Path::new("A/A - T.flac")).unwrap().len(), 2);
        assert!(matches!(
            t.read(Path::new("A/B - T.flac")),
            Err(ReadError::Inconsistent { .. })
        ));
        let read = template("%artist% - %title%")
            .read(Path::new(" - T.flac"))
            .unwrap();
        assert_eq!(read, [(Field::Title.into(), "T".to_owned())]);
    }
}
