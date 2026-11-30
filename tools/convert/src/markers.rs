//! Parse the marker lines `instrument.m4` leaves in an expanded configure.
//!
//! The expanded script is a sequence of plain shell lines and marker lines.
//! `parse()` turns it into a tree: every `AC_DEFUN`'d macro that was expanded
//! becomes a `Node` of kind `defun` (BEGIN/END), every instrumented leaf
//! macro call a `Node` of kind `call` (CALL/ENDCALL), and the shell text in
//! between is kept as `Text` items with their line numbers.
//!
//! The nodes live in an arena owned by the `Tree` (the Python objects point at
//! each other through `items` and `parent`); a `NodeRef` names a node, `tree[node]`
//! is its data, and the methods that follow the tree (`children`, `ancestors`,
//! `walk`, `calls`...) are on `NodeRef` and take the tree.

use std::ops::Index;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

use crate::shparse as sh;

/// The tag every marker line starts with.
pub const MARKER_TAG: &str = "#RCCAC";
/// The start of a marker line: the tag and a tab.
pub const MARKER_PREFIX: &str = "#RCCAC\t";
/// The start of a continuation line of an ARG or PROG marker's free text.
pub const CONTINUATION_PREFIX: &str = "#RCCAC|";

/// `_AC_Header_stdio_h`, `_AC_Func_malloc`, `_AC_UNDECLARED_BUILTIN_c`...:
/// definitions autoconf's own *_ONCE and helper macros create at expansion
/// time.  Their `loc` is the configure.ac line of the top-level call.
pub static INTERNAL_DEFUN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^_A[CHM]_").expect("the pattern is a literal"));
static HEREDOC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)cat confdefs\.h - <<_ACEOF >conftest\.\$ac_ext\n/\* end confdefs\.h\.  \*/\n(.*?)\n_ACEOF")
        .expect("the pattern is a literal")
});

/// Macros whose action arguments the translator turns back into shell (`_flag_shell`,
/// `_cond_if_shell`): their embedded calls fold to placeholders.
pub const SHELL_ARGUMENT_MACROS: [&str; 3] = ["AC_ARG_ENABLE", "AC_ARG_WITH", "AM_COND_IF"];

/// What the Python raises (uncaught) on a marker line it cannot read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A marker without a field the parser reads (`KeyError` in the Python).
    #[error("line {line}: {kind} marker without a {key} field")]
    MissingField {
        /// Line number of the marker in the expanded file.
        line: usize,
        /// The marker's kind.
        kind: String,
        /// The missing field.
        key: String,
    },
    /// A numeric field that is not a number (`ValueError` in the Python).
    #[error("line {line}: {kind} marker with a non-numeric {key} {value:?}")]
    BadNumber {
        /// Line number of the marker in the expanded file.
        line: usize,
        /// The marker's kind.
        kind: String,
        /// The field's name.
        key: String,
        /// The field's text.
        value: String,
    },
    /// An ARG marker whose `n` points before the first argument (`IndexError` in the Python).
    #[error("line {line}: ARG n={n} is out of range")]
    ArgIndex {
        /// Line number of the marker in the expanded file.
        line: usize,
        /// The marker's `n`.
        n: i64,
    },
}

/// A run of shell text between two markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    /// The shell text.
    pub text: String,
    /// 1-based line number of the first line in the expanded file.
    pub line: usize,
}

/// `defun` or `call`: the two kinds of `Node`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A DEFUN body (BEGIN/END).
    Defun,
    /// A leaf macro call (CALL/ENDCALL).
    Call,
}

impl Kind {
    /// The Python spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Defun => "defun",
            Kind::Call => "call",
        }
    }
}

/// A node of the tree: an index into the `Tree`'s arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeRef(usize);

/// An expanded macro: a DEFUN body (`defun`) or a leaf call (`call`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// `defun` or `call`.
    pub kind: Kind,
    /// The marker id, unique over the expansion.
    pub id: u64,
    /// The macro's name.
    pub name: String,
    /// defun only: `file:line` of the AC_DEFUN.
    pub loc: Option<String>,
    /// The call's arguments as the ARG markers recorded them (`args[n - 1]` is `$n`).
    pub args: Vec<String>,
    /// call only: the expanded *_IFELSE program text.
    pub prog: Option<String>,
    /// The nested nodes and the shell text runs between them, in order.
    pub items: Vec<Item>,
    /// Line number of the BEGIN/CALL marker.
    pub line: usize,
    /// Line number of the END/ENDCALL marker.
    pub end_line: usize,
    /// The enclosing node, None at the top level.
    pub parent: Option<NodeRef>,
}

/// A nested node or a run of shell text, the members of `items`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A nested node.
    Node(NodeRef),
    /// A run of shell text.
    Text(Text),
}

impl Node {
    /// The residual shell text of this node, children elided.
    pub fn shell(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            if let Item::Text(text) = item {
                out.push_str(&text.text);
            }
        }
        out
    }

    /// Whether this is a DEFUN body autoconf's own machinery created.
    pub fn is_internal(&self) -> bool {
        self.kind == Kind::Defun && INTERNAL_DEFUN_RE.is_match(&self.name)
    }

    /// The file of `loc`, forward slashes.
    pub fn loc_file(&self) -> Option<String> {
        let loc = self.loc.as_deref().filter(|loc| !loc.is_empty())?;
        let file = loc.rsplit_once(':').map_or(loc, |(file, _)| file);
        Some(normalize_path(file))
    }

    /// The line of `loc`, None when it has none or it is not a number.
    pub fn loc_line(&self) -> Option<i64> {
        let loc = self.loc.as_deref().filter(|loc| !loc.is_empty())?;
        let (_, line) = loc.rsplit_once(':')?;
        py_int(line)
    }
}

impl NodeRef {
    /// The nested nodes, in order.
    pub fn children(self, tree: &Tree) -> Vec<NodeRef> {
        tree[self]
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Node(node) => Some(*node),
                Item::Text(_) => None,
            })
            .collect()
    }

    /// Enclosing nodes, nearest first.
    pub fn ancestors(self, tree: &Tree) -> impl Iterator<Item = NodeRef> + '_ {
        std::iter::successors(tree[self].parent, move |node| tree[*node].parent)
    }

    /// The nearest ancestor whose name is one of `names`.
    pub fn enclosing(self, tree: &Tree, names: &[&str]) -> Option<NodeRef> {
        self.ancestors(tree)
            .find(|node| names.contains(&tree[*node].name.as_str()))
    }

    /// The nearest enclosing DEFUN body.
    pub fn defun(self, tree: &Tree) -> Option<NodeRef> {
        self.ancestors(tree).find(|node| tree[*node].kind == Kind::Defun)
    }

    /// This node and every descendant, pre-order.
    pub fn walk(self, tree: &Tree) -> Vec<NodeRef> {
        let mut out = vec![self];
        for child in self.children(tree) {
            out.extend(child.walk(tree));
        }
        out
    }

    /// Direct and nested `call` nodes, optionally filtered by macro name.
    ///
    /// Nested calls are the implementation of the call they sit in (the
    /// `AC_REQUIRE`s inside an `AC_CHECK_HEADERS`); use `direct_calls` for
    /// what this macro's body itself says.
    pub fn calls(self, tree: &Tree, macro_name: Option<&str>) -> Vec<NodeRef> {
        self.walk(tree)
            .into_iter()
            .filter(|node| {
                *node != self && tree[*node].kind == Kind::Call && macro_name.is_none_or(|m| tree[*node].name == m)
            })
            .collect()
    }

    /// `call` nodes that are immediate children, optionally filtered.
    pub fn direct_calls(self, tree: &Tree, macro_name: Option<&str>) -> Vec<NodeRef> {
        self.children(tree)
            .into_iter()
            .filter(|node| tree[*node].kind == Kind::Call && macro_name.is_none_or(|m| tree[*node].name == m))
            .collect()
    }

    /// The shell text of this node and its descendants, markers removed.
    pub fn full_text(self, tree: &Tree) -> String {
        let mut out = String::new();
        for item in &tree[self].items {
            match item {
                Item::Text(text) => out.push_str(&text.text),
                Item::Node(node) => out.push_str(&node.full_text(tree)),
            }
        }
        out
    }

    /// The conftest program an `AC_*_IFELSE` expansion writes.
    ///
    /// `AC_LANG_CONFTEST` emits `cat confdefs.h - <<_ACEOF >conftest.$ac_ext`
    /// followed by the program and `_ACEOF`; this is the fully expanded
    /// program text (macros such as GL_MDA_DEFINES already substituted).
    /// Macros recorded inside the program (AC_INCLUDES_DEFAULT) contribute
    /// their text; their markers do not.
    pub fn heredoc_program(self, tree: &Tree) -> Option<String> {
        let full = self.full_text(tree);
        HEREDOC_RE.captures(&full).map(|captures| captures[1].to_string())
    }

    /// The probe's program: the PROG payload if any, else the heredoc.
    pub fn program(self, tree: &Tree) -> Option<String> {
        match &tree[self].prog {
            Some(prog) => Some(prog.clone()),
            None => self.heredoc_program(tree),
        }
    }
}

/// The parsed expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// The top-level nodes and the shell text runs between them, in order.
    pub items: Vec<Item>,
    /// Malformed nesting met while parsing.
    pub warnings: Vec<String>,
    /// Every node of the expansion, in the order its BEGIN/CALL marker was met; `NodeRef`
    /// indexes it.
    arena: Vec<Node>,
}

impl Index<NodeRef> for Tree {
    type Output = Node;

    fn index(&self, node: NodeRef) -> &Node {
        &self.arena[node.0]
    }
}

impl Tree {
    /// Add a node built in code (the synthetic root DEFUN of `translate_root`) to the arena,
    /// without listing it among the top-level `items`; its children keep their parents.
    pub fn add_node(&mut self, node: Node) -> NodeRef {
        self.arena.push(node);
        NodeRef(self.arena.len() - 1)
    }

    /// The node `node` names.
    pub fn node(&self, node: NodeRef) -> &Node {
        &self[node]
    }

    /// The top-level nodes, in order.
    pub fn nodes(&self) -> Vec<NodeRef> {
        self.items
            .iter()
            .filter_map(|item| match item {
                Item::Node(node) => Some(*node),
                Item::Text(_) => None,
            })
            .collect()
    }

    /// Every node, pre-order.
    pub fn walk(&self) -> Vec<NodeRef> {
        self.nodes().into_iter().flat_map(|node| node.walk(self)).collect()
    }

    /// Every expanded DEFUN body, in output order.
    pub fn defuns(&self, include_internal: bool) -> Vec<NodeRef> {
        self.walk()
            .into_iter()
            .filter(|node| self[*node].kind == Kind::Defun && (include_internal || !self[*node].is_internal()))
            .collect()
    }

    /// Every node named `name`, pre-order.
    pub fn find(&self, name: &str) -> Vec<NodeRef> {
        self.walk()
            .into_iter()
            .filter(|node| self[*node].name == name)
            .collect()
    }
}

/// Forward slashes (native perl on Windows writes `m4\foo.m4`).
pub fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Python's `int()` of a string: surrounding whitespace, a sign and single underscores
/// between digits are allowed; None where Python raises `ValueError`.
fn py_int(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let mut value: i64 = 0;
    for byte in digits.bytes() {
        if byte == b'_' {
            continue;
        }
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(if negative { -value } else { value })
}

/// Python's `repr()` of a string: the quote that needs the least escaping, backslash escapes
/// for it, backslashes, `\t`, `\n`, `\r` and the ASCII and Latin-1 control characters.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for char in text.chars() {
        match char {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..0xa1).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// One marker line, continuation lines folded in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Marker {
    /// BEGIN, END, CALL, ENDCALL, ARG or PROG.
    kind: String,
    /// The key=value fields.
    fields: IndexMap<String, String>,
    /// Free text after the key=value fields (ARG, PROG).
    text: String,
    /// Line number of the marker in the expanded file.
    line: usize,
}

impl Marker {
    /// The field `key`, or the error the Python's `marker.fields[key]` raises.
    fn field(&self, key: &str) -> Result<&str, Error> {
        self.fields
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| Error::MissingField {
                line: self.line,
                kind: self.kind.clone(),
                key: key.to_string(),
            })
    }

    /// The field `key` as `int(marker.fields[key])`.
    fn int_field(&self, key: &str) -> Result<i64, Error> {
        let value = self.field(key)?;
        py_int(value).ok_or_else(|| Error::BadNumber {
            line: self.line,
            kind: self.kind.clone(),
            key: key.to_string(),
            value: value.to_string(),
        })
    }

    /// The field `key` as a marker id.
    fn id_field(&self, key: &str) -> Result<u64, Error> {
        let value = self.field(key)?;
        py_int(value)
            .and_then(|id| u64::try_from(id).ok())
            .ok_or_else(|| Error::BadNumber {
                line: self.line,
                kind: self.kind.clone(),
                key: key.to_string(),
                value: value.to_string(),
            })
    }
}

/// One instrumentation marker line: its kind and key=value fields. ARG and PROG markers end with
/// free text (which may contain tabs and `=`), taken positionally after the fixed fields.
fn parse_marker(line: &str, line_no: usize) -> Marker {
    let parts: Vec<&str> = line[MARKER_PREFIX.len()..].split('\t').collect();
    let kind = parts[0].to_string();
    let mut fields: IndexMap<String, String> = IndexMap::new();
    let mut free = String::new();
    let positional = match kind.as_str() {
        "ARG" => Some(2),
        "PROG" => Some(1),
        _ => None,
    };
    let insert = |fields: &mut IndexMap<String, String>, part: &str| {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        fields.insert(key.to_string(), value.to_string());
    };
    match positional {
        None => {
            for part in &parts[1..] {
                insert(&mut fields, part);
            }
        }
        Some(positional) => {
            let fixed = parts.len().min(1 + positional);
            for part in &parts[1..fixed] {
                insert(&mut fields, part);
            }
            free = parts[fixed..].join("\t");
        }
    }
    Marker {
        kind,
        fields,
        text: free,
        line: line_no,
    }
}

/// A marker (continuation lines folded in) or a shell text run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A marker line.
    Marker(Marker),
    /// A run of shell text.
    Text(Text),
}

/// Markers (with continuation lines folded in) and shell text runs.
fn tokens(text: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut pending: Option<Marker> = None;
    let mut run: Vec<&str> = Vec::new();
    let mut run_start = 0;
    for (index, line) in text.split('\n').enumerate() {
        let index = index + 1;
        if let Some(marker) = pending.as_mut()
            && let Some(rest) = line.strip_prefix(CONTINUATION_PREFIX)
        {
            marker.text.push('\n');
            marker.text.push_str(rest);
            continue;
        }
        if line.starts_with(MARKER_PREFIX) {
            if let Some(marker) = pending.take() {
                out.push(Token::Marker(marker));
            }
            if !run.is_empty() {
                out.push(Token::Text(Text {
                    text: run.join("\n") + "\n",
                    line: run_start,
                }));
                run.clear();
            }
            pending = Some(parse_marker(line, index));
            continue;
        }
        if let Some(marker) = pending.take() {
            out.push(Token::Marker(marker));
        }
        if run.is_empty() {
            run_start = index;
        }
        run.push(line);
    }
    if let Some(marker) = pending.take() {
        out.push(Token::Marker(marker));
    }
    if !run.is_empty() {
        out.push(Token::Text(Text {
            text: run.join("\n"),
            line: run_start,
        }));
    }
    out
}

/// Build the node tree of an expanded, instrumented configure script.
pub fn parse(text: &str) -> Result<Tree, Error> {
    let mut root: Vec<Item> = Vec::new();
    let mut arena: Vec<Node> = Vec::new();
    let mut stack: Vec<NodeRef> = Vec::new();
    let mut by_id: IndexMap<u64, NodeRef> = IndexMap::new();
    let mut warnings: Vec<String> = Vec::new();

    fn current_items<'a>(root: &'a mut Vec<Item>, arena: &'a mut [Node], stack: &[NodeRef]) -> &'a mut Vec<Item> {
        match stack.last() {
            Some(top) => &mut arena[top.0].items,
            None => root,
        }
    }

    for token in tokens(text) {
        let marker = match token {
            Token::Text(text) => {
                current_items(&mut root, &mut arena, &stack).push(Item::Text(text));
                continue;
            }
            Token::Marker(marker) => marker,
        };
        let kind = marker.kind.as_str();
        match kind {
            "BEGIN" | "CALL" => {
                let name = match marker.fields.get("name") {
                    Some(name) if !name.is_empty() => name.clone(),
                    _ => marker.fields.get("macro").cloned().unwrap_or_default(),
                };
                let node = Node {
                    kind: if kind == "BEGIN" { Kind::Defun } else { Kind::Call },
                    id: marker.id_field("id")?,
                    name,
                    loc: marker.fields.get("loc").filter(|loc| *loc != "-").cloned(),
                    args: Vec::new(),
                    prog: None,
                    items: Vec::new(),
                    line: marker.line,
                    end_line: 0,
                    parent: stack.last().copied(),
                };
                let id = node.id;
                let node_ref = NodeRef(arena.len());
                arena.push(node);
                current_items(&mut root, &mut arena, &stack).push(Item::Node(node_ref));
                stack.push(node_ref);
                by_id.insert(id, node_ref);
            }
            "END" | "ENDCALL" => {
                let node_id = marker.id_field("id")?;
                if stack.last().is_some_and(|top| arena[top.0].id == node_id) {
                    let top = stack.pop().expect("the stack has a top");
                    arena[top.0].end_line = marker.line;
                } else if by_id.get(&node_id).is_some_and(|node| stack.contains(node)) {
                    // Should not happen (m4 output is well nested); recover.
                    let open: Vec<String> = stack.iter().map(|node| arena[node.0].id.to_string()).collect();
                    warnings.push(format!(
                        "line {}: {kind} id={node_id} closes a range that is not innermost (open: [{}])",
                        marker.line,
                        open.join(", ")
                    ));
                    while stack.last().is_some_and(|top| arena[top.0].id != node_id) {
                        let top = stack.pop().expect("the stack has a top");
                        arena[top.0].end_line = marker.line;
                    }
                    if let Some(top) = stack.pop() {
                        arena[top.0].end_line = marker.line;
                    }
                } else {
                    warnings.push(format!(
                        "line {}: {kind} id={node_id} without a matching open",
                        marker.line
                    ));
                }
            }
            "ARG" => {
                let Some(target) = by_id.get(&marker.id_field("id")?).copied() else {
                    warnings.push(format!(
                        "line {}: ARG for unknown id {}",
                        marker.line,
                        marker.field("id")?
                    ));
                    continue;
                };
                let index = marker.int_field("n")?;
                let target = &mut arena[target.0];
                while (target.args.len() as i64) < index {
                    target.args.push(String::new());
                }
                // The arguments the translator re-parses as shell (an option's actions, AM_COND_IF's
                // arms) keep the calls inside them as placeholders, so the shell's conditions reach
                // them; every other argument is read as m4 text (a check's action `AC_DEFINE(...)`),
                // with the expansion's marker lines dropped.
                let value = if SHELL_ARGUMENT_MACROS.contains(&target.name.as_str()) {
                    fold_embedded_calls(&marker.text)?
                } else {
                    strip_embedded_markers(&marker.text)
                };
                // NOTE(port): `args[n - 1]` with n <= 0 counts from the end in Python, so an ARG
                // with such an `n` overwrites an existing argument or raises IndexError.
                let len = target.args.len() as i64;
                let at = if index >= 1 { index - 1 } else { len + index - 1 };
                if at < 0 || at >= len {
                    return Err(Error::ArgIndex {
                        line: marker.line,
                        n: index,
                    });
                }
                target.args[at as usize] = value;
            }
            "PROG" => {
                let Some(target) = by_id.get(&marker.id_field("id")?).copied() else {
                    warnings.push(format!(
                        "line {}: PROG for unknown id {}",
                        marker.line,
                        marker.field("id")?
                    ));
                    continue;
                };
                arena[target.0].prog = Some(strip_embedded_markers(&marker.text));
            }
            _ => warnings.push(format!("line {}: unknown marker kind {}", marker.line, py_repr(kind))),
        }
    }

    for node in &stack {
        let node = &arena[node.0];
        warnings.push(format!(
            "line {}: {} {} (id={}) never closed",
            node.line,
            node.kind.as_str(),
            node.name,
            node.id
        ));
    }
    Ok(Tree {
        items: root,
        warnings,
        arena,
    })
}

/// An argument m4 expanded before it was recorded (an option's action-if-given, where
/// autoconf expands `$3` itself) carries the CALL/ENDCALL blocks of the calls inside it.  Each
/// outermost block becomes the call's placeholder command (`__RCCAC_NODE_<id>__`), so shell
/// re-parsed from the argument sees the call under the argument's conditions (gawk's
/// `AC_DEFINE(NO_LINT)` under `test "$enableval" = no`); the other marker lines are dropped.
pub fn fold_embedded_calls(text: &str) -> Result<String, Error> {
    if !text.contains(MARKER_TAG) {
        return Ok(text.to_string());
    }
    let mut out: Vec<String> = Vec::new();
    let mut depth: usize = 0;
    for line in text.split('\n') {
        if line.starts_with(MARKER_PREFIX) {
            let marker = parse_marker(line, 0);
            if marker.kind == "CALL" {
                if depth == 0 {
                    out.push(sh::placeholder(marker.id_field("id")?));
                }
                depth += 1;
            } else if marker.kind == "ENDCALL" {
                depth = depth.saturating_sub(1);
            }
            continue;
        }
        if depth > 0 || line.starts_with(CONTINUATION_PREFIX) {
            continue;
        }
        out.push(line.to_string());
    }
    Ok(out.join("\n"))
}

/// Drop marker lines that macro expansion injected into a payload.
///
/// `m4_expand` of a program that mentions an instrumented macro (an
/// `AC_REQUIRE` inside `AC_INCLUDES_DEFAULT`, say) leaves CALL/ENDCALL lines
/// in the captured text; they are not part of the program.
pub fn strip_embedded_markers(text: &str) -> String {
    if !text.contains(MARKER_TAG) {
        return text.to_string();
    }
    let lines: Vec<&str> = text
        .split('\n')
        .filter(|line| !(line.starts_with(MARKER_PREFIX) || line.starts_with(CONTINUATION_PREFIX)))
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "\t";

    fn marker(kind: &str, fields: &[&str]) -> String {
        format!("{MARKER_TAG}{T}{kind}{T}{}", fields.join(T))
    }

    fn item_names(items: &[Item]) -> Vec<&'static str> {
        items
            .iter()
            .map(|item| match item {
                Item::Text(_) => "Text",
                Item::Node(_) => "Node",
            })
            .collect()
    }

    fn names(tree: &Tree, nodes: &[NodeRef]) -> Vec<String> {
        nodes.iter().map(|node| tree[*node].name.clone()).collect()
    }

    #[test]
    fn test_defun_with_nested_call_and_text() {
        let text = [
            "#! /bin/sh".to_string(),
            marker("BEGIN", &["id=1", "name=gl_FOO", "loc=m4\\foo.m4:9"]),
            marker("ARG", &["id=1", "n=1", "first"]),
            "REPLACE_FOO=0".to_string(),
            marker("CALL", &["id=2", "macro=AC_DEFINE"]),
            marker("ARG", &["id=2", "n=1", "HAVE_FOO"]),
            marker("ARG", &["id=2", "n=2", "1"]),
            "printf '%s\\n' '#define HAVE_FOO 1' >>confdefs.h".to_string(),
            marker("ENDCALL", &["id=2", "macro=AC_DEFINE"]),
            "fi".to_string(),
            marker("END", &["id=1", "name=gl_FOO"]),
            "exit 0".to_string(),
        ]
        .join("\n");
        let tree = parse(&text).unwrap();
        assert_eq!(tree.warnings, Vec::<String>::new());
        assert_eq!(item_names(&tree.items), ["Text", "Node", "Text"]);
        let foo = tree.nodes()[0];
        assert_eq!(tree[foo].kind, Kind::Defun);
        assert_eq!(tree[foo].name, "gl_FOO");
        assert_eq!(tree[foo].loc_file().as_deref(), Some("m4/foo.m4"));
        assert_eq!(tree[foo].loc_line(), Some(9));
        assert_eq!(tree[foo].args, ["first"]);
        assert_eq!(tree[foo].line, 2);
        assert_eq!(tree[foo].end_line, 11);
        assert_eq!(tree[foo].shell(), "REPLACE_FOO=0\nfi\n");
        let [define] = foo.children(&tree)[..] else {
            panic!("one child");
        };
        assert_eq!(tree[define].kind, Kind::Call);
        assert_eq!(tree[define].name, "AC_DEFINE");
        assert_eq!(tree[define].args, ["HAVE_FOO", "1"]);
        assert_eq!(
            tree[define].shell(),
            "printf '%s\\n' '#define HAVE_FOO 1' >>confdefs.h\n"
        );
        assert_eq!(foo.calls(&tree, Some("AC_DEFINE")), vec![define]);
        assert_eq!(tree.find("AC_DEFINE"), vec![define]);
    }

    #[test]
    fn test_continuation_lines_and_tabs_in_free_text() {
        let text = [
            marker("CALL", &["id=7", "macro=AC_RUN_IFELSE"]),
            marker("ARG", &["id=7", "n=1", "AC_LANG_PROGRAM([[#include <x.h>]],"]),
            "#RCCAC|  [[return a[0] = b;]])".to_string(),
            marker("ARG", &["id=7", "n=4", "case $host_os in\tmingw*) x=yes ;; esac"]),
            marker("PROG", &["id=7", "#include <x.h>"]),
            "#RCCAC|int".to_string(),
            "#RCCAC|main (void)".to_string(),
            "#RCCAC|{".to_string(),
            "#RCCAC|return a[0] = b;".to_string(),
            "#RCCAC|  ;".to_string(),
            "#RCCAC|  return 0;".to_string(),
            "#RCCAC|}".to_string(),
            "if test \"$cross_compiling\" = yes".to_string(),
            marker("ENDCALL", &["id=7", "macro=AC_RUN_IFELSE"]),
        ]
        .join("\n");
        let tree = parse(&text).unwrap();
        assert_eq!(tree.warnings, Vec::<String>::new());
        let [call] = tree.nodes()[..] else {
            panic!("one node");
        };
        let call = &tree[call];
        assert_eq!(call.args.len(), 4);
        assert_eq!(
            call.args[0],
            "AC_LANG_PROGRAM([[#include <x.h>]],\n  [[return a[0] = b;]])"
        );
        assert_eq!(call.args[1], "");
        assert_eq!(call.args[3], "case $host_os in\tmingw*) x=yes ;; esac");
        assert_eq!(
            call.prog.as_deref(),
            Some("#include <x.h>\nint\nmain (void)\n{\nreturn a[0] = b;\n  ;\n  return 0;\n}")
        );
    }

    #[test]
    fn test_hoisted_defun_inside_top_level_call_is_a_child() {
        let text = [
            marker("CALL", &["id=1", "macro=AC_CHECK_HEADERS"]),
            marker("BEGIN", &["id=2", "name=gl_X", "loc=m4/x.m4:1"]),
            marker("END", &["id=2", "name=gl_X"]),
            "ac_fn_c_check_header_compile".to_string(),
            marker("ENDCALL", &["id=1", "macro=AC_CHECK_HEADERS"]),
        ]
        .join("\n");
        let tree = parse(&text).unwrap();
        assert_eq!(tree.warnings, Vec::<String>::new());
        let [call] = tree.nodes()[..] else {
            panic!("one node");
        };
        assert_eq!(names(&tree, &call.children(&tree)), ["gl_X"]);
        assert_eq!(names(&tree, &tree.defuns(false)), ["gl_X"]);
    }

    #[test]
    fn test_internal_defuns_are_filtered() {
        let text = [
            marker("BEGIN", &["id=1", "name=_AC_Header_stdio_h", "loc=configure.ac:5"]),
            marker("END", &["id=1", "name=_AC_Header_stdio_h"]),
            marker("BEGIN", &["id=2", "name=gl_Y", "loc=-"]),
            marker("END", &["id=2", "name=gl_Y"]),
        ]
        .join("\n");
        let tree = parse(&text).unwrap();
        assert_eq!(names(&tree, &tree.defuns(false)), ["gl_Y"]);
        assert_eq!(names(&tree, &tree.defuns(true)), ["_AC_Header_stdio_h", "gl_Y"]);
        assert_eq!(tree[tree.find("gl_Y")[0]].loc, None);
    }

    #[test]
    fn test_mismatched_markers_are_reported_not_fatal() {
        let text = [
            marker("BEGIN", &["id=1", "name=A", "loc=a.m4:1"]),
            marker("CALL", &["id=2", "macro=AC_SUBST"]),
            marker("END", &["id=1", "name=A"]),
            marker("ENDCALL", &["id=9", "macro=AC_SUBST"]),
            marker("ARG", &["id=8", "n=1", "x"]),
        ]
        .join("\n");
        let tree = parse(&text).unwrap();
        assert_eq!(tree.warnings.len(), 3, "{:?}", tree.warnings);
        assert_eq!(tree[tree.nodes()[0]].end_line, 3);
    }

    #[test]
    fn test_strip_embedded_markers() {
        let text = "int\n#RCCAC\tCALL\tid=3\tmacro=AC_REQUIRE\n#RCCAC\tARG\tid=3\tn=1\tX\n#RCCAC|y\nmain (void)";
        assert_eq!(strip_embedded_markers(text), "int\nmain (void)");
    }
}
