//! Checks: cache checks, decisions applied to probes and variables, AC_DEFINE/AC_SUBST, the
//! plural and singular check macros, language standards, sizes, libraries and programs
//! (translate.py lines 2463-3592).
//!
//! Each `m_*` handler returns the `Call` / `Raw` items the macro call translates to; the
//! others are the pieces they share.  A `DecisionError` the Python raises out of a handler
//! (a malformed decision, a decided value of the wrong shape) has no `Result` on the handler
//! contract, so it panics with the Python's message.

use std::sync::LazyLock;

use super::*;
use crate::ir::{DEFAULT_ARM, PLATFORM_FAMILIES, family_of_labels};
use crate::markers::Kind;

/// Python's `str()` of a decided scalar.
fn scalar_text(value: &dec::Scalar) -> String {
    match value {
        dec::Scalar::Str(text) => text.clone(),
        dec::Scalar::Int(number) => number.to_string(),
    }
}

/// A decided scalar as a call argument.
fn attr(value: dec::Scalar) -> AttrValue {
    match value {
        dec::Scalar::Str(text) => AttrValue::Str(text),
        dec::Scalar::Int(number) => AttrValue::Int(number),
    }
}

/// `Decisions.optional` as the Python raises it: a malformed decision stops the conversion.
fn optional_decision(decisions: &mut Decisions, key: &str, kind: &str) -> Option<dec::Decision> {
    match decisions.optional(key, kind) {
        Ok(decision) => decision,
        Err(error) => panic!("{error}"),
    }
}

/// `decision.checks or []`, as check items.
fn checks_of(decision: &dec::Decision) -> Vec<CheckItem> {
    decision.checks.iter().flatten().cloned().map(CheckItem::Call).collect()
}

/// `node.args + [""] * n`.
fn padded(args: &[String], n: usize) -> Vec<String> {
    let mut out = args.to_vec();
    out.extend(std::iter::repeat_n(String::new(), n));
    out
}

/// `[(label, args[i]) for label, i in ... if args[i].strip()]`: the action arguments given.
fn given_actions(args: &[String], found: usize, not_found: usize) -> Vec<(String, String)> {
    [("action-if-found", found), ("action-if-not-found", not_found)]
        .into_iter()
        .filter(|(_, i)| !args[*i].trim().is_empty())
        .map(|(label, i)| (label.to_string(), args[i].clone()))
        .collect()
}

/// The first line of a call's first argument, stripped (`""` without arguments).
fn first_line(args: &[String]) -> String {
    args.first()
        .map(|a| a.split('\n').next().unwrap_or("").trim().to_string())
        .unwrap_or_default()
}

/// Whether `text` is wrapped in one of `quotes` (the same character at both ends).
fn quoted_with(text: &str, quotes: &[char]) -> Option<char> {
    let chars: Vec<char> = text.chars().collect();
    match (chars.first(), chars.last()) {
        (Some(first), Some(last)) if chars.len() >= 2 && first == last && quotes.contains(first) => Some(*first),
        _ => None,
    }
}

impl Translator {
    /// Shell variables inside a probe's program.  configure expands them before compiling
    /// (gmp's `#define GMP_NAIL_BITS $GMP_NAIL_BITS` and `#include "$srcdir/gmp-h.in"`); the
    /// rules compile the text as written.  A variable the body assigns one literal is expanded
    /// here (gnulib's `statvfs_includes`, a multi-line string of includes), `$ac_includes_default`
    /// on a line of its own is the rules' own default includes, and anything else (a path of the
    /// source tree, a value chosen per ABI) makes the probe a decision: its value, a replacement,
    /// or IGNORE.
    pub(crate) fn expand_program_shell(&mut self, items: &[CheckItem], node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let mut out: Vec<CheckItem> = Vec::new();
        for item in items {
            let CheckItem::Call(call) = item else {
                out.push(item.clone());
                continue;
            };
            if !(call.kwargs.contains_key("code") || call.kwargs.contains_key("includes")) {
                out.push(item.clone());
                continue;
            }
            let mut call = call.clone();
            for key in ["code", "includes"] {
                if let Some(value) = call.kwargs.get(key) {
                    let expanded = self.expand_shell_refs(value, ctx);
                    call.kwargs.insert(key.to_string(), expanded);
                }
            }
            let mut unresolved: IndexSet<String> = IndexSet::new();
            for key in ["code", "includes"] {
                if let Some(value) = call.kwargs.get(key) {
                    unresolved.extend(shell_refs(value));
                }
            }
            if unresolved.is_empty() {
                out.push(CheckItem::Call(call));
                continue;
            }
            let var = match call.kwargs.get("name") {
                Some(AttrValue::Str(name)) if !name.is_empty() => name.clone(),
                _ => {
                    let mut provided: Vec<String> = provided_names(&call).into_iter().collect();
                    provided.sort();
                    provided
                        .into_iter()
                        .find(|n| n.contains("_cv_"))
                        .unwrap_or_else(|| ctx.target.name.clone())
                }
            };
            let mut sorted: Vec<String> = unresolved.into_iter().collect();
            sorted.sort();
            let names = sorted.iter().map(|n| format!("${n}")).collect::<Vec<_>>().join(", ");
            let node_name = self.tree[node].name.clone();
            let context: IndexMap<String, dec::ContextValue> = IndexMap::from([
                ("program".to_string(), dec::ContextValue::from(program_lines(&call))),
                ("shell_variables".to_string(), dec::ContextValue::from(sorted.clone())),
            ]);
            let decision = self.request_or_defer(
                &format!("probe:{var}"),
                "probe",
                ctx,
                &format!(
                    "{node_name}: the program reads {names}, which configure expands and the rules cannot (a path \
                     of the source tree, a value chosen elsewhere); the check would compile the text as written"
                ),
                Some(&context),
                Some(node),
                None,
                None,
            );
            let decision = match decision {
                Some(decision) if !decision.ignore() => decision,
                _ => {
                    ctx.dropped.insert(var);
                    continue;
                }
            };
            if decision.accept() {
                out.push(CheckItem::Call(call));
                continue;
            }
            let define = if VALUE_DEFINING_CHECKS.contains(&call.fn_name.as_str()) {
                match call.kwargs.get("define") {
                    Some(AttrValue::Str(define)) => Some(define.clone()),
                    _ => None,
                }
            } else {
                None
            };
            let guard = self.guard(node, ctx);
            let comment = self.source_comment(node, ctx);
            self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, define.as_deref());
        }
        out
    }

    /// `value` (a string, a list of lines, or a `utils.AC_LANG_PROGRAM` call) with its `$var`
    /// references expanded to the literals the body gives them.  A line of a list that expands
    /// to several lines becomes several; `$ac_includes_default` on a line of its own becomes
    /// `utils.AC_INCLUDES_DEFAULT`.  What stays unexpanded is for the caller to report.
    pub(crate) fn expand_shell_refs(&mut self, value: &AttrValue, ctx: &mut Ctx) -> AttrValue {
        match value {
            AttrValue::Call(call) => {
                let mut call = (**call).clone();
                call.args = call.args.iter().map(|arg| self.expand_shell_refs(arg, ctx)).collect();
                AttrValue::Call(Box::new(call))
            }
            AttrValue::List(lines) => {
                let mut out: Vec<AttrValue> = Vec::new();
                for line in lines {
                    let expanded = match line {
                        AttrValue::Str(_) => self.expand_shell_refs(line, ctx),
                        other => other.clone(),
                    };
                    let parts: Vec<AttrValue> = match &expanded {
                        AttrValue::Str(text) if text.contains('\n') => {
                            block_lines(text).into_iter().map(AttrValue::Str).collect()
                        }
                        _ => vec![expanded],
                    };
                    for part in parts {
                        // As the variable, or as the macro a quoted argument keeps unexpanded
                        // (libtool's `AC_CHECK_HEADERS([dlfcn.h], [], [], [AC_INCLUDES_DEFAULT])`).
                        let is_default = matches!(&part, AttrValue::Str(text) if text.trim() == format!("${INCLUDES_DEFAULT_VARIABLE}") || text.trim() == "AC_INCLUDES_DEFAULT");
                        out.push(if is_default {
                            AttrValue::Raw(Raw::new("utils.AC_INCLUDES_DEFAULT"))
                        } else {
                            part
                        });
                    }
                }
                AttrValue::List(out)
            }
            AttrValue::Str(text) if text.contains('$') => {
                let expanded = SHELL_REF_RE.replace_all(text, |captures: &regex::Captures| {
                    match self.program_literal(&captures[1], ctx, 0) {
                        Some(found) => found,
                        None => captures[0].to_string(),
                    }
                });
                AttrValue::Str(expanded.into_owned())
            }
            other => other.clone(),
        }
    }

    /// The text `$name` stands for inside a probe's program: the body's one unconditional
    /// assignment of it, with the `$var`s of that assignment expanded the same way.  configure's
    /// directories are never a literal (`#include "$srcdir/gmp-h.in"` wants a file of the tree),
    /// and `$ac_includes_default` stays as written: it is the rules' default includes, not text.
    pub(crate) fn program_literal(&mut self, name: &str, ctx: &mut Ctx, depth: i64) -> Option<String> {
        if TREE_PATH_VARIABLES.contains(&name) || name == INCLUDES_DEFAULT_VARIABLE || depth > 3 {
            return None;
        }
        let literal = match self.shell_literal(&format!("${name}"), ctx, 0) {
            Some(literal) => literal,
            None if self.known_host_literal(name, ctx).is_some() => {
                self.known_host_literal(name, ctx).expect("checked above")
            }
            None => {
                // gnulib's `statvfs_includes="\<newline>$ac_includes_default<newline>#include ..."`: the
                // value is no literal to the analysis (a variable inside), but every piece of it is.
                let decisions = ctx.analysis.decisions(name);
                if decisions.len() != 1 || decisions[0].cond != df::Cond::TRUE {
                    return None;
                }
                assignment_value(&decisions[0].text, name)?
            }
        };
        let literal = literal.replace("\\\n", ""); // a line continuation inside double quotes
        let mut resolved = true;
        let expanded = SHELL_REF_RE
            .replace_all(&literal, |captures: &regex::Captures| {
                if &captures[1] == INCLUDES_DEFAULT_VARIABLE {
                    return captures[0].to_string();
                }
                match self.program_literal(&captures[1], ctx, depth + 1) {
                    Some(inner) => inner,
                    None => {
                        resolved = false;
                        captures[0].to_string()
                    }
                }
            })
            .into_owned();
        if resolved { Some(expanded) } else { None }
    }

    /// The one literal `name` holds on every platform a Bazel build has: its assignments, less
    /// those only a host without a constraint reaches (BIND's `isc_netinetin6_hack`, an include
    /// on UnixWare and empty anywhere else).  None unless exactly one is left, unconditional.
    fn known_host_literal(&self, name: &str, ctx: &Ctx) -> Option<String> {
        let reached: Vec<&df::Assignment> = ctx
            .analysis
            .decisions(name)
            .iter()
            .filter(|decision| crate::lower::on_known_hosts(&decision.cond) != df::Cond::FALSE)
            .collect();
        let [only] = reached.as_slice() else {
            return None;
        };
        if crate::lower::on_known_hosts(&only.cond) != df::Cond::TRUE {
            return None;
        }
        let value = assignment_value(&only.text, name)?;
        (!value.contains('$') && !value.contains('`')).then_some(value)
    }

    /// AC_CACHE_CHECK / AC_CACHE_VAL: look through to the probe inside.
    pub(crate) fn cache_check(&mut self, node: NodeRef, ctx: &mut Ctx) {
        static BRACKETS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\[\]\s]").expect("a valid pattern"));
        let (node_name, node_args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let args = padded(&node_args, 3);
        let mut commands = if node_name == "AC_CACHE_CHECK" {
            args[2].clone()
        } else {
            args[1].clone()
        };
        let var = cache_node_var(&self.tree, node, ctx.language());
        let comment = self.source_comment(node, ctx);
        let guard = self.guard(node, ctx);
        if var.contains('$') {
            // `AC_CACHE_CHECK([...], [$gt_func_gnugettext_libc], ...)`: the
            // variable is named by the shell; no check can be attached to it.
            let key = format!("probe:{}:{}", ctx.target.name, slug(&var));
            let context: IndexMap<String, dec::ContextValue> = IndexMap::from([
                ("cache_variable".to_string(), dec::ContextValue::from(var.clone())),
                (
                    "commands".to_string(),
                    dec::ContextValue::from(block_lines(&m4args::quadrigraphs(&commands))),
                ),
            ]);
            let decision = self.request_or_defer(
                &key,
                "probe",
                ctx,
                &format!(
                    "{comment}: the cache variable's name is computed by the shell ({var}); \
                     only replacement checks (or IGNORE) can stand for it"
                ),
                Some(&context),
                Some(node),
                None,
                None,
            );
            if let Some(decision) = decision {
                ctx.target.checks.extend(checks_of(&decision));
                if !decision.ignore() && decision.checks.is_none() {
                    self.report.note(&format!(
                        "{comment}: the decision for {var} must be IGNORE or checks; left out"
                    ));
                }
            }
            return;
        }
        if self.toolchain_vars.contains(&var) {
            self.report.note(&format!(
                "{comment}: a compiler-option test (an empty program compiled with the flag in \
                 CFLAGS), which the toolchain decides; left out, {var} reads \"no\""
            ));
            return;
        }
        let probes: Vec<NodeRef> = node
            .children(&self.tree)
            .into_iter()
            .filter(|c| self.tree[*c].kind == Kind::Call && PROBES.contains(&self.tree[*c].name.as_str()))
            .collect();
        let assigns_re = Regex::new(&format!(r"\b{}=(\S+)", regex::escape(&var))).expect("an escaped name");
        if BRACKETS_RE.replace_all(&commands, "").is_empty()
            || (probes.len() == 1
                && EXPANDED_PROBE_RE.is_match(&commands)
                && !var.is_empty()
                && assigns_re
                    .captures_iter(&commands)
                    .all(|c| matches!(c[1].trim_matches(['"', '\'']), "yes" | "no")))
        {
            // `AC_CACHE_VAL(var, AC_TRY_COMPILE(...))` unquoted: m4 expanded the probe while
            // collecting the argument, so the markers record the probe's own expansion
            // (`cat confdefs.h - <<_ACEOF ... if ac_fn_c_try_compile`) as the commands; the
            // probe is the child, and the cache variable is its yes/no actions.
            commands = String::new();
        }
        let shell_commands = m4args::parse_call(&commands).is_none() && !commands.trim().is_empty();
        if shell_commands && !var.is_empty() && self.cache_from_shell(node, ctx, &var, &guard, &comment) {
            return;
        }
        if shell_commands {
            // The commands do more than one probe call (save/restore flags,
            // several probes, shell logic): the probe alone may not be it.
            let key = format!(
                "probe:{}",
                if var.is_empty() {
                    ctx.target.name.clone()
                } else {
                    var.clone()
                }
            );
            let programs: Vec<dec::ContextValue> = probes
                .iter()
                .map(|p| dec::ContextValue::from(block_lines(&p.program(&self.tree).unwrap_or_default())))
                .collect();
            let context: IndexMap<String, dec::ContextValue> = IndexMap::from([
                (
                    "commands".to_string(),
                    dec::ContextValue::from(block_lines(&m4args::quadrigraphs(&commands))),
                ),
                ("programs".to_string(), dec::ContextValue::List(programs)),
            ]);
            let decision = self.request_or_defer(
                &key,
                "probe",
                ctx,
                &format!("{comment}: the cache value comes from shell around the probe, not from one probe"),
                Some(&context),
                Some(node),
                None,
                None,
            );
            let decision = match decision {
                Some(decision) if !decision.ignore() => decision,
                _ => {
                    if !var.is_empty() {
                        ctx.dropped.insert(var);
                    }
                    return;
                }
            };
            if !decision.accept() {
                if !var.is_empty() {
                    self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, None);
                }
                return;
            }
        }
        if !shell_commands
            && !var.is_empty()
            && let Some(decision) = optional_decision(&mut self.decisions, &format!("probe:{var}"), "probe")
            && !decision.accept()
        {
            // Never requested here, since the probe inside has a translation, but applied when
            // present: the entry's value or replacement probe stands in for a translation that
            // is wrong for it (a program the converter misread, a library the registry lacks).
            if decision.ignore() {
                ctx.dropped.insert(var);
            } else {
                self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, None);
            }
            return;
        }
        let items = self.tree[node].items.clone();
        let cache = if var.is_empty() { None } else { Some(var) };
        self.with_inner(ctx, cache, Some(comment), guard, |translator, ctx| {
            translator.walk(&items, ctx)
        });
    }

    /// `AC_CACHE_VAL([var], [shell that calls other macros and assigns var])`:
    /// translate the nested calls, then `var` from the body's assignments
    /// (`M4_VARIABLE` with the conditions over the nested results).  False
    /// when the body assigns `var` nowhere the dataflow can follow.
    pub(crate) fn cache_from_shell(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        var: &str,
        guard: &df::Cond,
        comment: &str,
    ) -> bool {
        let decisions: Vec<df::Assignment> = ctx.analysis.decisions(var).to_vec();
        if decisions.is_empty() || decisions.iter().any(|d| !matches!(d.value, df::Value::Lit { .. })) {
            return false;
        }
        // make's AC_STRUCT_ST_MTIM_NSEC: `var=no`, then a probe inside a loop whose
        // action assigns `var=$ac_val`.  The action is the probe's argument, not
        // body shell the dataflow sees: the literal would be wrong.
        let assigns = Regex::new(&format!(r"\b{}=", regex::escape(var))).expect("an escaped name");
        for probe in node.walk(&self.tree) {
            if probe == node {
                continue;
            }
            let data = &self.tree[probe];
            if data.kind == Kind::Call
                && PROBES.contains(&data.name.as_str())
                && data.args.iter().skip(1).take(2).any(|arg| assigns.is_match(arg))
            {
                return false;
            }
        }
        // The nested checks first (the probes the assignments branch on).
        let items = self.tree[node].items.clone();
        self.with_inner(ctx, None, None, guard.clone(), |translator, ctx| {
            translator.walk(&items, ctx)
        });
        ctx.probe_vars.insert(var.to_string());
        let decisions: Vec<df::Assignment> = decisions
            .into_iter()
            .map(|d| df::Assignment {
                cond: df::substitute_unset(&d.cond, &|name| self.never_set(name)),
                value: d.value,
                text: d.text,
            })
            .collect();
        let arm_decisions: Vec<(df::Cond, df::Assignment)> =
            decisions.iter().map(|d| (d.cond.clone(), d.clone())).collect();
        let (check, dropped) = self.lower_decisions(var, &arm_decisions, "checks.M4_VARIABLE", false);
        if let Some(mut check) = check
            && dropped.is_empty()
        {
            check
                .comments
                .insert(0, format!("{comment}: {var} from the shell of the cache commands"));
            append_unique(&mut ctx.target.checks, check);
            return true;
        }
        // Several values on several paths: no single check spells it, but every
        // `test $var = value` in this body already became the matching
        // condition over the probes.  Uses from other bodies become decisions.
        ctx.probe_vars.shift_remove(var);
        self.dropped_global.insert(var.to_string());
        self.report.note(&format!(
            "{comment}: {var} takes {} values on different paths; the tests on it \
             in this body were rewritten to the probes it depends on",
            decisions.len()
        ));
        true
    }

    /// Top-level configure.ac macros that shape the project (project mode).
    pub(crate) fn project_call(&mut self, node: NodeRef, ctx: &mut Ctx) -> bool {
        let (name, args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let first_words = || args.first().map(|a| m4args::words(a)).unwrap_or_default();
        match name.as_str() {
            "AC_INIT" => {
                self.state().init_args = Some(args.iter().map(|a| m4args::quadrigraphs(a)).collect());
                true
            }
            "AC_CONFIG_LIBOBJ_DIR" => {
                self.state().libobj_dir = args.first().map(|a| a.trim().to_string()).unwrap_or_default();
                true
            }
            "AC_CONFIG_HEADERS" => {
                let words = first_words();
                self.state().config_headers.extend(words);
                true
            }
            "AC_CONFIG_FILES" => {
                let words = first_words();
                self.state().config_files.extend(words);
                true
            }
            "AC_CONFIG_SUBDIRS" => {
                // Literal directories only: `AC_CONFIG_SUBDIRS([$subdirs])` names
                // them at configure time and is reported, not followed.
                let words = first_words();
                self.state()
                    .config_subdirs
                    .extend(words.iter().filter(|w| !w.contains('$')).cloned());
                // The condition configure enters the sub-configure under (gawk's extension/ only when
                // `$enable_extensions` is yes): `project._subdir_gates` turns it into the
                // sub-package's `target_compatible_with`, or asks a `subdir:` decision.
                let guard = self.guard(node, ctx);
                for word in &words {
                    if word.contains('$') {
                        self.report.note(&format!(
                            "AC_CONFIG_SUBDIRS({word}): computed at configure time; not followed"
                        ));
                    } else {
                        let state = self.state();
                        let cond = match state.subdir_conditions.get(word) {
                            Some(existing) => df::disj([existing.clone(), guard.clone()]),
                            None => guard.clone(),
                        };
                        state.subdir_conditions.insert(word.clone(), cond);
                    }
                }
                true
            }
            "AC_ARG_ENABLE" | "AC_ARG_WITH" => {
                // The option itself is modeled by the synthesized shell around its placeholder
                // (`_flag_shell`); the calls its actions expand to (gawk's `AC_DEFINE(NO_LINT)`
                // under `test "$enableval" = no`) are translated under the condition that shell
                // gives their placeholders.
                let items = self.tree[node].items.clone();
                self.walk(&items, ctx);
                true
            }
            _ => false,
        }
    }

    // -- decided checks -------------------------------------------------------

    /// A decided value or replacement probe for cache variable `var`.  `define` names the
    /// define a value-recording check (AC_CHECK_SIZEOF, AC_COMPUTE_INT) sets to the value: a
    /// decided value defines it too.
    pub(crate) fn apply_probe_decision(
        &mut self,
        var: &str,
        decision: &dec::Decision,
        ctx: &mut Ctx,
        guard: &df::Cond,
        comment: &str,
        define: Option<&str>,
    ) {
        if decision.ignore() {
            return;
        }
        if decision.values.is_none() && decision.value.is_none() {
            // A replacement probe answers yes/no by succeeding or failing; a
            // literal is a plain variable, which `test $var = yes` compares by value
            // (gzip_cv_assembler = "no" is a result that says no, not a failed probe).
            ctx.probe_vars.insert(var.to_string());
        }

        // NOTE(port): the Python rejects a float value here; `Scalar` has no float.
        let decided = |value: dec::Scalar| -> Vec<Call> {
            let mut calls = vec![Call {
                fn_name: "checks.M4_VARIABLE".to_string(),
                args: vec![AttrValue::from(var), attr(value.clone())],
                comments: vec![format!("{comment} (decisions file)")],
                ..Default::default()
            }];
            if let Some(define) = define.filter(|d| !d.is_empty()) {
                calls.push(Call {
                    fn_name: "checks.AC_DEFINE".to_string(),
                    args: vec![AttrValue::from(define), attr(value)],
                    comments: vec![format!("{comment} (decisions file)")],
                    ..Default::default()
                });
            }
            calls
        };

        if let Some(values) = &decision.values {
            self.place_decided_values(values, ctx, &decided);
            return;
        }
        if let Some(value) = &decision.value {
            let calls: Vec<CheckItem> = decided(value.clone()).into_iter().map(CheckItem::Call).collect();
            self.place(&calls, guard, ctx);
            return;
        }
        if let Some(probe) = decision.try_compile.as_ref().or(decision.try_link.as_ref()) {
            let mut call = clone(probe);
            call.comments = vec![format!("{comment} (decisions file)")];
            self.place(&[CheckItem::Call(call)], guard, ctx);
            return;
        }
        ctx.target.checks.extend(checks_of(decision));
        if decision.checks.is_none() && !decision.accept() {
            panic!("decision for probe:{var} has no known form: {decision:?}");
        }
    }

    /// A decision's select() arms, plus the host-OS arms other conditions already opened in
    /// the same family: they win over the default arm on their platform, so they take the
    /// default arm's value (a new arm copies the default arm when it is opened; an existing
    /// one would miss it).
    pub(crate) fn decided_arms(
        values: &IndexMap<String, dec::Scalar>,
        ctx: &Ctx,
    ) -> (String, IndexMap<String, dec::Scalar>) {
        let family = family_of_labels(values.keys().map(String::as_str));
        let mut arms = values.clone();
        if PLATFORM_FAMILIES.contains(&family.as_str())
            && let Some(default) = arms.get(DEFAULT_ARM).cloned()
            && let Some(existing) = ctx.target.selects.get(&family)
        {
            for label in existing.keys() {
                arms.entry(label.clone()).or_insert_with(|| default.clone());
            }
        }
        (family, arms)
    }

    /// A decision's `values` (one per select() arm): `build(value)`'s checks in each arm, as plain
    /// checks when the default arm is the only one.
    pub(crate) fn place_decided_values(
        &mut self,
        values: &IndexMap<String, dec::Scalar>,
        ctx: &mut Ctx,
        build: &dyn Fn(dec::Scalar) -> Vec<Call>,
    ) {
        let (family, values) = Self::decided_arms(values, ctx);
        let count = values.len();
        for (label, value) in &values {
            let calls: Vec<CheckItem> = build(value.clone()).into_iter().map(CheckItem::Call).collect();
            let dest = if label == DEFAULT_ARM && count == 1 {
                &mut ctx.target.checks
            } else {
                ctx.target.arm(label, Some(&family))
            };
            dest.extend(calls);
        }
        if count > 1 {
            ctx.target.arm(DEFAULT_ARM, Some(&family));
            if let Some(default) = values.get(DEFAULT_ARM) {
                let calls: Vec<CheckItem> = build(default.clone()).into_iter().map(CheckItem::Call).collect();
                ctx.target
                    .decided
                    .push((family.clone(), values.keys().cloned().collect(), calls));
            }
        }
    }

    /// Emit the checks a `variable:` decision asks for: a literal per select arm (`values`), a
    /// condition / if_true / if_false subst, one literal (optionally under requires), or
    /// verbatim checks; IGNORE emits nothing.
    pub(crate) fn apply_variable_decision(
        &mut self,
        var: &str,
        kind: &str,
        decision: &dec::Decision,
        ctx: &mut Ctx,
        comment: &str,
    ) {
        if decision.ignore() {
            return;
        }
        if self.hand_checks(var, decision, ctx) {
            return;
        }
        let comments = vec![format!("{comment} (decisions file)")];
        if let Some(values) = &decision.values {
            let build = |value: dec::Scalar| {
                vec![Call {
                    fn_name: kind.to_string(),
                    args: vec![AttrValue::from(var), attr(literal(&scalar_text(&value)))],
                    comments: comments.clone(),
                    ..Default::default()
                }]
            };
            self.place_decided_values(values, ctx, &build);
            return;
        }
        if let Some(condition) = &decision.condition {
            ctx.target.checks.push(CheckItem::Call(Call {
                fn_name: kind.to_string(),
                args: vec![AttrValue::from(var)],
                kwargs: IndexMap::from([("condition".to_string(), AttrValue::from(condition.clone()))]),
                comments,
                ..Default::default()
            }));
            return;
        }
        if let Some(value) = &decision.value {
            let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
            if let Some(requires) = &decision.requires {
                kwargs.insert("requires".to_string(), AttrValue::from(requires.clone()));
            }
            ctx.target.checks.push(CheckItem::Call(Call {
                fn_name: kind.to_string(),
                args: vec![AttrValue::from(var), attr(literal(&scalar_text(value)))],
                kwargs,
                comments,
                ..Default::default()
            }));
            return;
        }
        ctx.target.checks.extend(checks_of(decision));
        if decision.checks.is_none() && !decision.accept_partial() {
            panic!("decision for variable:{var} has no known form: {decision:?}");
        }
    }

    /// `decision.attrs(deps = [":platform"], ...)`: what is added produces `var`, so no check
    /// is emitted and each value joins its attribute of the target, a select as it is written.
    /// A `deps` label of this package must be an `autoconf` rule of the hand-written BUILD.bazel;
    /// any other label is taken as written.
    pub(crate) fn hand_checks(&mut self, var: &str, decision: &dec::Decision, ctx: &mut Ctx) -> bool {
        let Some(attrs) = &decision.attrs else {
            return false;
        };
        for label in attrs.get("deps").map(dec::attr_strings).unwrap_or_default() {
            let Some(name) = label.strip_prefix(':') else {
                continue;
            };
            let kind = self.project.as_ref().and_then(|project| project.hand_targets.get(name));
            let problem = match kind.map(String::as_str) {
                Some("autoconf") => continue,
                Some(kind) => format!("which is a {kind} rule, not an autoconf rule"),
                None => "which the hand-written BUILD file does not define (a rule a macro or a \
                         comprehension declares is not seen: spell it out)"
                    .to_string(),
            };
            self.decision_error.get_or_insert(dec::DecisionError::new(format!(
                "decision 'variable:{var}' adds {label} to deps, {problem}"
            )));
            return true;
        }
        for (attr, value) in attrs {
            let is_dict = dec::RULE_ATTRS.iter().any(|(name, is_dict)| name == attr && *is_dict);
            match value {
                dec::DecisionValue::List(labels) if attr == "deps" => {
                    for label in labels.iter().flat_map(dec::attr_strings) {
                        ctx.target.add_dep(label, Some(&format!("{var} (decisions file)")));
                    }
                }
                _ => {
                    let expression = dec::starlark(value);
                    let expressions = match attr.as_str() {
                        "deps" => &mut ctx.target.deps_suffix,
                        "default_deps" => &mut ctx.target.default_deps_suffix,
                        _ => {
                            &mut ctx
                                .target
                                .appended
                                .entry(attr.clone())
                                .or_insert((is_dict, Vec::new()))
                                .1
                        }
                    };
                    if !expressions.contains(&expression) {
                        expressions.push(expression);
                    }
                }
            }
        }
        self.report.note(&format!(
            "{var}: produced by what the decisions file adds to {} of {}",
            attrs.keys().cloned().collect::<Vec<_>>().join(", "),
            ctx.target.name
        ));
        true
    }

    /// `sees_through`, unless the decisions file answers the check's actions as a whole
    /// (`actions:AC_CHECK_FUNC:tgetent`): that decision stands in for them.
    pub(crate) fn sees_through(&mut self, node: NodeRef) -> bool {
        sees_through(&self.tree, node) && self.decisions.lookup(&actions_key(&self.tree, node)).is_none()
    }

    /// Action arguments with no mechanical translation: a decision or nothing.
    pub(crate) fn actions_decision(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        actions: &[(String, String)],
    ) -> Vec<CheckItem> {
        let (node_name, first) = {
            let data = &self.tree[node];
            (data.name.clone(), first_line(&data.args))
        };
        let key = actions_key(&self.tree, node);
        if self.guard(node, ctx) == df::Cond::FALSE && self.decisions.lookup(&key).is_none() {
            // No configure run of this build reaches the check (an option that is `NEVER`):
            // its actions never run, so there is nothing to decide.
            let where_ = ctx.where_();
            self.report.note(&format!(
                "{where_}: {node_name}([{first}]) is never reached; its actions are left out"
            ));
            return Vec::new();
        }
        let context: IndexMap<String, dec::ContextValue> = actions
            .iter()
            .map(|(label, text)| (label.clone(), dec::ContextValue::from(text.trim())))
            .collect();
        let decision = self.request_or_defer(
            &key,
            "actions",
            ctx,
            &format!("{node_name}([{first}]) has actions the converter does not translate"),
            Some(&context),
            Some(node),
            None,
            None,
        );
        match decision {
            Some(decision) if !decision.ignore() => checks_of(&decision),
            _ => {
                // The actions' own checks are not translated: what they would have produced is
                // known to be missing (tcpdump's AC_CACHE_CHECK for a buggy ether_ntohost inside
                // AC_CHECK_FUNCS' action), so conditions over it become guard decisions.
                for child in node.walk(&self.tree) {
                    if child == node || self.tree[child].kind != Kind::Call {
                        continue;
                    }
                    let data = &self.tree[child];
                    if data.name == "AC_CACHE_CHECK" || data.name == "AC_CACHE_VAL" {
                        ctx.dropped.insert(cache_node_var(&self.tree, child, "c"));
                    } else if PROBES.contains(&data.name.as_str())
                        && let Some(action) = action_var(data.args.get(1).map(String::as_str).unwrap_or(""))
                    {
                        ctx.dropped.insert(action);
                    }
                }
                Vec::new()
            }
        }
    }

    /// `AC_DEFINE([X], [v])` in an action argument -> a define that requires the
    /// probe's cache variable (negated for the not-found action).
    pub(crate) fn action_defines(
        &mut self,
        _node: NodeRef,
        cache: &str,
        actions: &[(String, String)],
    ) -> (Vec<Call>, Vec<(String, String)>) {
        let mut checks: Vec<Call> = Vec::new();
        let mut leftover: Vec<(String, String)> = Vec::new();
        for (label, text) in actions {
            // Progress messages are not actions; an AC_MSG_ERROR in the not-found
            // branch stops configure where the header or function is missing,
            // which a result that says so already reports.
            let text = FATAL_RE.replace_all(&strip_messages(text), "").trim().to_string();
            if text.is_empty() {
                continue;
            }
            let defines = match action_define(&text) {
                Some(found) => vec![found],
                None => action_defines(&text),
            };
            if defines.is_empty() {
                leftover.push((label.clone(), text));
                continue;
            }
            let requires = if label == "action-if-found" {
                cache.to_string()
            } else {
                format!("!{cache}")
            };
            for (define, value) in defines {
                checks.push(Call {
                    fn_name: "checks.AC_DEFINE".to_string(),
                    args: vec![AttrValue::from(define), attr(literal(&value))],
                    kwargs: IndexMap::from([("requires".to_string(), AttrValue::from(vec![requires.clone()]))]),
                    ..Default::default()
                });
            }
        }
        (checks, leftover)
    }

    /// An action that only appends words to a shell list variable (coreutils' `gl_ADD_PROG([optional_bin_progs],
    /// [hostid])`: `optional_bin_progs="$optional_bin_progs hostid"`): recorded as the words listed under the
    /// probe's result, for the program lists; not a decision.  Returns the actions that are something else.
    pub(crate) fn action_list_appends(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        cache: &str,
        actions: &[(String, String)],
    ) -> Vec<(String, String)> {
        if self.project.is_none() {
            return actions.to_vec();
        }
        let mut leftover: Vec<(String, String)> = Vec::new();
        for (label, text) in actions {
            let Some((var, words)) = list_append_words(&strip_messages(text)) else {
                leftover.push((label.clone(), text.clone()));
                continue;
            };
            let cond = if label == "action-if-found" {
                df::Cond::truthy(cache)
            } else {
                df::neg(df::Cond::truthy(cache))
            };
            let cond = df::conj([self.guard(node, ctx), cond]);
            let where_ = {
                let data = &self.tree[node];
                format!("{}([{}]) {label}", data.name, first_line(&data.args))
            };
            self.state()
                .shell_list_appends
                .entry(var)
                .or_default()
                .extend(words.iter().map(|w| (w.clone(), cond.clone(), where_.clone())));
        }
        leftover
    }

    // Each handler returns a list of Call / Raw items.

    /// AC_DEFINE / AC_DEFINE_UNQUOTED: a literal value is emitted as is; a value taken from the
    /// shell is resolved from the analysis when the assignments allow it, otherwise it becomes a
    /// `variable:` decision. A `define:` IGNORE decision drops it (a dependency already provides
    /// it).
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_DEFINE(&mut self, node: NodeRef, ctx: &mut Ctx, unquoted: bool) -> Vec<CheckItem> {
        let node_args = self.tree[node].args.clone();
        let args = padded(&node_args, 2);
        let name = args[0].trim().to_string();
        let value = args[1].clone();
        let fn_name = if unquoted {
            "checks.AC_DEFINE_UNQUOTED"
        } else {
            "checks.AC_DEFINE"
        };
        let bare = name.split('(').next().unwrap_or("").to_string();
        if self.dropped_by_decision("define", &bare) {
            return Vec::new();
        }
        ctx.defines.insert(bare);
        if node_args.len() < 2 || value.trim().is_empty() {
            let mut call = Call::new(fn_name).arg(name);
            if node_args.len() >= 2 {
                call.comments
                    .push("empty value in the m4; consumers test it with #ifdef".to_string());
            }
            return vec![CheckItem::Call(call)];
        }
        if value.contains('$') || value.contains('`') {
            let resolved = self.shell_value(&value, ctx);
            if resolved.is_none() && self.define_from_assignments(&name, &value, fn_name, ctx, node) {
                return Vec::new();
            }
            let Some(mut resolved) = resolved else {
                let quoted = value.trim().starts_with('"');
                let short = fn_name.split('.').nth(1).unwrap_or("");
                let context: IndexMap<String, dec::ContextValue> =
                    IndexMap::from([("value_expression".to_string(), dec::ContextValue::from(value.trim()))]);
                let summary = format!(
                    "{short}([{name}]) takes its value from shell: {}{}",
                    value.trim(),
                    if quoted {
                        " (a string decision is the C literal's contents, without its quotes)"
                    } else {
                        ""
                    }
                );
                let decision = self.request_or_defer(
                    &format!("variable:{name}"),
                    "variable",
                    ctx,
                    &summary,
                    Some(&context),
                    None,
                    None,
                    None,
                );
                match decision {
                    Some(mut decision) if !decision.ignore() => {
                        // `AC_DEFINE_UNQUOTED([X], ["$x"])` / `['$x']`: the decision is the
                        // shell value; the quotes around it in the m4 are the C literal's.
                        let written = value.trim();
                        let mut applied_fn = fn_name;
                        if let Some(q) = quoted_with(written, &['\'', '"']) {
                            if let Some(current) = &decision.value {
                                decision.value = Some(dec::Scalar::Str(format!("{q}{}{q}", scalar_text(current))));
                                applied_fn = "checks.AC_DEFINE";
                            } else if let Some(values) = &decision.values {
                                // one literal per select() arm
                                decision.values = Some(
                                    values
                                        .iter()
                                        .map(|(label, v)| {
                                            (label.clone(), dec::Scalar::Str(format!("{q}{}{q}", scalar_text(v))))
                                        })
                                        .collect(),
                                );
                                applied_fn = "checks.AC_DEFINE";
                            }
                            // The rules render an AC_DEFINE_UNQUOTED value without its
                            // quotes (its shell expansion); the C literal wants AC_DEFINE.
                        }
                        let comment = self.source_comment(node, ctx);
                        self.apply_variable_decision(&name, applied_fn, &decision, ctx, &comment);
                    }
                    _ => {
                        ctx.dropped.insert(name);
                    }
                }
                return Vec::new();
            };
            let stripped = value.trim();
            if let dec::Scalar::Str(text) = &resolved
                && quoted_with(stripped, &['"']).is_some()
            {
                resolved = dec::Scalar::Str(format!("\"{text}\"")); // `["$M4"]`: a C string literal, quotes and all
            }
            // The shell expansion is done here: a plain define keeps the value as written.
            let mut call = Call::new("checks.AC_DEFINE").arg(name).arg(attr(resolved));
            call.comments.push(format!("value {} in the m4", value.trim()));
            return vec![CheckItem::Call(call)];
        }
        vec![CheckItem::Call(Call::new(fn_name).arg(name).arg(attr(literal(&value))))]
    }

    /// `AC_DEFINE_UNQUOTED`: `m_AC_DEFINE` with the unquoted form.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_DEFINE_UNQUOTED(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.m_AC_DEFINE(node, ctx, true)
    }

    /// `AC_DEFINE_UNQUOTED([X], [$var])` where the body assigns `var` a
    /// literal on each path: the define takes the same conditions.
    pub(crate) fn define_from_assignments(
        &mut self,
        name: &str,
        value: &str,
        fn_name: &str,
        ctx: &mut Ctx,
        node: NodeRef,
    ) -> bool {
        let Some(captures) = VAR_REF_RE.captures(value) else {
            return false;
        };
        let decisions: Vec<df::Assignment> = ctx.analysis.decisions(&captures[1]).to_vec();
        if decisions.is_empty() || decisions.iter().any(|d| !matches!(d.value, df::Value::Lit { .. })) {
            return false;
        }
        let mut decisions: Vec<df::Assignment> = decisions
            .into_iter()
            .map(|d| df::Assignment {
                cond: df::substitute_unset(&d.cond, &|n| self.never_set(n)),
                value: d.value,
                text: d.text,
            })
            .collect();
        let mut fn_name = fn_name.to_string();
        if value.trim().starts_with('"') {
            // `AC_DEFINE_UNQUOTED([SCCS_GET], ["$SCCS_GET"])`: the C string literal; the
            // rules render an AC_DEFINE_UNQUOTED value without its quotes, so AC_DEFINE.
            // (Every value is a `Lit`, checked above.)
            decisions = decisions
                .into_iter()
                .filter_map(|d| match d.value {
                    df::Value::Lit { text } => Some(df::Assignment {
                        cond: d.cond,
                        value: df::Value::lit(&format!("\"{text}\"")),
                        text: d.text,
                    }),
                    _ => None,
                })
                .collect();
            fn_name = "checks.AC_DEFINE".to_string();
        }
        ctx.defines.insert(name.split('(').next().unwrap_or("").to_string());
        let before = self.decisions.pending.len();
        let comment = format!("{}: value {} in the m4", self.source_comment(node, ctx), value.trim());
        if let Err(error) = self.decision_checks(name, &decisions, ctx, &fn_name, &comment, false) {
            self.decision_error.get_or_insert(error);
        }
        self.decisions.pending.len() == before // a decision request means it did not lower
    }

    /// The literal `$var` stands for when the body assigns `var` once,
    /// possibly through another variable (`x=$y`, `y=literal`).
    pub(crate) fn shell_literal(&mut self, text: &str, ctx: &mut Ctx, depth: i64) -> Option<String> {
        let captures = VAR_REF_RE.captures(text)?;
        if depth > 3 {
            return None;
        }
        let var = captures[1].to_string();
        if let Some(program) = ctx.analysis.program_literals.get(&var) {
            return Some(program.clone());
        }
        let decisions = ctx.analysis.decisions(&var);
        if decisions.is_empty() {
            return match Self::seeded_literal(&var, ctx) {
                Some(df::Value::Lit { text }) => Some(text),
                _ => None,
            };
        }
        if decisions.len() != 1 || decisions[0].cond != df::Cond::TRUE {
            return None;
        }
        match decisions[0].value.clone() {
            df::Value::Lit { text } => Some(text),
            df::Value::Ref { name } => self.shell_literal(&format!("${name}"), ctx, depth + 1),
            _ => None,
        }
    }

    /// `AC_SUBST([M4], [$ac_cv_path_M4])` assigns M4 inside its own expansion, out of the
    /// body's sight: let the body's shell see the value (flex defines M4 from it next).
    pub(crate) fn seed(ctx: &mut Ctx, var: &str, text: &str) {
        if ctx.analysis.evaluator.is_some() && ctx.analysis.decisions(var).is_empty() {
            ctx.analysis.with_evaluator(|evaluator| {
                evaluator.state.insert(var.to_string(), Some(df::Value::lit(text)));
            });
        }
    }

    /// A variable the analysis was seeded with rather than one the body assigns: a program
    /// lookup's result (`ac_cv_path_M4`), or a literal the caller's body settled.
    pub(crate) fn seeded_literal(var: &str, ctx: &Ctx) -> Option<df::Value> {
        let evaluator = ctx.analysis.evaluator.as_ref()?;
        match evaluator.state.get(var) {
            Some(Some(value @ df::Value::Lit { .. })) => Some(value.clone()),
            _ => None,
        }
    }

    /// The literal a `$var` value has when the body assigns it unconditionally.
    pub(crate) fn shell_value(&mut self, text: &str, ctx: &mut Ctx) -> Option<dec::Scalar> {
        let captures = VAR_REF_RE.captures(text)?;
        let var = &captures[1];
        if let Some(program) = ctx.analysis.program_literals.get(var) {
            return Some(literal(program));
        }
        let decisions = ctx.analysis.decisions(var);
        if decisions.len() == 1
            && decisions[0].cond == df::Cond::TRUE
            && let df::Value::Lit { text } = &decisions[0].value
        {
            return Some(literal(text));
        }
        if decisions.is_empty()
            && let Some(df::Value::Lit { text }) = Self::seeded_literal(var, ctx)
        {
            return Some(literal(&text));
        }
        None
    }

    /// AC_SUBST: with a value argument, a literal subst or one resolved from the shell (else a
    /// `variable:` decision); the one-argument form only marks the variable as substituted, and
    /// the variables pass emits the check from the shell's assignments.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_SUBST(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let args = self.tree[node].args.clone();
        let var = args.first().expect("AC_SUBST names a variable").trim().to_string();
        if args.len() > 1 {
            let value = args[1].clone();
            if value.contains('$') || value.contains('`') {
                let resolved = self.shell_value(&value, ctx);
                if resolved.is_none() && self.subst_from_value_option(&var, &value, ctx) {
                    return Vec::new();
                }
                let Some(resolved) = resolved else {
                    let context: IndexMap<String, dec::ContextValue> =
                        IndexMap::from([("value_expression".to_string(), dec::ContextValue::from(value.trim()))]);
                    let decision = self.request_or_defer(
                        &format!("variable:{var}"),
                        "variable",
                        ctx,
                        &format!("AC_SUBST([{var}]) takes its value from shell: {}", value.trim()),
                        Some(&context),
                        None,
                        None,
                        None,
                    );
                    match decision {
                        Some(decision) if !decision.ignore() => {
                            let comment = self.source_comment(node, ctx);
                            self.apply_variable_decision(&var, "checks.AC_SUBST", &decision, ctx, &comment);
                        }
                        _ => {
                            ctx.dropped.insert(var);
                        }
                    }
                    return Vec::new();
                };
                Self::seed(ctx, &var, &scalar_text(&resolved));
                return vec![CheckItem::Call(
                    Call::new("checks.AC_SUBST").arg(var).arg(attr(resolved)),
                )];
            }
            Self::seed(ctx, &var, value.trim());
            return vec![CheckItem::Call(
                Call::new("checks.AC_SUBST").arg(var).arg(attr(literal(&value))),
            )];
        }
        // One-argument form: the value is whatever the shell assigned; the
        // variable pass emits the check from the assignments' decision list.
        let comment = self.source_comment(node, ctx);
        ctx.explicit_substs.insert(var, comment);
        Vec::new()
    }

    /// `AC_CHECK_HEADERS` (and `_ONCE`): `macros.AC_CHECK_HEADERS` over the list.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_HEADERS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.plural(node, ctx, "macros.AC_CHECK_HEADERS", Some(3), false)
    }

    /// `AC_CHECK_FUNCS` (and `_ONCE`): `macros.AC_CHECK_FUNCS` over the list.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_FUNCS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.plural(node, ctx, "macros.AC_CHECK_FUNCS", None, false)
    }

    /// Port mode only: in project mode `_gnulib_project_macro` takes AC_REPLACE_FUNCS first.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_REPLACE_FUNCS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let items = self.plural(node, ctx, "macros.AC_CHECK_FUNCS", None, false);
        let words = m4args::words(self.tree[node].args.first().map(String::as_str).unwrap_or(""));
        self.report.note(&format!(
            "{}: AC_REPLACE_FUNCS([{}]) AC_LIBOBJs the missing \
             functions' sources; conditional sources are a project-level concern (autoconf_srcs)",
            ctx.where_(),
            words.join(" ")
        ));
        items
    }

    /// `AC_CHECK_DECLS` (and `_ONCE`): `macros.AC_CHECK_DECLS` over the comma list.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_DECLS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.plural(node, ctx, "macros.AC_CHECK_DECLS", Some(3), true)
    }

    /// `AC_CHECK_TYPES`: `macros.AC_CHECK_TYPES` over the comma list.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_TYPES(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.plural(node, ctx, "macros.AC_CHECK_TYPES", Some(3), true)
    }

    /// `AC_CHECK_MEMBERS`: `macros.AC_CHECK_MEMBERS` over the comma list.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_MEMBERS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.plural(node, ctx, "macros.AC_CHECK_MEMBERS", Some(3), true)
    }

    /// The list macros (AC_CHECK_HEADERS, AC_CHECK_FUNCS, AC_CHECK_DECLS, ...): one
    /// `macros.X([...])` call over the literal list, minus the names a `check:` decision drops
    /// or a port already probes. Action arguments become defines where they are plain AC_DEFINEs
    /// over a single name, otherwise an `actions` decision. A computed list is a `macro`
    /// decision.
    pub(crate) fn plural(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        fn_name: &str,
        includes_index: Option<i64>,
        comma: bool,
    ) -> Vec<CheckItem> {
        let (node_name, node_args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let args = padded(&node_args, 4);
        if !m4args::is_literal_list(&args[0]) {
            let first = args[0].trim().to_string();
            let context: IndexMap<String, dec::ContextValue> =
                IndexMap::from([("arguments".to_string(), dec::ContextValue::from(node_args.clone()))]);
            let decision = self.request_or_defer(
                &format!("macro:{node_name}:{}", slug(&first)),
                "macro",
                ctx,
                &format!("{node_name} over a computed list: {first}"),
                Some(&context),
                Some(node),
                None,
                None,
            );
            return match decision {
                Some(decision) if !decision.ignore() => checks_of(&decision),
                _ => Vec::new(),
            };
        }
        let listed: Vec<String> = if comma {
            // m4 strips a level of quoting from each element as it walks the list: kmod's
            // `AC_CHECK_DECLS_ONCE([[basename]])` is a check of `basename`, not `[basename]`.
            m4args::split_args(&args[0])
                .iter()
                .map(|n| m4args::unquote(n))
                .collect()
        } else {
            m4args::words(&args[0])
        };
        let mut kept: Vec<String> = Vec::new();
        for n in listed {
            if !n.is_empty()
                && !self.dropped_by_decision("check", &cache_var(&node_name, &n))
                && !self.dropped_by_decision("define", &define_of(&node_name, &n))
            {
                kept.push(n);
            }
        }
        let mut names: Vec<String> = Vec::new();
        for n in kept {
            if !self.decided_check(node, &cache_var(&node_name, &n), &define_of(&node_name, &n), ctx)
                && !self.check_from_port(node, &n, ctx)
            {
                names.push(n);
            }
        }
        if names.is_empty() {
            return Vec::new();
        }
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        if let Some(index) = includes_index
            && !args[index as usize].trim().is_empty()
        {
            kwargs.insert(
                "includes".to_string(),
                AttrValue::from(includes_arg(&args[index as usize])),
            );
        }
        if ctx.language() != "c" {
            kwargs.insert("language".to_string(), AttrValue::from(ctx.language()));
        }
        let mut items: Vec<CheckItem> = vec![CheckItem::Call(Call {
            fn_name: fn_name.to_string(),
            args: vec![AttrValue::from(names.clone())],
            kwargs,
            returns_list: true,
            ..Default::default()
        })];
        let mut actions = given_actions(&args, 1, 2);
        if !actions.is_empty() {
            if names.len() == 1 {
                let cache = cache_var(&node_name, &names[0]);
                let (defines, rest) = self.action_defines(node, &cache, &actions);
                items.extend(defines.into_iter().map(CheckItem::Call));
                actions = self.action_list_appends(node, ctx, &cache, &rest);
                if action_probe_cache(&self.tree, node).is_some() {
                    actions.retain(|(_, text)| !pure_assignments(text));
                }
            } else if plural_assignment_caches(&self.tree, node).len() == names.len() {
                // The dataflow saw the assignments once per subject, each under its own result.
                actions.retain(|(_, text)| !pure_assignments(text));
            }
            if !actions.is_empty() {
                items.extend(self.actions_decision(node, ctx, &actions));
            }
        }
        items
    }

    /// `define:<NAME>` / `check:<cache variable>` IGNORE: a check a
    /// dependency already provides (never requested, applied when present).
    /// A list check's member is matched by either name: `define:HAVE_NL_LANGINFO`
    /// and `check:ac_cv_func_nl_langinfo` both drop `nl_langinfo` from
    /// AC_CHECK_FUNCS, which is what the rules' duplicate-producer error names.
    pub(crate) fn dropped_by_decision(&mut self, kind: &str, name: &str) -> bool {
        let decision = optional_decision(&mut self.decisions, &format!("{kind}:{name}"), kind);
        decision.is_some_and(|decision| decision.ignore())
    }

    /// A `probe:<cache variable>` decision answering a header, function, type or library
    /// check with a value: the value stands in for the probe, as it does for a cache check
    /// (`"no"` for a library the registry does not have, which configure would probe the host
    /// for), compared by value where the script tests it; `"yes"` also makes the check's
    /// define.  IGNORE drops the check, so conditions over it become decisions.  Never
    /// requested: a check without a decision is emitted as it is.
    pub(crate) fn decided_check(&mut self, node: NodeRef, var: &str, define: &str, ctx: &mut Ctx) -> bool {
        if var.is_empty() {
            return false;
        }
        let Some(decision) = optional_decision(&mut self.decisions, &format!("probe:{var}"), "probe") else {
            return false;
        };
        let comment = format!("{}: {var} (decisions file)", self.source_comment(node, ctx));
        if decision.ignore() {
            ctx.dropped.insert(var.to_string());
            return true;
        }
        let Some(value) = decision.value.clone() else {
            panic!("probe:{var}: a header, function or library check takes a value (\"yes\" / \"no\")");
        };
        let mut calls: Vec<CheckItem> = vec![CheckItem::Call(Call {
            fn_name: "checks.M4_VARIABLE".to_string(),
            args: vec![AttrValue::from(var), attr(value.clone())],
            comments: vec![comment.clone()],
            ..Default::default()
        })];
        if !define.is_empty() && df::YES.contains(&scalar_text(&value).as_str()) {
            calls.push(CheckItem::Call(Call {
                fn_name: "checks.AC_DEFINE".to_string(),
                args: vec![AttrValue::from(define), AttrValue::Int(1)],
                comments: vec![comment],
                ..Default::default()
            }));
        }
        // Whatever the check ran under: the answer is a fact about the host the project is built
        // for, and the script's conditions over it carry the check's own condition already.
        self.place(&calls, &df::Cond::TRUE, ctx);
        true
    }

    /// Project mode: a `*_ONCE` check (or any check a port carries under its
    /// own target) becomes a dep on that port instead of a second probe.
    pub(crate) fn check_from_port(&mut self, node: NodeRef, subject: &str, ctx: &mut Ctx) -> bool {
        if self
            .project
            .as_ref()
            .is_none_or(|project| project.flatten_files.is_empty())
        {
            return false; // only gl_INIT repeats the modules' own checks
        }
        let name = self.tree[node].name.clone();
        let once = name.replace("_ONCE", "");
        let slugged = slug(subject);
        let candidates: IndexSet<String> = IndexSet::from([
            format!("{name}_{slugged}"),
            format!("{once}_ONCE_{slugged}"),
            format!("{name}_{}", slugged.to_uppercase()),
            format!("{once}_ONCE_{}", slugged.to_uppercase()),
            cache_var(&name, subject),
            define_of(&name, subject),
        ]);
        let candidates: Vec<String> = candidates.into_iter().collect();
        let Some(port) = self.port_for_check(&candidates) else {
            return false;
        };
        let comment = format!(
            "{}: {subject} (the port's shared check)",
            self.source_comment(node, ctx)
        );
        self.add_port_dep(&port, ctx, &comment);
        true
    }

    /// The single-subject check macros (AC_CHECK_HEADER, AC_CHECK_FUNC, AC_CHECK_TYPE, ...):
    /// `checks.X(subject, ...)` with the define folded in from a plain AC_DEFINE action, the
    /// includes and the language; other actions become defines or an `actions` decision.
    pub(crate) fn singular(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        fn_name: &str,
        includes_index: Option<i64>,
    ) -> Vec<CheckItem> {
        let (node_name, node_args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let args = padded(&node_args, 4);
        let subject = m4args::quadrigraphs(args[0].trim());
        if self.dropped_by_decision("check", &cache_var(&node_name, &subject))
            || self.dropped_by_decision("define", &define_of(&node_name, &subject))
            || self.decided_check(
                node,
                &cache_var(&node_name, &subject),
                &define_of(&node_name, &subject),
                ctx,
            )
            || self.check_from_port(node, &subject, ctx)
        {
            return Vec::new();
        }
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        // A see-through check's actions are walked as nested calls (the AC_DEFINE among them,
        // under the check's result); folding it into `define` as well would define it twice.
        let define = if self.sees_through(node) {
            None
        } else {
            fold_define(&args[1])
        };
        if let Some(define) = &define {
            kwargs.insert("define".to_string(), AttrValue::from(define.clone()));
            ctx.defines.insert(define.clone());
        }
        if let Some(index) = includes_index
            && !args[index as usize].trim().is_empty()
        {
            kwargs.insert(
                "includes".to_string(),
                AttrValue::from(includes_arg(&args[index as usize])),
            );
        }
        if ctx.language() != "c" {
            kwargs.insert("language".to_string(), AttrValue::from(ctx.language()));
        }
        let mut items: Vec<CheckItem> = vec![CheckItem::Call(Call {
            fn_name: fn_name.to_string(),
            args: vec![AttrValue::from(subject.clone())],
            kwargs,
            ..Default::default()
        })];
        let mut leftover: Vec<(String, String)> = given_actions(&args, 1, 2)
            .into_iter()
            .filter(|(label, _)| !(label == "action-if-found" && define.is_some()))
            .collect();
        if !leftover.is_empty() && self.sees_through(node) {
            // The actions are the body's shell (see `_placeholder_text`): their assignments are in
            // the dataflow and the nested calls are translated here, under the check's result.
            ctx.probe_vars.insert(cache_var(&node_name, &subject));
            let nested = self.tree[node].items.clone();
            self.walk(&nested, ctx);
            return items;
        }
        if !leftover.is_empty() {
            let cache = cache_var(&node_name, &subject);
            let (defines, rest) = self.action_defines(node, &cache, &leftover);
            items.extend(defines.into_iter().map(CheckItem::Call));
            leftover = self.action_list_appends(node, ctx, &cache, &rest);
            if action_probe_cache(&self.tree, node).is_some() {
                // `needstrlcat=yes` in the not-found action: the dataflow saw it under the probe's result.
                leftover.retain(|(_, text)| !pure_assignments(text));
            }
            if !leftover.is_empty() {
                items.extend(self.actions_decision(node, ctx, &leftover));
            }
        }
        items
    }

    /// `AC_CHECK_HEADER`: `checks.AC_CHECK_HEADER`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_HEADER(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.singular(node, ctx, "checks.AC_CHECK_HEADER", Some(3))
    }

    /// `AC_CHECK_FUNC`: `checks.AC_CHECK_FUNC`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_FUNC(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.singular(node, ctx, "checks.AC_CHECK_FUNC", None)
    }

    /// `AC_CHECK_DECL`: `checks.AC_CHECK_DECL`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_DECL(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.singular(node, ctx, "checks.AC_CHECK_DECL", Some(3))
    }

    /// `AC_CHECK_MEMBER`: `checks.AC_CHECK_MEMBER`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_MEMBER(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.singular(node, ctx, "checks.AC_CHECK_MEMBER", Some(3))
    }

    /// AC_CHECK_TYPE, including the obsolete two-argument form `AC_CHECK_TYPE([pid_t], [int])`,
    /// which defines the type to the fallback when it is missing.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_TYPE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let node_args = self.tree[node].args.clone();
        let args = padded(&node_args, 4);
        let default = args[1].trim().to_string();
        if node_args.len() == 2
            && !default.is_empty()
            && !default.contains('(')
            && !default.contains('=')
            && !default.contains('$')
            && !ALLCAPS_RE.is_match(&default)
        {
            // Obsolete two-argument form: AC_CHECK_TYPE([pid_t], [int]).
            let type_name = args[0].trim().to_string();
            return vec![
                CheckItem::Call(Call::new("checks.AC_CHECK_TYPE").arg(type_name.clone())),
                CheckItem::Call(
                    Call::new("checks.AC_DEFINE")
                        .arg(type_name.clone())
                        .arg(default)
                        .kwarg("requires", vec![format!("!ac_cv_type_{}", cache_name(&type_name))]),
                ),
            ];
        }
        self.singular(node, ctx, "checks.AC_CHECK_TYPE", Some(3))
    }

    // -- language standards: a requirement, not a flag -------------------------
    //
    // configure switches the compiler into the mode a macro asks for (`-std=gnu99` appended to
    // CC) and records whether it could; only a script's own AC_MSG_ERROR stops it.  The
    // translation pins the mode on every target and check of the package (`pinned_standards`,
    // a compiler-family select until rules_cc names the standards as toolchain features) and
    // records the mode the compiler is then in with a checks.AC_LANG_STANDARD, which the
    // script's own test of `$ac_cv_prog_cc_c99` reads.

    /// A `CFLAGS="$CFLAGS -std=..."` of the script: the last one wins (configure appends in order).
    pub(crate) fn set_standard(&mut self, lang: &str, standard: &str) {
        if lang == "CXX" {
            self.state().cxx_standard = Some(standard.to_string());
        } else {
            self.state().c_standard = Some(standard.to_string());
        }
    }

    /// A macro that switches the compiler into `standard` mode (AC_PROG_CC_C99: `-std=gnu99`):
    /// the mode is pinned on the package (`pin`, as configure spells it) and the check records
    /// it, without stopping the build; autoconf's macro does not stop either, a script that
    /// wants to tests `$ac_cv_prog_cc_c99` itself (`_m_AC_MSG_ERROR`).
    pub(crate) fn standard(&mut self, lang: &str, standard: &str, node: NodeRef, pin: &str) -> Vec<CheckItem> {
        let node_name = self.tree[node].name.clone();
        if self.project.is_some() {
            self.state().required_standards.insert(iso_standard(standard));
            self.pin_standard(lang, pin, &node_name);
        }
        self.report.note(&format!(
            "{node_name}: every target and check compiles in {pin} mode, as configure would set CC"
        ));
        vec![CheckItem::Call(Call::new("checks.AC_LANG_STANDARD").arg(standard))]
    }

    /// Record the standard a macro switches the compiler into: the first macro to do so wins
    /// (the next ones run under the first's CC).  A `-std=` of the script's CFLAGS or of a
    /// Makefile comes later on the compile line and overrides it (`sources._require_standards`).
    pub(crate) fn pin_standard(&mut self, lang: &str, pin: &str, origin: &str) {
        let state = self.state();
        if !state.pinned_standards.contains_key(lang) {
            state.pinned_standards.insert(lang.to_string(), pin.to_string());
            state.standard_origins.insert(lang.to_string(), origin.to_string());
        }
    }

    /// AX_CXX_COMPILE_STDCXX: `checks.AX_CXX_COMPILE_STDCXX`, which defines HAVE_CXX<N> and, when
    /// mandatory, stops the build when the compiler is not in that mode; the mode is pinned on the
    /// package (`-std=gnu++N`, or `c++N` for `noext`), as the macro sets CXX.
    pub(crate) fn cxx_standard(&mut self, version: &str, ext: &str, mandatory: &str, node: NodeRef) -> Vec<CheckItem> {
        let ext = if matches!(ext.trim(), "ext" | "noext") {
            ext.trim().to_string()
        } else {
            "ext".to_string()
        };
        let optional = mandatory.trim() == "optional";
        let node_name = self.tree[node].name.clone();
        if self.project.is_some() {
            if !optional {
                self.state().required_standards.insert(format!("c++{version}"));
            }
            let pin = format!("{}++{version}", if ext == "noext" { "c" } else { "gnu" });
            self.pin_standard("CXX", &pin, &node_name);
        }
        self.report.note(&format!(
            "{node_name}: every target and check compiles in C++{version} mode, as the macro sets CXX"
        ));
        let mut call = Call::new("checks.AX_CXX_COMPILE_STDCXX").arg(version).arg(ext);
        if optional {
            call = call.kwarg("mandatory", false);
        }
        vec![CheckItem::Call(call)]
    }

    /// `AX_CXX_COMPILE_STDCXX([version], [ext], [mandatory])`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AX_CXX_COMPILE_STDCXX(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 3);
        let version = if args[0].trim().is_empty() {
            "11".to_string()
        } else {
            args[0].trim().to_string()
        };
        self.cxx_standard(&version, &args[1], &args[2], node)
    }

    /// `AX_CXX_COMPILE_STDCXX_11([ext], [mandatory])`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AX_CXX_COMPILE_STDCXX_11(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 2);
        self.cxx_standard("11", &args[0], &args[1], node)
    }

    /// `AX_CXX_COMPILE_STDCXX_14([ext], [mandatory])`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AX_CXX_COMPILE_STDCXX_14(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 2);
        self.cxx_standard("14", &args[0], &args[1], node)
    }

    /// `AX_CXX_COMPILE_STDCXX_17([ext], [mandatory])`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AX_CXX_COMPILE_STDCXX_17(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 2);
        self.cxx_standard("17", &args[0], &args[1], node)
    }

    /// `AC_PROG_CC_C99`: C99, pinned as `gnu99`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_PROG_CC_C99(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        self.standard("C", "c99", node, "gnu99")
    }

    /// ISO C, which autoconf 2.69 takes to be C99 (falling back to C89); `ac_cv_prog_cc_stdc`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_PROG_CC_STDC(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        self.standard("C", "c99", node, "gnu99")
    }

    /// `AC_CHECK_SIZEOF`: `checks.AC_CHECK_SIZEOF`, defining `SIZEOF_<TYPE>` as autoconf always does.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_SIZEOF(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 3);
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        if !args[2].trim().is_empty() {
            kwargs.insert("includes".to_string(), AttrValue::from(includes_arg(&args[2])));
        }
        // The rules define nothing unless asked; autoconf always defines SIZEOF_<TYPE>.
        kwargs.insert(
            "define".to_string(),
            AttrValue::from(format!("SIZEOF_{}", cache_name(args[0].trim()).to_uppercase())),
        );
        vec![CheckItem::Call(Call {
            fn_name: "checks.AC_CHECK_SIZEOF".to_string(),
            args: vec![AttrValue::from(args[0].trim())],
            kwargs,
            ..Default::default()
        })]
    }

    /// `AC_CHECK_ALIGNOF`: `checks.AC_CHECK_ALIGNOF`, defining `ALIGNOF_<TYPE>`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_ALIGNOF(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 2);
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        if !args[1].trim().is_empty() {
            kwargs.insert("includes".to_string(), AttrValue::from(includes_arg(&args[1])));
        }
        kwargs.insert(
            "define".to_string(),
            AttrValue::from(format!("ALIGNOF_{}", cache_name(args[0].trim()).to_uppercase())),
        );
        vec![CheckItem::Call(Call {
            fn_name: "checks.AC_CHECK_ALIGNOF".to_string(),
            args: vec![AttrValue::from(args[0].trim())],
            kwargs,
            ..Default::default()
        })]
    }

    /// `AC_COMPUTE_INT`: `checks.AC_COMPUTE_INT`, with a note that the variable is shell-only.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_COMPUTE_INT(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let args = padded(&self.tree[node].args, 4);
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        if !args[2].trim().is_empty() {
            kwargs.insert("includes".to_string(), AttrValue::from(includes_arg(&args[2])));
        }
        let mut call = Call {
            fn_name: "checks.AC_COMPUTE_INT".to_string(),
            args: vec![
                AttrValue::from(args[0].trim()),
                AttrValue::from(m4args::quadrigraphs(args[1].trim())),
            ],
            kwargs,
            ..Default::default()
        };
        call.comments.push(format!(
            "{} is a shell variable in the m4; consumers of it need a define or subst of that name",
            args[0].trim()
        ));
        vec![CheckItem::Call(call)]
    }

    /// Project mode, a library the registry provides: the module becomes a bazel_dep, its
    /// target a `cc_deps` entry of the main autoconf target (so the probe compiles against its
    /// headers and links its archive, as configure does with the library installed) and a dep of
    /// everything the project links, as LIBS would.  The check itself stays a real probe.
    pub(crate) fn registry_library(&mut self, lib: &str, what: &str) -> bool {
        let Some(found) = libraries::known(lib) else {
            return false;
        };
        if self.project.is_none() {
            return false;
        }
        if found.module == self.state_ref().module_name() {
            return false; // readline's configure probes -lreadline: the project itself, not a dependency
        }
        let package_path = self.state_ref().package_path.clone();
        let decision = optional_decision(&mut self.decisions, &format!("library:{package_path}:{lib}"), "library");
        if decision.is_some_and(|decision| decision.ignore()) {
            self.report.note(&format!(
                "{what}: -l{lib} left out (library:{package_path}:{lib} is IGNORE); \
                 the project builds as on a host without the library"
            ));
            return false;
        }
        if !self.state_ref().configure_libs.contains_key(lib) {
            let state = self.state();
            state
                .external_modules
                .insert(found.module.clone(), found.version.clone());
            state.configure_libs.insert(lib.to_string(), found.label.clone());
            self.report.note(&format!(
                "{what}: -l{lib} is the registry module {} ({}): declared in \
                 MODULE.bazel, probed through the main target's cc_deps and linked by the project's \
                 targets",
                found.module, found.label
            ));
        }
        true
    }

    /// gettext's `AC_LIB_HAVE_LINKFLAGS([ssl], [crypto], [#include <openssl/ssl.h>], [SSL_new(0)])`
    /// (lib-link.m4): a link probe against `-lssl -lcrypto` that defines `HAVE_LIBSSL` and
    /// substitutes `HAVE_LIBSSL` (yes/no), `LIBSSL` and `LTLIBSSL` (the link words, empty when
    /// missing); `AC_LIB_LINKFLAGS` is the same without the probe (the library is required).
    /// The libraries go through the registry lookup, as `AC_CHECK_LIB`'s do.  The macro's own
    /// `--with-lib<name>-prefix` option and search over `$prefix` are a host's business.
    pub(crate) fn lib_linkflags(&mut self, node: NodeRef, name: &str) -> Vec<CheckItem> {
        static NOT_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_]").expect("a valid pattern"));
        let args = padded(&self.tree[node].args, 4);
        let lib = args[0].trim().to_string();
        let deps = m4args::words(&args[1]);
        let upper = NOT_IDENT_RE.replace_all(&lib, "_").to_uppercase();
        let all: Vec<String> = std::iter::once(lib.clone()).chain(deps.iter().cloned()).collect();
        let words = all.iter().map(|word| format!("-l{word}")).collect::<Vec<_>>().join(" ");
        for word in &all {
            self.registry_library(word, &format!("{name}([{lib}])"));
        }
        let mut out: Vec<CheckItem> = Vec::new();
        if name == "AC_LIB_HAVE_LINKFLAGS" {
            let cache = format!("ac_cv_lib{}", NOT_IDENT_RE.replace_all(&lib, "_"));
            let includes = m4args::includes_lines(&m4args::quadrigraphs(&m4args::unquote_level(&args[2])));
            let body = m4args::quadrigraphs(&m4args::unquote_level(&args[3]));
            let body = if body.trim().is_empty() {
                "return 0;"
            } else {
                body.trim()
            };
            let mut lines = includes;
            lines.extend([
                "int main(void) {".to_string(),
                format!("  {body}"),
                "  return 0;".to_string(),
                "}".to_string(),
            ]);
            let code = lines.join("\n");
            let deps_text = if deps.is_empty() {
                String::new()
            } else {
                format!(", [{}]", deps.join(" "))
            };
            out.push(CheckItem::Call(Call {
                fn_name: "checks.AC_TRY_LINK".to_string(),
                kwargs: IndexMap::from([
                    ("name".to_string(), AttrValue::from(cache.clone())),
                    ("code".to_string(), AttrValue::from(code)),
                    (
                        "linkopts".to_string(),
                        AttrValue::from(words.split_whitespace().map(str::to_string).collect::<Vec<_>>()),
                    ),
                    ("define".to_string(), AttrValue::from(format!("HAVE_LIB{upper}"))),
                ]),
                comments: vec![format!("lib-link.m4: {name}([{lib}]{deps_text})")],
                ..Default::default()
            }));
            for (subst, if_true, if_false) in [
                (format!("HAVE_LIB{upper}"), "yes".to_string(), "no".to_string()),
                (format!("LIB{upper}"), words.clone(), String::new()),
                (format!("LTLIB{upper}"), words.clone(), String::new()),
            ] {
                out.push(CheckItem::Call(
                    Call::new("checks.AC_SUBST")
                        .arg(subst)
                        .kwarg("condition", cache.clone())
                        .kwarg("if_true", if_true)
                        .kwarg("if_false", if_false),
                ));
            }
        } else {
            out.extend([
                CheckItem::Call(
                    Call::new("checks.AC_SUBST")
                        .arg(format!("LIB{upper}"))
                        .arg(words.clone()),
                ),
                CheckItem::Call(Call::new("checks.AC_SUBST").arg(format!("LTLIB{upper}")).arg(words)),
                CheckItem::Call(Call::new("checks.AC_SUBST").arg(format!("LIB{upper}_PREFIX")).arg("")),
            ]);
        }
        out
    }

    /// `AC_CHECK_LIB`: `checks.AC_CHECK_LIB`, the registry lookup, the system library's link
    /// substitution and the actions' defines.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_LIB(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let args = padded(&self.tree[node].args, 5);
        let lib = args[0].trim().to_string();
        let function = args[1].trim().to_string();
        let cache = format!("ac_cv_lib_{}_{}", cache_name(&lib), cache_name(&function));
        if self.decided_check(
            node,
            &cache,
            &format!("HAVE_LIB{}", cache_name(&lib).to_uppercase()),
            ctx,
        ) {
            return Vec::new();
        }
        let registry = self.registry_library(&lib, &format!("AC_CHECK_LIB([{lib}], [{function}])"));
        let mut items: Vec<CheckItem> = vec![CheckItem::Call(
            Call::new("checks.AC_CHECK_LIB").arg(lib.clone()).arg(function),
        )];
        if self.project.is_some() && !registry && args[2].trim().is_empty() {
            // The default action-if-found is `LIBS="-l<lib> $LIBS"`: a system library (not a
            // registry module, which would be a dep of every target) reaches every link as a
            // substitution the shared linkopts target carries.  The check's own result is its
            // success, so a sibling substitution spells the flag.
            let var = self.link_var(&format!("{cache}_LIBS"));
            items.push(CheckItem::Call(
                Call::new("checks.AC_SUBST")
                    .arg(var)
                    .kwarg("condition", cache.clone())
                    .kwarg("if_true", format!("-l{lib}"))
                    .kwarg("if_false", ""),
            ));
        }
        let actions = given_actions(&args, 2, 3);
        if !actions.is_empty() {
            let (defines, actions) = self.action_defines(node, &cache, &actions);
            items.extend(defines.into_iter().map(CheckItem::Call));
            if !actions.is_empty() {
                items.extend(self.actions_decision(node, ctx, &actions));
            }
        }
        items
    }

    /// Register `name` as a substitution every target links through `:linkopts` (LIBS).
    pub(crate) fn link_var(&mut self, name: &str) -> String {
        let state = self.state();
        if !state.configure_link_vars.iter().any(|n| n == name) {
            state.configure_link_vars.push(name.to_string());
        }
        name.to_string()
    }

    /// `AC_SEARCH_LIBS`: `checks.AC_SEARCH_LIBS`, the registry lookup of every candidate, the
    /// system library's link substitution and the actions.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_SEARCH_LIBS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let args = padded(&self.tree[node].args, 5);
        let function = args[0].trim().to_string();
        let candidates = m4args::words(&args[1]);
        let what = format!("AC_SEARCH_LIBS([{function}], [{}])", candidates.join(" "));
        let registry: Vec<String> = candidates
            .iter()
            .filter(|lib| self.registry_library(lib, &what))
            .cloned()
            .collect();
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        if self.project.is_some() && !candidates.is_empty() && registry.is_empty() {
            // A search that finds the function in a library prepends `-l<lib>` to LIBS, whatever
            // its actions: for system libraries (a registry module would be a dep of every
            // target) the check's value, `-l<lib>` or empty, is a substitution the shared
            // linkopts target carries to every link.
            let var = self.link_var(&format!("ac_cv_search_{}_LIBS", cache_name(&function)));
            kwargs.insert("subst".to_string(), AttrValue::from(var));
        }
        let mut items: Vec<CheckItem> = vec![CheckItem::Call(Call {
            fn_name: "checks.AC_SEARCH_LIBS".to_string(),
            args: vec![AttrValue::from(function), AttrValue::from(candidates)],
            kwargs,
            ..Default::default()
        })];
        let actions = given_actions(&args, 2, 3);
        if !actions.is_empty() && self.sees_through(node) {
            // As `_singular`: the actions are the body's shell, their nested calls (tftp-hpa's
            // AC_LIBOBJ fallback) translated here under the check's result.
            ctx.probe_vars.insert(format!("ac_cv_search_{}", cache_name(&args[0])));
            let nested = self.tree[node].items.clone();
            self.walk(&nested, ctx);
            return items;
        }
        if !actions.is_empty() {
            let (defines, actions) =
                self.action_defines(node, &format!("ac_cv_search_{}", cache_name(&args[0])), &actions);
            items.extend(defines.into_iter().map(CheckItem::Call));
            if !actions.is_empty() {
                items.extend(self.actions_decision(node, ctx, &actions));
            }
        }
        items
    }

    /// AC_PATH_PROGS_FEATURE_CHECK(VAR, [progs], feature-test, ...): sets ac_cv_path_VAR
    /// (configure.ac substitutes or defines from it); the last, plainest candidate stands in.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_PATH_PROGS_FEATURE_CHECK(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let data = &self.tree[node];
        let (var, value) = program_lookup_value(&data.name, &data.args);
        let mut call = Call::new("checks.M4_VARIABLE").arg(var).arg(value);
        call.comments.push(format!(
            "{}: program lookups are not modeled; the plain program name stands in",
            data.name
        ));
        vec![CheckItem::Call(call)]
    }

    /// `AC_CHECK_PROG(VAR, prog, value-if-found, ...)`: the value-if-found is substituted.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_PROG(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let data = &self.tree[node];
        let args = padded(&data.args, 4);
        let var = args[0].trim().to_string();
        let value = if args[2].is_empty() {
            args[1].trim()
        } else {
            args[2].trim()
        }
        .to_string();
        let mut call = Call::new("checks.AC_SUBST").arg(var).arg(value);
        call.comments.push(format!(
            "{}: program lookups are not modeled; the value-if-found is substituted",
            data.name
        ));
        vec![CheckItem::Call(call)]
    }

    /// AC_CHECK_TOOL / AC_PATH_PROG(VAR, prog, [value-if-not-found], [path]): unlike
    /// AC_CHECK_PROG, the third argument is the *not-found* value (libtool's
    /// `AC_CHECK_TOOL(OBJDUMP, objdump, false)`), so the program itself is substituted.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_TOOL(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let data = &self.tree[node];
        let args = padded(&data.args, 4);
        let var = args[0].trim().to_string();
        let program = args[1].trim().to_string();
        let mut call = Call::new("checks.AC_SUBST").arg(var).arg(program);
        call.comments.push(format!(
            "{}: program lookups are not modeled; the program name is substituted",
            data.name
        ));
        vec![CheckItem::Call(call)]
    }

    /// `AC_CHECK_PROGS` / `AC_PATH_PROGS(VAR, [progs], [value-if-not-found])`: the first candidate is substituted.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_CHECK_PROGS(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let _ = ctx;
        let data = &self.tree[node];
        let args = padded(&data.args, 4);
        let var = args[0].trim().to_string();
        let programs = m4args::words(&args[1]);
        let value = programs.first().cloned().unwrap_or_else(|| args[2].trim().to_string());
        let mut call = Call::new("checks.AC_SUBST").arg(var).arg(value);
        call.comments.push(format!(
            "{}: program lookups are not modeled; the first candidate is substituted",
            data.name
        ));
        vec![CheckItem::Call(call)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx::new(Target::new("t"), "pkg", Vec::new(), df::Analysis::default())
    }

    #[test]
    fn decided_arms_copies_the_default_into_open_os_arms() {
        // The Python: `arms.setdefault(label, arms[DEFAULT_ARM])` for the family's open arms.
        let mut ctx = ctx();
        ctx.target.arm("@platforms//os:windows", None);
        ctx.target.arm("@platforms//os:macos", None);
        let values: IndexMap<String, dec::Scalar> = IndexMap::from([
            ("@platforms//os:linux".to_string(), dec::Scalar::Str("yes".to_string())),
            (DEFAULT_ARM.to_string(), dec::Scalar::Str("no".to_string())),
        ]);
        let (family, arms) = Translator::decided_arms(&values, &ctx);
        assert_eq!(family, "@platforms//os:");
        let labels: Vec<&str> = arms.keys().map(String::as_str).collect();
        assert_eq!(
            labels,
            [
                "@platforms//os:linux",
                DEFAULT_ARM,
                "@platforms//os:windows",
                "@platforms//os:macos"
            ]
        );
        assert_eq!(arms["@platforms//os:windows"], dec::Scalar::Str("no".to_string()));
    }

    #[test]
    fn decided_arms_leaves_option_families_alone() {
        let mut ctx = ctx();
        ctx.target.arm("@platforms//os:windows", None);
        let values: IndexMap<String, dec::Scalar> = IndexMap::from([
            (":mpfr_enabled".to_string(), dec::Scalar::Int(1)),
            (DEFAULT_ARM.to_string(), dec::Scalar::Int(0)),
        ]);
        let (family, arms) = Translator::decided_arms(&values, &ctx);
        assert_eq!(family, ":mpfr");
        assert_eq!(arms.len(), 2);
    }

    #[test]
    fn seed_and_seeded_literal_round_trip() {
        let mut ctx = ctx();
        // No evaluator: nothing is seeded and nothing is read.
        Translator::seed(&mut ctx, "M4", "m4");
        assert_eq!(Translator::seeded_literal("M4", &ctx), None);
        ctx.analysis.evaluator = Some(Box::new(df::Evaluator::new(IndexMap::new())));
        Translator::seed(&mut ctx, "M4", "m4");
        assert_eq!(Translator::seeded_literal("M4", &ctx), Some(df::Value::lit("m4")));
        // A variable the body assigns is not reseeded.
        ctx.analysis.assigns.insert(
            "CC".to_string(),
            vec![df::Assignment {
                cond: df::Cond::TRUE,
                value: df::Value::lit("gcc"),
                text: "CC=gcc".to_string(),
            }],
        );
        Translator::seed(&mut ctx, "CC", "cc");
        assert_eq!(Translator::seeded_literal("CC", &ctx), None);
    }

    #[test]
    fn scalar_text_and_attr_follow_python_str() {
        assert_eq!(scalar_text(&dec::Scalar::Int(-3)), "-3");
        assert_eq!(scalar_text(&dec::Scalar::Str("yes".to_string())), "yes");
        assert_eq!(attr(dec::Scalar::Int(7)), AttrValue::Int(7));
        assert_eq!(attr(dec::Scalar::Str("x".to_string())), AttrValue::Str("x".to_string()));
    }

    #[test]
    fn quoted_with_matches_python_index_test() {
        assert_eq!(quoted_with("\"$x\"", &['\'', '"']), Some('"'));
        assert_eq!(quoted_with("'$x'", &['\'', '"']), Some('\''));
        assert_eq!(quoted_with("\"", &['"']), None);
        assert_eq!(quoted_with("\"$x'", &['\'', '"']), None);
        assert_eq!(quoted_with("$x", &['"']), None);
    }
}
