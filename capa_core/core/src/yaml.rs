//! A YAML document as the chain file parser reads it, with yaml-cpp 0.8's conversions: the file
//! format was defined by what yaml-cpp accepted, so a value reads as it did there. Parsing is
//! `yaml-rust2`'s; its syntax error texts differ from yaml-cpp's.

use std::collections::HashMap;
use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};

/// Where a node starts, 1-based, as yaml-cpp's messages count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mark {
    line: usize,
    column: usize,
}

impl Mark {
    fn of(m: Marker) -> Self {
        Self {
            line: m.line(),
            column: m.col() + 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Null(Mark),
    Scalar(String, Mark),
    Seq(Vec<Node>, Mark),
    Map(Vec<(Node, Node)>, Mark),
}

/// A conversion or iteration yaml-cpp refused, as its exception's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused(pub String);

impl Refused {
    fn bad_conversion(mark: Mark) -> Self {
        Self(format!(
            "error at line {}, column {}: bad conversion",
            mark.line, mark.column
        ))
    }
}

// yaml-cpp 0.8 read 499 nested sequences and not 500. yaml-rust2 refuses flow nesting past 255
// itself; this bounds block nesting, so that building and dropping the tree stays within the
// stack.
const MAX_DEPTH: usize = 499;

fn null_string(s: &str) -> bool {
    matches!(s, "" | "~" | "null" | "Null" | "NULL")
}

fn scalar(value: String, style: TScalarStyle, tag: Option<&Tag>, mark: Mark) -> Node {
    if style == TScalarStyle::Plain && tag.is_none() && null_string(&value) {
        Node::Null(mark)
    } else {
        Node::Scalar(value, mark)
    }
}

enum Open {
    Seq(Vec<Node>, Mark, usize),
    /// The entries so far, and a key waiting for its value.
    Map(Vec<(Node, Node)>, Option<Node>, Mark, usize),
}

/// The first document of `text`, as yaml-cpp's `LoadFile` reads only the first. An empty stream
/// is a null document. The error is the parser's text.
pub fn load(text: &str) -> Result<Node, String> {
    let mut parser = Parser::new_from_str(text);
    let mut anchors: HashMap<usize, Node> = HashMap::new();
    let mut open: Vec<Open> = Vec::new();
    loop {
        let (event, marker) = parser.next_token().map_err(|e| e.to_string())?;
        let mark = Mark::of(marker);
        let (node, anchor) = match event {
            Event::StreamStart | Event::DocumentStart | Event::Nothing => continue,
            Event::StreamEnd | Event::DocumentEnd => return Ok(Node::Null(Mark::default())),
            Event::Alias(id) => match anchors.get(&id) {
                Some(n) => (n.clone(), 0),
                None => return Err(format!("unknown anchor at line {}", mark.line)),
            },
            Event::Scalar(value, style, anchor, tag) => {
                (scalar(value, style, tag.as_ref(), mark), anchor)
            }
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                if open.len() >= MAX_DEPTH {
                    return Err(format!(
                        "more than {MAX_DEPTH} nested collections at line {}",
                        mark.line
                    ));
                }
                open.push(if matches!(event, Event::SequenceStart(..)) {
                    Open::Seq(Vec::new(), mark, anchor)
                } else {
                    Open::Map(Vec::new(), None, mark, anchor)
                });
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => match open.pop() {
                Some(Open::Seq(items, m, anchor)) => (Node::Seq(items, m), anchor),
                Some(Open::Map(items, _, m, anchor)) => (Node::Map(items, m), anchor),
                None => return Err("a collection ended that never started".to_owned()),
            },
        };
        if anchor != 0 {
            anchors.insert(anchor, node.clone());
        }
        match open.last_mut() {
            None => {
                // The rest of the document, so an error after the root is still one.
                parser.next_token().map_err(|e| e.to_string())?;
                return Ok(node);
            }
            Some(Open::Seq(items, ..)) => items.push(node),
            Some(Open::Map(items, key, ..)) => match key.take() {
                None => *key = Some(node),
                Some(k) => items.push((k, node)),
            },
        }
    }
}

impl Node {
    pub fn mark(&self) -> Mark {
        match self {
            Self::Null(m) | Self::Scalar(_, m) | Self::Seq(_, m) | Self::Map(_, m) => *m,
        }
    }

    pub fn is_map(&self) -> bool {
        matches!(self, Self::Map(..))
    }

    pub fn is_seq(&self) -> bool {
        matches!(self, Self::Seq(..))
    }

    /// yaml-cpp's `size()`: entries of a collection, 0 for anything else.
    pub fn size(&self) -> usize {
        match self {
            Self::Seq(v, _) => v.len(),
            Self::Map(v, _) => v.len(),
            Self::Null(_) | Self::Scalar(..) => 0,
        }
    }

    /// `node[key]` of a map: the first entry whose key is the scalar `key`.
    pub fn get(&self, key: &str) -> Option<&Node> {
        let Self::Map(entries, _) = self else {
            return None;
        };
        entries
            .iter()
            .find(|(k, _)| matches!(k, Self::Scalar(s, _) if s == key))
            .map(|(_, v)| v)
    }

    pub fn entries(&self) -> &[(Node, Node)] {
        match self {
            Self::Map(v, _) => v,
            _ => &[],
        }
    }

    /// The elements, as a range-for over the node visits them: none for a scalar or null, and a
    /// map's entries cannot be read as elements.
    pub fn items(&self) -> Result<&[Node], Refused> {
        match self {
            Self::Seq(v, _) => Ok(v),
            Self::Map(v, _) if !v.is_empty() => Err(Refused(
                "invalid node; this may result from using a map iterator as a sequence iterator, \
                 or vice-versa"
                    .to_owned(),
            )),
            _ => Ok(&[]),
        }
    }

    /// `as<std::string>()`: a scalar's text, "null" for a null.
    pub fn as_string(&self) -> Result<String, Refused> {
        match self {
            Self::Scalar(s, _) => Ok(s.clone()),
            Self::Null(_) => Ok("null".to_owned()),
            _ => Err(Refused::bad_conversion(self.mark())),
        }
    }

    fn scalar_text(&self) -> Result<&str, Refused> {
        match self {
            Self::Scalar(s, _) => Ok(s),
            _ => Err(Refused::bad_conversion(self.mark())),
        }
    }

    /// `as<bool>()`: y/yes/true/on and n/no/false/off, all lower, all upper, or capitalized.
    pub fn as_bool(&self) -> Result<bool, Refused> {
        let s = self.scalar_text()?;
        let mut chars = s.chars();
        let flexible = s.chars().all(|c| !c.is_ascii_uppercase())
            || s.chars().all(|c| !c.is_ascii_lowercase())
            || (chars.next().is_some_and(|c| !c.is_ascii_lowercase())
                && chars.all(|c| !c.is_ascii_uppercase()));
        let lower = s.to_ascii_lowercase();
        match (flexible, lower.as_str()) {
            (true, "y" | "yes" | "true" | "on") => Ok(true),
            (true, "n" | "no" | "false" | "off") => Ok(false),
            _ => Err(Refused::bad_conversion(self.mark())),
        }
    }

    /// `as<int>()`.
    pub fn as_i32(&self) -> Result<i32, Refused> {
        let v = integer(self.scalar_text()?, false).ok_or(Refused::bad_conversion(self.mark()))?;
        i32::try_from(v).map_err(|_| Refused::bad_conversion(self.mark()))
    }

    /// `as<std::uint32_t>()`.
    pub fn as_u32(&self) -> Result<u32, Refused> {
        let v = integer(self.scalar_text()?, true).ok_or(Refused::bad_conversion(self.mark()))?;
        u32::try_from(v).map_err(|_| Refused::bad_conversion(self.mark()))
    }
}

/// An integer as a C++ stream with no base set reads it, the whole text: an optional sign, then
/// 0x hex, 0 octal or decimal, then only spaces. An unsigned target refuses a leading '-'.
fn integer(s: &str, unsigned: bool) -> Option<i128> {
    if unsigned && s.starts_with('-') {
        return None;
    }
    let (neg, rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let rest = rest.trim_end_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (radix, digits) = if let Some(h) = rest.strip_prefix("0x").or(rest.strip_prefix("0X")) {
        (16, h)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let v = i128::from_str_radix(digits, radix).ok()?;
    Some(if neg { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Node {
        load(text).expect("the document parses")
    }

    #[test]
    fn integers_read_as_yaml_cpp_read_them() {
        for (text, want) in [
            ("5", Some(5)),
            ("+5", Some(5)),
            ("-5", Some(-5)),
            (" 5", Some(5)),
            ("5 ", Some(5)),
            ("'5'", Some(5)),
            ("0x10", Some(16)),
            ("017", Some(15)),
            ("-0", Some(0)),
            ("0o17", None),
            ("1e3", None),
            ("5.0", None),
            ("99999999999", None),
            ("5x", None),
            ("0b11", None),
            ("+", None),
            ("~", None),
            ("[1]", None),
        ] {
            assert_eq!(value(text).as_i32().ok(), want, "{text}");
        }
        for (text, want) in [
            ("5", Some(5)),
            ("+3", Some(3)),
            ("0x10", Some(16)),
            ("-1", None),
            ("-0", None),
            ("4294967296", None),
        ] {
            assert_eq!(value(text).as_u32().ok(), want, "{text}");
        }
    }

    #[test]
    fn booleans_read_as_yaml_cpp_read_them() {
        for t in [
            "yes", "Yes", "YES", "y", "Y", "on", "ON", "On", "true", "True", "TRUE", "'true'",
        ] {
            assert_eq!(value(t).as_bool(), Ok(true), "{t}");
        }
        for t in ["no", "n", "off", "false"] {
            assert_eq!(value(t).as_bool(), Ok(false), "{t}");
        }
        for t in ["tRue", "1", "0", "~"] {
            assert!(value(t).as_bool().is_err(), "{t}");
        }
    }

    #[test]
    fn strings_null_and_collections_convert_as_there() {
        assert_eq!(value("abc").as_string().ok().as_deref(), Some("abc"));
        assert_eq!(value("~").as_string().ok().as_deref(), Some("null"));
        assert_eq!(value("").as_string().ok().as_deref(), Some("null"));
        assert_eq!(value("'~'").as_string().ok().as_deref(), Some("~"));
        assert_eq!(
            value("[a]").as_string(),
            Err(Refused(
                "error at line 1, column 1: bad conversion".to_owned()
            ))
        );
        assert_eq!(
            value("5x").as_i32(),
            Err(Refused(
                "error at line 1, column 1: bad conversion".to_owned()
            ))
        );
    }

    #[test]
    fn a_map_finds_its_first_key_and_keeps_duplicates() {
        let m = value("a: 1\na: 2\nb: &x {c: 3}\nd: *x\n");
        assert_eq!(m.entries().len(), 4);
        assert_eq!(m.get("a").and_then(|n| n.as_i32().ok()), Some(1));
        assert_eq!(m.get("d"), m.get("b"));
        assert!(m.get("zz").is_none());
    }

    #[test]
    fn a_scalar_or_null_iterates_as_nothing_and_a_map_refuses() {
        assert!(value("3").items().is_ok_and(<[Node]>::is_empty));
        assert!(value("~").items().is_ok_and(<[Node]>::is_empty));
        assert!(value("{}").items().is_ok_and(<[Node]>::is_empty));
        assert!(value("{k: 1}").items().is_err());
        assert_eq!(value("[1, 2]").items().map(<[Node]>::len), Ok(2));
    }

    #[test]
    fn only_the_first_document_is_read() {
        assert_eq!(value("--- 1\n--- [").as_i32(), Ok(1));
        assert!(matches!(value(""), Node::Null(_)));
    }

    #[test]
    fn nesting_is_bounded() {
        // yaml-rust2 stops flow nesting at 256 levels; yaml-cpp read 499.
        let ok = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(load(&ok).is_ok());
        let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
        assert!(load(&deep).is_err());
    }

    #[test]
    fn a_syntax_error_is_an_error() {
        assert!(load("a: [1, 2").is_err());
        assert!(load("a: b: c").is_err());
        assert!(load("a: *nope").is_err());
    }
}
