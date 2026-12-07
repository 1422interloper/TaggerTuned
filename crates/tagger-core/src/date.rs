//! Partial dates, as stored in tags: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.

use std::fmt;
use std::str::FromStr;

/// A date with year, optional month and optional day, as tags store them.
///
/// Ordering compares year, then month, then day, with a missing part sorting first, so
/// `2001` < `2001-01` < `2001-01-01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartialDate {
    year: u16,
    month: Option<u8>,
    day: Option<u8>,
}

impl PartialDate {
    /// A year-only date.
    ///
    /// # Errors
    /// Returns [`InvalidDate`] if the year is 0 or above 9999.
    pub fn year(year: u16) -> Result<Self, InvalidDate> {
        Self::new(year, None, None)
    }

    /// Build a date, validating each part. A day requires a month.
    ///
    /// # Errors
    /// Returns [`InvalidDate`] if any part is out of range, or the day doesn't exist in that
    /// month (leap years included).
    pub fn new(year: u16, month: Option<u8>, day: Option<u8>) -> Result<Self, InvalidDate> {
        if !(1..=9999).contains(&year) {
            return Err(InvalidDate::OutOfRange);
        }
        match (month, day) {
            (None, Some(_)) => return Err(InvalidDate::DayWithoutMonth),
            (Some(m), _) if !(1..=12).contains(&m) => return Err(InvalidDate::OutOfRange),
            (Some(m), Some(d)) if d == 0 || d > days_in_month(year, m) => {
                return Err(InvalidDate::OutOfRange);
            }
            _ => {}
        }
        Ok(Self { year, month, day })
    }

    /// The year.
    #[must_use]
    pub fn get_year(self) -> u16 {
        self.year
    }

    /// The month (1–12), if known.
    #[must_use]
    pub fn get_month(self) -> Option<u8> {
        self.month
    }

    /// The day of the month, if known.
    #[must_use]
    pub fn get_day(self) -> Option<u8> {
        self.day
    }
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => 31,
    }
}

/// Why a date couldn't be parsed or built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidDate {
    /// The text isn't in a recognised date layout.
    Malformed,
    /// A part is out of range, or the day doesn't exist in that month.
    OutOfRange,
    /// A day was given without a month.
    DayWithoutMonth,
}

impl fmt::Display for InvalidDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "expected YYYY, YYYY-MM or YYYY-MM-DD",
            Self::OutOfRange => "date part out of range",
            Self::DayWithoutMonth => "a day needs a month",
        })
    }
}

impl std::error::Error for InvalidDate {}

impl FromStr for PartialDate {
    type Err = InvalidDate;

    /// Parse `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    ///
    /// Also accepts what real files contain: surrounding whitespace, `.` or `/` as the
    /// separator, and a trailing time (`2001-02-03T04:05:06`, `2001-02-03 04:05`), which is
    /// dropped because Navidrome only uses the date.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let date = s.split(['T', ' ']).next().unwrap_or_default();
        let mut parts = date.split(['-', '.', '/']);

        let year = parse_part(parts.next(), 4)?;
        let month = parts.next().map(|p| parse_part(Some(p), 2)).transpose()?;
        let day = parts.next().map(|p| parse_part(Some(p), 2)).transpose()?;
        if parts.next().is_some() {
            return Err(InvalidDate::Malformed);
        }

        let year = u16::try_from(year).map_err(|_| InvalidDate::OutOfRange)?;
        let month = month
            .map(u8::try_from)
            .transpose()
            .map_err(|_| InvalidDate::OutOfRange)?;
        let day = day
            .map(u8::try_from)
            .transpose()
            .map_err(|_| InvalidDate::OutOfRange)?;
        Self::new(year, month, day)
    }
}

/// Parse a run of exactly `width` ASCII digits.
fn parse_part(part: Option<&str>, width: usize) -> Result<u32, InvalidDate> {
    match part {
        Some(p) if p.len() == width && p.bytes().all(|b| b.is_ascii_digit()) => {
            p.parse().map_err(|_| InvalidDate::Malformed)
        }
        _ => Err(InvalidDate::Malformed),
    }
}

impl fmt::Display for PartialDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}", self.year)?;
        if let Some(month) = self.month {
            write!(f, "-{month:02}")?;
            if let Some(day) = self.day {
                write!(f, "-{day:02}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<PartialDate, InvalidDate> {
        s.parse()
    }

    #[test]
    fn parses_each_precision_and_round_trips() {
        for s in ["1999", "1999-07", "1999-07-31"] {
            assert_eq!(parse(s).unwrap().to_string(), s);
        }
    }

    #[test]
    fn accepts_common_variants() {
        assert_eq!(parse(" 2001.02.03 ").unwrap().to_string(), "2001-02-03");
        assert_eq!(parse("2001/02").unwrap().to_string(), "2001-02");
        assert_eq!(
            parse("2001-02-03T04:05:06").unwrap().to_string(),
            "2001-02-03"
        );
        assert_eq!(parse("2001-02-03 04:05").unwrap().to_string(), "2001-02-03");
    }

    #[test]
    fn rejects_garbage_and_impossible_dates() {
        for s in [
            "",
            "99",
            "19999",
            "2001-2-3",
            "2001-13",
            "2001-02-30",
            "abcd",
            "2001-01-01-01",
        ] {
            assert!(parse(s).is_err(), "{s:?} should not parse");
        }
        assert_eq!(parse("0000"), Err(InvalidDate::OutOfRange));
    }

    #[test]
    fn leap_years() {
        assert!(parse("2000-02-29").is_ok());
        assert!(parse("2024-02-29").is_ok());
        assert!(parse("1900-02-29").is_err());
        assert!(parse("2023-02-29").is_err());
    }

    #[test]
    fn day_requires_month() {
        assert_eq!(
            PartialDate::new(2001, None, Some(1)),
            Err(InvalidDate::DayWithoutMonth)
        );
    }

    #[test]
    fn orders_by_precision_within_a_year() {
        assert!(parse("2001").unwrap() < parse("2001-01").unwrap());
        assert!(parse("2001-01").unwrap() < parse("2001-01-01").unwrap());
        assert!(parse("2001-12-31").unwrap() < parse("2002").unwrap());
    }
}
