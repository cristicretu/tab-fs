// CDP modifier bits, also used to build WebDriver modifier actions.
pub(super) const ALT: u8 = 1;
pub(super) const CTRL: u8 = 2;
pub(super) const META: u8 = 4;
pub(super) const SHIFT: u8 = 8;

// Unshifted and shifted US legends share a physical code and Windows VK.
const SYMBOLS: &[(char, char, &str, u8)] = &[
    ('0', ')', "Digit0", 48),
    ('1', '!', "Digit1", 49),
    ('2', '@', "Digit2", 50),
    ('3', '#', "Digit3", 51),
    ('4', '$', "Digit4", 52),
    ('5', '%', "Digit5", 53),
    ('6', '^', "Digit6", 54),
    ('7', '&', "Digit7", 55),
    ('8', '*', "Digit8", 56),
    ('9', '(', "Digit9", 57),
    (';', ':', "Semicolon", 186),
    ('=', '+', "Equal", 187),
    (',', '<', "Comma", 188),
    ('-', '_', "Minus", 189),
    ('.', '>', "Period", 190),
    ('/', '?', "Slash", 191),
    ('`', '~', "Backquote", 192),
    ('[', '{', "BracketLeft", 219),
    ('\\', '|', "Backslash", 220),
    (']', '}', "BracketRight", 221),
    ('\'', '"', "Quote", 222),
];

pub(super) struct Key {
    pub key: String,
    pub code: String,
    pub vk: u8,
    pub modifiers: u8,
    pub webdriver: char,
}

impl Key {
    // None means literal text without a corresponding US key.
    pub fn resolve(name: &str, mut modifiers: u8) -> Option<Self> {
        let (key, vk, webdriver) = match name {
            "Enter" | "Return" | "\n" | "\r" => ("Enter", 13, '\u{E007}'),
            "Tab" | "\t" => ("Tab", 9, '\u{E004}'),
            "Escape" | "Esc" => ("Escape", 27, '\u{E00C}'),
            "Backspace" => ("Backspace", 8, '\u{E003}'),
            "Delete" => ("Delete", 46, '\u{E017}'),
            "ArrowLeft" => ("ArrowLeft", 37, '\u{E012}'),
            "ArrowUp" => ("ArrowUp", 38, '\u{E013}'),
            "ArrowRight" => ("ArrowRight", 39, '\u{E014}'),
            "ArrowDown" => ("ArrowDown", 40, '\u{E015}'),
            "Home" => ("Home", 36, '\u{E011}'),
            "End" => ("End", 35, '\u{E010}'),
            "PageUp" => ("PageUp", 33, '\u{E00E}'),
            "PageDown" => ("PageDown", 34, '\u{E00F}'),
            "Space" | " " => (" ", 32, ' '),
            _ => {
                let mut chars = name.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                let (base, shifted, code, vk) = if ch.is_ascii_alphabetic() {
                    let upper = ch.to_ascii_uppercase();
                    (
                        ch.to_ascii_lowercase(),
                        upper,
                        format!("Key{upper}"),
                        upper as u8,
                    )
                } else {
                    let &(base, shifted, code, vk) =
                        SYMBOLS.iter().find(|&&(a, b, _, _)| ch == a || ch == b)?;
                    (base, shifted, code.to_owned(), vk)
                };
                if ch == shifted {
                    modifiers |= SHIFT;
                }
                let value = if modifiers & SHIFT != 0 {
                    shifted
                } else {
                    base
                };
                return Some(Self {
                    key: value.to_string(),
                    code,
                    vk,
                    modifiers,
                    webdriver: value,
                });
            }
        };
        let code = if key == " " { "Space" } else { key };
        Some(Self {
            key: key.into(),
            code: code.into(),
            vk,
            modifiers,
            webdriver,
        })
    }

    pub fn text(&self) -> Option<&str> {
        if self.modifiers & !SHIFT != 0 {
            return None;
        }
        match self.key.as_str() {
            "Enter" => Some("\r"),
            s if s.len() == 1 => Some(s),
            _ => None,
        }
    }
}

pub(super) fn shortcut(keys: &[String]) -> anyhow::Result<Key> {
    let mut modifiers = 0;
    let mut primary = None;
    for key in keys {
        match key.to_ascii_lowercase().as_str() {
            "alt" | "option" | "⌥" => modifiers |= ALT,
            "ctrl" | "control" | "⌃" => modifiers |= CTRL,
            "cmd" | "meta" | "command" | "super" | "⌘" => modifiers |= META,
            "shift" | "⇧" => modifiers |= SHIFT,
            _ => primary = Some(key),
        }
    }
    let name = primary.ok_or_else(|| anyhow::anyhow!("shortcut needs a primary key"))?;
    // Shortcut labels conventionally capitalize letters even without Shift.
    let key = if name.len() == 1 {
        name.to_ascii_lowercase()
    } else {
        name.clone()
    };
    Key::resolve(&key, modifiers).ok_or_else(|| anyhow::anyhow!("unsupported shortcut key: {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctl::{CtlCommand, parse_ctl_command};

    #[test]
    fn printable_ascii() {
        // Independent expected values in ASCII order, including both legends
        // of each punctuation key.
        let punctuation = [
            ("Space", 32),
            ("Digit1", 49),
            ("Quote", 222),
            ("Digit3", 51),
            ("Digit4", 52),
            ("Digit5", 53),
            ("Digit7", 55),
            ("Quote", 222),
            ("Digit9", 57),
            ("Digit0", 48),
            ("Digit8", 56),
            ("Equal", 187),
            ("Comma", 188),
            ("Minus", 189),
            ("Period", 190),
            ("Slash", 191),
            ("Semicolon", 186),
            ("Semicolon", 186),
            ("Comma", 188),
            ("Equal", 187),
            ("Period", 190),
            ("Slash", 191),
            ("Digit2", 50),
            ("BracketLeft", 219),
            ("Backslash", 220),
            ("BracketRight", 221),
            ("Digit6", 54),
            ("Minus", 189),
            ("Backquote", 192),
            ("BracketLeft", 219),
            ("Backslash", 220),
            ("BracketRight", 221),
            ("Backquote", 192),
        ];
        let mut symbols = punctuation.into_iter();
        for ch in ' '..='~' {
            let name = ch.to_string();
            let key = Key::resolve(&name, 0).unwrap();
            let (code, vk) = if ch.is_ascii_alphabetic() {
                let upper = ch.to_ascii_uppercase();
                (format!("Key{upper}"), upper as u8)
            } else if ch.is_ascii_digit() {
                (format!("Digit{ch}"), ch as u8)
            } else {
                let (code, vk) = symbols.next().unwrap();
                (code.to_owned(), vk)
            };
            let shifted = ch.is_ascii_uppercase() || r#"!@#$%^&*()_+{}|:"<>?~"#.contains(ch);
            assert_eq!(key.key, name);
            assert_eq!(key.text(), Some(name.as_str()));
            assert_eq!(key.webdriver, ch);
            assert_eq!((key.code, key.vk), (code, vk), "{ch}");
            assert_eq!(key.modifiers, if shifted { SHIFT } else { 0 }, "{ch}");
        }
        assert!(symbols.next().is_none());
    }

    #[test]
    fn controls_and_unicode() {
        for name in ["\r", "\n", "Return", "Enter"] {
            let key = Key::resolve(name, 0).unwrap();
            assert_eq!(
                (key.code.as_str(), key.vk, key.text()),
                ("Enter", 13, Some("\r"))
            );
        }
        let tab = Key::resolve("\t", 0).unwrap();
        assert_eq!((tab.code.as_str(), tab.vk, tab.text()), ("Tab", 9, None));
        for name in ["é", "🙂", "中"] {
            assert!(Key::resolve(name, 0).is_none());
        }
    }

    #[test]
    fn shortcut_shift_comes_from_modifiers_or_symbols() {
        for (spec, expected, modifiers) in [
            ("Cmd+F", "f", META),
            ("Cmd+f", "f", META),
            ("Cmd+Shift+F", "F", META | SHIFT),
            ("Cmd+Shift+o", "O", META | SHIFT),
            ("Cmd++", "+", META | SHIFT),
            ("Ctrl+Shift+/", "?", CTRL | SHIFT),
            ("Alt+#", "#", ALT | SHIFT),
        ] {
            let CtlCommand::Shortcut { keys } =
                parse_ctl_command(&format!("shortcut {spec}")).unwrap()
            else {
                unreachable!()
            };
            let key = shortcut(&keys).unwrap();
            assert_eq!(
                (key.key.as_str(), key.modifiers),
                (expected, modifiers),
                "{spec}"
            );
            assert_eq!(key.text(), None);
        }
    }
}
