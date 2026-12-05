//! Tag values keyed by canonical field, and validated edits to them.

use std::collections::BTreeMap;
use std::fmt;

use crate::date::PartialDate;
use crate::field::{Field, FieldKind};
use crate::mbid::Mbid;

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

/// A set of changes to apply to one file: each field is either replaced with new values or,
/// when given no values, removed. Fields not mentioned are left exactly as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagEdits {
    changes: BTreeMap<Field, Vec<String>>,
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

    /// Whether there are no changes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// The changes, in field order. An empty slice means "remove".
    pub fn iter(&self) -> impl Iterator<Item = (Field, &[String])> {
        self.changes.iter().map(|(f, v)| (*f, v.as_slice()))
    }

    /// The new values for a field, if this edit touches it.
    #[must_use]
    pub fn get(&self, field: Field) -> Option<&[String]> {
        self.changes.get(&field).map(Vec::as_slice)
    }

    pub(crate) fn insert(&mut self, field: Field, values: Vec<String>) {
        self.changes.insert(field, values);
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

fn normalise(field: Field, values: &[String]) -> Result<Vec<String>, InvalidValue> {
    let invalid = |value: &str, reason: String| InvalidValue {
        field,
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
            if value.trim().is_empty() {
                return Err(invalid(
                    value,
                    "empty value; remove the field instead".to_owned(),
                ));
            }
            // NUL separates multiple values inside ID3v2 and APE frames, so a NUL inside a
            // value would silently split it.
            if value.contains('\0') {
                return Err(invalid(value, "contains a NUL character".to_owned()));
            }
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

/// A value that doesn't fit its field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidValue {
    /// The field being edited.
    pub field: Field,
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
            self.field, self.value, self.reason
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
            TagEdits::new().set(Field::RecordingDate, ["last year"]),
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
