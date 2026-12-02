//! A TOML writer for the converter's generated tables (`index.toml`, `libraries.toml`).
//!
//! The tables are flat: strings, booleans, numbers, lists and string-keyed maps (inline
//! tables), so a few lines suffice, and the output is deterministic (sorted keys where the
//! caller does not order them) so a regeneration that changes nothing produces no diff.  A
//! leading comment says how the file is generated, which is the reason these are TOML and not
//! JSON.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use thiserror::Error;

static BARE_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("the bare key pattern is valid"));

/// Python's `TypeError` for a value with no TOML form.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("no TOML form for {0}")]
pub struct TypeError(pub String);

/// A value the writer knows: Python's `str`, `bool`, `int`, `float`, `list`, `set` (written
/// sorted), string-keyed `dict`, and `None` (left out of tables, an error as a value).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Python's `None`.
    None,
    /// A string, written as a JSON (and so TOML basic) string.
    Str(String),
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A float, written as Python's `str(float)`.
    Float(f64),
    /// A list or tuple, in its order.
    List(Vec<Value>),
    /// A set of strings, written sorted.
    Set(BTreeSet<String>),
    /// A string-keyed map, written as an inline table in its order.
    Dict(IndexMap<String, Value>),
}

impl From<&str> for Value {
    fn from(item: &str) -> Self {
        Value::Str(item.to_string())
    }
}

impl From<String> for Value {
    fn from(item: String) -> Self {
        Value::Str(item)
    }
}

impl From<bool> for Value {
    fn from(item: bool) -> Self {
        Value::Bool(item)
    }
}

impl From<i64> for Value {
    fn from(item: i64) -> Self {
        Value::Int(item)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(item: Option<T>) -> Self {
        item.map_or(Value::None, Into::into)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(item: Vec<T>) -> Self {
        Value::List(item.into_iter().map(Into::into).collect())
    }
}

impl From<BTreeSet<String>> for Value {
    fn from(item: BTreeSet<String>) -> Self {
        Value::Set(item)
    }
}

impl<T: Into<Value>> From<IndexMap<String, T>> for Value {
    fn from(item: IndexMap<String, T>) -> Self {
        Value::Dict(item.into_iter().map(|(k, v)| (k, v.into())).collect())
    }
}

/// A value the tables leave out: None, an empty string, list, dict or set.
fn is_empty(item: &Value) -> bool {
    match item {
        Value::None => true,
        Value::Str(s) => s.is_empty(),
        Value::List(l) => l.is_empty(),
        Value::Set(s) => s.is_empty(),
        Value::Dict(d) => d.is_empty(),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) => false,
    }
}

/// Python's `json.dumps(str)`: a double-quoted string with `ensure_ascii` escapes (`\uXXXX`,
/// lowercase hex, surrogate pairs beyond the BMP).
fn json_dumps(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
        }
    }
    out.push('"');
    out
}

/// Python's `str(float)`: the shortest round-tripping digits, fixed notation while the decimal
/// point sits within `-4 <= exponent < 16`, scientific (`1e+16`, `1.5e-05`) otherwise.
fn float_repr(item: f64) -> String {
    if item.is_nan() {
        return "nan".to_string();
    }
    if item.is_infinite() {
        return if item > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if item == 0.0 {
        return if item.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let sci = format!("{:e}", item.abs());
    let (mantissa, exponent) = sci.split_once('e').expect("Rust's {:e} always writes an exponent");
    let exponent: i32 = exponent.parse().expect("Rust's {:e} writes a decimal exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if item < 0.0 { "-" } else { "" };
    let decpt = exponent + 1;
    if !(-3..=16).contains(&decpt) {
        let (first, rest) = digits.split_at(1);
        let fraction = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let exp_sign = if exponent < 0 { "-" } else { "+" };
        return format!("{sign}{first}{fraction}e{exp_sign}{:02}", exponent.abs());
    }
    let body = if decpt <= 0 {
        format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
    } else if decpt as usize >= digits.len() {
        format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
    } else {
        let (whole, fraction) = digits.split_at(decpt as usize);
        format!("{whole}.{fraction}")
    };
    format!("{sign}{body}")
}

/// A TOML key: bare when it may be, quoted otherwise (`"pcre2-8"` is bare, `"glib-2.0"` too;
/// `"a b"` is quoted).
pub fn key(name: &str) -> String {
    if BARE_KEY_RE.is_match(name) {
        name.to_string()
    } else {
        json_dumps(name)
    }
}

/// A TOML value for a string, a bool, a number, a list (a set is sorted) or a string-keyed
/// map (inline table).
pub fn value(item: &Value) -> Result<String, TypeError> {
    match item {
        Value::None => Err(TypeError("NoneType".to_string())),
        Value::Str(s) => Ok(json_dumps(s)), // a JSON string is a valid TOML basic string
        Value::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
        Value::Int(i) => Ok(i.to_string()),
        Value::Float(f) => Ok(float_repr(*f)),
        Value::List(items) => {
            if items.is_empty() {
                return Ok("[]".to_string());
            }
            let mut out = String::from("[\n");
            for v in items {
                let _ = writeln!(out, "    {},", value(v)?);
            }
            out.push(']');
            Ok(out)
        }
        Value::Set(items) => {
            if items.is_empty() {
                return Ok("[]".to_string());
            }
            let mut out = String::from("[\n");
            for v in items {
                let _ = writeln!(out, "    {},", json_dumps(v));
            }
            out.push(']');
            Ok(out)
        }
        Value::Dict(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for (k, v) in items {
                parts.push(format!("{} = {}", key(k), value(v)?));
            }
            Ok(format!("{{ {} }}", parts.join(", ")))
        }
    }
}

/// The comment that opens a generated file.
pub fn header(command: &str, what: &str) -> String {
    format!("# @generated: {what}.\n# Regenerate with `{command}`; do not edit.\n")
}

/// `[[name]]` entries, one per row, keys in the row's order, empty values left out.
pub fn table_array(name: &str, rows: &[IndexMap<String, Value>]) -> Result<String, TypeError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut lines = vec![format!("[[{}]]", key(name))];
        for (k, v) in row {
            if is_empty(v) {
                continue;
            }
            lines.push(format!("{} = {}", key(k), value(v)?));
        }
        out.push(lines.join("\n"));
    }
    Ok(out.join("\n\n") + "\n")
}

/// `[name.<row>]` tables, one per row, in the rows' order.
pub fn tables(name: &str, rows: &IndexMap<String, IndexMap<String, Value>>) -> Result<String, TypeError> {
    let mut out = Vec::with_capacity(rows.len());
    for (row_name, row) in rows {
        let mut lines = vec![format!("[{}.{}]", key(name), key(row_name))];
        for (k, v) in row {
            if !is_empty(v) {
                lines.push(format!("{} = {}", key(k), value(v)?));
            }
        }
        out.push(lines.join("\n"));
    }
    Ok(out.join("\n\n") + "\n")
}

/// One `[name]` table of key = value lines, in the entries' order, empty values left out.
pub fn table(name: &str, entries: &IndexMap<String, Value>) -> Result<String, TypeError> {
    let mut lines = vec![format!("[{}]", key(name))];
    for (k, v) in entries {
        if !is_empty(v) {
            lines.push(format!("{} = {}", key(k), value(v)?));
        }
    }
    Ok(lines.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Python module has no test file; these pin the formatting rules the port reimplements.
    fn row(pairs: Vec<(&str, Value)>) -> IndexMap<String, Value> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn keys_are_bare_or_json_quoted() {
        assert_eq!(key("pcre2-8"), "pcre2-8");
        // NOTE(port): the Python docstring calls `glib-2.0` bare, but `.` is outside its bare key
        // class, so it is quoted; the port keeps the regex, not the docstring.
        assert_eq!(key("glib-2.0"), "\"glib-2.0\"");
        assert_eq!(key("a b"), "\"a b\"");
        assert_eq!(key("sys/types.h"), "\"sys/types.h\"");
        assert_eq!(key(""), "\"\"");
    }

    #[test]
    fn strings_escape_as_json_dumps_does() {
        assert_eq!(
            json_dumps("a\"b\\c\n\t\r\u{08}\u{0c}"),
            "\"a\\\"b\\\\c\\n\\t\\r\\b\\f\""
        );
        assert_eq!(
            json_dumps("\u{01}\u{7f}\u{e9}\u{1f600}"),
            "\"\\u0001\\u007f\\u00e9\\ud83d\\ude00\""
        );
        assert_eq!(json_dumps("/~ "), "\"/~ \"");
    }

    #[test]
    fn floats_print_as_python_does() {
        for (f, want) in [
            (1.0, "1.0"),
            (1.5, "1.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (-2.25, "-2.25"),
            (123456.789, "123456.789"),
            (0.1, "0.1"),
            (1e100, "1e+100"),
            (f64::INFINITY, "inf"),
        ] {
            assert_eq!(float_repr(f), want, "{f}");
        }
    }

    #[test]
    fn tables_leave_empty_values_out() {
        let rows = vec![
            row(vec![
                ("package", "a".into()),
                ("m4_file", Value::None),
                ("url", "".into()),
                ("targets", vec!["x", "y"].into()),
                ("none", Value::List(vec![])),
                ("flag", true.into()),
                ("count", 3i64.into()),
                ("conditionals", Value::Dict(row(vec![("HAVE_X", "yes".into())]))),
            ]),
            row(vec![("package", "b".into())]),
        ];
        assert_eq!(
            table_array("ports", &rows).unwrap(),
            "[[ports]]\npackage = \"a\"\ntargets = [\n    \"x\",\n    \"y\",\n]\nflag = true\ncount = 3\n\
             conditionals = { HAVE_X = \"yes\" }\n\n[[ports]]\npackage = \"b\"\n"
        );
        let mut by_name = IndexMap::new();
        by_name.insert(
            "z".to_string(),
            row(vec![("module", "m".into()), ("label", "@m//:z".into())]),
        );
        by_name.insert("pcre2-8".to_string(), row(vec![("module", Value::None)]));
        assert_eq!(
            tables("libraries", &by_name).unwrap(),
            "[libraries.z]\nmodule = \"m\"\nlabel = \"@m//:z\"\n\n[libraries.pcre2-8]\n"
        );
        assert_eq!(
            table(
                "headers",
                &row(vec![("zlib.h", "z".into()), ("x", Value::Set(BTreeSet::new()))])
            )
            .unwrap(),
            "[headers]\n\"zlib.h\" = \"z\"\n"
        );
        assert_eq!(table_array("ports", &[]).unwrap(), "\n");
        assert_eq!(value(&Value::None), Err(TypeError("NoneType".to_string())));
        assert_eq!(
            header("bazel run //tools/convert:update_index", "the hand ports"),
            "# @generated: the hand ports.\n# Regenerate with `bazel run //tools/convert:update_index`; do not edit.\n"
        );
    }
}
