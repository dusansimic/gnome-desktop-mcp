//! Key names, chords such as `ctrl+shift+s`, and how they become Mutter key events.

use kbvm::Keysym;

use super::layout::Layout;
use crate::error::{Error, Result};

const SHIFT_L: u32 = 0xffe1;
const CONTROL_L: u32 = 0xffe3;
const ALT_L: u32 = 0xffe9;
const SUPER_L: u32 = 0xffeb;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Super,
    AltGr,
}

impl Modifier {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Self::Ctrl,
            "shift" => Self::Shift,
            "alt" => Self::Alt,
            "super" | "meta" | "win" | "cmd" => Self::Super,
            "altgr" => Self::AltGr,
            _ => return None,
        })
    }

    pub fn keysym(self) -> u32 {
        match self {
            Self::Ctrl => CONTROL_L,
            Self::Shift => SHIFT_L,
            Self::Alt => ALT_L,
            Self::Super => SUPER_L,
            Self::AltGr => ISO_LEVEL3_SHIFT,
        }
    }
}

/// A modifier-less key, or a key with modifiers held while it is pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<Modifier>,
    pub keysym: u32,
    /// The key as the caller wrote it, for error messages.
    pub name: String,
}

/// How a key reaches Mutter: by keysym, which Mutter looks up in the active layout, or by
/// evdev keycode, which does not depend on the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Keysym(u32),
    Evdev(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub down: bool,
}

const NAMED_KEYS: [(&str, &str); 24] = [
    ("enter", "Return"),
    ("esc", "Escape"),
    ("del", "Delete"),
    ("ins", "Insert"),
    ("pgup", "Prior"),
    ("pageup", "Prior"),
    ("page_up", "Prior"),
    ("pgdn", "Next"),
    ("pagedown", "Next"),
    ("page_down", "Next"),
    ("plus", "plus"),
    ("minus", "minus"),
    ("comma", "comma"),
    ("period", "period"),
    ("dot", "period"),
    ("slash", "slash"),
    ("backslash", "backslash"),
    ("equal", "equal"),
    ("semicolon", "semicolon"),
    ("apostrophe", "apostrophe"),
    ("grave", "grave"),
    ("backtick", "grave"),
    ("capslock", "Caps_Lock"),
    ("printscreen", "Print"),
];

fn key_keysym(name: &str) -> Option<u32> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(Keysym::from_char(c).0);
    }
    let lower = name.to_ascii_lowercase();
    let xkb_name = NAMED_KEYS
        .iter()
        .find(|(alias, _)| *alias == lower)
        .map_or(name, |(_, xkb)| xkb);
    // XKB names such as Return, BackSpace, F5, KP_Enter.
    let keysym = Keysym::from_str_insensitive(xkb_name)?;
    keysym.is_valid().then_some(keysym.0)
}

/// Parses `a`, `Return`, `F5`, `ctrl+s`, `ctrl+shift+Tab`, `ctrl++` and the like.
pub fn parse_chord(input: &str) -> Result<Chord> {
    let invalid = |reason: &str| Error::InvalidKey {
        key: input.to_owned(),
        reason: reason.to_owned(),
    };
    let text = input.trim();
    if text.is_empty() {
        return Err(invalid("it is empty"));
    }
    let (modifier_part, key_part) = if text == "+" {
        ("", "+")
    } else if let Some(rest) = text.strip_suffix("++") {
        (rest, "+")
    } else if let Some((rest, key)) = text.rsplit_once('+') {
        (rest, key)
    } else {
        ("", text)
    };

    let mut modifiers = Vec::new();
    if !modifier_part.is_empty() {
        for word in modifier_part.split('+') {
            let modifier = Modifier::parse(word)
                .ok_or_else(|| invalid(&format!("{word:?} is not a modifier")))?;
            if modifiers.contains(&modifier) {
                return Err(invalid(&format!("{word:?} is repeated")));
            }
            modifiers.push(modifier);
        }
    }
    if key_part.is_empty() {
        return Err(invalid("the key after the last + is missing"));
    }
    // A modifier as the last word is a tap of that modifier key: "ctrl+shift".
    let keysym = match Modifier::parse(key_part) {
        Some(modifier) if !modifiers.contains(&modifier) => modifier.keysym(),
        _ => key_keysym(key_part).ok_or_else(|| invalid(&format!("{key_part:?} is not a key")))?,
    };
    Ok(Chord {
        modifiers,
        keysym,
        name: key_part.to_owned(),
    })
}

/// Picks how to send each key of a chord for the active layout.
///
/// Keysyms are looked up in the active layout. A shortcut key that the layout lacks (`v`
/// on a Cyrillic layout) falls back to the evdev keycode at its place on a US keyboard.
/// A key that cannot be found either way is an error, because Mutter would drop it silently.
pub fn resolve(chord: &Chord, layout: &Layout, us: &Layout) -> Result<(Vec<Key>, Key)> {
    let mut modifiers = chord.modifiers.clone();
    let key = if layout.has_keysym(chord.keysym) {
        Key::Keysym(chord.keysym)
    } else {
        let shortcut = modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Ctrl | Modifier::Alt | Modifier::Super));
        let lower = Keysym(chord.keysym).to_lowercase().0;
        let evdev = shortcut.then(|| us.evdev_for_keysym(lower)).flatten();
        match evdev {
            Some(code) => {
                // The keysym path would have pressed Shift for an upper case letter.
                if lower != chord.keysym && !modifiers.contains(&Modifier::Shift) {
                    modifiers.push(Modifier::Shift);
                }
                Key::Evdev(code)
            }
            None => {
                return Err(Error::KeyUnavailable {
                    key: chord.name.clone(),
                    layout: layout.id().to_owned(),
                });
            }
        }
    };
    let modifiers = modifiers.iter().map(|m| Key::Keysym(m.keysym())).collect();
    Ok((modifiers, key))
}

/// The events of one key press: modifiers down in the given order, the key down and up,
/// then the modifiers up in reverse order.
pub fn press_events(modifiers: &[Key], key: Key) -> Vec<KeyEvent> {
    let mut events: Vec<KeyEvent> = modifiers
        .iter()
        .map(|&key| KeyEvent { key, down: true })
        .collect();
    events.push(KeyEvent { key, down: true });
    events.push(KeyEvent { key, down: false });
    events.extend(
        modifiers
            .iter()
            .rev()
            .map(|&key| KeyEvent { key, down: false }),
    );
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layouts() -> (Layout, Layout, Layout) {
        (
            Layout::load("us").unwrap(),
            Layout::load("rs").unwrap(),
            Layout::load("rs+latin").unwrap(),
        )
    }

    #[test]
    fn parses_plain_keys_and_names() {
        assert_eq!(parse_chord("a").unwrap().keysym, 0x61);
        assert_eq!(parse_chord("A").unwrap().keysym, 0x41);
        assert_eq!(parse_chord("Return").unwrap().keysym, 0xff0d);
        assert_eq!(parse_chord("enter").unwrap().keysym, 0xff0d);
        assert_eq!(parse_chord("Esc").unwrap().keysym, 0xff1b);
        assert_eq!(parse_chord("BackSpace").unwrap().keysym, 0xff08);
        assert_eq!(parse_chord("F5").unwrap().keysym, 0xffc2);
        assert_eq!(parse_chord("PageDown").unwrap().keysym, 0xff56);
        assert_eq!(parse_chord("space").unwrap().keysym, 0x20);
        assert_eq!(parse_chord("č").unwrap().keysym, 0x1e8);
    }

    #[test]
    fn parses_chords_in_order() {
        let chord = parse_chord("ctrl+shift+s").unwrap();
        assert_eq!(chord.modifiers, [Modifier::Ctrl, Modifier::Shift]);
        assert_eq!(chord.keysym, 0x73);
        let chord = parse_chord("Alt+Tab").unwrap();
        assert_eq!(chord.modifiers, [Modifier::Alt]);
        assert_eq!(chord.keysym, 0xff09);
        assert_eq!(
            parse_chord("super+control+altgr+x").unwrap().modifiers,
            [Modifier::Super, Modifier::Ctrl, Modifier::AltGr]
        );
    }

    #[test]
    fn plus_can_be_the_key() {
        assert_eq!(parse_chord("+").unwrap().keysym, u32::from('+'));
        let chord = parse_chord("ctrl++").unwrap();
        assert_eq!(chord.modifiers, [Modifier::Ctrl]);
        assert_eq!(chord.keysym, u32::from('+'));
        assert_eq!(parse_chord("ctrl+plus").unwrap().keysym, u32::from('+'));
    }

    #[test]
    fn a_trailing_modifier_is_a_tap_of_that_key() {
        let chord = parse_chord("ctrl+shift").unwrap();
        assert_eq!(chord.modifiers, [Modifier::Ctrl]);
        assert_eq!(chord.keysym, SHIFT_L);
        assert_eq!(parse_chord("shift").unwrap().keysym, SHIFT_L);
    }

    #[test]
    fn rejects_nonsense() {
        for bad in [
            "",
            "  ",
            "ctrl+",
            "ctrl+nosuchkey",
            "foo+a",
            "ctrl+ctrl+a",
            "ctrl+shift+",
        ] {
            let e = parse_chord(bad).unwrap_err();
            assert_eq!(e.code(), "invalid_key", "{bad:?}");
        }
    }

    #[test]
    fn press_order_releases_modifiers_in_reverse() {
        let a = Key::Keysym(1);
        let b = Key::Keysym(2);
        let k = Key::Keysym(3);
        let events = press_events(&[a, b], k);
        let expected = [
            (a, true),
            (b, true),
            (k, true),
            (k, false),
            (b, false),
            (a, false),
        ];
        assert_eq!(
            events.iter().map(|e| (e.key, e.down)).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn shortcut_keys_use_the_layout_when_it_has_them() {
        let (us, _, _) = layouts();
        let (mods, key) = resolve(&parse_chord("ctrl+v").unwrap(), &us, &us).unwrap();
        assert_eq!(key, Key::Keysym(0x76));
        assert_eq!(mods, [Key::Keysym(CONTROL_L)]);
    }

    #[test]
    fn shortcuts_fall_back_to_the_us_keycode_on_a_cyrillic_layout() {
        let (us, rs, _) = layouts();
        let (_, key) = resolve(&parse_chord("ctrl+v").unwrap(), &rs, &us).unwrap();
        assert_eq!(key, Key::Evdev(47));
        let (_, key) = resolve(&parse_chord("ctrl+s").unwrap(), &rs, &us).unwrap();
        assert_eq!(key, Key::Evdev(31));
        let (_, key) = resolve(&parse_chord("alt+a").unwrap(), &rs, &us).unwrap();
        assert_eq!(key, Key::Evdev(30));
    }

    #[test]
    fn upper_case_shortcut_letters_add_shift_in_the_fallback() {
        let (us, rs, _) = layouts();
        let (mods, key) = resolve(&parse_chord("ctrl+V").unwrap(), &rs, &us).unwrap();
        assert_eq!(key, Key::Evdev(47));
        assert_eq!(mods, [Key::Keysym(CONTROL_L), Key::Keysym(SHIFT_L)]);
    }

    #[test]
    fn serbian_latin_has_v_so_no_fallback_is_needed() {
        let (us, _, latin) = layouts();
        let (_, key) = resolve(&parse_chord("ctrl+v").unwrap(), &latin, &us).unwrap();
        assert_eq!(key, Key::Keysym(0x76));
    }

    #[test]
    fn plain_keys_the_layout_lacks_are_errors_not_silent_drops() {
        let (us, rs, _) = layouts();
        let e = resolve(&parse_chord("v").unwrap(), &rs, &us).unwrap_err();
        assert_eq!(e.code(), "key_unavailable");
        assert!(e.to_string().contains("rs"));
        // Shift alone does not make it a shortcut.
        let e = resolve(&parse_chord("shift+v").unwrap(), &rs, &us).unwrap_err();
        assert_eq!(e.code(), "key_unavailable");
    }

    #[test]
    fn keys_missing_from_us_too_are_errors() {
        let (us, _, _) = layouts();
        let e = resolve(&parse_chord("ctrl+č").unwrap(), &us, &us).unwrap_err();
        assert_eq!(e.code(), "key_unavailable");
    }
}
