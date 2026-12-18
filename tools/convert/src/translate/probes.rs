//! Probes (AC_*_IFELSE, AC_EGREP_CPP, AC_C_BIGENDIAN), AC_LIBOBJ, AC_MSG_ERROR, AC_ARG_ENABLE and
//! AM_CONDITIONAL (translate.py lines 3593-4057).
//!
//! A probe is a `checks.AC_TRY_COMPILE` / `AC_TRY_LINK` named after the enclosing cache variable,
//! the action variable or a synthesized name; its two actions decide whether the probe alone is
//! the translation (canonical `var=yes` / `var=no`), whether defines or a conditional subst follow
//! it, whether a second probe written in the not-found action follows it under its failure, or
//! whether the whole thing is a `probe:` decision.  Runtime probes (AC_RUN_IFELSE) are never
//! modeled: their cross-compiling guess is, per platform.

use std::cell::RefCell;

use fancy_regex::Regex as FancyRegex;

use crate::ir::{DEFAULT_ARM, strings};
use crate::lower;
use crate::shparse as sh;

use super::*;

/// A shell identifier, the whole text (`re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", ...)`).
static IDENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());

/// A call of an m4sugar macro (`m4_case(`, `m4_if(`) left in a probe's program argument.
static M4_CALL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bm4_[a-z0-9_]+\(").unwrap());

impl Translator {
    /// AC_COMPILE_IFELSE / AC_LINK_IFELSE / AC_PREPROC_IFELSE and the AC_TRY_* forms: a
    /// `checks.AC_TRY_COMPILE` / `AC_TRY_LINK` named after the enclosing cache variable, the
    /// action variable, or a synthesized probe name; the program keeps its AC_LANG_PROGRAM parts
    /// when it was written that way. Canonical yes/no actions bind the cache variable; other
    /// actions become defines or decisions.
    pub(crate) fn probe(&mut self, node: NodeRef, ctx: &mut Ctx, fn_name: &str, note: Option<&str>) -> Vec<CheckItem> {
        let name = self.tree[node].name.clone();
        let args = padded_args(&self.tree[node].args, 3);
        let program = args[0].clone();
        let yes = Self::probe_action(&self.tree, &args[1], node, ctx);
        let no = Self::probe_action(&self.tree, &args[2], node, ctx);
        if compiler_option_test(&self.tree, node) {
            // libpcap's AC_LBL_CHECK_COMPILER_OPT: an empty program compiled with a candidate
            // option in CFLAGS tests the option, not the code; Bazel's toolchain owns the options.
            let var = cache_var(ctx).or_else(|| action_var(&yes)).or_else(|| action_var(&no));
            let reads_no = var.map(|var| format!(", {var} reads \"no\"")).unwrap_or_default();
            self.report.note(&format!(
                "{}: {name} compiles an empty program: a compiler-option test (the CFLAGS of the moment), which the \
                 toolchain decides; left out{reads_no}",
                ctx.where_()
            ));
            return Vec::new();
        }
        let var = match cache_var(ctx).or_else(|| action_var(&yes)) {
            Some(var) => var,
            None => self.anonymous_name(node, ctx, "probe"),
        };
        let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
        kwargs.insert("name".to_string(), AttrValue::Str(var.clone()));
        // A program whose parts still call m4 (kmod's `m4_case([$1], ...)` picking the statement
        // per builtin) is only known once expanded: the conftest text stands in for the parts.
        let expanded = Some(&program)
            .filter(|program| M4_CALL_RE.is_match(program))
            .and_then(|_| node.program(&self.tree))
            .filter(|expanded| !expanded.is_empty());
        let code = match m4args::lang_program(&program).filter(|_| expanded.is_none()) {
            Some(lang_program) => {
                let prologue = m4args::quadrigraphs(&lang_program.prologue);
                let body = m4args::quadrigraphs(&lang_program.body);
                AttrValue::Call(Box::new(
                    Call::new("utils.AC_LANG_PROGRAM")
                        .arg(AttrValue::strings(block_lines(&prologue)))
                        .arg(AttrValue::strings(block_lines(&body))),
                ))
            }
            None => AttrValue::Str(expanded.unwrap_or_else(|| expanded_program(&self.tree, node, &program))),
        };
        kwargs.insert("code".to_string(), code);
        if ctx.language() != "c" {
            kwargs.insert("language".to_string(), AttrValue::Str(ctx.language().to_string()));
        }
        let mut call = Call::new(fn_name);
        call.kwargs = kwargs;
        if let Some(note) = note.filter(|note| !note.is_empty()) {
            call.comments.push(note.to_string());
        }
        self.probe_actions(node, ctx, call, &var, &yes, &no, &program)
    }

    /// The checks a probe `call` named `var` and its two actions amount to: the probe alone for
    /// canonical yes/no actions (its cache variable bound), with a `define =` or trailing defines
    /// for AC_DEFINE actions, with a conditional subst when both arms substitute one name; anything
    /// else makes the probe a `probe:` decision.  May rename the probe after its action variable.
    /// A not-found action that is itself a probe (mpfr tries `__float128` when `_Float128` does
    /// not link) follows this probe, under its failure.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn probe_actions(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        mut call: Call,
        var: &str,
        yes: &str,
        no: &str,
        program: &str,
    ) -> Vec<CheckItem> {
        // AC_MSG_RESULT(yes) / AC_MSG_RESULT(no) around the real action is
        // configure's progress output, not a result.
        let yes = strip_messages(yes);
        let mut no = strip_messages(no);
        if !no.is_empty() && fatal_only(&no) {
            // mpfr's `if test "$enable_float128" = yes; then AC_MSG_ERROR(...) fi` when neither
            // float128 type links: configure stops there, which records nothing.  With nothing in
            // the found action either, the probe is a sanity check (gmp.h links): no result at all.
            if yes.is_empty() {
                let comment = self.source_comment(node, ctx);
                self.report.note(&format!(
                    "{comment}: a sanity check (configure aborts when it fails); left out"
                ));
                ctx.dropped.insert(var.to_string());
                return Vec::new();
            }
            let comment = self.source_comment(node, ctx);
            self.report.note(&format!(
                "{comment}: the not-found action only aborts configure; not modeled"
            ));
            no = String::new();
        }
        // `[AC_DEFINE(HAVE_VA_COPY)], [AC_COMPILE_IFELSE(... __va_copy ...)]`: the
        // not-found action is another probe, tried when this one fails.
        let mut fallback: Option<NodeRef> = None;
        if let Some(nested) = m4args::parse_call(&no)
            && (PROBES.contains(&nested.name.as_str()) || obsolete_probe(&nested.name).is_some())
        {
            fallback = match obsolete_probe(&nested.name) {
                // `AC_TRY_COMPILE` is recorded as the `AC_COMPILE_IFELSE` it expands to, after
                // whatever the found action expanded.
                Some(modern) => node.children(&self.tree).into_iter().rfind(|child| {
                    self.tree[*child].kind == crate::markers::Kind::Call && self.tree[*child].name == modern
                }),
                None => nested_probe(&self.tree, node, &nested),
            };
            if fallback.is_none() {
                let comment = self.source_comment(node, ctx);
                self.report.note(&format!(
                    "{comment}: the not-found action is a probe the expansion did not record; left out"
                ));
            }
            no = String::new();
        }
        let mut items = self.probe_own_actions(node, ctx, &mut call, var, &yes, &no, program);
        let Some(fallback) = fallback else {
            return items;
        };
        let var = probe_name(&call);
        if !ctx.probe_vars.contains(&var) {
            let comment = self.source_comment(fallback, ctx);
            self.report.note(&format!(
                "{comment}: the fallback probe of {var}, which is not a probe here; left out"
            ));
            return items;
        }
        let more = self.fallback_probe(node, fallback, &var, ctx, &mut call, &mut items);
        items.extend(more);
        items
    }

    /// The probe `inner` written in `outer`'s not-found action: translated as any probe, under
    /// `!outer_var`.  A name both probes define is one define (the rules take one producer per
    /// define): required under either probe when the values agree, conditional on the outer probe
    /// otherwise (mpfr's `MPFR_WANT_FLOAT128` is 1 with `_Float128`, 2 with `__float128`).  The
    /// defines merged out of `own` are removed from it in place.
    pub(crate) fn fallback_probe(
        &mut self,
        outer: NodeRef,
        inner: NodeRef,
        outer_var: &str,
        ctx: &mut Ctx,
        outer_call: &mut Call,
        own: &mut Vec<CheckItem>,
    ) -> Vec<CheckItem> {
        let inner_name = self.tree[inner].name.clone();
        // Python: `getattr(self, "_m_" + inner.name)`; the caller only passes a PROBES name.
        let handled = match inner_name.as_str() {
            "AC_COMPILE_IFELSE" => self.m_AC_COMPILE_IFELSE(inner, ctx),
            "AC_LINK_IFELSE" => self.m_AC_LINK_IFELSE(inner, ctx),
            "AC_PREPROC_IFELSE" => self.m_AC_PREPROC_IFELSE(inner, ctx),
            "AC_RUN_IFELSE" => self.m_AC_RUN_IFELSE(inner, ctx),
            other => panic!("'Translator' object has no attribute '_m_{other}'"),
        };
        let mut items = self.expand_program_shell(&handled, inner, ctx);
        let call_indices: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| matches!(item, CheckItem::Call(_)).then_some(index))
            .collect();
        let Some(&probe_index) = call_indices.first() else {
            return items;
        };
        let mut probe = match &items[probe_index] {
            CheckItem::Call(call) => call.clone(),
            CheckItem::Raw(_) => unreachable!("call_indices holds the Call items"),
        };
        if probe.fn_name != "checks.AC_TRY_COMPILE" && probe.fn_name != "checks.AC_TRY_LINK" {
            return items;
        }
        let inner_var = probe_name(&probe);
        let comment = self.source_comment(inner, ctx);
        for &index in &call_indices {
            if let CheckItem::Call(call) = &mut items[index] {
                call.comments.insert(0, comment.clone());
            }
        }
        // NOTE(port): the Python mutates `probe` (an element of `items`) and `outer_call` (an
        // element of `own`) in place; here the probe is a copy written back into `items` after
        // each change, and `own`'s copy of the outer call is kept in step the same way.
        probe.comments.insert(0, comment);
        probe.comments.push(format!(
            "{}: the not-found action of {outer_var}; tried when it fails",
            self.tree[outer].name
        ));
        let mut requires = strings(probe.kw("requires")).unwrap_or_else(|e| panic!("{e}"));
        requires.push(format!("!{outer_var}"));
        probe
            .kwargs
            .insert("requires".to_string(), AttrValue::strings(requires));
        items[probe_index] = CheckItem::Call(probe.clone());
        // The fallback's own fallbacks are tried only when this probe failed too.
        for &index in call_indices.iter().skip(1) {
            if let CheckItem::Call(deeper) = &mut items[index]
                && deeper.fn_name.starts_with("checks.AC_TRY_")
            {
                let mut requires = strings(deeper.kw("requires")).unwrap_or_else(|e| panic!("{e}"));
                if !requires.contains(&format!("!{outer_var}")) {
                    requires.push(format!("!{outer_var}"));
                    deeper
                        .kwargs
                        .insert("requires".to_string(), AttrValue::strings(requires));
                }
            }
        }
        let either = format!("{outer_var} || {inner_var}");
        let outer_defines = probe_defines(outer_call, own, outer_var);
        for (name, inner_value) in probe_defines(&probe, &items, &inner_var) {
            let Some(outer_value) = outer_defines.get(&name).cloned() else {
                continue;
            };
            remove_define(outer_call, own, &name);
            sync_alias(own, outer_call);
            remove_define(&mut probe, &mut items, &name);
            items[probe_index] = CheckItem::Call(probe.clone());
            let mut merged = if outer_value == inner_value {
                let mut merged = Call::new("checks.AC_DEFINE").arg(AttrValue::Str(name.clone()));
                if outer_value != dec::Scalar::Int(1) {
                    merged = merged.arg(AttrValue::from(outer_value));
                }
                merged.kwarg("requires", AttrValue::strings([either.clone()]))
            } else {
                Call::new("checks.AC_DEFINE")
                    .arg(AttrValue::Str(name.clone()))
                    .kwarg("condition", AttrValue::Str(outer_var.to_string()))
                    .kwarg("if_true", outer_value)
                    .kwarg("if_false", inner_value)
                    .kwarg("requires", AttrValue::strings([either.clone()]))
            };
            merged.comments.push(format!(
                "{name}: defined by {outer_var} and its fallback {inner_var}; one define"
            ));
            items.push(CheckItem::Call(merged));
        }
        // BIND's getnameinfo prototypes: the fallback defines the name on both of its outcomes
        // (`condition`, with no `requires`), so the name has a value however the probes go.  The
        // fallback's condition only holds when the outer probe failed, which leaves one define
        // whenever the three outcomes give two values.
        let outer_defines = probe_defines(outer_call, own, outer_var);
        let mut index = 0;
        while index < items.len() {
            let found = match &items[index] {
                CheckItem::Call(define)
                    if define.fn_name == "checks.AC_DEFINE"
                        && !define.kwargs.contains_key("requires")
                        && define.kwargs.contains_key("if_true")
                        && define.kwargs.contains_key("if_false") =>
                {
                    match (define.args.first(), define.kw("condition")) {
                        (Some(AttrValue::Str(name)), Some(AttrValue::Str(condition))) => Some((
                            name.clone(),
                            condition.clone(),
                            define.kwargs["if_true"].clone(),
                            define.kwargs["if_false"].clone(),
                        )),
                        _ => None,
                    }
                }
                _ => None,
            };
            let Some((name, condition, if_true, if_false)) = found else {
                index += 1;
                continue;
            };
            let Some(outer_value) = outer_defines.get(&name).cloned() else {
                index += 1;
                continue;
            };
            let outer_value = AttrValue::from(outer_value);
            let define = |call: Call| {
                let mut call = call;
                call.comments.push(format!(
                    "{name}: defined by {outer_var} and its fallback {inner_var}; one define"
                ));
                CheckItem::Call(call)
            };
            let base = Call::new("checks.AC_DEFINE").arg(AttrValue::Str(name.clone()));
            let merged = if if_true == if_false && outer_value == if_true {
                Some(if outer_value == AttrValue::from(dec::Scalar::Int(1)) {
                    base
                } else {
                    base.arg(outer_value)
                })
            } else if if_true == if_false {
                Some(
                    base.kwarg("condition", AttrValue::Str(outer_var.to_string()))
                        .kwarg("if_true", outer_value)
                        .kwarg("if_false", if_true),
                )
            } else if outer_value == if_false {
                Some(
                    base.kwarg("condition", AttrValue::Str(condition))
                        .kwarg("if_true", if_true)
                        .kwarg("if_false", if_false),
                )
            } else if outer_value == if_true {
                let condition = if condition.contains("&&") {
                    format!("({condition})")
                } else {
                    condition
                };
                Some(
                    base.kwarg("condition", AttrValue::Str(format!("{outer_var} || {condition}")))
                        .kwarg("if_true", if_true)
                        .kwarg("if_false", if_false),
                )
            } else {
                None
            };
            match merged {
                Some(merged) => {
                    remove_define(outer_call, own, &name);
                    sync_alias(own, outer_call);
                    items[index] = define(merged);
                    index += 1;
                }
                None => {
                    // Three values: one define cannot say it, and two would collide.
                    let comment = self.source_comment(inner, ctx);
                    self.report.note(&format!(
                        "{comment}: {name} takes a third value when {outer_var} fails; only {outer_var}'s is \
                         defined (a `define:{name}` decision says the rest)"
                    ));
                    items.remove(index);
                }
            }
        }
        items
    }

    /// `probe_actions` for the probe's own two actions (messages stripped, a fallback probe taken
    /// out of the not-found action).  The returned items hold a copy of `call`; a rename after the
    /// action variable is made on `call` itself, so the caller reads the probe's name from it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn probe_own_actions(
        &mut self,
        node: NodeRef,
        ctx: &mut Ctx,
        call: &mut Call,
        var: &str,
        yes: &str,
        no: &str,
        program: &str,
    ) -> Vec<CheckItem> {
        let mut var = var.to_string();
        let renamed = action_var(yes);
        if cache_var(ctx).is_none()
            && let Some(renamed) = renamed
            && renamed != var
        {
            var = renamed; // `AC_MSG_RESULT([yes]) mpfr_pthread_ok=yes`
            call.kwargs.insert("name".to_string(), AttrValue::Str(var.clone()));
        }
        let var_yes = format!("{var}=yes");
        let var_no = format!("{var}=no");
        let canonical = yes == var_yes && no == var_no;
        if canonical || (yes.is_empty() && no.is_empty()) || (yes == var_yes && no.is_empty()) {
            ctx.probe_vars.insert(var);
            return vec![CheckItem::Call(call.clone())];
        }
        if let Some(define) = fold_define(yes)
            && no.is_empty()
        {
            call.kwargs.insert("define".to_string(), AttrValue::Str(define.clone()));
            ctx.defines.insert(define);
            ctx.probe_vars.insert(var);
            return vec![CheckItem::Call(call.clone())];
        }
        let defines = action_defines(yes);
        if !defines.is_empty() && no.is_empty() {
            // `AC_DEFINE([mpfr_float128], [__float128])`: a define with a value other than 1 (which
            // `fold_define` above does not fold): the probe, then the define on its success.
            ctx.probe_vars.insert(var.clone());
            let mut out: Vec<CheckItem> = vec![CheckItem::Call(call.clone())];
            for (name, value) in defines {
                let mut define = Call::new("checks.AC_DEFINE").arg(AttrValue::Str(name.clone()));
                if value != "1" {
                    define = define.kwarg("value", literal(&value));
                }
                define = define.kwarg("requires", AttrValue::strings([var.clone()]));
                out.push(CheckItem::Call(define));
                ctx.defines.insert(name);
            }
            return out;
        }
        let substs = (action_subst(yes), action_subst(no));
        if let (Some(found), Some(not_found)) = &substs
            && found.0 == not_found.0
        {
            // mpc's `AC_LINK_IFELSE([...], [AC_SUBST([MPC_HAVE_COMPLEX_H], [1])], [AC_SUBST([...], [0])])`:
            // the two arms substitute one name to constants, which is one conditional
            // substitution over the probe.
            ctx.probe_vars.insert(var.clone());
            let name_ = found.0.clone();
            let mut subst = Call::new("checks.AC_SUBST")
                .arg(AttrValue::Str(name_.clone()))
                .kwarg("condition", AttrValue::Str(var))
                .kwarg("if_true", literal(&found.1))
                .kwarg("if_false", literal(&not_found.1));
            subst
                .comments
                .push(format!("{}: both arms substitute {name_}", self.tree[node].name));
            return vec![CheckItem::Call(call.clone()), CheckItem::Call(subst)];
        }
        if cache_var(ctx).is_none()
            && self.decisions.lookup(&format!("probe:{var}")).is_none()
            && let Some((found, not_found)) = assigning_probe(&self.tree, node)
        {
            // The actions assign literals: `placeholder_text` made them the body's shell under
            // this probe's result, so the probe is its success.  A name both arms define is one
            // conditional define; one arm's define requires that outcome.
            ctx.probe_vars.insert(var.clone());
            let mut out: Vec<CheckItem> = vec![CheckItem::Call(call.clone())];
            let other: IndexMap<String, String> = not_found.defines.iter().cloned().collect();
            for (name, value) in &found.defines {
                let mut define = Call::new("checks.AC_DEFINE").arg(AttrValue::Str(name.clone()));
                match other.get(name) {
                    Some(otherwise) => {
                        define = define
                            .kwarg("condition", AttrValue::Str(var.clone()))
                            .kwarg("if_true", literal(value))
                            .kwarg("if_false", literal(otherwise));
                    }
                    None => {
                        if value != "1" {
                            define = define.kwarg("value", literal(value));
                        }
                        define = define.kwarg("requires", AttrValue::strings([var.clone()]));
                    }
                }
                out.push(CheckItem::Call(define));
                ctx.defines.insert(name.clone());
            }
            let both: IndexSet<&String> = found.defines.iter().map(|(name, _)| name).collect();
            for (name, value) in &not_found.defines {
                if both.contains(name) {
                    continue;
                }
                let mut define = Call::new("checks.AC_DEFINE").arg(AttrValue::Str(name.clone()));
                if value != "1" {
                    define = define.kwarg("value", literal(value));
                }
                define = define.kwarg("requires", AttrValue::strings([format!("!{var}")]));
                out.push(CheckItem::Call(define));
                ctx.defines.insert(name.clone());
            }
            return out;
        }
        // The actions do something other than record the result: the probe's
        // outcome is not the cache value.
        let mut context: IndexMap<String, dec::ContextValue> = IndexMap::new();
        context.insert(
            "program".to_string(),
            dec::ContextValue::from(block_lines(&expanded_program(&self.tree, node, program))),
        );
        context.insert("action_if_true".to_string(), dec::ContextValue::from(yes));
        context.insert("action_if_false".to_string(), dec::ContextValue::from(no));
        if yes == var_no && no == var_yes {
            context.insert(
                "note".to_string(),
                dec::ContextValue::from(format!("inverted: {var} is yes when the program does NOT compile/link")),
            );
        }
        let summary = format!(
            "{}: the actions decide {var}, not the probe's success",
            self.tree[node].name
        );
        let decision = self.request_or_defer(
            &format!("probe:{var}"),
            "probe",
            ctx,
            &summary,
            Some(&context),
            Some(node),
            None,
            None,
        );
        let Some(decision) = decision.filter(|decision| !decision.ignore()) else {
            ctx.dropped.insert(var);
            return Vec::new();
        };
        if decision.accept() {
            ctx.probe_vars.insert(var);
            return vec![CheckItem::Call(call.clone())];
        }
        let guard = self.guard(node, ctx);
        let comment = self.source_comment(node, ctx);
        self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, None);
        Vec::new()
    }

    /// A probe's action argument as shell: m4sh forms spelled out (`AS_VAR_SET([cache], [yes])` is
    /// `cache=yes`), and the enclosing cache check's AS_VAR_PUSHDEF alias replaced by the variable it
    /// stands for (nasm's PA_HAVE_FUNC), so the canonical `var=yes` / `var=no` actions are seen as such.
    pub(crate) fn probe_action(tree: &Tree, text: &str, node: NodeRef, ctx: &Ctx) -> String {
        let text = m4args::m4sh_to_shell(text).trim().to_string();
        let Some(cache_var) = cache_var(ctx) else {
            return text;
        };
        let Some(cache) = node.enclosing(tree, &["AC_CACHE_CHECK", "AC_CACHE_VAL"]) else {
            return text;
        };
        let padded = padded_args(&tree[cache].args, 2);
        let alias = if tree[cache].name == "AC_CACHE_CHECK" {
            &padded[1]
        } else {
            &padded[0]
        };
        alias_to_cache(&text, alias.trim(), &cache_var)
    }

    /// `_m_AC_COMPILE_IFELSE`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_COMPILE_IFELSE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.probe(node, ctx, "checks.AC_TRY_COMPILE", None)
    }

    /// `_m_AC_LINK_IFELSE`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_LINK_IFELSE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.probe(node, ctx, "checks.AC_TRY_LINK", None)
    }

    /// `_m_AC_PREPROC_IFELSE`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_PREPROC_IFELSE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.probe(
            node,
            ctx,
            "checks.AC_TRY_COMPILE",
            Some("AC_PREPROC_IFELSE in the m4: modeled as a compile probe"),
        )
    }

    /// Runtime probes are not modeled: the cross-compiling branch decides.
    ///
    /// The m4's own `case $host_os` guesses become `M4_VARIABLE` values per
    /// platform (1 for "yes", 0 for "no"); the program stays in a comment so
    /// the reviewer sees what the guess stands for.  Without a usable guess,
    /// or with one blanket guess for every platform, the value is a decision.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_RUN_IFELSE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let args = padded_args(&self.tree[node].args, 4);
        let var = cache_var(ctx).or_else(|| action_var(args[1].trim()));
        let program = expanded_program(&self.tree, node, &args[0]);
        let cross = args[3].clone();
        let comment = self.source_comment(node, ctx);
        let guard = self.guard(node, ctx);
        let mut context: IndexMap<String, dec::ContextValue> = IndexMap::new();
        context.insert("program".to_string(), dec::ContextValue::from(block_lines(&program)));
        context.insert("action_if_true".to_string(), dec::ContextValue::from(args[1].trim()));
        context.insert("action_if_false".to_string(), dec::ContextValue::from(args[2].trim()));
        let Some(var) = var else {
            // No cache variable: a decision can still stand in for the probe (the checks of its
            // actions, mpfr's MPFR_USE_THREAD_SAFE defines for the TLS run test).
            let name = self.anonymous_name(node, ctx, "run");
            let key = format!("probe:{}:{name}", ctx.target.name);
            let decision = self.request_or_defer(
                &key,
                "probe",
                ctx,
                "AC_RUN_IFELSE without a cache variable: runtime probes are not modeled",
                Some(&context),
                Some(node),
                None,
                None,
            );
            if let Some(decision) = decision
                && !decision.ignore()
            {
                self.apply_probe_decision(&name, &decision, ctx, &guard, &comment, None);
            }
            return Vec::new();
        };
        let cross_shell = m4args::quadrigraphs(&m4args::strip_m4(&cross));
        let decisions: Vec<df::Assignment> = if !cross.trim().is_empty() {
            let seq = sh::parse(&cross_shell).unwrap_or_else(|e| panic!("{e}"));
            df::Evaluator::new(IndexMap::new()).run(&seq).decisions(&var).to_vec()
        } else {
            Vec::new()
        };
        let whole = if decisions.is_empty() {
            None
        } else {
            Some(df::disj(decisions.iter().map(|d| d.cond.clone())))
        };
        let blanket = whole
            .as_ref()
            .is_some_and(|whole| df::flag_atoms(whole).is_empty() && !lower::platform_atoms(whole));
        if decisions.is_empty() || blanket {
            // No guess, or one guess for every platform (gawk's `has_a_format=no
            // dnl Cross-compiling, assuming the worst`): the reviewer decides.
            context.insert(
                "cross_compiling".to_string(),
                dec::ContextValue::from(block_lines(&cross_shell)),
            );
            let summary = format!(
                "AC_RUN_IFELSE sets {var} at run time; its cross-compiling branch {}",
                if blanket {
                    "guesses the same value on every platform"
                } else {
                    "gives no value"
                }
            );
            let decision = self.request_or_defer(
                &format!("probe:{var}"),
                "probe",
                ctx,
                &summary,
                Some(&context),
                Some(node),
                None,
                None,
            );
            match decision.filter(|decision| !decision.ignore()) {
                None => {
                    ctx.dropped.insert(var);
                }
                Some(decision) => self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, None),
            }
            return Vec::new();
        }
        ctx.probe_vars.insert(var.clone());
        let mut provenance = vec![format!(
            "{var}: the m4 runs a program; the value is its cross-compiling guess per platform:"
        )];
        provenance.extend(block_lines(&cross_shell).into_iter().map(|line| format!("  {line}")));
        if let Err(error) = self.decision_checks(
            &var,
            &decisions,
            ctx,
            "checks.M4_VARIABLE",
            &provenance.join("\n"),
            true,
        ) {
            self.decision_error.get_or_insert(error);
        }
        Vec::new()
    }

    /// `AC_EGREP_CPP(pattern, program, yes, no)` greps the preprocessed program.
    ///
    /// The gnulib shape `#if !defined X / token / #endif ...` (the token
    /// appears iff some macro is undefined) becomes a compile probe of
    /// `int e[] = {X, ...};`; anything else is a decision.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_EGREP_CPP(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let name = self.tree[node].name.clone();
        let args = padded_args(&self.tree[node].args, 4);
        let pattern = args[0].trim().to_string();
        let program = m4args::quadrigraphs(&args[1]);
        let yes = args[2].trim().to_string();
        let no = args[3].trim().to_string();
        let var = cache_var(ctx).or_else(|| action_var(&yes)).or_else(|| action_var(&no));
        let blocks = egrep_blocks(&program, &pattern);
        let comment = self.source_comment(node, ctx);
        if let Some(var) = &var
            && !blocks.macros.is_empty()
            && blocks.macros.len() == blocks.count
            && !blocks.rest.contains(pattern.as_str())
        {
            // Found (some macro undefined) <=> the array does not compile.
            let found_sets_no = yes == format!("{var}=no") && (no == format!("{var}=yes") || no.is_empty());
            let includes: Vec<String> = splitlines(&blocks.rest)
                .iter()
                .map(|line| line.trim())
                .filter(|line| line.starts_with('#'))
                .map(str::to_string)
                .collect();
            if found_sets_no {
                ctx.probe_vars.insert(var.clone());
                let mut call = Call::new("checks.AC_TRY_COMPILE")
                    .kwarg("name", AttrValue::Str(var.clone()))
                    .kwarg(
                        "code",
                        AttrValue::Str(format!("int e[] = {{{}}}; (void)e;", blocks.macros.join(", "))),
                    )
                    .kwarg("includes", AttrValue::strings(includes));
                call.comments.push(format!(
                    "{name}([{pattern}]) finds the token when one of the macros is undefined: compiled as one array \
                     of them"
                ));
                return vec![CheckItem::Call(call)];
            }
        }
        if let Some(var) = &var
            && IDENT_RE.is_match(&pattern)
            && blocks.count == 0
        {
            let found_sets_yes = yes == format!("{var}=yes") && (no == format!("{var}=no") || no.is_empty());
            if found_sets_yes {
                // The token appears in the preprocessed program when the
                // headers declare it: close enough to "it compiles as a name".
                ctx.probe_vars.insert(var.clone());
                let is_type = pattern.ends_with("_t");
                let body = if is_type {
                    format!("{pattern} probe_var; (void) probe_var;")
                } else {
                    format!("(void) {pattern};")
                };
                let code = Call::new("utils.AC_LANG_PROGRAM")
                    .arg(AttrValue::strings(block_lines(&program)))
                    .arg(AttrValue::strings([body]));
                let mut call = Call::new("checks.AC_TRY_COMPILE")
                    .kwarg("name", AttrValue::Str(var.clone()))
                    .kwarg("code", AttrValue::Call(Box::new(code)));
                call.comments.push(format!(
                    "{name}([{pattern}]) in the m4: the preprocessed program mentions the name; compiled here as a \
                     {} use instead",
                    if is_type { "type" } else { "declaration" }
                ));
                return vec![CheckItem::Call(call)];
            }
        }
        if let Some((defined, rest)) = egrep_defined(&program, &pattern)
            && (var.is_some() || assigning_probe(&self.tree, node).is_some())
        {
            // Found <=> the headers define the macro: a compile probe that needs it defined.
            let var = match &var {
                Some(var) => var.clone(),
                None => self.anonymous_name(node, ctx, "probe"),
            };
            let mut prologue = block_lines(&rest);
            prologue.extend([
                format!("#ifndef {defined}"),
                format!("#error \"{defined} is not defined\""),
                "#endif".to_string(),
            ]);
            let code = Call::new("utils.AC_LANG_PROGRAM")
                .arg(AttrValue::strings(prologue))
                .arg(AttrValue::strings(Vec::<String>::new()));
            let mut call = Call::new("checks.AC_TRY_COMPILE")
                .kwarg("name", AttrValue::Str(var.clone()))
                .kwarg("code", AttrValue::Call(Box::new(code)));
            call.comments.push(format!(
                "{name}([{pattern}]) finds the token when the headers define {defined}: compiled as a test of it"
            ));
            return self.probe_actions(node, ctx, call, &var, &yes, &no, &program);
        }
        let key = format!(
            "probe:{}",
            var.clone()
                .unwrap_or_else(|| format!("{}:egrep_{}", ctx.target.name, slug(&pattern)))
        );
        let summary = format!("{name}([{pattern}]) greps preprocessor output; needs a compile-time probe");
        let mut context: IndexMap<String, dec::ContextValue> = IndexMap::new();
        context.insert("pattern".to_string(), dec::ContextValue::from(pattern.as_str()));
        context.insert("program".to_string(), dec::ContextValue::from(block_lines(&program)));
        context.insert("action_if_found".to_string(), dec::ContextValue::from(yes.as_str()));
        context.insert("action_if_not_found".to_string(), dec::ContextValue::from(no.as_str()));
        let decision = self.request_or_defer(&key, "probe", ctx, &summary, Some(&context), Some(node), None, None);
        let Some(var) = var else {
            return Vec::new();
        };
        match decision {
            Some(decision) if !decision.ignore() => {
                let guard = self.guard(node, ctx);
                self.apply_probe_decision(&var, &decision, ctx, &guard, &comment, None);
            }
            _ => {
                ctx.dropped.insert(var);
            }
        }
        Vec::new()
    }

    /// `_m_AC_EGREP_HEADER = _m_AC_EGREP_CPP`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_EGREP_HEADER(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.m_AC_EGREP_CPP(node, ctx)
    }

    /// AC_C_BIGENDIAN([big], [little], [unknown], [universal]): the port (WORDS_BIGENDIAN), and
    /// the actions when each is one AC_DEFINE (mpfr's HAVE_BIG_ENDIAN / HAVE_LITTLE_ENDIAN), as
    /// defines on WORDS_BIGENDIAN.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_C_BIGENDIAN(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let loc_file = self.tree[node].loc_file();
        let resolution = self
            .index
            .as_ref()
            .and_then(|index| index.resolve("AC_C_BIGENDIAN", loc_file.as_deref(), false));
        if let Some(resolution) = resolution {
            let comment = self.source_comment(node, ctx);
            self.add_port_dep(&resolution, ctx, &comment);
        }
        let mut out: Vec<CheckItem> = Vec::new();
        let args = padded_args(&self.tree[node].args, 4);
        for (action, requirement) in [(&args[0], "WORDS_BIGENDIAN"), (&args[1], "!WORDS_BIGENDIAN")] {
            let action = strip_messages(action);
            if action.is_empty() || action == "true" || action == ":" {
                continue;
            }
            let defines = action_defines(&action);
            if defines.is_empty() {
                let head: String = splitlines(&action)
                    .first()
                    .map(|line| line.chars().take(60).collect())
                    .unwrap_or_default();
                self.report.note(&format!(
                    "{}: AC_C_BIGENDIAN action `{head}` is not an AC_DEFINE; not modeled",
                    ctx.where_()
                ));
                continue;
            }
            for (name, value) in defines {
                let mut call = Call::new("checks.AC_DEFINE")
                    .arg(AttrValue::Str(name.clone()))
                    .kwarg("requires", AttrValue::strings([requirement]));
                if value != "1" {
                    call.kwargs.insert("value".to_string(), literal(&value).into());
                }
                call.comments.push(format!(
                    "AC_C_BIGENDIAN: on a {}-endian host",
                    if requirement == "WORDS_BIGENDIAN" {
                        "big"
                    } else {
                        "little"
                    }
                ));
                out.push(CheckItem::Call(call));
                ctx.defines.insert(name);
            }
        }
        out
    }

    /// `_m_AC_LIBOBJ`: a conditional source, a project-level concern.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_LIBOBJ(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let first = self.tree[node].args.first().cloned().unwrap_or_default();
        self.report.note(&format!(
            "{}: AC_LIBOBJ([{first}]) is a conditional source; a project-level concern (autoconf_srcs)",
            ctx.where_()
        ));
        Vec::new()
    }

    /// `if test "$ac_cv_prog_cc_c99" = no; then AC_MSG_ERROR(...)`: the script's own stop when
    /// the compiler is not in the mode it needs, the one fatal part of a standard macro: the
    /// standard's check gets the message as `error`.  Any other abort is reported, not modeled.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_MSG_ERROR(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let guard = self.guard(node, ctx);
        let message = match self.tree[node].args.first() {
            Some(arg) => m4args::strip_m4(arg)
                .trim()
                .split('\n')
                .next()
                .unwrap_or_default()
                .to_string(),
            None => String::new(),
        };
        if self.standard_abort(&guard, &message, &mut ctx.target) {
            return Vec::new();
        }
        // The options decide an abort only on the path as the script wrote it, at the top level
        // of a body no condition wraps.
        let id = self.tree[node].id;
        if ctx.guard == df::Cond::TRUE
            && ctx.analysis.option_guards.contains(&id)
            && let Some(path) = ctx.analysis.guards.get(&id).cloned()
            && self.option_abort(&path, &message, &mut ctx.target)
        {
            return Vec::new();
        }
        self.report.note(&format!(
            "{}: configure aborts with AC_MSG_ERROR({message}) when {}; not modeled",
            ctx.where_(),
            describe(&guard)
        ));
        Vec::new()
    }

    /// `_m_AC_MSG_FAILURE = _m_AC_MSG_ERROR`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_MSG_FAILURE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.m_AC_MSG_ERROR(node, ctx)
    }

    /// An abort under a standard check's failure (`!ac_cv_std_c99`): the check gets `message` as
    /// its `error`, the one fatal part of AC_PROG_CC_C99 and friends.  False for any other abort.
    pub(crate) fn standard_abort(&mut self, guard: &df::Cond, message: &str, target: &mut Target) -> bool {
        standard_abort_in(guard, message, target)
    }

    /// The body's own `AC_MSG_ERROR`s the expansion spelled as `as_fn_error` (`analyze` records
    /// them with their path): the ones under a standard check's failure become the check's
    /// `error`; the rest only bound the dataflow's paths (`fatal`).
    pub(crate) fn script_aborts(&mut self, analysis: &df::Analysis, target: &mut Target) {
        for (at, (path, message)) in analysis.aborts.iter().enumerate() {
            // `never_set` takes `&mut self`; the cell lends it to the `Fn` the substitution wants.
            let settled = {
                let translator = RefCell::new(&mut *self);
                df::substitute_unset(path, &|name| translator.borrow_mut().never_set(name))
            };
            // The options decide an abort only on the path as the script wrote it: a test of a
            // variable nothing sets (pkg-config's answer) is not theirs to settle.
            if !self.standard_abort(&settled, message, target) && analysis.option_aborts.contains(&at) {
                self.option_abort(path, message, target);
            }
        }
    }

    /// An abort that only the configure options decide (ppp's `--without-openssl` while
    /// `--disable-eaptls` and `--disable-peap` were not given): the build fails with `message`
    /// in the same combinations.  Each combination of the options' flags the condition holds in
    /// is a config_setting (`state.error_settings`) and an arm of one select() whose check
    /// cannot pass.  False for an abort over anything else (ppp's reads `with_openssl`, a
    /// variable its own macro computes), over a value option, over more options than are worth
    /// spelling out, or with a message the script's source does not spell.
    pub(crate) fn option_abort(&mut self, guard: &df::Cond, message: &str, target: &mut Target) -> bool {
        let Some(state) = self.project.as_mut() else {
            return false;
        };
        let names = df::option_names(guard);
        if names.is_empty() || names.len() > MAX_ABORT_OPTIONS || message.is_empty() {
            return false;
        }
        // The script's own error, spelled in its source.  One a macro writes for it
        // (PKG_CHECK_MODULES's "Package requirements (x) were not met") stops configure on a
        // test the path here does not carry.
        let own = self
            .sources
            .values()
            .any(|source| source.lines.iter().any(|line| line.contains(message)));
        if !own {
            return false;
        }
        let plain = names.iter().all(|name| {
            state.flags.get(name).is_some_and(|flag| !flag.takes_value)
                && state.flag_values.get(name).is_none_or(|values| values.is_empty())
        });
        if !plain {
            return false;
        }
        let mut refused: Vec<IndexMap<String, bool>> = Vec::new();
        for bits in 0..(1u32 << names.len()) {
            let mut cond = guard.clone();
            let mut setting: IndexMap<String, bool> = IndexMap::new();
            for (at, name) in names.iter().enumerate() {
                let on = (bits >> at) & 1 == 1;
                // The invocation a flag's state stands for, as `lower::flag_arms` reads it.
                let given = match (state.flags[name].default, on) {
                    (true, true) | (false, false) => None,
                    (true, false) => Some("no"),
                    (false, true) => Some("yes"),
                };
                cond = df::substitute_option(&cond, name, given);
                setting.insert(name.clone(), on);
            }
            if cond == df::Cond::TRUE {
                refused.push(setting);
            } else if cond != df::Cond::FALSE {
                return false; // something besides the options decides
            }
        }
        if refused.is_empty() {
            return false;
        }
        let number = state
            .error_settings
            .keys()
            .filter_map(|name| {
                name.strip_prefix(ERROR_SETTING_PREFIX)?
                    .split('_')
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
            .max()
            .unwrap_or(0)
            + 1;
        let family = format!(":{ERROR_SETTING_PREFIX}{number}");
        let check = Call::new("checks.AC_TRY_COMPILE")
            .kwarg("name", AttrValue::Str(format!("rccac_{ERROR_SETTING_PREFIX}{number}")))
            .kwarg("code", AttrValue::Str("#error \"configure stops here\"".to_string()))
            .kwarg("error", AttrValue::Str(message.to_string()));
        for (at, setting) in refused.into_iter().enumerate() {
            let name = format!("{ERROR_SETTING_PREFIX}{number}_{}", at + 1);
            target
                .arm(&format!(":{name}"), Some(&family))
                .push(CheckItem::Call(check.clone()));
            state.error_settings.insert(name, setting);
        }
        target.arm(DEFAULT_ARM, Some(&family));
        state
            .error_messages
            .insert(format!("{ERROR_SETTING_PREFIX}{number}"), message.to_string());
        true
    }

    /// `_m_AC_ARG_ENABLE`: a configure option, modeled in project mode only.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_ARG_ENABLE(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let name = self.tree[node].name.clone();
        let first = self.tree[node].args.first().cloned().unwrap_or_default();
        self.report.note(&format!(
            "{}: {name}([{first}]) is a configure option; modeled in project mode only",
            ctx.where_()
        ));
        Vec::new()
    }

    /// `_m_AC_ARG_WITH = _m_AC_ARG_ENABLE`.
    #[allow(non_snake_case)]
    pub(crate) fn m_AC_ARG_WITH(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        self.m_AC_ARG_ENABLE(node, ctx)
    }

    /// `_m_AM_CONDITIONAL`: an automake conditional, modeled in project mode only.
    #[allow(non_snake_case)]
    pub(crate) fn m_AM_CONDITIONAL(&mut self, node: NodeRef, ctx: &mut Ctx) -> Vec<CheckItem> {
        let first = self.tree[node].args.first().cloned().unwrap_or_default();
        self.report.note(&format!(
            "{}: AM_CONDITIONAL([{first}]) is an automake conditional; modeled in project mode only",
            ctx.where_()
        ));
        Vec::new()
    }
}

/// The most options an abort is spelled out over: one config_setting per refused combination.
const MAX_ABORT_OPTIONS: usize = 4;

/// The config_settings of the combinations configure refuses: `configure_error_<abort>_<n>`.
pub const ERROR_SETTING_PREFIX: &str = "configure_error_";

/// `node.args + ["", ...]`: the arguments padded with empty strings to at least `count`.
fn padded_args(args: &[String], count: usize) -> Vec<String> {
    let mut padded = args.to_vec();
    padded.extend(std::iter::repeat_n(String::new(), count));
    padded
}

/// `ctx.cache` as Python's truth test reads it: None and the empty string are no cache variable.
fn cache_var(ctx: &Ctx) -> Option<String> {
    ctx.cache.clone().filter(|cache| !cache.is_empty())
}

/// `node.program() or m4args.quadrigraphs(program)`.
fn expanded_program(tree: &Tree, node: NodeRef, program: &str) -> String {
    match node.program(tree).filter(|expanded| !expanded.is_empty()) {
        Some(expanded) => expanded,
        None => m4args::quadrigraphs(program),
    }
}

/// `str(call.kwargs["name"])`: the probe's name, always set by `probe`.
fn probe_name(call: &Call) -> String {
    match call.kw("name") {
        Some(AttrValue::Str(name)) => name.clone(),
        Some(AttrValue::Int(n)) => n.to_string(),
        other => panic!("a probe call carries its name: {other:?}"),
    }
}

/// Keep `own`'s copy of `call` (the item with its function and name) equal to `call`, as the
/// Python's one shared object is.
fn sync_alias(own: &mut [CheckItem], call: &Call) {
    for item in own.iter_mut() {
        if let CheckItem::Call(candidate) = item
            && candidate.fn_name == call.fn_name
            && candidate.kw("name") == call.kw("name")
        {
            *candidate = call.clone();
            return;
        }
    }
}

/// `_probe_action`'s alias replacement: `alias=` (not preceded by an identifier character or `$`)
/// becomes `cache=` when `alias` is an identifier other than the cache variable.
fn alias_to_cache(text: &str, alias: &str, cache: &str) -> String {
    if alias.is_empty() || alias == cache || !IDENT_RE.is_match(alias) {
        return text.to_string();
    }
    let pattern = format!("(?<![A-Za-z0-9_$]){}=", fancy_regex::escape(alias));
    let alias_re = FancyRegex::new(&pattern).expect("an escaped identifier is a valid pattern");
    alias_re.replace_all(text, format!("{cache}=").as_str()).into_owned()
}

/// What `EGREP_BLOCK_RE` finds in an AC_EGREP_CPP program.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EgrepBlocks {
    /// The number of `#if !defined X / token / #endif` blocks.
    count: usize,
    /// The macros of the blocks whose token is the pattern.
    macros: Vec<String>,
    /// The program with the blocks removed.
    rest: String,
}

/// The `#if !defined X / token / #endif` blocks of `program`, the macros of those whose token is
/// `pattern`, and the program without them.
fn egrep_blocks(program: &str, pattern: &str) -> EgrepBlocks {
    let mut count = 0;
    let mut macros = Vec::new();
    for captures in EGREP_BLOCK_RE.captures_iter(program) {
        count += 1;
        if &captures[2] == pattern {
            macros.push(captures[1].to_string());
        }
    }
    EgrepBlocks {
        count,
        macros,
        rest: EGREP_BLOCK_RE.replace_all(program, "").into_owned(),
    }
}

/// Python's `str.splitlines()`: split at every line boundary (`\n`, `\r`, `\r\n`, `\v`, `\f`,
/// `\x1c`-`\x1e`, `\x85`, U+2028, U+2029), the boundaries dropped, no empty last line.
fn splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                lines.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// `_standard_abort` over the target alone: an abort under `!ac_cv_std_<standard>` sets the
/// standard check's `error` (`message`, or `True` without one), adding the check when the target
/// has none.
fn standard_abort_in(guard: &df::Cond, message: &str, target: &mut Target) -> bool {
    let df::Cond::Not { cond } = guard else {
        return false;
    };
    let df::Cond::Truthy { name } = cond.as_ref() else {
        return false;
    };
    let Some(standard) = name.strip_prefix("ac_cv_std_") else {
        return false;
    };
    let error = if message.is_empty() {
        AttrValue::Bool(true)
    } else {
        AttrValue::Str(message.to_string())
    };
    let set_error = |items: &mut Vec<CheckItem>| -> bool {
        for item in items.iter_mut() {
            if let CheckItem::Call(call) = item
                && call.fn_name == "checks.AC_LANG_STANDARD"
                && call.args.first() == Some(&AttrValue::Str(standard.to_string()))
            {
                call.kwargs.insert("error".to_string(), error.clone());
                return true;
            }
        }
        false
    };
    if set_error(&mut target.checks) {
        return true;
    }
    for items in target.arm_lists_mut() {
        if set_error(items) {
            return true;
        }
    }
    target.checks.push(CheckItem::Call(
        Call::new("checks.AC_LANG_STANDARD")
            .arg(AttrValue::Str(standard.to_string()))
            .kwarg("error", error),
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alias_to_cache() {
        // nasm's PA_HAVE_FUNC: AS_VAR_PUSHDEF's alias stands for the cache variable.
        assert_eq!(
            alias_to_cache("pa_var=yes", "pa_var", "ac_cv_func_x"),
            "ac_cv_func_x=yes"
        );
        assert_eq!(alias_to_cache("x_pa_var=yes", "pa_var", "ac_cv_func_x"), "x_pa_var=yes");
        assert_eq!(alias_to_cache("$pa_var=yes", "pa_var", "ac_cv_func_x"), "$pa_var=yes");
        assert_eq!(alias_to_cache("a=yes", "a", "a"), "a=yes");
        assert_eq!(alias_to_cache("a=yes", "", "b"), "a=yes");
        assert_eq!(alias_to_cache("a-b=yes", "a-b", "c"), "a-b=yes");
    }

    #[test]
    fn test_egrep_blocks_gnulib_shape() {
        // gnulib's shape: one token line per `#if !defined X` block (the token appears iff some
        // macro is undefined); the blocks are matched whatever the spelling of the test.
        let program = "#include <stdio.h>\n#if !defined FOO\n  choke\n#endif\n#ifndef (BAR)\nchoke\n#endif\n";
        let blocks = egrep_blocks(program, "choke");
        assert_eq!(blocks.count, 2);
        assert_eq!(blocks.macros, vec!["FOO".to_string(), "BAR".to_string()]);
        assert!(!blocks.rest.contains("choke"));
        assert_eq!(
            splitlines(&blocks.rest)
                .iter()
                .map(|l| l.trim())
                .filter(|l| l.starts_with('#'))
                .collect::<Vec<_>>(),
            vec!["#include <stdio.h>"]
        );
        // Another pattern: the blocks are still blocks, none of them is the pattern's.
        let other = egrep_blocks(program, "me");
        assert_eq!(other.count, 2);
        assert!(other.macros.is_empty());
        // A two-word line is not a token line.
        assert_eq!(egrep_blocks("#if !defined FOO\nchoke me\n#endif\n", "choke").count, 0);
        assert_eq!(egrep_blocks("int x;", "x").count, 0);
    }

    #[test]
    fn test_splitlines() {
        assert_eq!(splitlines("a\nb\r\nc\rd\x0ce"), vec!["a", "b", "c", "d", "e"]);
        assert_eq!(splitlines("a\n"), vec!["a"]);
        assert_eq!(splitlines(""), Vec::<String>::new());
        assert_eq!(splitlines("\n\n"), vec!["", ""]);
    }

    #[test]
    fn test_padded_args() {
        assert_eq!(padded_args(&["x".to_string()], 3), vec!["x", "", "", ""]);
    }

    #[test]
    fn test_standard_abort_sets_error_on_the_standard_check() {
        let mut target = Target::new("t");
        target.checks.push(CheckItem::Call(
            Call::new("checks.AC_LANG_STANDARD").arg(AttrValue::Str("c99".to_string())),
        ));
        let guard = df::Cond::Not {
            cond: Box::new(df::Cond::truthy("ac_cv_std_c99")),
        };
        assert!(standard_abort_in(&guard, "need C99", &mut target));
        let CheckItem::Call(call) = &target.checks[0] else {
            panic!()
        };
        assert_eq!(call.kw("error"), Some(&AttrValue::Str("need C99".to_string())));
        // No check yet: one is added, `error = True` without a message.
        let mut empty = Target::new("u");
        assert!(standard_abort_in(&guard, "", &mut empty));
        let CheckItem::Call(call) = &empty.checks[0] else {
            panic!()
        };
        assert_eq!(call.fn_name, "checks.AC_LANG_STANDARD");
        assert_eq!(call.args, vec![AttrValue::Str("c99".to_string())]);
        assert_eq!(call.kw("error"), Some(&AttrValue::Bool(true)));
        // Any other abort is not a standard's.
        assert!(!standard_abort_in(&df::Cond::truthy("ac_cv_std_c99"), "x", &mut empty));
        let other = df::Cond::Not {
            cond: Box::new(df::Cond::truthy("ac_cv_func_x")),
        };
        assert!(!standard_abort_in(&other, "x", &mut empty));
        assert_eq!(empty.checks.len(), 1);
    }

    #[test]
    fn test_sync_alias_keeps_owns_copy_in_step() {
        let mut call = Call::new("checks.AC_TRY_LINK")
            .kwarg("name", AttrValue::Str("p".to_string()))
            .kwarg("define", AttrValue::Str("HAVE_P".to_string()));
        let mut own = vec![
            CheckItem::Call(call.clone()),
            CheckItem::Call(Call::new("checks.AC_DEFINE")),
        ];
        call.kwargs.shift_remove("define");
        sync_alias(&mut own, &call);
        assert_eq!(own[0], CheckItem::Call(call));
        assert_eq!(own[1], CheckItem::Call(Call::new("checks.AC_DEFINE")));
    }
}
