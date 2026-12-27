//! The YAML of a recipe as a tree that remembers where each part came from.
//!
//! The file is first read into this tree, and only then turned into steps. That way every
//! problem can name its line and column, one bad step does not hide the others, and a
//! variable can only ever change a string value, never the shape of the file.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_saphyr::Spanned;

use super::problem::{Loc, Problem, Problems};

/// A recipe file is small. This stops a huge file early.
pub const MAX_BYTES: usize = 1 << 20;

#[derive(Debug)]
pub struct Node {
    pub loc: Loc,
    pub kind: Kind,
}

#[derive(Debug)]
pub enum Kind {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<Node>),
    Map(Vec<(Key, Node)>),
}

#[derive(Debug)]
pub struct Key {
    pub name: String,
    pub loc: Loc,
}

impl Node {
    /// What the node is, for messages such as "expected text, found a list".
    pub fn describe(&self) -> &'static str {
        match self.kind {
            Kind::Null => "nothing",
            Kind::Bool(_) => "a yes/no value",
            Kind::Int(_) | Kind::Float(_) => "a number",
            Kind::Str(_) => "text",
            Kind::Seq(_) => "a list",
            Kind::Map(_) => "a mapping",
        }
    }
}

fn loc_of(location: serde_saphyr::Location) -> Loc {
    Loc {
        line: u32::try_from(location.line()).unwrap_or(u32::MAX),
        column: u32::try_from(location.column()).unwrap_or(u32::MAX),
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let spanned = Spanned::<Kind>::deserialize(deserializer)?;
        Ok(Node {
            loc: loc_of(spanned.referenced),
            kind: spanned.value,
        })
    }
}

struct KindVisitor;

impl<'de> Visitor<'de> for KindVisitor {
    type Value = Kind;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML value")
    }

    fn visit_unit<E>(self) -> Result<Kind, E> {
        Ok(Kind::Null)
    }

    fn visit_none<E>(self) -> Result<Kind, E> {
        Ok(Kind::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Kind, E> {
        Ok(Kind::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Kind, E> {
        Ok(Kind::Int(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Kind, E> {
        i64::try_from(v)
            .map(Kind::Int)
            .map_err(|_| E::custom("the number is too large"))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Kind, E> {
        Ok(Kind::Float(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Kind, E> {
        Ok(Kind::Str(v.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Kind, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<Node>()? {
            items.push(item);
        }
        Ok(Kind::Seq(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Kind, A::Error> {
        let mut entries = Vec::new();
        while let Some((key, value)) = map.next_entry::<Spanned<String>, Node>()? {
            let key = Key {
                loc: loc_of(key.referenced),
                name: key.value,
            };
            entries.push((key, value));
        }
        Ok(Kind::Map(entries))
    }
}

impl<'de> Deserialize<'de> for Kind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(KindVisitor)
    }
}

/// Reads the text into a tree. A syntax error is the only problem returned; the parser
/// stops at the first one.
pub fn parse(text: &str) -> Result<Node, Problems> {
    let fail = |loc: Loc, message: String| Problems(vec![Problem::new(None, "", loc, message)]);
    if text.len() > MAX_BYTES {
        return Err(fail(
            Loc::NONE,
            format!("the recipe is larger than {} KiB", MAX_BYTES / 1024),
        ));
    }
    let options = serde_saphyr::options! { with_snippet: false };
    serde_saphyr::from_str_with_options::<Node>(text, options).map_err(|e| {
        let loc = e.location().map(loc_of).unwrap_or(Loc::NONE);
        fail(loc, syntax_message(&e.to_string()))
    })
}

/// The parser puts the position at the end of its message; the problem has it on its own.
fn syntax_message(message: &str) -> String {
    let message = message.trim();
    let without_prefix = message
        .strip_prefix("error: ")
        .and_then(|rest| rest.split_once(": "))
        .filter(|(position, _)| position.starts_with("line "))
        .map_or(message, |(_, rest)| rest);
    match without_prefix.rfind(" at line ") {
        Some(at) if is_position(&without_prefix[at + " at line ".len()..]) => {
            without_prefix[..at].to_owned()
        }
        _ => without_prefix.to_owned(),
    }
}

/// `3` or `3, column 9`.
fn is_position(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match text.split_once(", column ") {
        Some((line, column)) => digits(line) && digits(column),
        None => digits(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(node: &'a Node, key: &str) -> &'a Node {
        let Kind::Map(entries) = &node.kind else {
            panic!("not a map")
        };
        &entries.iter().find(|(k, _)| k.name == key).unwrap().1
    }

    #[test]
    fn values_and_keys_keep_their_position() {
        let tree = parse("a: 1\nb:\n  - x: \"s\"\n    y: 2.5\nc: true\nd:\n").unwrap();
        assert_eq!(tree.loc, Loc { line: 1, column: 1 });
        assert!(matches!(get(&tree, "a").kind, Kind::Int(1)));
        assert_eq!(get(&tree, "a").loc, Loc { line: 1, column: 4 });
        let Kind::Seq(items) = &get(&tree, "b").kind else {
            panic!()
        };
        assert_eq!(items[0].loc.line, 3);
        let Kind::Map(entries) = &items[0].kind else {
            panic!()
        };
        assert_eq!(entries[1].0.loc, Loc { line: 4, column: 5 });
        assert!(matches!(entries[1].1.kind, Kind::Float(v) if v == 2.5));
        assert!(matches!(get(&tree, "c").kind, Kind::Bool(true)));
        assert!(matches!(get(&tree, "d").kind, Kind::Null));
    }

    #[test]
    fn syntax_errors_have_a_position_and_a_plain_message() {
        let p = parse("a: [1\n").unwrap_err();
        let p = &p.0[0];
        assert_eq!((p.line, p.column), (Some(1), Some(4)));
        assert_eq!(p.message, "unclosed bracket '['");
    }

    #[test]
    fn duplicate_keys_and_second_documents_are_refused() {
        let p = parse("a: 1\na: 2\n").unwrap_err();
        assert!(p.0[0].message.contains("duplicate mapping key"), "{p}");
        let p = parse("a: 1\n---\nb: 2\n").unwrap_err();
        assert!(p.0[0].message.contains("multiple YAML documents"), "{p}");
    }

    #[test]
    fn a_huge_file_is_refused_before_it_is_parsed() {
        let p = parse(&"a: 1\n".repeat(MAX_BYTES)).unwrap_err();
        assert!(p.0[0].message.contains("larger than"), "{p}");
    }

    #[test]
    fn the_position_suffix_is_cut_from_messages() {
        assert_eq!(syntax_message("oops at line 3, column 9"), "oops");
        assert_eq!(
            syntax_message("error: line 2 column 1: duplicate mapping key: a"),
            "duplicate mapping key: a"
        );
        assert_eq!(
            syntax_message("a text at line breaks"),
            "a text at line breaks"
        );
    }
}
