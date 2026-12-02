//! A small shell AST over tree-sitter-bash for the residual configure shell.
//!
//! The converter only needs the control flow between macro calls: `if`/`elif`
//! with `test` conditions, `case` on a variable, assignments, `&&`/`||` lists
//! and `for` over literal words.  Everything else is kept as an opaque `Cmd`
//! (or `Unknown` when it could matter for dataflow, such as `eval`).
//!
//! Macro calls are not shell: the caller replaces each marker node with a
//! placeholder command (`__RCCAC_NODE_<id>__`) before parsing, and gets a
//! `Placeholder` statement back at that position.

use std::sync::LazyLock;

use regex::Regex;
use tree_sitter::{Language, Node, Parser};

/// The prefix of a macro call's stand-in command.
pub const PLACEHOLDER_PREFIX: &str = "__RCCAC_NODE_";
// Python's `$` also matches before a trailing newline; `\n?$` keeps that.
static PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^__RCCAC_NODE_([0-9]+)__\n?$").expect("the placeholder pattern is valid"));
/// gnulib-tool --conditional-dependencies
const GNULIB_M4CODE_FUNCTION: &str = "func_gl_gnulib_m4code_";
static SIMPLE_VAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?"?\n?$"#).expect("the simple variable pattern is valid")
});

/// The errors `parse` raises (Python's `ValueError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A `variable_assignment` node without a `name` field, with the node's text.
    #[error("variable_assignment without a name: {}", repr(.0))]
    AssignmentWithoutName(String),
}

/// The bash grammar, as the Python module loads it once.
pub fn language() -> Language {
    Language::new(tree_sitter_bash::LANGUAGE)
}

/// A parser for the bash grammar.
pub fn parser() -> Parser {
    let mut parser = Parser::new();
    parser
        .set_language(&language())
        .expect("the tree-sitter-bash grammar matches the tree-sitter runtime");
    parser
}

/// The stand-in command for marker node `node_id`.
pub fn placeholder(node_id: u64) -> String {
    format!("{PLACEHOLDER_PREFIX}{node_id}__")
}

/// `x` for `$x`, `"$x"`, `${x}`; None for any other text.
pub fn simple_var(text: &str) -> Option<&str> {
    SIMPLE_VAR_RE
        .captures(text)
        .map(|m| m.get(1).expect("group 1 always participates").as_str())
}

// -- words -------------------------------------------------------------------

/// A shell word: its source text and the variables it expands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Word {
    /// The word's source text, quotes included.
    pub text: String,
    /// The names of the variables the word expands, in order.
    pub vars: Vec<String>,
    /// The word holds something the analysis cannot follow: a command substitution, arithmetic,
    /// a glob...
    pub unknown: bool,
}

impl Word {
    /// A word of `text` that expands no variable (Python's `Word(text)`).
    pub fn new(text: impl Into<String>) -> Self {
        Word {
            text: text.into(),
            vars: Vec::new(),
            unknown: false,
        }
    }

    /// The word's value when it expands no variable.
    pub fn literal(&self) -> Option<String> {
        if !self.vars.is_empty() || self.unknown {
            return None;
        }
        Some(unquote_word(&self.text))
    }

    /// `x` for `$x`, `"$x"`, `${x}`.
    pub fn single_var(&self) -> Option<&str> {
        simple_var(&self.text)
    }
}

/// The text without its surrounding quotes, or with its backslashes dropped when it has none.
pub fn unquote_word(text: &str) -> String {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0] == bytes[bytes.len() - 1] && matches!(bytes[0], b'"' | b'\'') {
        return text[1..text.len() - 1].to_string();
    }
    text.replace('\\', "")
}

// -- statements and expressions ----------------------------------------------

/// A sequence of statements: a script, a body, a branch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Seq {
    /// The statements, in order.
    pub stmts: Vec<Stmt>,
    /// Top level only: the syntax errors, as `line N: snippet`.
    pub errors: Vec<String>,
}

/// A macro call's stand-in command (`__RCCAC_NODE_<id>__`).
#[derive(Debug, Clone, PartialEq)]
pub struct Placeholder {
    /// The marker node's id.
    pub node_id: u64,
}

/// `name=value`.
#[derive(Debug, Clone, PartialEq)]
pub struct Assign {
    /// The variable assigned.
    pub name: String,
    /// The word assigned to it.
    pub value: Word,
}

/// An opaque command (printf, rm, :, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct Cmd {
    /// The command's source text.
    pub text: String,
}

/// A construct the dataflow cannot follow (eval, pipelines into vars...).
#[derive(Debug, Clone, PartialEq)]
pub struct Unknown {
    /// The construct's source text.
    pub text: String,
}

/// `if` / `elif` / `else`, and `a && b` / `a || b` lists as one-branch ifs.
#[derive(Debug, Clone, PartialEq)]
pub struct If {
    /// `(condition, body)` per branch; `(None, body)` is the else branch.
    pub branches: Vec<(Option<Expr>, Seq)>,
}

/// `case subject in ... esac`.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    /// The word the arms' patterns are matched against.
    pub subject: Word,
    /// `(patterns, body)` per arm.
    pub items: Vec<(Vec<String>, Seq)>,
}

/// `for var in words; do body; done`.
#[derive(Debug, Clone, PartialEq)]
pub struct For {
    /// The loop variable.
    pub var: String,
    /// The words iterated over.
    pub words: Vec<Word>,
    /// The loop body.
    pub body: Seq,
}

/// A statement (Python's `Stmt` union).
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    /// A nested sequence: a compound statement, a `do` group, a subshell.
    Seq(Seq),
    /// A macro call's placeholder.
    Placeholder(Placeholder),
    /// An assignment.
    Assign(Assign),
    /// An opaque command.
    Cmd(Cmd),
    /// A construct the dataflow cannot follow.
    Unknown(Unknown),
    /// A conditional.
    If(If),
    /// A `case`.
    Case(Case),
    /// A `for` loop.
    For(For),
}

/// `test lhs = rhs` (also `==`, `!=`, `-eq`, `-ne`).
#[derive(Debug, Clone, PartialEq)]
pub struct TestEq {
    /// The left operand.
    pub lhs: Word,
    /// The right operand.
    pub rhs: Word,
    /// `!=` (or `-ne`) rather than `=`.
    pub negate: bool,
}

/// `test -op arg`.
#[derive(Debug, Clone, PartialEq)]
pub struct TestUnary {
    /// The operator: `-z`, `-n`, `-f`, `-d`, `-x`...
    pub op: String,
    /// The operand.
    pub arg: Word,
}

/// `! expr`.
#[derive(Debug, Clone, PartialEq)]
pub struct Not {
    /// The negated condition.
    pub expr: Box<Expr>,
}

/// `a && b` (or `test a -a b`) as a condition.
#[derive(Debug, Clone, PartialEq)]
pub struct And {
    /// The conjuncts.
    pub exprs: Vec<Expr>,
}

/// `a || b` (or `test a -o b`) as a condition.
#[derive(Debug, Clone, PartialEq)]
pub struct Or {
    /// The disjuncts.
    pub exprs: Vec<Expr>,
}

/// A command used as a condition (`if ac_fn_c_try_compile "$LINENO"`).
#[derive(Debug, Clone, PartialEq)]
pub struct CmdExpr {
    /// The command's source text.
    pub text: String,
    /// The marker node's id when the command is a macro call's placeholder.
    pub placeholder: Option<u64>,
}

/// A condition the parser did not follow.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownExpr {
    /// The condition's source text.
    pub text: String,
}

/// A condition (Python's `Expr` union).
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// An equality comparison.
    TestEq(TestEq),
    /// A unary test.
    TestUnary(TestUnary),
    /// A negation.
    Not(Not),
    /// A conjunction.
    And(And),
    /// A disjunction.
    Or(Or),
    /// A command's exit status.
    CmdExpr(CmdExpr),
    /// A condition the parser did not follow.
    UnknownExpr(UnknownExpr),
}

impl Expr {
    /// `Not(expr)`.
    fn not(expr: Expr) -> Expr {
        Expr::Not(Not { expr: Box::new(expr) })
    }

    /// `UnknownExpr(text)`.
    fn unknown(text: impl Into<String>) -> Expr {
        Expr::UnknownExpr(UnknownExpr { text: text.into() })
    }
}

// -- parsing ------------------------------------------------------------------

/// Turn backtick command substitutions into `$(...)`.
///
/// A scanner rather than a regex: a backtick inside single quotes (libtool's
/// `sed_quote_subst='s/\(["`$\\]\)/.../'`) or in a comment (the GNU
/// `like this' idiom) is not a substitution and must not pair with the next
/// real one; substitutions themselves may span lines.
pub fn rewrite_backticks(text: &str) -> String {
    // The scanner only compares against ASCII bytes, and the continuation bytes of a multi-byte
    // character never equal one, so byte by byte gives the same output as Python's code points.
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_single = false;
    let mut in_double = false;
    // Index in `out` and length of the `$(` of an open substitution.
    let mut open_at: Option<(usize, usize)> = None;
    let mut at_line_start = true;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'\n' {
            at_line_start = true;
            out.push(byte);
            i += 1;
            continue;
        }
        if byte == b'\\' && !in_single && i + 1 < bytes.len() {
            out.extend_from_slice(&bytes[i..i + 2]);
            i += 2;
            at_line_start = false;
            continue;
        }
        if byte == b'\'' && !in_double && open_at.is_none() {
            in_single = !in_single;
        } else if byte == b'"' && !in_single {
            in_double = !in_double;
        } else if byte == b'#'
            && !in_single
            && !in_double
            && (at_line_start || (i > 0 && matches!(bytes[i - 1], b' ' | b'\t' | b';')))
        {
            let end = bytes[i..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |offset| i + offset);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        } else if byte == b'`' && !in_single {
            if open_at.is_none() {
                // `( ... )` would become `$((`, an arithmetic expansion.
                let opener: &[u8] = if bytes.get(i + 1) == Some(&b'(') { b"$( " } else { b"$(" };
                open_at = Some((out.len(), opener.len()));
                out.extend_from_slice(opener);
            } else {
                out.push(b')');
                open_at = None;
            }
            i += 1;
            at_line_start = false;
            continue;
        }
        out.push(byte);
        at_line_start = at_line_start && matches!(byte, b' ' | b'\t');
        i += 1;
    }
    if let Some((start, len)) = open_at {
        out.splice(start..start + len, *b"`"); // unterminated: leave the stray backtick as it was
    }
    String::from_utf8(out).expect("the input's bytes in order plus ASCII are valid UTF-8")
}

/// A line that is nothing but assignments of bare words, the last one empty
/// (`AUTO_CFLAGS= AUTO_LDFLAGS= STYLE_CFLAGS=`).
static ASSIGNMENT_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^([ \t]*)((?:[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_./:@%+,-]*[ \t]+)+[A-Za-z_][A-Za-z0-9_]*=)[ \t]*$")
        .expect("the assignment line pattern is valid")
});

/// Separate the assignments of such a line with `;`.
///
/// tree-sitter-bash reads the word after the trailing empty assignment as the command the
/// assignments are the environment of, the next line's `fi` or `if` included: bash's
/// `else AUTO_CFLAGS= AUTO_LDFLAGS= STYLE_CFLAGS=` arm then stays open until the next such line,
/// and every macro call in between is read as conditional on it. The lines are kept, so the
/// errors still name the right one.
pub fn split_assignment_lines(text: &str) -> String {
    ASSIGNMENT_LINE_RE
        .replace_all(text, |found: &regex::Captures<'_>| {
            let assignments: Vec<&str> = found[2].split_whitespace().collect();
            format!("{}{}", &found[1], assignments.join("; "))
        })
        .into_owned()
}

/// Parse shell text into a `Seq` (syntax errors are listed in `errors`).
pub fn parse(text: &str) -> Result<Seq, Error> {
    // tree-sitter-bash trips over backtick substitutions holding quoted
    // backslashes (configure's `printf '%s\n' ... | sed` idiom); the modern
    // form parses the same for our purposes.
    let text = split_assignment_lines(&rewrite_backticks(text));
    let source = text.as_bytes();
    let tree = parser()
        .parse(source, None)
        .expect("a parser with a language and no cancellation always yields a tree");
    let converter = Converter { source };
    let root = tree.root_node();
    let mut seq = converter.seq(children(root))?;
    if root.has_error() {
        seq.errors = converter.errors(root, 8);
    }
    Ok(seq)
}

/// All children of `node`, anonymous ones included (Python's `node.children`).
fn children(node: Node<'_>) -> Vec<Node<'_>> {
    (0..node.child_count()).filter_map(|i| node.child(i)).collect()
}

/// The named children of `node` (Python's `node.named_children`).
fn named_children(node: Node<'_>) -> Vec<Node<'_>> {
    (0..node.named_child_count())
        .filter_map(|i| node.named_child(i))
        .collect()
}

/// The children of `node` under field `name` (Python's `node.children_by_field_name`).
fn children_by_field_name<'tree>(node: Node<'tree>, name: &str) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.children_by_field_name(name, &mut cursor).collect()
}

/// Python's `repr()` of a `str`, for the error message.
fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            _ if (ch as u32) < 0x20 || ch == '\x7f' => out.push_str(&format!("\\x{:02x}", ch as u32)),
            _ => out.push(ch),
        }
    }
    out.push(quote);
    out
}

/// The tree-sitter tree to AST conversion over one source.
struct Converter<'a> {
    /// The parsed bytes.
    source: &'a [u8],
}

impl Converter<'_> {
    fn text(&self, node: Node<'_>) -> String {
        let bytes = self.source.get(node.start_byte()..node.end_byte()).unwrap_or(&[]);
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// `line N: snippet` for the first ERROR / MISSING nodes.
    fn errors(&self, root: Node<'_>, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        self.visit_errors(root, limit, &mut out);
        out
    }

    fn visit_errors(&self, node: Node<'_>, limit: usize, out: &mut Vec<String>) {
        if out.len() >= limit {
            return;
        }
        if node.kind() == "ERROR" || node.is_missing() {
            let text = self.text(node);
            let mut snippet: String = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();
            if snippet.is_empty() {
                snippet = node.kind().to_string();
            }
            out.push(format!("line {}: {}", node.start_position().row + 1, snippet));
            return;
        }
        if node.has_error() {
            for child in children(node) {
                self.visit_errors(child, limit, out);
            }
        }
    }

    // statements

    fn seq<'tree>(&self, nodes: impl IntoIterator<Item = Node<'tree>>) -> Result<Seq, Error> {
        let mut out = Seq::default();
        for node in nodes {
            if let Some(stmt) = self.stmt(node)? {
                out.stmts.push(stmt);
            }
        }
        Ok(out)
    }

    /// A tree-sitter statement node as a Stmt: assignments, commands (macro placeholders
    /// included), if / case / for, compound statements; anything else is Unknown with its text,
    /// which the analysis reports.
    fn stmt(&self, node: Node<'_>) -> Result<Option<Stmt>, Error> {
        let kind = node.kind();
        if matches!(kind, "comment" | ";" | "\n" | ";;" | "&" | "&&" | "||" | "|") {
            return Ok(None);
        }
        if matches!(kind, "compound_statement" | "do_group" | "subshell") {
            return Ok(Some(Stmt::Seq(self.seq(named_children(node))?)));
        }
        if kind == "variable_assignment" {
            let name = node.child_by_field_name("name");
            let value = node.child_by_field_name("value");
            let Some(name) = name else {
                return Err(Error::AssignmentWithoutName(self.text(node)));
            };
            let value = match value {
                Some(value) => self.word(Some(value)),
                None => Word::new(""),
            };
            return Ok(Some(Stmt::Assign(Assign {
                name: self.text(name),
                value,
            })));
        }
        if kind == "variable_assignments" {
            // `A=1 B=2` on one line: each assignment in turn.
            return Ok(Some(Stmt::Seq(self.seq(named_children(node))?)));
        }
        if kind == "command" {
            return Ok(Some(self.command(node)));
        }
        if matches!(kind, "test_command" | "negated_command" | "pipeline") {
            return Ok(Some(Stmt::Cmd(Cmd { text: self.text(node) })));
        }
        if kind == "if_statement" {
            return Ok(Some(Stmt::If(self.if_statement(node)?)));
        }
        if kind == "case_statement" {
            return Ok(Some(Stmt::Case(self.case_statement(node)?)));
        }
        if kind == "for_statement" {
            let var = node.child_by_field_name("variable");
            let words = children_by_field_name(node, "value")
                .into_iter()
                .map(|c| self.word(Some(c)))
                .collect();
            let body = node.child_by_field_name("body");
            return Ok(Some(Stmt::For(For {
                var: var.map(|v| self.text(v)).unwrap_or_default(),
                words,
                body: match body {
                    Some(body) => self.seq(named_children(body))?,
                    None => Seq::default(),
                },
            })));
        }
        if kind == "list" {
            return Ok(Some(self.list_statement(node)?));
        }
        if kind == "redirected_statement" {
            let body = node.child_by_field_name("body");
            let inner = match body {
                Some(body) => self.stmt(body)?,
                None => None,
            };
            if let Some(inner @ (Stmt::Placeholder(_) | Stmt::Assign(_))) = inner {
                return Ok(Some(inner));
            }
            return Ok(Some(Stmt::Cmd(Cmd { text: self.text(node) })));
        }
        if kind == "function_definition" {
            // gnulib-tool's conditional-dependencies shape: gl_INIT defines
            // `func_gl_gnulib_m4code_<module> () { if ! $gl_gnulib_enabled_<module>; then
            // <the module's m4 code> gl_gnulib_enabled_<module>=true; fi }` and calls each once a
            // module is enabled.  A static build enables every module, so the body counts as run
            // where it is defined; the `! $gl_gnulib_enabled_...` test reads the `=false` above it.
            // Other functions stay opaque: when they run is not known here.
            let name = node.child_by_field_name("name");
            let body = node.child_by_field_name("body");
            if let (Some(name), Some(body)) = (name, body)
                && self.text(name).starts_with(GNULIB_M4CODE_FUNCTION)
            {
                return self.stmt(body);
            }
            return Ok(Some(Stmt::Unknown(Unknown { text: self.text(node) })));
        }
        if matches!(
            kind,
            "while_statement" | "c_style_for_statement" | "declaration_command" | "unset_command"
        ) {
            return Ok(Some(Stmt::Unknown(Unknown { text: self.text(node) })));
        }
        if kind == "ERROR" {
            return Ok(Some(Stmt::Unknown(Unknown { text: self.text(node) })));
        }
        Ok(Some(Stmt::Cmd(Cmd { text: self.text(node) })))
    }

    fn command(&self, node: Node<'_>) -> Stmt {
        let name_node = node.child_by_field_name("name");
        let name = name_node.map(|n| self.text(n)).unwrap_or_default();
        if let Some(node_id) = placeholder_id(&name) {
            return Stmt::Placeholder(Placeholder { node_id });
        }
        if name == "eval" {
            return Stmt::Unknown(Unknown { text: self.text(node) });
        }
        Stmt::Cmd(Cmd { text: self.text(node) })
    }

    /// `a && b` / `a || b` as statements: conditional execution of b.
    fn list_statement(&self, node: Node<'_>) -> Result<Stmt, Error> {
        let children: Vec<Node<'_>> = children(node)
            .into_iter()
            .filter(|c| !matches!(c.kind(), "\n" | ";"))
            .collect();
        let [left, op, right] = children[..] else {
            return Ok(Stmt::Unknown(Unknown { text: self.text(node) }));
        };
        let cond = self.expr(left);
        let body = self.stmt(right)?;
        let body_seq = match body {
            Some(Stmt::Seq(seq)) => seq,
            Some(stmt) => Seq {
                stmts: vec![stmt],
                errors: Vec::new(),
            },
            None => Seq::default(),
        };
        if op.kind() == "&&" {
            return Ok(Stmt::If(If {
                branches: vec![(Some(cond), body_seq)],
            }));
        }
        if op.kind() == "||" {
            return Ok(Stmt::If(If {
                branches: vec![(Some(Expr::not(cond)), body_seq)],
            }));
        }
        Ok(Stmt::Unknown(Unknown { text: self.text(node) }))
    }

    fn if_statement(&self, node: Node<'_>) -> Result<If, Error> {
        let mut branches: Vec<(Option<Expr>, Seq)> = Vec::new();
        let head: Vec<Node<'_>> = children(node)
            .into_iter()
            .filter(|c| !matches!(c.kind(), "elif_clause" | "else_clause"))
            .collect();
        let (cond, body) = self.conditional_branch(head, "if")?;
        branches.push((Some(cond), body));
        for child in children(node) {
            if child.kind() == "elif_clause" {
                let (cond, body) = self.conditional_branch(children(child), "elif")?;
                branches.push((Some(cond), body));
            } else if child.kind() == "else_clause" {
                let else_body: Vec<Node<'_>> = children(child)
                    .into_iter()
                    .filter(|c| !matches!(c.kind(), "else" | ";" | "\n" | "comment"))
                    .collect();
                branches.push((None, self.seq(else_body)?));
            }
        }
        Ok(If { branches })
    }

    /// `if`/`elif` CONDITIONS `then` BODY: split on the `then` token.
    ///
    /// (tree-sitter-bash tags the `if` conditions with a field but not the
    /// `elif` ones, so both are found positionally.)
    fn conditional_branch<'tree>(
        &self,
        children: impl IntoIterator<Item = Node<'tree>>,
        keyword: &str,
    ) -> Result<(Expr, Seq), Error> {
        let mut conditions: Vec<Node<'tree>> = Vec::new();
        let mut body: Vec<Node<'tree>> = Vec::new();
        let mut seen_then = false;
        for child in children {
            if child.kind() == keyword {
                continue;
            }
            if child.kind() == "then" {
                seen_then = true;
                continue;
            }
            if matches!(child.kind(), "fi" | ";" | "\n" | "comment") {
                continue;
            }
            if seen_then {
                body.push(child);
            } else {
                conditions.push(child);
            }
        }
        Ok((self.conditions(conditions), self.seq(body)?))
    }

    fn conditions<'tree>(&self, nodes: impl IntoIterator<Item = Node<'tree>>) -> Expr {
        let mut exprs: Vec<Expr> = nodes
            .into_iter()
            .filter(|n| !matches!(n.kind(), ";" | "\n" | "comment"))
            .map(|n| self.expr(n))
            .collect();
        // `if a; b; then`: only the last command's status counts.
        exprs.pop().unwrap_or_else(|| Expr::unknown(""))
    }

    /// A `case` node: the subject word and, per arm, its unquoted patterns and body.
    fn case_statement(&self, node: Node<'_>) -> Result<Case, Error> {
        let subject = self.word(node.child_by_field_name("value"));
        let mut items: Vec<(Vec<String>, Seq)> = Vec::new();
        for child in children(node) {
            if child.kind() != "case_item" {
                continue;
            }
            let values = children_by_field_name(child, "value");
            let patterns = values.iter().map(|p| unquote_word(&self.text(*p))).collect();
            let body: Vec<Node<'_>> = children(child)
                .into_iter()
                .filter(|c| {
                    !matches!(c.kind(), ")" | "(" | ";;" | ";&" | ";;&" | "\n" | "comment" | "|") && !values.contains(c)
                })
                .collect();
            items.push((patterns, self.seq(body)?));
        }
        Ok(Case { subject, items })
    }

    // expressions

    /// A tree-sitter condition node as an Expr: `test` / `[ ]` commands, `!`, `&&` / `||` lists,
    /// binary and unary test expressions; a plain command is a CmdExpr (a macro placeholder when
    /// it is one).
    fn expr(&self, node: Node<'_>) -> Expr {
        let kind = node.kind();
        if kind == "command" {
            let name_node = node.child_by_field_name("name");
            let name = name_node.map(|n| self.text(n)).unwrap_or_default();
            let args: Vec<Node<'_>> = children(node)
                .into_iter()
                .filter(|c| Some(*c) != name_node && c.kind() != "variable_assignment")
                .collect();
            if name == "test" {
                return self.test_args(args.into_iter().map(|a| self.word(Some(a))).collect());
            }
            if name == "!" {
                return Expr::not(self.expr_from_words(&args));
            }
            return Expr::CmdExpr(CmdExpr {
                text: self.text(node),
                placeholder: placeholder_id(&name),
            });
        }
        if kind == "test_command" {
            let inner: Vec<Node<'_>> = children(node)
                .into_iter()
                .filter(|c| !matches!(c.kind(), "[" | "]" | "[[" | "]]"))
                .collect();
            if let [only] = inner[..]
                && matches!(only.kind(), "binary_expression" | "unary_expression" | "negated")
            {
                return self.test_expression(only);
            }
            return self.test_args(inner.into_iter().map(|c| self.word(Some(c))).collect());
        }
        if kind == "negated_command" {
            let inner: Vec<Node<'_>> = children(node).into_iter().filter(|c| c.kind() != "!").collect();
            return match inner[..] {
                [only] => Expr::not(self.expr(only)),
                _ => Expr::unknown(self.text(node)),
            };
        }
        if kind == "list" {
            let children: Vec<Node<'_>> = children(node)
                .into_iter()
                .filter(|c| !matches!(c.kind(), "\n" | ";"))
                .collect();
            if let [left, op, right] = children[..] {
                if op.kind() == "&&" {
                    return Expr::And(And {
                        exprs: vec![self.expr(left), self.expr(right)],
                    });
                }
                if op.kind() == "||" {
                    return Expr::Or(Or {
                        exprs: vec![self.expr(left), self.expr(right)],
                    });
                }
            }
            return Expr::unknown(self.text(node));
        }
        if matches!(kind, "compound_statement" | "subshell") {
            let inner = named_children(node);
            return match inner.last() {
                Some(last) => self.expr(*last),
                None => Expr::unknown(self.text(node)),
            };
        }
        if kind == "pipeline" {
            return Expr::CmdExpr(CmdExpr {
                text: self.text(node),
                placeholder: None,
            });
        }
        Expr::unknown(self.text(node))
    }

    fn expr_from_words(&self, nodes: &[Node<'_>]) -> Expr {
        let Some((first, rest)) = nodes.split_first() else {
            return Expr::unknown("");
        };
        if self.text(*first) == "test" {
            return self.test_args(rest.iter().map(|a| self.word(Some(*a))).collect());
        }
        let text = nodes.iter().map(|n| self.text(*n)).collect::<Vec<_>>().join(" ");
        Expr::CmdExpr(CmdExpr {
            text,
            placeholder: None,
        })
    }

    /// A `[ ... ]` binary or unary expression node: equality comparisons (also `-eq` / `-ne`)
    /// and unary tests; other operators are Unknown.
    fn test_expression(&self, node: Node<'_>) -> Expr {
        if node.kind() == "binary_expression" {
            let left = node.child_by_field_name("left");
            let right = node.child_by_field_name("right");
            let op = node.child_by_field_name("operator");
            let op_text = op.map(|o| self.text(o)).unwrap_or_default();
            if matches!(op_text.as_str(), "=" | "==" | "!=" | "-eq" | "-ne") {
                return Expr::TestEq(TestEq {
                    lhs: self.word(left),
                    rhs: self.word(right),
                    negate: matches!(op_text.as_str(), "!=" | "-ne"),
                });
            }
            return Expr::unknown(self.text(node));
        }
        if node.kind() == "unary_expression" {
            let op = node.child_by_field_name("operator");
            let children: Vec<Node<'_>> = children(node).into_iter().filter(|c| Some(*c) != op).collect();
            return Expr::TestUnary(TestUnary {
                op: op.map(|o| self.text(o)).unwrap_or_default(),
                arg: match children.first() {
                    Some(first) => self.word(Some(*first)),
                    None => Word::new(""),
                },
            });
        }
        Expr::unknown(self.text(node))
    }

    /// The words of a `test` command: `A = B` style comparisons (also `-eq` / `-ne`), unary
    /// tests, `!`, and `-a` / `-o` conjunctions; a lone word tests for non-emptiness.
    fn test_args(&self, words: Vec<Word>) -> Expr {
        let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        if words.len() == 3 && matches!(texts[1], "=" | "==" | "!=" | "-eq" | "-ne") {
            // `-eq` on configure's integer results (`$ac_cv_sizeof_void_p -eq 8`)
            // compares the same literal text as `=`.
            let negate = matches!(texts[1], "!=" | "-ne");
            let mut words = words;
            let rhs = words.remove(2);
            let lhs = words.remove(0);
            return Expr::TestEq(TestEq { lhs, rhs, negate });
        }
        if words.len() == 2 && texts[0].starts_with('-') {
            let mut words = words;
            let arg = words.remove(1);
            let op = words.remove(0).text;
            return Expr::TestUnary(TestUnary { op, arg });
        }
        if words.len() >= 2 && texts[0] == "!" {
            return Expr::not(self.test_args(words[1..].to_vec()));
        }
        for op in ["-o", "-a"] {
            if let Some(index) = texts.iter().position(|t| *t == op) {
                let exprs = vec![
                    self.test_args(words[..index].to_vec()),
                    self.test_args(words[index + 1..].to_vec()),
                ];
                return if op == "-o" {
                    Expr::Or(Or { exprs })
                } else {
                    Expr::And(And { exprs })
                };
            }
        }
        if words.len() == 1 {
            let mut words = words;
            return Expr::TestUnary(TestUnary {
                op: "-n".to_string(),
                arg: words.remove(0),
            });
        }
        Expr::unknown(format!("test {}", texts.join(" ")))
    }

    // words

    /// A word node as a Word: its text, the variables it expands, and whether it holds anything
    /// the analysis cannot follow (command substitution, `${x:-y}` style expansions,
    /// arithmetic).
    fn word(&self, node: Option<Node<'_>>) -> Word {
        let Some(node) = node else {
            return Word::new("");
        };
        let text = self.text(node);
        let mut variables: Vec<String> = Vec::new();
        let mut unknown = false;
        self.visit_word(node, &mut variables, &mut unknown);
        if matches!(node.kind(), "word" | "concatenation") && text.contains(['*', '?', '[']) {
            unknown = unknown || variables.is_empty(); // a glob
        }
        Word {
            text,
            vars: variables,
            unknown,
        }
    }

    fn visit_word(&self, n: Node<'_>, variables: &mut Vec<String>, unknown: &mut bool) {
        if matches!(n.kind(), "simple_expansion" | "expansion") {
            let children = children(n);
            if let Some(name) = children
                .iter()
                .find(|c| matches!(c.kind(), "variable_name" | "special_variable_name"))
            {
                variables.push(self.text(*name));
            }
            if n.kind() == "expansion"
                && children
                    .iter()
                    .any(|c| !matches!(c.kind(), "${" | "}" | "variable_name"))
            {
                *unknown = true; // ${x+y}, ${x:-y} ...
            }
            return;
        }
        if matches!(
            n.kind(),
            "command_substitution" | "arithmetic_expansion" | "process_substitution"
        ) {
            *unknown = true;
            return;
        }
        for c in children(n) {
            self.visit_word(c, variables, unknown);
        }
    }
}

/// The marker node id of a placeholder command name.
fn placeholder_id(name: &str) -> Option<u64> {
    // NOTE(port): `[0-9]+` rather than Python's `\d+`; the names come from `placeholder()`, so
    // they only ever hold ASCII digits.
    PLACEHOLDER_RE
        .captures(name)
        .and_then(|m| m.get(1).expect("group 1 always participates").as_str().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    // tests/treesitter_smoke_test.py

    #[test]
    fn test_parse_if() {
        let mut parser = parser();
        let tree = parser
            .parse(b"if test \"$ac_cv_header_x_h\" = yes; then\n  REPLACE_X=1\nfi\n", None)
            .unwrap();
        let root = tree.root_node();
        assert_eq!(root.kind(), "program");
        assert!(!root.has_error());
        let kinds: Vec<&str> = children(root).iter().map(|child| child.kind()).collect();
        assert_eq!(kinds, ["if_statement"]);
        let if_statement = root.child(0).unwrap();
        // `test` is an ordinary command; `[ ... ]` would be a test_command.
        let condition = if_statement.child_by_field_name("condition");
        assert!(condition.is_some());
        assert_eq!(condition.unwrap().kind(), "command");
    }

    // tests/dataflow_test.py: shell parsing

    fn expect_if(stmt: &Stmt) -> &If {
        match stmt {
            Stmt::If(stmt) => stmt,
            other => panic!("expected If, got {other:?}"),
        }
    }

    fn expect_assign(stmt: &Stmt) -> &Assign {
        match stmt {
            Stmt::Assign(stmt) => stmt,
            other => panic!("expected Assign, got {other:?}"),
        }
    }

    fn expect_case(stmt: &Stmt) -> &Case {
        match stmt {
            Stmt::Case(stmt) => stmt,
            other => panic!("expected Case, got {other:?}"),
        }
    }

    fn expect_test_eq(expr: &Option<Expr>) -> &TestEq {
        match expr {
            Some(Expr::TestEq(expr)) => expr,
            other => panic!("expected TestEq, got {other:?}"),
        }
    }

    #[test]
    fn test_if_elif_else_with_test() {
        let seq =
            parse("if test \"$a\" = yes; then\n  X=1\nelif test $b != no; then\n  X=2\nelse\n  X=3\nfi\n").unwrap();
        let [stmt] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let stmt = expect_if(stmt);
        assert_eq!(stmt.branches.len(), 3);
        let (cond0, body0) = &stmt.branches[0];
        let cond0 = expect_test_eq(cond0);
        assert_eq!(cond0.lhs.single_var(), Some("a"));
        assert_eq!(cond0.rhs.literal().as_deref(), Some("yes"));
        let assign0 = expect_assign(&body0.stmts[0]);
        assert_eq!(assign0.name, "X");
        let cond1 = expect_test_eq(&stmt.branches[1].0);
        assert!(cond1.negate);
        assert!(stmt.branches[2].0.is_none());
    }

    /// `-eq` / `-ne` on configure's integer results compare like `=` / `!=`.
    #[test]
    fn test_numeric_test_is_equality() {
        let seq = parse("if test $ac_cv_sizeof_void_p -eq 8; then\n  X=1\nfi\nif [ \"$n\" -ne 0 ]; then\n  Y=1\nfi\n")
            .unwrap();
        let [first, second] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let first = expect_if(first);
        let second = expect_if(second);
        let cond = expect_test_eq(&first.branches[0].0);
        assert_eq!(
            (cond.lhs.single_var(), cond.rhs.literal().as_deref(), cond.negate),
            (Some("ac_cv_sizeof_void_p"), Some("8"), false)
        );
        let second_cond = expect_test_eq(&second.branches[0].0);
        assert!(second_cond.negate);
    }

    #[test]
    fn test_autoconf_as_if_shape() {
        let text = "if test ${gl_cv_x+y}\nthen :\n  printf %s \"(cached) \" >&6\nelse case e in #(\n  e)\n    __RCCAC_NODE_7__\n    gl_cv_x=yes ;;\nesac\nfi\n";
        let seq = parse(text).unwrap();
        let [stmt] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let stmt = expect_if(stmt);
        let else_body = &stmt.branches[1].1;
        let [case] = &else_body.stmts[..] else {
            panic!("{:?}", else_body.stmts)
        };
        let case = expect_case(case);
        assert_eq!(case.subject.literal().as_deref(), Some("e"));
        assert_eq!(case.items[0].0, ["e"]);
        let kinds: Vec<&str> = case.items[0]
            .1
            .stmts
            .iter()
            .map(|s| match s {
                Stmt::Placeholder(_) => "Placeholder",
                Stmt::Assign(_) => "Assign",
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(kinds, ["Placeholder", "Assign"]);
    }

    #[test]
    fn test_case_and_list() {
        let seq =
            parse("case \"$host_os\" in\n  darwin* | mingw*) REPLACE_X=1 ;;\n  *) : ;;\nesac\ntest $y = 1 && Z=2\n")
                .unwrap();
        let [case, lst] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let case = expect_case(case);
        assert_eq!(case.subject.single_var(), Some("host_os"));
        assert_eq!(case.items[0].0, ["darwin*", "mingw*"]);
        expect_if(lst);
    }

    #[test]
    fn test_words() {
        let seq = parse("A=\"$B\"\nC=$(uname)\nD=\"guessing yes\"\nE=${F:-x}\n").unwrap();
        let [a, c, d, e] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let a = expect_assign(a);
        let c = expect_assign(c);
        let d = expect_assign(d);
        let e = expect_assign(e);
        assert_eq!(a.value.single_var(), Some("B"));
        assert!(c.value.unknown);
        assert_eq!(d.value.literal().as_deref(), Some("guessing yes"));
        assert!(e.value.unknown);
    }

    #[test]
    fn test_rewrite_backticks() {
        assert_eq!(rewrite_backticks("x=`a b`\n"), "x=$(a b)\n");
        assert_eq!(rewrite_backticks("# like `this'\nx=`a`\n"), "# like `this'\nx=$(a)\n");
        assert_eq!(
            rewrite_backticks("q='s/[\"`$]/x/'\nx=`a`\n"),
            "q='s/[\"`$]/x/'\nx=$(a)\n"
        );
        assert_eq!(
            rewrite_backticks("x=`cat <<EOF\nabc\nEOF`\n"),
            "x=$(cat <<EOF\nabc\nEOF)\n"
        );
        assert_eq!(rewrite_backticks("x=\"`a`\" # c `d'\n"), "x=\"$(a)\" # c `d'\n");
        assert_eq!(rewrite_backticks("x=`a\n"), "x=`a\n");
        assert_eq!(
            rewrite_backticks("x=`( print -n ) 2>/dev/null`\n"),
            "x=$( ( print -n ) 2>/dev/null)\n"
        );
    }

    /// bash's `configure.ac`, as the dataflow sees it: the else arm and a later line each end in
    /// an empty assignment.
    const TRAILING_EMPTY_ASSIGNMENTS: &str = "\
if test -z \"$CFLAGS\"; then
\twant_auto_cflags=1
fi
if test -n \"$want_auto_cflags\"; then
\tAUTO_CFLAGS=\"-g ${GCC:+-O2}\"
\tAUTO_LDFLAGS=\"-g ${GCC:+-O2}\"
\tSTYLE_CFLAGS=\"${GCC:+-Wno-parentheses} ${GCC:+-Wno-format-security}\"
else
\tAUTO_CFLAGS= AUTO_LDFLAGS= STYLE_CFLAGS=
fi
__RCCAC_NODE_132__
CFLAGS=${CFLAGS-\"$AUTO_CFLAGS\"}
if test \"x$cross_compiling\" = \"xno\"; then
\tif test -n \"$want_auto_cflags\" ; then
\t\tCFLAGS_FOR_BUILD=\"${CFLAGS}\"
\telse
\t\tCFLAGS_FOR_BUILD=${CFLAGS-'$(CFLAGS)'}
\tfi
fi
__RCCAC_NODE_133__
__RCCAC_NODE_134__
__RCCAC_NODE_165__
__RCCAC_NODE_185__
if test \"$ac_cv_func_mkfifo\" = yes; then
printf '%s\\n' \"#define HAVE_MKFIFO 1\" >>confdefs.h
else
:
fi
INTL_DEP= INTL_INC= LIBINTL_H=
if test \"x$USE_INCLUDED_LIBINTL\" = \"xyes\"; then
\tINTL_DEP=x
fi
__RCCAC_NODE_189__
__RCCAC_NODE_190__
";

    #[test]
    fn test_line_of_assignments_ending_in_an_empty_one() {
        let seq = parse(TRAILING_EMPTY_ASSIGNMENTS).unwrap();
        assert_eq!(seq.errors, Vec::<String>::new());
        // The else arm ends at its `fi`: every macro call after it is at the top level.
        let placeholders: Vec<u64> = seq
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Placeholder(placeholder) => Some(placeholder.node_id),
                _ => None,
            })
            .collect();
        assert_eq!(placeholders, [132, 133, 134, 165, 185, 189, 190]);
        // The arm's three assignments are read one by one.
        let branches = &expect_if(&seq.stmts[1]).branches;
        assert_eq!(branches.len(), 2);
        let arm = &branches[1].1.stmts;
        let names: Vec<&str> = arm.iter().map(|stmt| expect_assign(stmt).name.as_str()).collect();
        assert_eq!(names, ["AUTO_CFLAGS", "AUTO_LDFLAGS", "STYLE_CFLAGS"]);
        assert!(arm.iter().all(|stmt| expect_assign(stmt).value.text.is_empty()));
    }

    #[test]
    fn test_assignments_sharing_a_line_keep_their_values() {
        let seq = parse("A=1 B=\"two words\" C=$x\n").unwrap();
        let [Stmt::Seq(line)] = &seq.stmts[..] else {
            panic!("{:?}", seq.stmts)
        };
        let pairs: Vec<(&str, &str)> = line
            .stmts
            .iter()
            .map(|stmt| {
                (
                    expect_assign(stmt).name.as_str(),
                    expect_assign(stmt).value.text.as_str(),
                )
            })
            .collect();
        assert_eq!(pairs, [("A", "1"), ("B", "\"two words\""), ("C", "$x")]);
    }

    #[test]
    fn test_split_assignment_lines_leaves_other_lines_alone() {
        assert_eq!(split_assignment_lines("\tA= B=1 C=\nfi\n"), "\tA=; B=1; C=\nfi\n");
        // A command with its environment, a value that is not a bare word, a last value given.
        for text in ["A= B= make\n", "A=\"x y\" B=\n", "A= B=1\n", "A=\n"] {
            assert_eq!(split_assignment_lines(text), text);
        }
    }
}
