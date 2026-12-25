//! Key combinations for synthetic keyboard input (`key` steps).
//!
//! A combination is written as modifiers and one key joined by `+`:
//! `return`, `escape`, `ctrl+a`, `cmd+shift+g`, `alt+left`, `f5`. Names are
//! case-insensitive. The parser only knows the platform independent vocabulary;
//! each backend maps [`Key`] to its own key codes.

use std::fmt;

/// Longest accepted combination text, to keep error messages readable.
const MAX_LEN: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Command on macOS, the Super key elsewhere.
    pub meta: bool,
}

impl Modifiers {
    pub(crate) fn parse_one(text: &str) -> Result<Self, ()> {
        let mut modifiers = Self::default();
        parse_modifier(&text.trim().to_ascii_lowercase(), &mut modifiers)
            .then_some(modifiers)
            .ok_or(())
    }

    pub fn is_empty(self) -> bool {
        !(self.shift || self.ctrl || self.alt || self.meta)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A printable key without shift: a letter (lower case), a digit or one of
    /// `` ` - = [ ] \ ; ' , . / ``.
    Char(char),
    Return,
    Escape,
    Tab,
    Space,
    /// The key above Return that deletes backwards.
    Backspace,
    ForwardDelete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    /// `F(1)` to `F(20)`.
    F(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    pub key: Key,
}

/// Punctuation keys that can be named by their own character.
const PUNCTUATION: &str = "`-=[]\\;',./";

const MODIFIER_HELP: &str = "cmd (command, super, meta), ctrl (control), alt (opt, option), shift";

fn parse_modifier(token: &str, m: &mut Modifiers) -> bool {
    match token {
        "cmd" | "command" | "super" | "meta" | "win" => m.meta = true,
        "ctrl" | "control" => m.ctrl = true,
        "alt" | "opt" | "option" => m.alt = true,
        "shift" => m.shift = true,
        _ => return false,
    }
    true
}

fn parse_key(token: &str) -> Result<Key, String> {
    let named = match token {
        "return" | "enter" => Some(Key::Return),
        "escape" | "esc" => Some(Key::Escape),
        "tab" => Some(Key::Tab),
        "space" => Some(Key::Space),
        "backspace" => Some(Key::Backspace),
        "forwarddelete" | "del" => Some(Key::ForwardDelete),
        "left" | "arrowleft" => Some(Key::Left),
        "right" | "arrowright" => Some(Key::Right),
        "up" | "arrowup" => Some(Key::Up),
        "down" | "arrowdown" => Some(Key::Down),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "pgup" => Some(Key::PageUp),
        "pagedown" | "pgdn" => Some(Key::PageDown),
        "minus" => Some(Key::Char('-')),
        "equal" | "equals" => Some(Key::Char('=')),
        "comma" => Some(Key::Char(',')),
        "period" | "dot" => Some(Key::Char('.')),
        "slash" => Some(Key::Char('/')),
        "backslash" => Some(Key::Char('\\')),
        "semicolon" => Some(Key::Char(';')),
        "quote" | "apostrophe" => Some(Key::Char('\'')),
        "grave" | "backtick" => Some(Key::Char('`')),
        "leftbracket" => Some(Key::Char('[')),
        "rightbracket" => Some(Key::Char(']')),
        _ => None,
    };
    if let Some(key) = named {
        return Ok(key);
    }
    if token == "delete" {
        return Err(
            "'delete' is ambiguous: use backspace (deletes backwards) or forwarddelete".into(),
        );
    }
    if let Some(n) = token.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()) {
        if (1..=20).contains(&n) && token[1..].bytes().all(|b| b.is_ascii_digit()) {
            return Ok(Key::F(n));
        }
        return Err(format!("'{token}': function keys go from f1 to f20"));
    }
    let mut chars = token.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() || PUNCTUATION.contains(c) {
            return Ok(Key::Char(c.to_ascii_lowercase()));
        }
        if !c.is_ascii() {
            return Err(format!(
                "'{c}' is not a key name; use a type step to enter text"
            ));
        }
        if c == '+' {
            return Err("the + key is shift+equal".into());
        }
        return Err(format!(
            "'{c}' is not an unshifted key: name the key and add shift (for example shift+1)"
        ));
    }
    Err(format!(
        "'{token}' is not a key name (examples: return, escape, tab, space, backspace, forwarddelete, left, home, pageup, f5, a, 7, comma)"
    ))
}

impl KeyCombo {
    /// Parses `ctrl+a`, `cmd+shift+g`, `escape`. The last element is the key,
    /// everything before it a modifier.
    pub fn parse(text: &str) -> Result<KeyCombo, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("empty key combination".into());
        }
        if text.chars().count() > MAX_LEN {
            return Err(format!(
                "a key combination has at most {MAX_LEN} characters"
            ));
        }
        let lower = text.to_lowercase();
        let tokens: Vec<&str> = lower.split('+').map(str::trim).collect();
        let (key, modifier_tokens) = tokens.split_last().expect("split gives one element");
        if key.is_empty() || modifier_tokens.iter().any(|t| t.is_empty()) {
            return Err(
                "empty key name between '+' signs (the + key itself is shift+equal)".into(),
            );
        }
        let mut modifiers = Modifiers::default();
        for token in modifier_tokens {
            if !parse_modifier(token, &mut modifiers) {
                return Err(format!(
                    "'{token}' is not a modifier (use {MODIFIER_HELP}); the key goes last"
                ));
            }
        }
        // A lone modifier name ("shift") is not a key to press.
        if parse_modifier(key, &mut Modifiers::default()) {
            return Err(format!(
                "'{key}' is a modifier; add the key to press after it (for example {key}+a)"
            ));
        }
        Ok(KeyCombo {
            modifiers,
            key: parse_key(key)?,
        })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Char(c) => write!(f, "{c}"),
            Key::Return => f.write_str("return"),
            Key::Escape => f.write_str("escape"),
            Key::Tab => f.write_str("tab"),
            Key::Space => f.write_str("space"),
            Key::Backspace => f.write_str("backspace"),
            Key::ForwardDelete => f.write_str("forwarddelete"),
            Key::Left => f.write_str("left"),
            Key::Right => f.write_str("right"),
            Key::Up => f.write_str("up"),
            Key::Down => f.write_str("down"),
            Key::Home => f.write_str("home"),
            Key::End => f.write_str("end"),
            Key::PageUp => f.write_str("pageup"),
            Key::PageDown => f.write_str("pagedown"),
            Key::F(n) => write!(f, "f{n}"),
        }
    }
}

/// The canonical spelling: modifiers in the order cmd, ctrl, alt, shift, then the key.
impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.modifiers;
        for (on, name) in [
            (m.meta, "cmd"),
            (m.ctrl, "ctrl"),
            (m.alt, "alt"),
            (m.shift, "shift"),
        ] {
            if on {
                write!(f, "{name}+")?;
            }
        }
        write!(f, "{}", self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(text: &str) -> KeyCombo {
        KeyCombo::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn plain_keys_and_named_keys() {
        assert_eq!(combo("return").key, Key::Return);
        assert_eq!(combo("Enter").key, Key::Return);
        assert_eq!(combo("ESC").key, Key::Escape);
        assert_eq!(combo("escape").modifiers, Modifiers::default());
        assert_eq!(combo("a").key, Key::Char('a'));
        assert_eq!(combo("7").key, Key::Char('7'));
        assert_eq!(combo("F12").key, Key::F(12));
        assert_eq!(combo("pagedown").key, Key::PageDown);
        assert_eq!(combo("space").key, Key::Space);
        assert_eq!(combo(",").key, Key::Char(','));
        assert_eq!(combo("comma").key, Key::Char(','));
        assert_eq!(combo("equal").key, Key::Char('='));
    }

    #[test]
    fn modifiers_in_any_order_and_spelling() {
        let c = combo("cmd+shift+g");
        assert_eq!(
            c.modifiers,
            Modifiers {
                meta: true,
                shift: true,
                ..Modifiers::default()
            }
        );
        assert_eq!(c.key, Key::Char('g'));
        assert_eq!(combo("Shift+Command+G"), c);
        assert_eq!(combo(" ctrl + a "), combo("control+a"));
        let all = combo("super+ctrl+opt+shift+left");
        assert!(
            all.modifiers.meta && all.modifiers.ctrl && all.modifiers.alt && all.modifiers.shift
        );
        assert_eq!(all.key, Key::Left);
    }

    #[test]
    fn display_is_a_canonical_spelling_that_parses_back() {
        for text in [
            "cmd+shift+g",
            "ctrl+a",
            "alt+left",
            "escape",
            "f5",
            "ctrl+equal",
            "return",
        ] {
            let c = combo(text);
            assert_eq!(combo(&c.to_string()), c, "{text} -> {c}");
        }
        assert_eq!(combo("shift+cmd+G").to_string(), "cmd+shift+g");
    }

    #[test]
    fn mistakes_are_explained() {
        for (text, fragment) in [
            ("", "empty"),
            ("   ", "empty"),
            ("cmd+", "empty key name"),
            ("+a", "empty key name"),
            ("cmd++", "empty key name"),
            ("shift", "is a modifier"),
            ("cmd+shift", "is a modifier"),
            ("hyper+a", "not a modifier"),
            ("cmd+nonsense", "not a key name"),
            ("delete", "ambiguous"),
            ("f21", "f1 to f20"),
            ("f0", "f1 to f20"),
            ("ctrl+한", "type step"),
            ("!", "shift"),
            ("a+b", "not a modifier"),
        ] {
            let e = KeyCombo::parse(text).unwrap_err();
            assert!(e.contains(fragment), "{text:?}: {e}");
        }
        let long = format!("cmd+{}", "a".repeat(100));
        assert!(KeyCombo::parse(&long).unwrap_err().contains("at most"));
    }
}
