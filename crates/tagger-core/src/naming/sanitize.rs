//! Making text safe to use as one component of a file path.

/// How strictly generated file names are cleaned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameRules {
    /// Also avoid what Windows forbids: `< > : " \ | ? *`, names ending in a dot or a
    /// space, and reserved device names such as `CON` or `COM1`. On by default, so files
    /// survive SMB shares, USB sticks and syncing to other systems.
    pub windows_safe: bool,
}

impl Default for NameRules {
    fn default() -> Self {
        Self { windows_safe: true }
    }
}

/// The longest file name most Linux filesystems accept, in bytes.
pub(crate) const MAX_NAME_BYTES: usize = 255;

const WINDOWS_FORBIDDEN: &[char] = &['<', '>', ':', '"', '\\', '|', '?', '*'];

const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Make a tag value safe to put inside a path component: path separators become `_`, so a
/// value can never add or climb a folder level.
pub(crate) fn value(text: &str) -> String {
    text.replace(['/', '\\'], "_")
}

/// Make `text` a safe path component, at most `max_bytes` long.
///
/// Control characters (and, with [`NameRules::windows_safe`], Windows' forbidden ones)
/// become `_`; surrounding whitespace is trimmed; a leading dot becomes `_`, so nothing
/// comes out hidden and `.` or `..` can't come out at all; an empty result becomes `_`.
pub(crate) fn component(text: &str, rules: NameRules, max_bytes: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|c| {
            let forbidden = c == '/'
                || c.is_control()
                || (rules.windows_safe && WINDOWS_FORBIDDEN.contains(&c));
            if forbidden { '_' } else { c }
        })
        .collect();
    truncate(&mut out, max_bytes);
    tidy(&mut out, rules);
    if out.starts_with('.') {
        out.replace_range(..1, "_");
    }
    if out.is_empty() {
        out.push('_');
    }
    if rules.windows_safe && is_reserved(&out) {
        let stem_end = out.find('.').unwrap_or(out.len());
        out.insert(stem_end, '_');
        if out.len() > max_bytes {
            truncate(&mut out, max_bytes);
            tidy(&mut out, rules);
        }
    }
    out
}

/// Trim surrounding whitespace and, for Windows, trailing dots.
fn tidy(text: &mut String, rules: NameRules) {
    let trimmed = if rules.windows_safe {
        text.trim().trim_end_matches(['.', ' '])
    } else {
        text.trim()
    };
    if trimmed.len() != text.len() {
        *text = trimmed.to_owned();
    }
}

/// Cut `text` to at most `max_bytes`, on a character boundary.
pub(crate) fn truncate(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// Whether Windows reserves this name: a device name, alone or before an extension.
fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    WINDOWS_RESERVED
        .iter()
        .any(|r| stem.eq_ignore_ascii_case(r))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: NameRules = NameRules {
        windows_safe: false,
    };

    fn windows(text: &str) -> String {
        component(text, NameRules::default(), MAX_NAME_BYTES)
    }

    #[test]
    fn values_cannot_add_folders() {
        assert_eq!(value("AC/DC"), "AC_DC");
        assert_eq!(value(r"..\..\etc"), ".._.._etc");
    }

    #[test]
    fn windows_safe_names() {
        assert_eq!(windows(r#"What? <Live>: "1|2" *"#), "What_ _Live__ _1_2_ _");
        assert_eq!(windows("Trailing dots..."), "Trailing dots");
        assert_eq!(windows("  spaced  "), "spaced");
        assert_eq!(windows("CON"), "CON_");
        assert_eq!(windows("com1.flac"), "com1_.flac");
        assert_eq!(windows("Console"), "Console");
    }

    #[test]
    fn linux_rules_keep_more() {
        assert_eq!(component("What? <Live>", LINUX, 255), "What? <Live>");
        assert_eq!(component("dots...", LINUX, 255), "dots...");
        assert_eq!(component("CON", LINUX, 255), "CON");
        assert_eq!(component("tab\there", LINUX, 255), "tab_here");
    }

    #[test]
    fn never_hidden_never_empty_never_a_dot_folder() {
        for rules in [LINUX, NameRules::default()] {
            assert_eq!(component(".hidden", rules, 255), "_hidden");
            assert_eq!(component("..", rules, 255).chars().next(), Some('_'));
            assert_eq!(component(".", rules, 255), "_");
            assert_eq!(component("   ", rules, 255), "_");
            assert_eq!(component("", rules, 255), "_");
        }
    }

    #[test]
    fn long_names_are_cut_on_a_character_boundary() {
        let long = "é".repeat(200); // 400 bytes
        let out = windows(&long);
        assert!(out.len() <= MAX_NAME_BYTES);
        assert_eq!(out, "é".repeat(127));
        // Trimming happens after the cut, so the result never ends in a space or a dot.
        let spaced = format!("{} b", "a".repeat(254));
        assert_eq!(windows(&spaced), "a".repeat(254));
    }
}
