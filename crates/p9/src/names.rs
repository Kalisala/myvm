//! Validation of single path components supplied by the client.
//!
//! The same rules apply on every platform, so a share populated on Linux stays
//! usable from Windows. `.` and `..` are not names: the walker handles them.

use crate::errno::{EINVAL, ENAMETOOLONG};

/// Maximum component length in bytes (`NAME_MAX`).
pub(crate) const NAME_MAX: usize = 255;

/// Device names Windows reserves (compared case-insensitively on the stem).
const RESERVED: [&str; 24] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
    "LPT8", "LPT9",
];

/// Returns the Linux errno for a rejected name, or `Ok(())` for a usable one.
pub(crate) fn validate_name(name: &str) -> Result<(), u32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    if name.is_empty() || name == "." || name == ".." {
        return Err(EINVAL);
    }
    let forbidden_char = name.chars().any(|c| {
        (c as u32) < 0x20 || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    });
    if forbidden_char {
        return Err(EINVAL);
    }
    // Windows silently strips trailing dots and spaces, which would alias names.
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(EINVAL);
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(EINVAL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_separators_control_and_windows_characters() {
        for bad in [
            "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a\u{1}b", "x\0y",
        ] {
            assert_eq!(validate_name(bad), Err(EINVAL), "{bad:?}");
        }
    }

    #[test]
    fn rejects_empty_dot_and_dotdot_as_create_names() {
        assert_eq!(validate_name(""), Err(EINVAL));
        assert_eq!(validate_name("."), Err(EINVAL));
        assert_eq!(validate_name(".."), Err(EINVAL));
    }

    #[test]
    fn rejects_reserved_device_names_with_or_without_extension() {
        for bad in [
            "CON", "con", "nul.txt", "COM1", "lpt9.log", "aux", "CONIN$", "PRN .txt", "Com5",
        ] {
            assert_eq!(validate_name(bad), Err(EINVAL), "{bad:?}");
        }
    }

    #[test]
    fn rejects_trailing_dot_or_space() {
        assert_eq!(validate_name("trailing."), Err(EINVAL));
        assert_eq!(validate_name("trailing "), Err(EINVAL));
    }

    #[test]
    fn rejects_overlong_names() {
        let long = "x".repeat(NAME_MAX + 1);
        assert_eq!(validate_name(&long), Err(ENAMETOOLONG));
    }

    #[test]
    fn accepts_ordinary_names() {
        for good in [
            "normal.txt",
            "CONSOLE",
            "com10",
            "name with space",
            "a.b.c",
            ".hidden",
            "unicode-\u{e9}",
        ] {
            assert_eq!(validate_name(good), Ok(()), "{good:?}");
        }
        assert_eq!(validate_name(&"y".repeat(NAME_MAX)), Ok(()));
    }
}
