//! Tag values keyed by canonical field, and validated edits to them.

use std::collections::BTreeMap;
use std::fmt;

use crate::date::PartialDate;
use crate::field::{Field, FieldKind};
use crate::mbid::Mbid;
use crate::picture::{Picture, PictureKind};

/// The tags of one file, keyed by canonical field.
///
/// Values are kept exactly as read (no trimming or splitting) so that problems such as
/// stray whitespace or `" / "`-joined artists stay visible to the conformance checks.
/// Typed accessors parse on demand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagSet {
    values: BTreeMap<Field, Vec<String>>,
}

impl TagSet {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// All values of a field, empty if absent.
    #[must_use]
    pub fn get(&self, field: Field) -> &[String] {
        self.values.get(&field).map_or(&[], Vec::as_slice)
    }

    /// The first value of a field.
    #[must_use]
    pub fn first(&self, field: Field) -> Option<&str> {
        self.get(field).first().map(String::as_str)
    }

    /// Whether the field has at least one value.
    #[must_use]
    pub fn contains(&self, field: Field) -> bool {
        !self.get(field).is_empty()
    }

    /// Replace a field's values. An empty list removes the field.
    pub fn set<I, S>(&mut self, field: Field, values: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let values: Vec<String> = values.into_iter().map(Into::into).collect();
        if values.is_empty() {
            self.values.remove(&field);
        } else {
            self.values.insert(field, values);
        }
    }

    /// Remove a field, returning its values.
    pub fn remove(&mut self, field: Field) -> Vec<String> {
        self.values.remove(&field).unwrap_or_default()
    }

    /// Append one value to a field.
    pub(crate) fn push(&mut self, field: Field, value: String) {
        self.values.entry(field).or_default().push(value);
    }

    /// Number of fields present.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether no field is present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Fields and their values, in field order.
    pub fn iter(&self) -> impl Iterator<Item = (Field, &[String])> {
        self.values.iter().map(|(f, v)| (*f, v.as_slice()))
    }

    /// The first value of a date field, if it parses.
    #[must_use]
    pub fn date(&self, field: Field) -> Option<PartialDate> {
        self.first(field)?.parse().ok()
    }

    /// The first value of a numeric field, if it parses.
    #[must_use]
    pub fn number(&self, field: Field) -> Option<u32> {
        self.first(field)?.trim().parse().ok()
    }

    /// The first value of a flag field, if it's a recognised boolean.
    #[must_use]
    pub fn flag(&self, field: Field) -> Option<bool> {
        parse_flag(self.first(field)?)
    }

    /// Every value of an MBID field that parses. Malformed IDs are skipped.
    #[must_use]
    pub fn mbids(&self, field: Field) -> Vec<Mbid> {
        self.get(field)
            .iter()
            .filter_map(|v| v.parse().ok())
            .collect()
    }

    /// Copy over every field this set lacks. Used to fill gaps from a lower-priority tag
    /// (an MP3's APE or ID3v1 tag, say) without overriding the primary one.
    pub(crate) fn fill_from(&mut self, other: TagSet) {
        for (field, values) in other.values {
            self.values.entry(field).or_insert(values);
        }
    }

    /// Split `number/total` values (`TRCK=3/12`, `TRACKNUMBER=3/12`, MP4 `trkn`) into the
    /// number field and, when not set separately, the total field, as Navidrome does.
    pub(crate) fn split_number_pairs(&mut self) {
        for (number, total) in NUMBER_PAIRS {
            let Some((n, t)) = self.first(number).and_then(|v| v.split_once('/')) else {
                continue;
            };
            let (n, t) = (n.trim().to_owned(), t.trim().to_owned());
            self.set(number, (!n.is_empty()).then_some(n));
            if !self.contains(total) && !t.is_empty() && t != "0" {
                self.set(total, [t]);
            }
        }
    }
}

/// Fields that share one combined `number/total` frame in ID3v2 and MP4.
pub(crate) const NUMBER_PAIRS: [(Field, Field); 2] = [
    (Field::Track, Field::TrackTotal),
    (Field::Disc, Field::DiscTotal),
];

fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" | "" => Some(false),
        _ => None,
    }
}

/// A set of changes to apply to one file: each field or custom tag is either replaced with
/// new values or, when given no values, removed. Anything not mentioned is left exactly as
/// it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagEdits {
    changes: BTreeMap<Field, Vec<String>>,
    custom: BTreeMap<CustomKey, Vec<String>>,
    pictures: BTreeMap<PictureKind, Vec<Picture>>,
}

impl TagEdits {
    /// No changes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace a field's values.
    ///
    /// Values are checked against the field's kind when the edit is applied (see
    /// [`TagEdits::validated`]). An empty list removes the field.
    #[must_use]
    pub fn set<I, S>(mut self, field: Field, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.changes
            .insert(field, values.into_iter().map(Into::into).collect());
        self
    }

    /// Remove a field.
    #[must_use]
    pub fn remove(mut self, field: Field) -> Self {
        self.changes.insert(field, Vec::new());
        self
    }

    /// Replace a custom tag's values. An empty list removes it.
    #[must_use]
    pub fn set_custom<I, S>(mut self, key: CustomKey, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.custom
            .insert(key, values.into_iter().map(Into::into).collect());
        self
    }

    /// Replace every picture of one kind. An empty list removes them.
    #[must_use]
    pub fn set_pictures(mut self, kind: PictureKind, pictures: Vec<Picture>) -> Self {
        self.pictures.insert(kind, pictures);
        self
    }

    /// Whether there are no changes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.custom.is_empty() && self.pictures.is_empty()
    }

    /// The picture changes, by kind. An empty slice means "remove".
    pub fn pictures(&self) -> impl Iterator<Item = (PictureKind, &[Picture])> {
        self.pictures.iter().map(|(k, p)| (*k, p.as_slice()))
    }

    pub(crate) fn insert_pictures(&mut self, kind: PictureKind, pictures: Vec<Picture>) {
        self.pictures.insert(kind, pictures);
    }

    /// The field changes, in field order. An empty slice means "remove".
    pub fn iter(&self) -> impl Iterator<Item = (Field, &[String])> {
        self.changes.iter().map(|(f, v)| (*f, v.as_slice()))
    }

    /// The custom tag changes, in key order. An empty slice means "remove".
    pub fn custom(&self) -> impl Iterator<Item = (&CustomKey, &[String])> {
        self.custom.iter().map(|(k, v)| (k, v.as_slice()))
    }

    /// The new values for a field, if this edit touches it.
    #[must_use]
    pub fn get(&self, field: Field) -> Option<&[String]> {
        self.changes.get(&field).map(Vec::as_slice)
    }

    /// The new values for a field or custom tag, if this edit touches it.
    #[must_use]
    pub fn get_key(&self, key: &TagKey) -> Option<&[String]> {
        match key {
            TagKey::Field(field) => self.get(*field),
            TagKey::Custom(key) => self.custom.get(key).map(Vec::as_slice),
        }
    }

    pub(crate) fn insert(&mut self, field: Field, values: Vec<String>) {
        self.changes.insert(field, values);
    }

    pub(crate) fn insert_key(&mut self, key: TagKey, values: Vec<String>) {
        match key {
            TagKey::Field(field) => self.insert(field, values),
            TagKey::Custom(key) => {
                self.custom.insert(key, values);
            }
        }
    }

    /// Check every value against its field's kind and return the edits in normalised form:
    /// dates as `YYYY[-MM[-DD]]`, MBIDs lower case, numbers without padding, flags as
    /// `1`/`0`.
    ///
    /// # Errors
    /// Returns the first [`InvalidValue`] found.
    pub fn validated(&self) -> Result<TagEdits, InvalidValue> {
        let mut out = TagEdits::new();
        for (field, values) in self.iter() {
            out.insert(field, normalise(field, values)?);
        }
        for (key, values) in self.custom() {
            let values = values
                .iter()
                .map(|v| check_text(&TagKey::Custom(key.clone()), v).map(|()| v.clone()))
                .collect::<Result<_, _>>()?;
            out.custom.insert(key.clone(), values);
        }
        // Pictures are checked when they're made.
        out.pictures.clone_from(&self.pictures);
        Ok(out)
    }

    /// Edits to a track or disc number that leave its total untouched (or the reverse) are
    /// widened to cover both, using the file's current values. ID3v2 and MP4 store both in
    /// one frame, and a combined `3/12` value elsewhere would otherwise keep a stale half.
    /// Add every field of `current` that these edits don't touch, normalised like an
    /// edit. Fields whose values don't validate are skipped. Returns `(carried, skipped)`.
    pub(crate) fn carry_over(&mut self, current: &TagSet) -> (usize, usize) {
        let (mut carried, mut skipped) = (0, 0);
        for (field, values) in current.iter() {
            if self.changes.contains_key(&field) {
                continue;
            }
            match normalise(field, values) {
                Ok(values) if !values.is_empty() => {
                    self.changes.insert(field, values);
                    carried += 1;
                }
                _ => skipped += 1,
            }
        }
        (carried, skipped)
    }

    pub(crate) fn widen_number_pairs(&mut self, current: &TagSet) {
        for (number, total) in NUMBER_PAIRS {
            match (
                self.changes.contains_key(&number),
                self.changes.contains_key(&total),
            ) {
                (true, false) => self.insert(total, current.get(total).to_vec()),
                (false, true) => self.insert(number, current.get(number).to_vec()),
                _ => {}
            }
        }
    }
}

/// The checks every text value must pass, whatever its field.
fn check_text(key: &TagKey, value: &str) -> Result<(), InvalidValue> {
    let invalid = |reason: &str| InvalidValue {
        key: key.clone(),
        value: value.to_owned(),
        reason: reason.to_owned(),
    };
    if value.trim().is_empty() {
        return Err(invalid("empty value; remove the field instead"));
    }
    // NUL separates multiple values inside ID3v2 and APE frames, so a NUL inside a value
    // would silently split it.
    if value.contains('\0') {
        return Err(invalid("contains a NUL character"));
    }
    Ok(())
}

fn normalise(field: Field, values: &[String]) -> Result<Vec<String>, InvalidValue> {
    let invalid = |value: &str, reason: String| InvalidValue {
        key: TagKey::Field(field),
        value: value.to_owned(),
        reason,
    };
    let single = !matches!(
        field.kind(),
        FieldKind::Text | FieldKind::Multi | FieldKind::MultiMbid
    );
    if single && values.len() > 1 {
        return Err(invalid(
            &values.join(", "),
            "this field holds a single value".to_owned(),
        ));
    }

    values
        .iter()
        .map(|value| {
            check_text(&TagKey::Field(field), value)?;
            match field.kind() {
                FieldKind::Text | FieldKind::Multi => Ok(value.clone()),
                FieldKind::Number => value
                    .trim()
                    .parse::<u32>()
                    .map(|n| n.to_string())
                    .map_err(|_| invalid(value, "expected a whole number".to_owned())),
                FieldKind::Flag => parse_flag(value)
                    .map(|b| if b { "1" } else { "0" }.to_owned())
                    .ok_or_else(|| invalid(value, "expected 1 or 0".to_owned())),
                FieldKind::Date => value
                    .parse::<PartialDate>()
                    .map(|d| d.to_string())
                    .map_err(|e| invalid(value, e.to_string())),
                FieldKind::Mbid | FieldKind::MultiMbid => value
                    .parse::<Mbid>()
                    .map(|m| m.to_string())
                    .map_err(|e| invalid(value, e.to_string())),
            }
        })
        .collect()
}

/// The name of a tag that isn't one of the canonical [`Field`]s, such as `ENCODER` or
/// `QBZ:TID`: what the original Tagger called a custom property.
///
/// Stored as Picard stores custom tags: the key itself in Vorbis comments and APE, a
/// `TXXX` frame with this description in ID3v2, and a `----:com.apple.iTunes:` atom with
/// this name in MP4. Names compare ignoring ASCII case, as Vorbis comment keys do.
#[derive(Debug, Clone)]
pub struct CustomKey(String);

impl CustomKey {
    /// A custom key, checked: 2 to 255 printable ASCII characters other than `=` (what both
    /// Vorbis comments and APE allow), and not the name or key of a canonical field.
    ///
    /// # Errors
    /// [`InvalidCustomKey`] saying why.
    pub fn new(name: &str) -> Result<Self, InvalidCustomKey> {
        let invalid = |reason: &str| InvalidCustomKey {
            name: name.to_owned(),
            reason: reason.to_owned(),
        };
        if !(2..=255).contains(&name.len()) {
            return Err(invalid("must be 2 to 255 characters long"));
        }
        if !name
            .bytes()
            .all(|b| (0x20..=0x7d).contains(&b) && b != b'=')
        {
            return Err(invalid(
                "may only hold printable ASCII characters other than = and ~",
            ));
        }
        if Field::from_key(name).is_some() || name.parse::<Field>().is_ok() {
            return Err(invalid("is a standard field; edit the field instead"));
        }
        Ok(Self(name.to_owned()))
    }

    /// A key as found in a file, not checked: files can hold keys `new` would refuse.
    pub(crate) fn from_file(name: &str) -> Self {
        Self(name.to_owned())
    }

    /// The name, spelled as given.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn folded(&self) -> impl Iterator<Item = u8> + '_ {
        self.0.bytes().map(|b| b.to_ascii_lowercase())
    }
}

impl PartialEq for CustomKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}

impl Eq for CustomKey {}

impl PartialOrd for CustomKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CustomKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.folded().cmp(other.folded())
    }
}

impl std::hash::Hash for CustomKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        for b in self.folded() {
            state.write_u8(b);
        }
    }
}

impl fmt::Display for CustomKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for CustomKey {
    type Err = InvalidCustomKey;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// A name [`CustomKey::new`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCustomKey {
    /// The name.
    pub name: String,
    /// Why.
    pub reason: String,
}

impl fmt::Display for InvalidCustomKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "custom tag name {:?} {}", self.name, self.reason)
    }
}

impl std::error::Error for InvalidCustomKey {}

/// What a change addresses: a canonical field or a custom tag.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TagKey {
    /// A canonical field.
    Field(Field),
    /// A custom tag.
    Custom(CustomKey),
}

impl From<Field> for TagKey {
    fn from(field: Field) -> Self {
        Self::Field(field)
    }
}

impl From<CustomKey> for TagKey {
    fn from(key: CustomKey) -> Self {
        Self::Custom(key)
    }
}

impl fmt::Display for TagKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(field) => field.fmt(f),
            Self::Custom(key) => key.fmt(f),
        }
    }
}

/// A value that doesn't fit its field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidValue {
    /// The field or custom tag being edited.
    pub key: TagKey,
    /// The offending value.
    pub value: String,
    /// Why it was rejected.
    pub reason: String,
}

impl fmt::Display for InvalidValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {} value {:?}: {}",
            self.key, self.value, self.reason
        )
    }
}

impl std::error::Error for InvalidValue {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_with_no_values_removes() {
        let mut tags = TagSet::new();
        tags.set(Field::Album, ["X"]);
        tags.set(Field::Album, Vec::<String>::new());
        assert!(!tags.contains(Field::Album));
    }

    #[test]
    fn splits_number_pairs_without_overriding_explicit_totals() {
        let mut tags = TagSet::new();
        tags.set(Field::Track, ["3/12"]);
        tags.set(Field::Disc, ["1/2"]);
        tags.set(Field::DiscTotal, ["3"]);
        tags.split_number_pairs();
        assert_eq!(tags.number(Field::Track), Some(3));
        assert_eq!(tags.number(Field::TrackTotal), Some(12));
        assert_eq!(tags.number(Field::Disc), Some(1));
        assert_eq!(tags.number(Field::DiscTotal), Some(3));
    }

    #[test]
    fn fill_from_only_adds_missing_fields() {
        let mut primary = TagSet::new();
        primary.set(Field::Title, ["Primary"]);
        let mut fallback = TagSet::new();
        fallback.set(Field::Title, ["Fallback"]);
        fallback.set(Field::Album, ["Album"]);
        primary.fill_from(fallback);
        assert_eq!(primary.first(Field::Title), Some("Primary"));
        assert_eq!(primary.first(Field::Album), Some("Album"));
    }

    #[test]
    fn validation_normalises_by_kind() {
        let edits = TagEdits::new()
            .set(Field::ReleaseDate, ["2001.02.03"])
            .set(
                Field::MusicBrainzAlbumId,
                ["5B11F4CE-A62D-471E-81FC-A69A8278C7DA"],
            )
            .set(Field::Track, [" 007 "])
            .set(Field::Compilation, ["true"])
            .set(Field::Artists, ["A", "B"])
            .remove(Field::Comment)
            .validated()
            .unwrap();
        assert_eq!(
            edits.get(Field::ReleaseDate),
            Some(&["2001-02-03".to_owned()][..])
        );
        assert_eq!(
            edits.get(Field::MusicBrainzAlbumId),
            Some(&["5b11f4ce-a62d-471e-81fc-a69a8278c7da".to_owned()][..])
        );
        assert_eq!(edits.get(Field::Track), Some(&["7".to_owned()][..]));
        assert_eq!(edits.get(Field::Compilation), Some(&["1".to_owned()][..]));
        assert_eq!(edits.get(Field::Artists).map(<[String]>::len), Some(2));
        assert_eq!(edits.get(Field::Comment), Some(&[][..]));
    }

    #[test]
    fn validation_rejects_bad_values() {
        let cases = [
            TagEdits::new().set(Field::Date, ["last year"]),
            TagEdits::new().set(Field::MusicBrainzRecordingId, ["not-an-id"]),
            TagEdits::new().set(Field::Track, ["three"]),
            TagEdits::new().set(Field::Track, ["1", "2"]),
            TagEdits::new().set(Field::Title, [""]),
            TagEdits::new().set(Field::Title, ["a\0b"]),
        ];
        for edits in cases {
            assert!(edits.validated().is_err(), "{edits:?} should be rejected");
        }
    }

    #[test]
    fn widening_fills_the_other_half_from_current_values() {
        let mut current = TagSet::new();
        current.set(Field::Track, ["3"]);
        current.set(Field::TrackTotal, ["12"]);
        let mut edits = TagEdits::new().set(Field::TrackTotal, ["13"]);
        edits.widen_number_pairs(&current);
        assert_eq!(edits.get(Field::Track), Some(&["3".to_owned()][..]));
        assert_eq!(edits.get(Field::Disc), None);
    }
}
