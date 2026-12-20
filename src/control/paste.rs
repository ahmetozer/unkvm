// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! US-layout text to key presses, for `POST /api/hid/paste`.

use crate::hid::Key;

/// The key and whether Shift is needed. None: not typeable on a US keyboard.
pub fn us_key(c: char) -> Option<(Key, bool)> {
    let (name, shift): (String, bool) = match c {
        'a'..='z' => (format!("Key{}", c.to_ascii_uppercase()), false),
        'A'..='Z' => (format!("Key{c}"), true),
        '0'..='9' => (format!("Digit{c}"), false),
        ' ' => ("Space".into(), false),
        '\n' => ("Enter".into(), false),
        '\t' => ("Tab".into(), false),
        _ => {
            let (n, s) = match c {
                '!' => ("Digit1", true),
                '@' => ("Digit2", true),
                '#' => ("Digit3", true),
                '$' => ("Digit4", true),
                '%' => ("Digit5", true),
                '^' => ("Digit6", true),
                '&' => ("Digit7", true),
                '*' => ("Digit8", true),
                '(' => ("Digit9", true),
                ')' => ("Digit0", true),
                '-' => ("Minus", false),
                '_' => ("Minus", true),
                '=' => ("Equal", false),
                '+' => ("Equal", true),
                '[' => ("BracketLeft", false),
                '{' => ("BracketLeft", true),
                ']' => ("BracketRight", false),
                '}' => ("BracketRight", true),
                '\\' => ("Backslash", false),
                '|' => ("Backslash", true),
                ';' => ("Semicolon", false),
                ':' => ("Semicolon", true),
                '\'' => ("Quote", false),
                '"' => ("Quote", true),
                '`' => ("Backquote", false),
                '~' => ("Backquote", true),
                ',' => ("Comma", false),
                '<' => ("Comma", true),
                '.' => ("Period", false),
                '>' => ("Period", true),
                '/' => ("Slash", false),
                '?' => ("Slash", true),
                _ => return None,
            };
            (n.into(), s)
        }
    };
    Key::from_web_name(&name).map(|k| (k, shift))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps() {
        let n = |k: Key| k.web_name();
        assert_eq!(us_key('a').map(|(k, s)| (n(k), s)), Some(("KeyA", false)));
        assert_eq!(us_key('Z').map(|(k, s)| (n(k), s)), Some(("KeyZ", true)));
        assert_eq!(us_key('@').map(|(k, s)| (n(k), s)), Some(("Digit2", true)));
        assert_eq!(us_key('\n').map(|(k, s)| (n(k), s)), Some(("Enter", false)));
        assert!(us_key('é').is_none());
        assert!(us_key('\r').is_none());
    }

    #[test]
    fn every_ascii_printable_maps() {
        for c in ' '..='~' {
            assert!(us_key(c).is_some(), "{c:?}");
        }
    }
}
