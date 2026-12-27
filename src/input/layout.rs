//! Which characters and keysyms a keyboard layout can produce.
//!
//! Mutter turns a keysym into a key press by searching the active layout for a key that
//! has it on level 1, 2 or 3 (plain, Shift, AltGr) and drops it silently if there is none.
//! This module mirrors that search, so we know beforehand when a character cannot be typed.

use std::collections::{HashMap, HashSet};

use kbvm::xkb::Context;
use kbvm::xkb::diagnostic::{Diagnostic, DiagnosticKind};
use kbvm::xkb::rmlvo::Group;

use crate::error::{Error, Result};

/// Mutter handles the first three levels: plain, Shift and AltGr.
const MAX_LEVELS: usize = 3;
const RETURN: u32 = 0xff0d;

#[derive(Clone)]
pub struct Layout {
    id: String,
    keysyms: HashSet<u32>,
    chars: HashMap<char, u32>,
    /// Evdev code of the first key that has the keysym without modifiers.
    evdev: HashMap<u32, u32>,
}

impl std::fmt::Debug for Layout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Layout({})", self.id)
    }
}

impl Layout {
    /// Loads a layout by its XKB id, as the Shell reports it: `us`, `rs`, `rs+latin`.
    pub fn load(id: &str) -> Result<Self> {
        let (name, variant) = id.split_once('+').unwrap_or((id, ""));
        let groups: Vec<_> = Group::from_layouts_and_variants(name, variant).collect();
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        let keymap =
            Context::default().keymap_from_names(&mut diagnostics, None, None, Some(&groups), None);

        let mut layout = Layout {
            id: id.to_owned(),
            keysyms: HashSet::new(),
            chars: HashMap::new(),
            evdev: HashMap::new(),
        };
        let mut keys: Vec<_> = keymap.keys().collect();
        // Mutter takes the first matching keycode, so go in keycode order.
        keys.sort_by_key(|k| k.keycode().raw());
        for key in keys {
            let Some(Some(group)) = key.groups().next() else {
                continue;
            };
            for (level, symbols) in group.levels().take(MAX_LEVELS).enumerate() {
                for keysym in symbols.symbols() {
                    let raw = keysym.0;
                    layout.keysyms.insert(raw);
                    if let Some(c) = keysym.char() {
                        layout.chars.entry(c).or_insert(raw);
                    }
                    if level == 0 {
                        layout
                            .evdev
                            .entry(raw)
                            .or_insert_with(|| key.keycode().to_evdev());
                    }
                }
            }
        }
        // An unknown layout or variant only shows up as a missing symbols file.
        let missing_file = diagnostics
            .iter()
            .any(|d| d.kind() == DiagnosticKind::FileNotFound);
        if missing_file || !layout.keysyms.contains(&RETURN) {
            return Err(Error::InvalidArgument(format!(
                "keyboard layout {id:?} is unknown"
            )));
        }
        Ok(layout)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn has_keysym(&self, keysym: u32) -> bool {
        self.keysyms.contains(&keysym)
    }

    /// The keysym that types `c`, if the layout has one. A line feed types Return.
    pub fn keysym_for_char(&self, c: char) -> Option<u32> {
        let c = if c == '\n' { '\r' } else { c };
        self.chars.get(&c).copied()
    }

    /// The characters of `text` this layout cannot type, without repeats, in order.
    pub fn missing(&self, text: &str) -> Vec<char> {
        let mut seen = HashSet::new();
        text.chars()
            .filter(|&c| self.keysym_for_char(c).is_none() && seen.insert(c))
            .collect()
    }

    /// The evdev code of the key that produces `keysym` without modifiers.
    pub fn evdev_for_keysym(&self, keysym: u32) -> Option<u32> {
        self.evdev.get(&keysym).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_types_ascii_but_not_latin_extended_or_cjk() {
        let us = Layout::load("us").unwrap();
        assert!(us.missing("Hello, World! 123 ~`|{}\n\t").is_empty());
        assert_eq!(
            us.missing("čćž 日本 🙂 č"),
            vec!['č', 'ć', 'ž', '日', '本', '🙂']
        );
    }

    #[test]
    fn serbian_cyrillic_has_cyrillic_but_no_latin_letters() {
        let rs = Layout::load("rs").unwrap();
        assert!(rs.missing("Здраво свете ЂђЖжЉљЊњЋћЏџ").is_empty());
        assert!(rs.missing("123 .,").is_empty());
        let missing = rs.missing("vs");
        assert_eq!(missing, vec!['v', 's']);
        assert!(!rs.has_keysym(u32::from('v')));
    }

    #[test]
    fn serbian_latin_variant_has_the_serbian_letters() {
        let latin = Layout::load("rs+latin").unwrap();
        assert!(latin.missing("čćšđž ČĆŠĐŽ hello").is_empty());
        assert!(!latin.missing("Здраво").is_empty());
    }

    #[test]
    fn newline_types_return_and_tab_types_tab() {
        let us = Layout::load("us").unwrap();
        assert_eq!(us.keysym_for_char('\n'), Some(RETURN));
        assert_eq!(us.keysym_for_char('\t'), Some(0xff09));
    }

    #[test]
    fn letters_resolve_to_their_own_keysyms() {
        let us = Layout::load("us").unwrap();
        assert_eq!(us.keysym_for_char('a'), Some(0x61));
        assert_eq!(us.keysym_for_char('A'), Some(0x41));
    }

    #[test]
    fn us_positions_come_from_the_evdev_key_table() {
        let us = Layout::load("us").unwrap();
        // KEY_V is 47, KEY_A is 30, KEY_S is 31.
        assert_eq!(us.evdev_for_keysym(u32::from('v')), Some(47));
        assert_eq!(us.evdev_for_keysym(u32::from('a')), Some(30));
        assert_eq!(us.evdev_for_keysym(u32::from('s')), Some(31));
        // Upper case is on the second level, so it has no unmodified key.
        assert_eq!(us.evdev_for_keysym(u32::from('V')), None);
    }

    #[test]
    fn unknown_layouts_are_rejected() {
        assert_eq!(
            Layout::load("no-such-layout").unwrap_err().code(),
            "invalid_argument"
        );
    }
}
