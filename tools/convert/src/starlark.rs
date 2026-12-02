//! Starlark source as the Python converter saw it through `ast` and `tokenize`.
//!
//! The Python reads BUILD files, `.bzl` files and `MODULE.bazel` with Python's own parser
//! (Starlark being a subset of Python) and walks `ast` nodes with their line numbers and
//! source segments.  This module parses them with `starlark_syntax` and presents the same
//! shapes: a `Module` of `Stmt`s over `Expr`s with Python's positions (`lineno`, `col_offset`
//! in UTF-8 bytes, `end_lineno`, `end_col_offset`), `walk` in breadth-first order like
//! `ast.walk`, `get_source_segment`, `literal_eval`, `unparse` for dotted names, and
//! `tokenize` with Python's row and character-column positions.

use std::fmt;

use starlark_syntax::codemap::CodeMap;
use starlark_syntax::dialect::Dialect;
use starlark_syntax::lexer::{Lexer, Token as LexToken};
use starlark_syntax::syntax::ast::{
    ArgumentP, AssignTargetP, AstExpr, AstLiteral, AstStmt, BinOp as AstBinOp, ClauseP, ExprP, StmtP,
};
use starlark_syntax::syntax::module::AstModule;

/// A parse failure, as Python's `SyntaxError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SyntaxError(pub String);

/// Where a node sits in the source, in Python's `ast` terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Pos {
    /// Byte offset of the node's first character.
    pub start: usize,
    /// Byte offset just past the node's last character.
    pub end: usize,
    /// 1-based line of the first character.
    pub lineno: usize,
    /// UTF-8 byte offset of the first character within its line (`ast`'s `col_offset`).
    pub col_offset: usize,
    /// 1-based line of the last character.
    pub end_lineno: usize,
    /// UTF-8 byte offset just past the last character within its line.
    pub end_col_offset: usize,
}

/// A literal value, as `ast.Constant` holds one.
#[derive(Debug, Clone, PartialEq)]
pub enum Constant {
    /// A string literal.
    Str(String),
    /// An int literal.
    Int(i64),
    /// `True` / `False`.
    Bool(bool),
    /// `None`.
    None,
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x` (`ast.USub`).
    USub,
    /// `+x`.
    UAdd,
    /// `not x`.
    Not,
    /// `~x`.
    Invert,
}

/// A binary operator, spelled as the source does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `+` (`ast.Add`).
    Add,
    /// Any other operator (`-`, `*`, `%`, comparisons, `and`, `or`, `in`, ...).
    Other,
}

/// A keyword argument of a call; `arg` is None for `**kwargs`.
#[derive(Debug, Clone, PartialEq)]
pub struct Keyword {
    /// The argument name, None for a `**kwargs` expansion.
    pub arg: Option<String>,
    /// The value.
    pub value: Expr,
}

/// An expression node.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    /// Its position.
    pub pos: Pos,
    /// What it is.
    pub kind: ExprKind,
}

/// The kinds of expression the converter looks at; everything else is `Other` with its children.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// A literal, `True`, `False` or `None`.
    Constant(Constant),
    /// An identifier (`ast.Name`).
    Name(String),
    /// `value.attr` (`ast.Attribute`).
    Attribute {
        /// The object.
        value: Box<Expr>,
        /// The attribute name.
        attr: String,
    },
    /// `func(args, keywords)` (`ast.Call`); `*args` are positional `Starred` children in
    /// Python, kept here as plain positional arguments.
    Call {
        /// The callee.
        func: Box<Expr>,
        /// Positional arguments.
        args: Vec<Expr>,
        /// Keyword arguments.
        keywords: Vec<Keyword>,
    },
    /// `[...]`.
    List(Vec<Expr>),
    /// `(...)`.
    Tuple(Vec<Expr>),
    /// `{k: v, ...}`.
    Dict(Vec<(Expr, Expr)>),
    /// `op operand`.
    UnaryOp {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        operand: Box<Expr>,
    },
    /// `left op right`.
    BinOp {
        /// The left operand.
        left: Box<Expr>,
        /// The operator.
        op: BinOp,
        /// The right operand.
        right: Box<Expr>,
    },
    /// `[elt for ...]` (`ast.ListComp`): the element and the clauses' expressions.
    ListComp(Vec<Expr>),
    /// Any other expression, with its sub-expressions.
    Other(Vec<Expr>),
}

/// A statement node.
#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    /// Its position.
    pub pos: Pos,
    /// What it is.
    pub kind: StmtKind,
}

/// The kinds of statement the converter looks at.
#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    /// An expression statement (`ast.Expr`), docstrings and calls among them.
    Expr(Expr),
    /// `targets = value` (`ast.Assign`); one target per `=`.
    Assign {
        /// The targets (a `Name`, a `Tuple` of them, or an `Other`).
        targets: Vec<Expr>,
        /// The value.
        value: Expr,
    },
    /// `target op= value` (`ast.AugAssign`).
    AugAssign {
        /// The target.
        target: Expr,
        /// The value.
        value: Expr,
    },
    /// `def name(...): body` (`ast.FunctionDef`).
    FunctionDef {
        /// The function name.
        name: String,
        /// The body statements.
        body: Vec<Stmt>,
    },
    /// `load("module", a = "b", ...)`: `(local, their)` pairs.
    Load {
        /// The loaded module label.
        module: String,
        /// `(local name, exported name)` pairs in order.
        args: Vec<(String, String)>,
    },
    /// Any other statement, with its nested statements and expressions.
    Other {
        /// Nested statements (an `if` or `for` body).
        body: Vec<Stmt>,
        /// Expressions the statement holds.
        exprs: Vec<Expr>,
    },
}

/// A parsed file: its top-level statements, over the text they came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Module {
    /// The top-level statements, in order.
    pub body: Vec<Stmt>,
}

/// A node reference `walk` yields.
#[derive(Debug, Clone, Copy)]
pub enum Node<'a> {
    /// A statement.
    Stmt(&'a Stmt),
    /// An expression.
    Expr(&'a Expr),
}

/// The line starts of `text`, for turning byte offsets into positions.
struct Lines<'a> {
    /// The source text.
    text: &'a str,
    /// Byte offset of each line's first character.
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Self { text, starts }
    }

    /// `(1-based line, byte column)` of a byte offset.
    fn line_col(&self, offset: usize) -> (usize, usize) {
        let line = self.starts.partition_point(|&start| start <= offset);
        (line, offset - self.starts[line - 1])
    }

    fn pos(&self, start: usize, end: usize) -> Pos {
        let (lineno, col_offset) = self.line_col(start);
        let (end_lineno, end_col_offset) = self.line_col(end);
        Pos {
            start,
            end,
            lineno,
            col_offset,
            end_lineno,
            end_col_offset,
        }
    }
}

/// Parse `text` as Python's `ast.parse` does, for the Starlark subset the converter reads.
pub fn parse(text: &str) -> Result<Module, SyntaxError> {
    let module = AstModule::parse("<string>", text.to_string(), &Dialect::Extended)
        .map_err(|error| SyntaxError(error.to_string()))?;
    let lines = Lines::new(text);
    let mut body = Vec::new();
    convert_stmt_into(module.statement(), &lines, &mut body);
    Ok(Module { body })
}

/// `node.pos` for a spanned AST node.  A block statement's span runs to the start of the next
/// line in `starlark_syntax`; Python ends a node at its last token, so trailing whitespace is
/// left out.
fn pos_of<T>(node: &starlark_syntax::codemap::Spanned<T>, lines: &Lines) -> Pos {
    let text = lines.text;
    let start = node.span.begin().get() as usize;
    let mut end = node.span.end().get() as usize;
    while end > start && text.as_bytes()[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    lines.pos(start, end)
}

/// Append `stmt` (its statements, when it is a block) to `out`.
fn convert_stmt_into(stmt: &AstStmt, lines: &Lines, out: &mut Vec<Stmt>) {
    if let StmtP::Statements(items) = &stmt.node {
        for item in items {
            convert_stmt_into(item, lines, out);
        }
        return;
    }
    out.push(convert_stmt(stmt, lines));
}

fn convert_block(stmt: &AstStmt, lines: &Lines) -> Vec<Stmt> {
    let mut out = Vec::new();
    convert_stmt_into(stmt, lines, &mut out);
    out
}

fn convert_stmt(stmt: &AstStmt, lines: &Lines) -> Stmt {
    let pos = pos_of(stmt, lines);
    let kind = match &stmt.node {
        StmtP::Expression(expr) => StmtKind::Expr(convert_expr(expr, lines)),
        StmtP::Assign(assign) => StmtKind::Assign {
            targets: vec![convert_target(&assign.lhs, lines)],
            value: convert_expr(&assign.rhs, lines),
        },
        StmtP::AssignModify(target, _, value) => StmtKind::AugAssign {
            target: convert_target(target, lines),
            value: convert_expr(value, lines),
        },
        StmtP::Def(def) => StmtKind::FunctionDef {
            name: def.name.node.ident.clone(),
            body: convert_block(&def.body, lines),
        },
        StmtP::Load(load) => StmtKind::Load {
            module: load.module.node.clone(),
            args: load
                .args
                .iter()
                .map(|arg| (arg.local.node.ident.clone(), arg.their.node.clone()))
                .collect(),
        },
        StmtP::If(cond, body) => StmtKind::Other {
            body: convert_block(body, lines),
            exprs: vec![convert_expr(cond, lines)],
        },
        StmtP::IfElse(cond, branches) => {
            let mut body = convert_block(&branches.0, lines);
            body.extend(convert_block(&branches.1, lines));
            StmtKind::Other {
                body,
                exprs: vec![convert_expr(cond, lines)],
            }
        }
        StmtP::For(for_) => StmtKind::Other {
            body: convert_block(&for_.body, lines),
            exprs: vec![convert_target(&for_.var, lines), convert_expr(&for_.over, lines)],
        },
        StmtP::Return(value) => StmtKind::Other {
            body: Vec::new(),
            exprs: value.iter().map(|v| convert_expr(v, lines)).collect(),
        },
        StmtP::Break | StmtP::Continue | StmtP::Pass => StmtKind::Other {
            body: Vec::new(),
            exprs: Vec::new(),
        },
        StmtP::Statements(_) => unreachable!("blocks are flattened by convert_stmt_into"),
    };
    Stmt { pos, kind }
}

fn convert_target(target: &starlark_syntax::syntax::ast::AstAssignTarget, lines: &Lines) -> Expr {
    let pos = pos_of(target, lines);
    let kind = match &target.node {
        AssignTargetP::Identifier(ident) => ExprKind::Name(ident.node.ident.clone()),
        AssignTargetP::Tuple(items) => ExprKind::Tuple(items.iter().map(|item| convert_target(item, lines)).collect()),
        AssignTargetP::Dot(value, attr) => ExprKind::Attribute {
            value: Box::new(convert_expr(value, lines)),
            attr: attr.node.clone(),
        },
        AssignTargetP::Index(pair) => ExprKind::Other(vec![convert_expr(&pair.0, lines), convert_expr(&pair.1, lines)]),
    };
    Expr { pos, kind }
}

fn convert_expr(expr: &AstExpr, lines: &Lines) -> Expr {
    let pos = pos_of(expr, lines);
    let kind = match &expr.node {
        ExprP::Literal(literal) => match literal {
            AstLiteral::String(s) => ExprKind::Constant(Constant::Str(s.node.clone())),
            AstLiteral::Int(i) => match &i.node {
                starlark_syntax::lexer::TokenInt::I32(v) => ExprKind::Constant(Constant::Int(i64::from(*v))),
                starlark_syntax::lexer::TokenInt::BigInt(v) => ExprKind::Constant(Constant::Str(v.to_string())),
            },
            AstLiteral::Float(_) | AstLiteral::Bytes(_) | AstLiteral::Ellipsis => ExprKind::Other(Vec::new()),
        },
        ExprP::Identifier(ident) => match ident.node.ident.as_str() {
            "True" => ExprKind::Constant(Constant::Bool(true)),
            "False" => ExprKind::Constant(Constant::Bool(false)),
            "None" => ExprKind::Constant(Constant::None),
            name => ExprKind::Name(name.to_string()),
        },
        ExprP::Dot(value, attr) => ExprKind::Attribute {
            value: Box::new(convert_expr(value, lines)),
            attr: attr.node.clone(),
        },
        ExprP::Call(func, call_args) => {
            let mut args = Vec::new();
            let mut keywords = Vec::new();
            for arg in &call_args.args {
                match &arg.node {
                    ArgumentP::Positional(value) | ArgumentP::Args(value) => args.push(convert_expr(value, lines)),
                    ArgumentP::Named(name, value) => keywords.push(Keyword {
                        arg: Some(name.node.clone()),
                        value: convert_expr(value, lines),
                    }),
                    ArgumentP::KwArgs(value) => keywords.push(Keyword {
                        arg: None,
                        value: convert_expr(value, lines),
                    }),
                }
            }
            ExprKind::Call {
                func: Box::new(convert_expr(func, lines)),
                args,
                keywords,
            }
        }
        ExprP::List(items) => ExprKind::List(items.iter().map(|item| convert_expr(item, lines)).collect()),
        ExprP::Tuple(items) => ExprKind::Tuple(items.iter().map(|item| convert_expr(item, lines)).collect()),
        ExprP::Dict(items) => ExprKind::Dict(
            items
                .iter()
                .map(|(k, v)| (convert_expr(k, lines), convert_expr(v, lines)))
                .collect(),
        ),
        ExprP::Minus(operand) => ExprKind::UnaryOp {
            op: UnaryOp::USub,
            operand: Box::new(convert_expr(operand, lines)),
        },
        ExprP::Plus(operand) => ExprKind::UnaryOp {
            op: UnaryOp::UAdd,
            operand: Box::new(convert_expr(operand, lines)),
        },
        ExprP::Not(operand) => ExprKind::UnaryOp {
            op: UnaryOp::Not,
            operand: Box::new(convert_expr(operand, lines)),
        },
        ExprP::BitNot(operand) => ExprKind::UnaryOp {
            op: UnaryOp::Invert,
            operand: Box::new(convert_expr(operand, lines)),
        },
        ExprP::Op(left, op, right) => ExprKind::BinOp {
            left: Box::new(convert_expr(left, lines)),
            op: if matches!(op, AstBinOp::Add) {
                BinOp::Add
            } else {
                BinOp::Other
            },
            right: Box::new(convert_expr(right, lines)),
        },
        ExprP::ListComprehension(elt, first, clauses) => {
            let mut exprs = vec![
                convert_expr(elt, lines),
                convert_target(&first.var, lines),
                convert_expr(&first.over, lines),
            ];
            for clause in clauses {
                match clause {
                    ClauseP::For(for_) => {
                        exprs.push(convert_target(&for_.var, lines));
                        exprs.push(convert_expr(&for_.over, lines));
                    }
                    ClauseP::If(cond) => exprs.push(convert_expr(cond, lines)),
                }
            }
            ExprKind::ListComp(exprs)
        }
        ExprP::DictComprehension(kv, first, clauses) => {
            let mut exprs = vec![
                convert_expr(&kv.0, lines),
                convert_expr(&kv.1, lines),
                convert_target(&first.var, lines),
                convert_expr(&first.over, lines),
            ];
            for clause in clauses {
                match clause {
                    ClauseP::For(for_) => {
                        exprs.push(convert_target(&for_.var, lines));
                        exprs.push(convert_expr(&for_.over, lines));
                    }
                    ClauseP::If(cond) => exprs.push(convert_expr(cond, lines)),
                }
            }
            ExprKind::Other(exprs)
        }
        ExprP::Index(pair) => ExprKind::Other(vec![convert_expr(&pair.0, lines), convert_expr(&pair.1, lines)]),
        ExprP::Index2(triple) => ExprKind::Other(vec![
            convert_expr(&triple.0, lines),
            convert_expr(&triple.1, lines),
            convert_expr(&triple.2, lines),
        ]),
        ExprP::Slice(value, a, b, c) => {
            let mut exprs = vec![convert_expr(value, lines)];
            for part in [a, b, c].into_iter().flatten() {
                exprs.push(convert_expr(part, lines));
            }
            ExprKind::Other(exprs)
        }
        ExprP::If(triple) => ExprKind::Other(vec![
            convert_expr(&triple.0, lines),
            convert_expr(&triple.1, lines),
            convert_expr(&triple.2, lines),
        ]),
        ExprP::Lambda(lambda) => ExprKind::Other(vec![convert_expr(&lambda.body, lines)]),
        ExprP::FString(_) => ExprKind::Other(Vec::new()),
    };
    Expr { pos, kind }
}

impl Expr {
    /// The direct sub-expressions, in source order.
    pub fn children(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Constant(_) | ExprKind::Name(_) => Vec::new(),
            ExprKind::Attribute { value, .. } => vec![value],
            ExprKind::Call { func, args, keywords } => {
                let mut out: Vec<&Expr> = vec![func];
                out.extend(args.iter());
                out.extend(keywords.iter().map(|k| &k.value));
                out
            }
            ExprKind::List(items) | ExprKind::Tuple(items) | ExprKind::ListComp(items) | ExprKind::Other(items) => {
                items.iter().collect()
            }
            ExprKind::Dict(items) => items.iter().flat_map(|(k, v)| [k, v]).collect(),
            ExprKind::UnaryOp { operand, .. } => vec![operand],
            ExprKind::BinOp { left, right, .. } => vec![left, right],
        }
    }

    /// The string literal, when the expression is one.
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            ExprKind::Constant(Constant::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// The identifier, when the expression is a `Name`.
    pub fn as_name(&self) -> Option<&str> {
        match &self.kind {
            ExprKind::Name(name) => Some(name),
            _ => None,
        }
    }

    /// The call parts, when the expression is a `Call`.
    pub fn as_call(&self) -> Option<(&Expr, &[Expr], &[Keyword])> {
        match &self.kind {
            ExprKind::Call { func, args, keywords } => Some((func, args, keywords)),
            _ => None,
        }
    }
}

impl Stmt {
    /// The expressions the statement holds directly, in source order.
    pub fn exprs(&self) -> Vec<&Expr> {
        match &self.kind {
            StmtKind::Expr(expr) => vec![expr],
            StmtKind::Assign { targets, value } => {
                let mut out: Vec<&Expr> = targets.iter().collect();
                out.push(value);
                out
            }
            StmtKind::AugAssign { target, value } => vec![target, value],
            StmtKind::FunctionDef { .. } | StmtKind::Load { .. } => Vec::new(),
            StmtKind::Other { exprs, .. } => exprs.iter().collect(),
        }
    }

    /// The nested statements, when the statement is a block.
    pub fn body(&self) -> &[Stmt] {
        match &self.kind {
            StmtKind::FunctionDef { body, .. } | StmtKind::Other { body, .. } => body,
            _ => &[],
        }
    }
}

/// Every node under `roots`, breadth first, as `ast.walk` yields them.
pub fn walk<'a>(roots: impl IntoIterator<Item = Node<'a>>) -> Vec<Node<'a>> {
    let mut queue: std::collections::VecDeque<Node<'a>> = roots.into_iter().collect();
    let mut out = Vec::new();
    while let Some(node) = queue.pop_front() {
        match node {
            Node::Stmt(stmt) => {
                queue.extend(stmt.body().iter().map(Node::Stmt));
                queue.extend(stmt.exprs().into_iter().map(Node::Expr));
            }
            Node::Expr(expr) => queue.extend(expr.children().into_iter().map(Node::Expr)),
        }
        out.push(node);
    }
    out
}

/// Every node of `module`, breadth first.
pub fn walk_module(module: &Module) -> Vec<Node<'_>> {
    walk(module.body.iter().map(Node::Stmt))
}

/// Every expression under `expr` (itself included), breadth first.
pub fn walk_expr(expr: &Expr) -> Vec<&Expr> {
    walk([Node::Expr(expr)])
        .into_iter()
        .filter_map(|node| match node {
            Node::Expr(e) => Some(e),
            Node::Stmt(_) => None,
        })
        .collect()
}

/// The source text of a node, as `ast.get_source_segment`.
pub fn get_source_segment(text: &str, pos: Pos) -> Option<&str> {
    text.get(pos.start..pos.end)
}

/// A value `literal_eval` produces.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A string.
    Str(String),
    /// An int.
    Int(i64),
    /// A bool.
    Bool(bool),
    /// `None`.
    None,
    /// A list.
    List(Vec<Value>),
    /// A tuple.
    Tuple(Vec<Value>),
    /// A dict with literal keys.
    Dict(Vec<(Value, Value)>),
}

impl Value {
    /// The string, when the value is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The items, when the value is a list or tuple.
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) | Value::Tuple(items) => Some(items),
            _ => None,
        }
    }
}

/// `ast.literal_eval`'s failure (`ValueError` for a non-literal, `SyntaxError` for bad text).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LiteralError(pub String);

/// Evaluate `text` as `ast.literal_eval` does: literals, containers of them and negated ints.
pub fn literal_eval(text: &str) -> Result<Value, LiteralError> {
    let module = parse(text.trim()).map_err(|error| LiteralError(error.0))?;
    match module.body.as_slice() {
        [
            Stmt {
                kind: StmtKind::Expr(expr),
                ..
            },
        ] => literal_eval_expr(expr),
        _ => Err(LiteralError("malformed node or string".to_string())),
    }
}

/// Evaluate a parsed expression as `ast.literal_eval` does.
pub fn literal_eval_expr(expr: &Expr) -> Result<Value, LiteralError> {
    let malformed = || LiteralError(format!("malformed node or string: {:?}", expr.kind));
    match &expr.kind {
        ExprKind::Constant(Constant::Str(s)) => Ok(Value::Str(s.clone())),
        ExprKind::Constant(Constant::Int(i)) => Ok(Value::Int(*i)),
        ExprKind::Constant(Constant::Bool(b)) => Ok(Value::Bool(*b)),
        ExprKind::Constant(Constant::None) => Ok(Value::None),
        ExprKind::List(items) => Ok(Value::List(
            items.iter().map(literal_eval_expr).collect::<Result<_, _>>()?,
        )),
        ExprKind::Tuple(items) => Ok(Value::Tuple(
            items.iter().map(literal_eval_expr).collect::<Result<_, _>>()?,
        )),
        ExprKind::Dict(items) => Ok(Value::Dict(
            items
                .iter()
                .map(|(k, v)| Ok((literal_eval_expr(k)?, literal_eval_expr(v)?)))
                .collect::<Result<_, LiteralError>>()?,
        )),
        ExprKind::UnaryOp {
            op: UnaryOp::USub,
            operand,
        } => match literal_eval_expr(operand)? {
            Value::Int(i) => Ok(Value::Int(-i)),
            _ => Err(malformed()),
        },
        ExprKind::UnaryOp {
            op: UnaryOp::UAdd,
            operand,
        } => match literal_eval_expr(operand)? {
            Value::Int(i) => Ok(Value::Int(i)),
            _ => Err(malformed()),
        },
        _ => Err(malformed()),
    }
}

/// `ast.unparse` for the expressions the converter unparses: dotted names; other expressions
/// render their literal forms where simple.
pub fn unparse(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Name(name) => name.clone(),
        ExprKind::Attribute { value, attr } => format!("{}.{}", unparse(value), attr),
        ExprKind::Constant(Constant::Str(s)) => python_repr(s),
        ExprKind::Constant(Constant::Int(i)) => i.to_string(),
        ExprKind::Constant(Constant::Bool(true)) => "True".to_string(),
        ExprKind::Constant(Constant::Bool(false)) => "False".to_string(),
        ExprKind::Constant(Constant::None) => "None".to_string(),
        ExprKind::List(items) => format!("[{}]", items.iter().map(unparse).collect::<Vec<_>>().join(", ")),
        ExprKind::Tuple(items) if items.len() == 1 => format!("({},)", unparse(&items[0])),
        ExprKind::Tuple(items) => format!("({})", items.iter().map(unparse).collect::<Vec<_>>().join(", ")),
        ExprKind::Call { func, args, keywords } => {
            let mut parts: Vec<String> = args.iter().map(unparse).collect();
            parts.extend(keywords.iter().map(|k| match &k.arg {
                Some(name) => format!("{}={}", name, unparse(&k.value)),
                None => format!("**{}", unparse(&k.value)),
            }));
            format!("{}({})", unparse(func), parts.join(", "))
        }
        ExprKind::UnaryOp {
            op: UnaryOp::USub,
            operand,
        } => format!("-{}", unparse(operand)),
        other => format!("<{other:?}>"),
    }
}

/// Python's `repr()` of a string: single quotes unless the text has a single quote and no
/// double quote, backslash escapes for the quote, backslashes and control characters.
pub fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// A token kind, named as Python's `tokenize` module names the ones the converter uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// An identifier or keyword (`tokenize.NAME`).
    Name,
    /// An operator or punctuation (`tokenize.OP`).
    Op,
    /// A string literal (`tokenize.STRING`).
    String,
    /// A number (`tokenize.NUMBER`).
    Number,
    /// A newline, indent, dedent or comment.
    Other,
}

/// One token with its source text and Python's `(row, character column)` positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The kind.
    pub kind: TokenKind,
    /// The source text of the token (`token.string`).
    pub string: String,
    /// `(1-based row, 0-based character column)` of the first character.
    pub start: (usize, usize),
    /// `(1-based row, 0-based character column)` just past the last character.
    pub end: (usize, usize),
}

/// Tokenize `text` as `tokenize.generate_tokens` does, for the tokens the converter rewrites.
pub fn tokenize(text: &str) -> Result<Vec<Token>, SyntaxError> {
    let codemap = CodeMap::new("<string>".to_string(), text.to_string());
    let lines = Lines::new(text);
    let char_col = |offset: usize| -> (usize, usize) {
        let (line, byte_col) = lines.line_col(offset);
        let line_start = offset - byte_col;
        (line, text[line_start..offset].chars().count())
    };
    let mut out = Vec::new();
    for lexeme in Lexer::new(text, &Dialect::Extended, codemap) {
        let (start, token, end) = lexeme.map_err(|error| SyntaxError(error.to_string()))?;
        let kind = match &token {
            LexToken::Identifier(_)
            | LexToken::And
            | LexToken::Break
            | LexToken::Continue
            | LexToken::Def
            | LexToken::Elif
            | LexToken::Else
            | LexToken::For
            | LexToken::If
            | LexToken::In
            | LexToken::Lambda
            | LexToken::Load
            | LexToken::Not
            | LexToken::Or
            | LexToken::Pass
            | LexToken::Return => TokenKind::Name,
            LexToken::String(_) | LexToken::Bytes(_) => TokenKind::String,
            LexToken::Int(_) | LexToken::Float(_) => TokenKind::Number,
            LexToken::Comment(_) | LexToken::Newline | LexToken::Indent | LexToken::Dedent | LexToken::Tabs => {
                TokenKind::Other
            }
            _ => TokenKind::Op,
        };
        out.push(Token {
            kind,
            string: text[start..end].to_string(),
            start: char_col(start),
            end: char_col(end),
        });
    }
    Ok(out)
}

impl fmt::Display for Constant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Constant::Str(s) => write!(f, "{}", python_repr(s)),
            Constant::Int(i) => write!(f, "{i}"),
            Constant::Bool(true) => write!(f, "True"),
            Constant::Bool(false) => write!(f, "False"),
            Constant::None => write!(f, "None"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD: &str = r#"load("@rules_cc//cc:cc_library.bzl", "cc_library")

"""The docstring."""

NAMES = ["a", "b"]

cc_library(
    name = "x",
    srcs = NAMES + ["c.c"],
    visibility = ["//visibility:public"],
)
"#;

    #[test]
    fn positions_match_python_ast() {
        let module = parse(BUILD).unwrap();
        assert_eq!(module.body.len(), 4);
        let StmtKind::Assign { targets, value } = &module.body[2].kind else {
            panic!("assign")
        };
        assert_eq!(targets[0].as_name(), Some("NAMES"));
        assert_eq!(value.pos.lineno, 5);
        assert_eq!(value.pos.col_offset, 8);
        assert_eq!(get_source_segment(BUILD, value.pos), Some(r#"["a", "b"]"#));
        let StmtKind::Expr(call) = &module.body[3].kind else {
            panic!("call")
        };
        assert_eq!((call.pos.lineno, call.pos.end_lineno, call.pos.col_offset), (7, 11, 0));
        let (func, args, keywords) = call.as_call().unwrap();
        assert_eq!(unparse(func), "cc_library");
        assert!(args.is_empty());
        assert_eq!(
            keywords.iter().map(|k| k.arg.as_deref().unwrap()).collect::<Vec<_>>(),
            ["name", "srcs", "visibility"]
        );
        assert_eq!(
            get_source_segment(BUILD, keywords[1].value.pos),
            Some(r#"NAMES + ["c.c"]"#)
        );
        assert!(matches!(keywords[1].value.kind, ExprKind::BinOp { op: BinOp::Add, .. }));
    }

    #[test]
    fn load_and_docstring() {
        let module = parse(BUILD).unwrap();
        let StmtKind::Load { module: label, args } = &module.body[0].kind else {
            panic!("load")
        };
        assert_eq!(label, "@rules_cc//cc:cc_library.bzl");
        assert_eq!(args, &[("cc_library".to_string(), "cc_library".to_string())]);
        let StmtKind::Expr(doc) = &module.body[1].kind else {
            panic!("docstring")
        };
        assert_eq!(doc.as_str(), Some("The docstring."));
        assert_eq!(doc.pos.end_lineno, 3);
    }

    #[test]
    fn walk_is_breadth_first() {
        let module = parse("f(g(1), [h(2)])\n").unwrap();
        let names: Vec<&str> = walk_module(&module)
            .into_iter()
            .filter_map(|node| match node {
                Node::Expr(expr) => expr.as_name(),
                Node::Stmt(_) => None,
            })
            .collect();
        assert_eq!(names, ["f", "g", "h"]);
    }

    #[test]
    fn literal_eval_matches_python() {
        assert_eq!(
            literal_eval("['a', \"b\"]").unwrap(),
            Value::List(vec![Value::Str("a".into()), Value::Str("b".into())])
        );
        assert_eq!(literal_eval("-3").unwrap(), Value::Int(-3));
        assert_eq!(
            literal_eval("{'k': (1, None, True)}").unwrap(),
            Value::Dict(vec![(
                Value::Str("k".into()),
                Value::Tuple(vec![Value::Int(1), Value::None, Value::Bool(true)])
            )])
        );
        assert!(literal_eval("foo").is_err());
        assert!(literal_eval("'a' + 'b'").is_err());
        assert!(literal_eval("[").is_err());
    }

    #[test]
    fn unparse_dotted_names_and_repr() {
        let module = parse("native.cc_library(name = 'x')\n").unwrap();
        let StmtKind::Expr(call) = &module.body[0].kind else {
            panic!()
        };
        assert_eq!(unparse(call.as_call().unwrap().0), "native.cc_library");
        assert_eq!(unparse(call), "native.cc_library(name='x')");
        assert_eq!(python_repr("it's"), "\"it's\"");
        assert_eq!(python_repr("a\"b'c\\"), "'a\"b\\'c\\\\'");
        assert_eq!(python_repr("tab\t"), "'tab\\t'");
    }

    #[test]
    fn tokens_have_character_columns() {
        let tokens = tokenize("x = [\"é\", y.z]\n").unwrap();
        type Row<'a> = (TokenKind, &'a str, (usize, usize), (usize, usize));
        let strings: Vec<Row<'_>> = tokens
            .iter()
            .map(|t| (t.kind, t.string.as_str(), t.start, t.end))
            .collect();
        assert_eq!(strings[0], (TokenKind::Name, "x", (1, 0), (1, 1)));
        assert_eq!(strings[1], (TokenKind::Op, "=", (1, 2), (1, 3)));
        assert_eq!(strings[3], (TokenKind::String, "\"é\"", (1, 5), (1, 8)));
        assert_eq!(strings[5], (TokenKind::Name, "y", (1, 10), (1, 11)));
        assert_eq!(strings[6], (TokenKind::Op, ".", (1, 11), (1, 12)));
    }

    #[test]
    fn true_false_none_are_constants() {
        let module = parse("x = (True, False, None, -1)\n").unwrap();
        let StmtKind::Assign { value, .. } = &module.body[0].kind else {
            panic!()
        };
        let ExprKind::Tuple(items) = &value.kind else { panic!() };
        assert_eq!(literal_eval_expr(&items[0]).unwrap(), Value::Bool(true));
        assert_eq!(literal_eval_expr(&items[2]).unwrap(), Value::None);
        assert!(matches!(items[3].kind, ExprKind::UnaryOp { op: UnaryOp::USub, .. }));
    }

    #[test]
    fn def_bodies_and_if_blocks_are_walked() {
        let module = parse("def f():\n    if x:\n        g()\n    return [h for h in y]\n").unwrap();
        let StmtKind::FunctionDef { name, body } = &module.body[0].kind else {
            panic!()
        };
        assert_eq!(name, "f");
        assert_eq!(body.len(), 2);
        let calls = walk_module(&module)
            .into_iter()
            .filter(|node| {
                matches!(
                    node,
                    Node::Expr(Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    })
                )
            })
            .count();
        assert_eq!(calls, 1);
        assert_eq!(body[0].pos.lineno, 2);
        assert_eq!(body[0].pos.end_lineno, 3);
    }
}
