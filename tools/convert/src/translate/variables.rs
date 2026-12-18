//! Substituted and M4 variables of a body: program lists, condition validation, value options, variable requests and the lowering of decided assignments (translate.py lines 4058-4600).
//!
//! The lists a `guard` decision edits in place in the Python (`ctx.target.checks` and the
//! select arms) are addressed by a `ListKey` here, so that `self` and `ctx` stay free for the
//! decision calls between the edits.

use std::collections::BTreeSet;

use super::*;
use crate::install_dirs::expand_install_dirs;
use crate::ir::{family_of_labels, strings};
use crate::lower;
use crate::shparse as sh;

/// One of the check lists of a target: the unconditional checks or a `select()` arm.  What the
/// Python holds as a reference to the list itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ListKey {
    /// `target.checks`.
    Checks,
    /// `target.selects[family][label]`.
    Arm {
        /// The select's family.
        family: String,
        /// The arm's label.
        label: String,
    },
}

/// `[target.checks] + target.arm_lists`, as keys.
fn check_lists(target: &Target) -> Vec<ListKey> {
    let mut keys = vec![ListKey::Checks];
    for (family, arms) in &target.selects {
        for label in arms.keys() {
            keys.push(ListKey::Arm {
                family: family.clone(),
                label: label.clone(),
            });
        }
    }
    keys
}

/// The list a key names.
fn list_mut<'a>(target: &'a mut Target, key: &ListKey) -> &'a mut Vec<CheckItem> {
    match key {
        ListKey::Checks => &mut target.checks,
        ListKey::Arm { family, label } => target
            .selects
            .get_mut(family)
            .and_then(|arms| arms.get_mut(label))
            .expect("the arm was listed from the target's selects and arms are never removed"),
    }
}

/// Python's `list.remove(item)`: the first equal element goes.
fn remove_first_equal(items: &mut Vec<CheckItem>, item: &CheckItem) {
    let position = items
        .iter()
        .position(|other| other == item)
        .expect("list.remove(x): x not in list");
    items.remove(position);
}

/// `decision_checks`'s `split_fn`: a decision's condition on one select arm.
type SplitFn = Box<dyn Fn(&df::Cond, &str) -> df::Cond>;

/// A `str | int` literal as a call argument.
fn scalar_attr(value: &dec::Scalar) -> AttrValue {
    match value {
        dec::Scalar::Str(text) => AttrValue::Str(text.clone()),
        dec::Scalar::Int(number) => AttrValue::Int(*number),
    }
}

/// Python's `type(value).__name__` for a dataflow value.
fn value_type_name(value: &df::Value) -> &'static str {
    match value {
        df::Value::Lit { .. } => "Lit",
        df::Value::Probe { .. } => "Probe",
        df::Value::Ref { .. } => "Ref",
        df::Value::UnknownValue { .. } => "UnknownValue",
        df::Value::HostDir { .. } => "HostDir",
    }
}

/// `_validate_conditions_once`'s `unproducible`: whether no check of the target produces `name`.
#[allow(clippy::too_many_arguments)]
fn unproducible(
    name: &str,
    own: &IndexSet<String>,
    emitted: &IndexSet<String>,
    ctx_dropped: &IndexSet<String>,
    dropped_global: &IndexSet<String>,
    bound: &IndexSet<String>,
    assigned: &IndexSet<String>,
) -> bool {
    if own.contains(name) {
        return true;
    }
    if emitted.contains(name) {
        return false;
    }
    if ctx_dropped.contains(name) || dropped_global.contains(name) {
        return true;
    }
    if bound.contains(name) {
        return false;
    }
    if ENVIRONMENT_VARIABLES.contains(&name) {
        return true;
    }
    if name.contains("_cv_") {
        return false;
    }
    if assigned.contains(name) {
        return true;
    }
    !ALLCAPS_RE.is_match(name)
}

impl Translator {
    /// `df.substitute_unset(cond, self._never_set)`: the atoms over the variables nothing in the
    /// script sets, evaluated as empty.  `never_set` is asked once per variable the condition
    /// names, ahead of the substitution.
    fn substitute_never_set(&mut self, cond: &df::Cond) -> df::Cond {
        let mut never_set: IndexMap<String, bool> = IndexMap::new();
        for atom in df::atoms(cond) {
            if let df::Cond::Truthy { name } | df::Cond::Eq { name, .. } | df::Cond::Glob { name, .. } = atom
                && !never_set.contains_key(&name)
            {
                let unset = self.never_set(&name);
                never_set.insert(name, unset);
            }
        }
        df::substitute_unset(cond, &|name| never_set.get(name).copied().unwrap_or(false))
    }

    /// Emit the substituted/tracked variables the body assigns.
    pub(crate) fn variables(&mut self, ctx: &mut Ctx) -> Result<(), dec::DecisionError> {
        for var in ctx.analysis.order.clone() {
            if ctx.probe_vars.contains(&var) || ctx.defines.contains(&var) {
                continue;
            }
            if self.project.is_some()
                && STDC_INDICATOR_RE.is_match(&var)
                && ctx
                    .analysis
                    .decisions(&var)
                    .iter()
                    .any(|d| d.cond == df::Cond::TRUE && matches!(&d.value, df::Value::Lit { text } if text == "1"))
            {
                // gnulib-comp.m4's `GL_STDC_BIT_WIDTH=1`: a module indicator of stdbit.in.h,
                // assigned directly (no gl_MODULE_INDICATOR_SET_VARIABLE); gl_STDBIT_H substitutes it.
                let project = self.state();
                if !project.indicator_substs.contains(&var) {
                    project.indicator_substs.push(var.clone());
                }
                continue;
            }
            let explicit = ctx.explicit_substs.get(&var).cloned();
            if explicit.is_none() && !(ctx.auto_variables && ALLCAPS_RE.is_match(&var)) {
                continue; // a local temporary (or configure.ac boilerplate)
            }
            let (kind, mut comment) = if let Some(explicit) = &explicit {
                ("checks.AC_SUBST", explicit.clone())
            } else if var.starts_with("GL_GENERATE_") {
                // Consumed by other modules' shell (gl_CONDITIONAL_HEADER
                // substitutes it later, from gl_INIT): tracked, not substituted.
                (
                    "checks.M4_VARIABLE",
                    format!("{var}: shell variable of the m4 that other modules branch on"),
                )
            } else {
                (
                    "checks.AC_SUBST",
                    format!("{var} is assigned by the shell of the m4 (an AC_SUBST'd gnulib default)"),
                )
            };
            let mut decisions: Vec<df::Assignment> = ctx.analysis.decisions(&var).to_vec();
            if self.project.is_some() && explicit.is_some() && TARGET_LIST_RE.is_match(&var) {
                // `bin_PROGRAMS` computed by configure: the program list, not a subst.
                self.program_list(&var, &decisions, ctx);
                continue;
            }
            if self.project.is_some()
                && explicit.is_some()
                && let Some(words) = self.source_words(&var, ctx)
                && !words.is_empty()
            {
                // libpcap's PLATFORM_C_SRC / MODULE_C_SRC: a list of sources configure
                // computes, which the Makefile compiles; each file under its condition.
                self.state().subst_sources.insert(var.clone(), words);
                continue;
            }
            if !ctx.probe_vars.contains(&var) && decisions.iter().any(|d| df::mentions(&d.cond, &var)) {
                // `test -n "$X" || X=default`: X before the body assigns it is
                // the configure environment, which a Bazel build does not have.
                decisions = decisions
                    .iter()
                    .map(|d| df::Assignment {
                        cond: df::substitute_empty(&d.cond, &var),
                        value: d.value.clone(),
                        text: d.text.clone(),
                    })
                    .collect();
                comment.push_str(&format!(
                    "; {var} is unset before the m4 assigns it (no configure environment)"
                ));
            }
            let decisions: Vec<df::Assignment> = decisions
                .iter()
                .map(|d| df::Assignment {
                    cond: self.substitute_never_set(&d.cond),
                    value: d.value.clone(),
                    text: d.text.clone(),
                })
                .collect();
            if explicit.is_some()
                && self.project.is_some()
                && !decisions.is_empty()
                && decisions.iter().all(|d| d.cond == df::Cond::FALSE)
                && !ctx.analysis.program_literals.contains_key(&var)
            {
                // Assigned only where no configure run of this build goes (BIND's
                // ISC_PLATFORM_GSSAPIHEADER with `flag:gssapi` NEVER).  configure would substitute
                // whatever the variable held before, which is not known to be nothing: a
                // `variable:` decision in the file says, and without one the report does.
                if self.decisions.lookup(&format!("variable:{var}")).is_some() {
                    self.variable_request(
                        &var,
                        kind,
                        ctx,
                        &comment,
                        &format!("{var}: assigned only by shell this build never reaches"),
                        &decisions,
                        false,
                    )?;
                    continue;
                }
                self.report.note(&format!(
                    "{var}: assigned only by shell this build never reaches; not substituted (a `variable:{var}` \
                     decision gives it a value, \"\" for the empty string configure substitutes when nothing \
                     else sets it)"
                ));
            }
            self.decision_checks(&var, &decisions, ctx, kind, &comment, false)?;
        }
        for (var, comment) in ctx.explicit_substs.clone() {
            if !ctx.analysis.assigns.contains_key(&var)
                && !ctx.probe_vars.contains(&var)
                && ctx.analysis.inherited.contains_key(&var)
            {
                // Assigned only inside a macro the body expands (nasm's PA_ARG_ENABLED([pdf-compression],
                // ..., [PDFOPT='-nocompress']) assigns through PA_ARG_BOOL): the macro's assignments, under
                // the call's condition; a `variable:` decision in the file stands for them.
                let inherited: Vec<df::Assignment> = ctx.analysis.inherited[&var].clone();
                let decisions: Vec<df::Assignment> = inherited
                    .iter()
                    .map(|d| df::Assignment {
                        cond: self.substitute_never_set(&d.cond),
                        value: d.value.clone(),
                        text: d.text.clone(),
                    })
                    .collect();
                let inherited_comment = format!("{comment}; assigned in a macro the body expands");
                if self.decisions.lookup(&format!("variable:{var}")).is_some() {
                    self.variable_request(
                        &var,
                        "checks.AC_SUBST",
                        ctx,
                        &inherited_comment,
                        &format!("{var}: assigned in a macro the body expands"),
                        &decisions,
                        false,
                    )?;
                } else {
                    self.decision_checks(&var, &decisions, ctx, "checks.AC_SUBST", &inherited_comment, false)?;
                }
                continue;
            }
            if !ctx.analysis.assigns.contains_key(&var) && !ctx.probe_vars.contains(&var) {
                let decision = self.request(
                    &format!("variable:{var}"),
                    "variable",
                    ctx,
                    &format!("{comment}: {var} is never assigned in this body; its value is not known here"),
                    Some(&IndexMap::new()),
                    None,
                    Some(("AC_SUBST".to_string(), Some(var.clone()))),
                    None,
                )?;
                match decision {
                    Some(decision) if !decision.ignore() => {
                        self.apply_variable_decision(&var, "checks.AC_SUBST", &decision, ctx, &comment);
                    }
                    _ => {
                        ctx.dropped.insert(var.clone());
                    }
                }
            }
        }
        Ok(())
    }

    /// The programs configure puts in a substituted `*_PROGRAMS` variable, with their conditions.
    ///
    /// coreutils: ``bin_PROGRAMS=`for p in $optional_bin_progs; do echo src/"$p"'$(EXEEXT)'; done` `` lists
    /// the words of `optional_bin_progs`, which the body appends to (`gl_ADD_PROG`) unconditionally, under
    /// `if test $ac_cv_sys_posix_termios = yes`, or in a probe's action; `pkglibexec_PROGRAMS='src/libstdbuf.so'`
    /// under a `case` lists a literal.  A backtick other than that loop (`gl_REMOVE_PROG`) is not followed.
    pub(crate) fn program_list(&mut self, var: &str, decisions: &[df::Assignment], ctx: &mut Ctx) {
        let self_reference = Regex::new(&format!(r"\$\{{?{}\b", regex::escape(var)))
            .expect("an escaped variable name is a valid pattern");
        let mut entries: Vec<ListedProgram> = Vec::new();
        for assignment in decisions {
            let Some(value) = assignment_value(&assignment.text, var) else {
                continue;
            };
            if let Some(found) = FOR_LIST_RE.captures(&value) {
                entries.extend(self.list_words(&found[1], ctx, &assignment.cond, 0));
            } else if value.contains('$') || value.contains('`') {
                if !self_reference.is_match(&value) {
                    // X=`echo $X` normalizes whitespace
                    self.report.note(&format!(
                        "{var}: `{}` is not followed; the programs it names are unknown",
                        assignment.text.trim()
                    ));
                }
            } else {
                entries.extend(value.split_whitespace().map(|w| ListedProgram {
                    name: program_word(w),
                    cond: assignment.cond.clone(),
                    source: format!("{var}={value}"),
                }));
            }
        }
        let mut merged: IndexMap<String, ListedProgram> = IndexMap::new();
        for entry in entries {
            if entry.cond == df::Cond::FALSE || entry.name.is_empty() {
                continue;
            }
            let value = match merged.get(&entry.name) {
                None => entry,
                Some(seen) => ListedProgram {
                    name: entry.name.clone(),
                    cond: df::disj([seen.cond.clone(), entry.cond]),
                    source: seen.source.clone(),
                },
            };
            merged.insert(value.name.clone(), value);
        }
        self.state()
            .program_lists
            .insert(var.to_string(), merged.into_values().collect());
    }

    /// `(file, condition)` for a substituted variable whose every literal assignment or append is
    /// a list of source or object files; None for any other variable.
    pub(crate) fn source_words(&mut self, var: &str, ctx: &mut Ctx) -> Option<Vec<(String, df::Cond)>> {
        let mut out: Vec<(String, df::Cond)> = Vec::new();
        let decisions = ctx.analysis.decisions(var);
        if decisions.is_empty() {
            return None;
        }
        for assignment in decisions {
            let value = assignment_value(&assignment.text, var)?;
            let rest = without_self_reference(&value, var);
            if rest.contains('$') || rest.contains('`') {
                return None;
            }
            let cond = df::substitute_empty(&assignment.cond, var);
            for word in rest.split_whitespace() {
                if ![".c", ".cc", ".cpp", ".cxx", ".o", ".lo"]
                    .iter()
                    .any(|ext| word.ends_with(ext))
                {
                    return None;
                }
                out.push((word.to_string(), cond.clone()));
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    /// The words the body and the probe actions put in shell list `listvar`, each under its condition
    /// (the list's own emptiness test in `gl_ADD_PROG` substituted away).
    pub(crate) fn list_words(
        &mut self,
        listvar: &str,
        ctx: &mut Ctx,
        outer: &df::Cond,
        depth: i64,
    ) -> Vec<ListedProgram> {
        let mut out: Vec<ListedProgram> = Vec::new();
        let decisions: Vec<df::Assignment> = ctx.analysis.decisions(listvar).to_vec();
        for assignment in &decisions {
            let Some(value) = assignment_value(&assignment.text, listvar) else {
                continue;
            };
            let cond = df::conj([outer.clone(), df::substitute_empty(&assignment.cond, listvar)]);
            if cond == df::Cond::FALSE {
                continue;
            }
            if let Some(found) = FOR_LIST_RE.captures(&value)
                && &found[1] != listvar
                && depth < 3
            {
                out.extend(self.list_words(&found[1], ctx, &cond, depth + 1));
                continue;
            }
            let rest = without_self_reference(&value, listvar);
            if rest.contains('$') || rest.contains('`') {
                continue; // gl_REMOVE_PROG's filter, or another computed value
            }
            out.extend(rest.split_whitespace().map(|w| ListedProgram {
                name: program_word(w),
                cond: cond.clone(),
                source: assignment.text.trim().to_string(),
            }));
        }
        let appends: Vec<(String, df::Cond, String)> = self
            .state()
            .shell_list_appends
            .get(listvar)
            .cloned()
            .unwrap_or_default();
        for (word, cond, where_) in appends {
            out.push(ListedProgram {
                name: program_word(&word),
                cond: df::conj([outer.clone(), cond]),
                source: where_,
            });
        }
        out
    }

    /// Checks whose `requires` / `condition` name a variable no check
    /// produces are turned into guard decisions.
    ///
    /// A name is known to be unproducible when it is a shell variable of the
    /// configure environment (`cross_compiling`, `CXX`, lower-case temporaries
    /// that are not cache variables) or one this body assigns without the
    /// assignment having become a check.  ALLCAPS and `*_cv_*` names the body
    /// never assigns are left alone: they come from dependencies.
    pub(crate) fn validate_conditions(&mut self, ctx: &mut Ctx) {
        // `subst:X: IGNORE`: a substitution a dependency already provides
        // (configure.ac's `X=0; AC_SUBST([X])` default next to the gnulib module that sets X),
        // or one a decision's own checks produce instead (mpc's MPC_HAVE_COMPLEX_H, substituted
        // in three branches upstream and by one conditional AC_SUBST here).  The decisions
        // file's calls stay: it is the translated ones that go.
        for key in check_lists(&ctx.target) {
            let snapshot = list_mut(&mut ctx.target, &key).clone();
            for item in &snapshot {
                if let CheckItem::Call(call) = item
                    && call.fn_name == "checks.AC_SUBST"
                    && !call.args.is_empty()
                    && !call.from_decision
                    && let AttrValue::Str(name) = &call.args[0]
                    && self.dropped_by_decision("subst", name)
                {
                    remove_first_equal(list_mut(&mut ctx.target, &key), item);
                }
            }
        }
        let bound: IndexSet<String> = ctx.probe_vars.union(&ctx.defines).cloned().collect();
        let assigned: IndexSet<String> = ctx.analysis.assigns.keys().cloned().collect();
        // Dropping a check can leave the checks conditional on its result
        // dangling in turn, so this runs to a fixpoint.
        while self.validate_conditions_once(ctx, &bound, &assigned) {}
    }

    /// One pass of `validate_conditions`: a check whose `requires` / `condition` names
    /// something no check of the target produces (the configure environment, a dropped probe, an
    /// assignment the converter did not translate) is removed and becomes a `guard` decision:
    /// ALWAYS strips the condition, NEVER drops the check, a requires list or a select replaces
    /// it. Returns whether anything was dropped, so the caller iterates to a fixpoint.
    pub(crate) fn validate_conditions_once(
        &mut self,
        ctx: &mut Ctx,
        bound: &IndexSet<String>,
        assigned: &IndexSet<String>,
    ) -> bool {
        // What the target's checks produce: a probe bound to a cache variable
        // counts only once it is placed (a guard decision may have dropped it).
        let mut emitted: IndexSet<String> = IndexSet::new();
        let lists = check_lists(&ctx.target);
        for key in &lists {
            for item in list_mut(&mut ctx.target, key).iter() {
                if let CheckItem::Call(call) = item {
                    emitted.extend(provided_names(call));
                }
            }
        }
        let mut dropped_any = false;

        for key in &lists {
            let snapshot = list_mut(&mut ctx.target, key).clone();
            for item in &snapshot {
                let CheckItem::Call(call) = item else {
                    continue;
                };
                let own = provided_names(call);
                let requires = strings(call.kwargs.get("requires")).unwrap_or_else(|e| panic!("{e}"));
                let condition: Option<String> = match call.kwargs.get("condition") {
                    Some(AttrValue::Str(text)) => Some(text.clone()),
                    _ => None,
                };
                let mut dangling: BTreeSet<String> = BTreeSet::new();
                for expr in requires.iter().chain(condition.iter().filter(|c| !c.is_empty())) {
                    for name in condition_names(expr) {
                        if unproducible(
                            &name,
                            &own,
                            &emitted,
                            &ctx.dropped,
                            &self.dropped_global,
                            bound,
                            assigned,
                        ) {
                            dangling.insert(name);
                        }
                    }
                }
                let dangling: Vec<String> = dangling.into_iter().collect();
                if dangling.is_empty() {
                    continue;
                }
                remove_first_equal(list_mut(&mut ctx.target, key), item);
                let kept: Vec<String> = requires
                    .iter()
                    .filter(|r| !condition_names(r).iter().any(|n| dangling.contains(n)))
                    .cloned()
                    .collect();
                let context: IndexMap<String, dec::ContextValue> = IndexMap::from([
                    ("requires".to_string(), dec::ContextValue::from(requires.clone())),
                    ("condition".to_string(), dec::ContextValue::from(condition.clone())),
                    ("unresolved".to_string(), dec::ContextValue::from(dangling.clone())),
                ]);
                let decision = self.request_or_defer(
                    &format!("guard:{}:{}", ctx.target.name, check_key(call)),
                    "guard",
                    ctx,
                    &format!(
                        "{} is conditional on {}, which no check produces \
                         (a variable of the configure environment, or an assignment the converter did not \
                         translate; a `variable:<name>` decision gives such a variable its word)",
                        check_key(call),
                        dangling.join(", ")
                    ),
                    Some(&context),
                    None,
                    None,
                    None,
                );
                let decision = match decision {
                    Some(decision) if !decision.never() => decision,
                    _ => {
                        self.drop(std::slice::from_ref(call), ctx);
                        dropped_any = true;
                        continue;
                    }
                };
                let mut stripped = clone(call);
                stripped.kwargs.shift_remove("requires");
                if !kept.is_empty() {
                    stripped.kwargs.insert("requires".to_string(), AttrValue::from(kept));
                }
                if let Some(condition) = &condition
                    && condition_names(condition).iter().any(|n| dangling.contains(n))
                {
                    // `condition = / if_true = / if_false =`: ALWAYS picks the
                    // true branch; an explicit requires list keeps the condition.
                    stripped.kwargs.shift_remove("condition");
                    let if_true = stripped.kwargs.shift_remove("if_true");
                    stripped.kwargs.shift_remove("if_false");
                    if let Some(requires) = &decision.requires {
                        stripped
                            .kwargs
                            .insert("condition".to_string(), AttrValue::from(requires.join(" && ")));
                        stripped.kwargs.insert("if_true".to_string(), AttrValue::from(if_true));
                        stripped.kwargs.insert(
                            "if_false".to_string(),
                            call.kwargs.get("if_false").cloned().unwrap_or(AttrValue::None),
                        );
                        list_mut(&mut ctx.target, key).push(CheckItem::Call(stripped));
                        continue;
                    }
                    stripped.args.truncate(1);
                    if let Some(if_true) = if_true
                        && !if_true.is_none()
                    {
                        stripped.args.push(if_true);
                    }
                }
                if decision.always() {
                    stripped.comments.push(format!(
                        "{}: condition dropped (decisions file: ALWAYS)",
                        dangling.join(", ")
                    ));
                    list_mut(&mut ctx.target, key).push(CheckItem::Call(stripped));
                    continue;
                }
                // The Python passes `items` as the destination.  A decision with arms places
                // the checks through `ctx.target.arm` and never reads the destination, so the
                // list stays in the target for it (a new arm is seeded from the default arm);
                // otherwise the destination alone is touched, and the list is lent out.
                match key {
                    ListKey::Checks => self.apply_guard_decision(&[stripped], &decision, ctx, None),
                    ListKey::Arm { .. } if decision.arms.is_some() => {
                        self.apply_guard_decision(&[stripped], &decision, ctx, None)
                    }
                    ListKey::Arm { .. } => {
                        let mut items = std::mem::take(list_mut(&mut ctx.target, key));
                        self.apply_guard_decision(&[stripped], &decision, ctx, Some(walk::Dest::from(&mut items)));
                        *list_mut(&mut ctx.target, key) = items;
                    }
                }
            }
        }
        dropped_any
    }

    /// `AC_SUBST([PPPD_PLUGIN_DIR], ["$PPPD_PLUGIN_DIR"])`, the two-argument form naming a
    /// variable that takes a configure option's value: the same template variable as the
    /// one-argument form gets from the variables pass, and no decision.
    pub(crate) fn subst_from_value_option(&mut self, var: &str, value: &str, ctx: &mut Ctx) -> bool {
        let Some(found) = VAR_REF_RE.captures(value.trim()) else {
            return false;
        };
        let decisions = ctx.analysis.decisions(&found[1]).to_vec();
        !decisions.is_empty() && self.value_option(var, &last_wins(&decisions, |d| &d.cond))
    }

    /// A substituted variable that takes a configure option's value: ppp's
    /// `AS_IF([test -n "$with_runtime_dir"], [PPPD_RUNTIME_DIR="$with_runtime_dir"],
    /// [PPPD_RUNTIME_DIR="${runstatedir}/pppd"])`.  No check expresses "the value the user
    /// gave", and a `variable:` decision could only pin a constant, which is how a published ppp
    /// hard-coded `/run/pppd`.  The option becomes a `string_flag` with configure's default,
    /// and the variable a `build_settings` entry of the main target, published as a make
    /// variable; the Makefile's `-DPPPD_RUNTIME_DIR` follows through it.  True when handled so.
    pub(crate) fn value_option(&mut self, var: &str, decisions: &[df::Assignment]) -> bool {
        let Some((flag, absent)) = value_option_parts(decisions) else {
            return false;
        };
        let tarname = self.tarname.clone().unwrap_or_default();
        let state = self.state();
        if !state.flags.contains_key(&flag) {
            return false;
        }
        if state.flags[&flag].value_default.is_empty() {
            let text = match absent.last().map(|d| &d.value) {
                Some(df::Value::Lit { text } | df::Value::UnknownValue { text }) => text.clone(),
                _ => String::new(),
            };
            let mut init: Vec<String> = state.init_args.clone().unwrap_or_default();
            init.extend(["", "", "", ""].map(str::to_string));
            let mut substs: IndexMap<String, String> = state.literal_substs.clone();
            substs.insert("PACKAGE_NAME".to_string(), init[0].clone());
            substs.insert("VERSION".to_string(), init[1].clone());
            substs.insert("PACKAGE_VERSION".to_string(), init[1].clone());
            substs.insert("PACKAGE".to_string(), tarname.clone());
            substs.insert("PACKAGE_TARNAME".to_string(), tarname.clone());
            state.flags[&flag].value_default = expand_install_dirs(&sh::unquote_word(&text), Some(&substs));
        }
        let info = &mut state.flags[&flag];
        info.takes_value = true;
        let option = format!(
            "--{}-{}",
            if info.macro_ == "AC_ARG_WITH" { "with" } else { "enable" },
            info.option
        );
        let value_default = info.value_default.clone();
        state.template_vars.insert(var.to_string(), flag.clone());
        self.report.note(&format!(
            "{var}: takes {option}=VALUE: the string_flag `{flag}` (default `{value_default}`), a \
             build setting of the main target; a Makefile's -D{var} reads it as $({var})"
        ));
        true
    }

    /// Ask for a `variable:` decision about `var`, with its assignments as context, and apply
    /// the answer. IGNORE or no answer records the variable as dropped, so conditions over it
    /// become decisions too; ACCEPT_PARTIAL is only valid where the caller allows it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn variable_request(
        &mut self,
        var: &str,
        kind: &str,
        ctx: &mut Ctx,
        comment: &str,
        summary: &str,
        decisions: &[df::Assignment],
        allow_partial: bool,
    ) -> Result<Option<dec::Decision>, dec::DecisionError> {
        let assignments: Vec<String> = decisions
            .iter()
            .map(|d| {
                let mut line = format!("{}  when {}", d.text, self.describe_cond(&d.cond));
                if !matches!(d.value, df::Value::Lit { .. }) {
                    line.push_str(&format!("  [value not a literal: {}]", value_type_name(&d.value)));
                }
                let lowered = lower::expression(&d.cond);
                if !lowered.ok() {
                    line.push_str(&format!(
                        "  [condition not expressible: {}]",
                        lowered.unknown.as_deref().unwrap_or("None")
                    ));
                }
                line
            })
            .collect();
        let context: IndexMap<String, dec::ContextValue> =
            IndexMap::from([("assignments".to_string(), dec::ContextValue::from(assignments))]);
        let shell: Vec<String> = decisions.iter().map(|d| d.text.clone()).collect();
        let decision = self.request(
            &format!("variable:{var}"),
            "variable",
            ctx,
            summary,
            Some(&context),
            None,
            None,
            Some(&shell),
        )?;
        if let Some(decision) = &decision
            && decision.accept_partial()
        {
            if !allow_partial {
                return Err(dec::DecisionError::Malformed(format!(
                    "variable:{var}: ACCEPT_PARTIAL applies only to a partially followed variable"
                )));
            }
            return Ok(Some(decision.clone()));
        }
        match &decision {
            Some(decision) if !decision.ignore() => self.apply_variable_decision(var, kind, decision, ctx, comment),
            _ => {
                ctx.dropped.insert(var.to_string()); // nothing produces it: conditions over it are decisions too
            }
        }
        Ok(decision)
    }

    /// Lower a variable's decision list to one check per select() arm.
    pub(crate) fn decision_checks(
        &mut self,
        var: &str,
        decisions: &[df::Assignment],
        ctx: &mut Ctx,
        kind: &str,
        comment: &str,
        guess: bool,
    ) -> Result<(), dec::DecisionError> {
        // On the platforms a Bazel build has: an assignment only another host reaches is not made.
        let known: Vec<df::Assignment> = decisions
            .iter()
            .map(|d| df::Assignment {
                cond: lower::on_known_hosts(&d.cond),
                value: d.value.clone(),
                text: d.text.clone(),
            })
            .filter(|d| d.cond != df::Cond::FALSE || decisions.len() == 1)
            .collect();
        if known.is_empty()
            && decisions.len() > 1
            && !df::flag_atoms(&df::disj(decisions.iter().map(|d| d.cond.clone()))).is_empty()
        {
            // Every assignment sits on a host no Bazel platform is, under an option besides
            // (tcpdump's `V_CCOPT="$V_CCOPT -arch i386 -arch ppc"` on `darwin9.*` unless
            // `--disable-universal`): nothing assigns it here, and the option decides nothing.
            self.report.note(&format!(
                "{var}: assigned only on hosts no Bazel platform matches ({}); left as the script had it before",
                lower::unmatched_patterns(&df::disj(decisions.iter().map(|d| d.cond.clone()))).join(", ")
            ));
            return Ok(());
        }
        let decisions: &[df::Assignment] = if known.is_empty() { decisions } else { &known };
        let mut decisions = last_wins(decisions, |d| &d.cond);
        // The raw disjunction: `disj` folds `GCC && !GCC` to TRUE, which would hide the
        // dimension (compiler, platform, option) the arms are split on.
        let whole = if decisions.len() > 1 {
            df::Cond::Or {
                conds: decisions.iter().map(|d| d.cond.clone()).collect(),
            }
        } else {
            decisions.first().map(|d| d.cond.clone()).unwrap_or(df::Cond::FALSE)
        };
        let has_flag = !df::flag_atoms(&whole).is_empty();
        let mut labels: Vec<String> = vec![lower::DEFAULT_ARM.to_string()];
        let mut split_fn: Option<SplitFn> = None;

        if has_flag && kind == "checks.AC_SUBST" && self.value_option(var, &decisions) {
            return Ok(());
        }
        if has_flag {
            let conds: Vec<df::Cond> = decisions.iter().map(|d| d.cond.clone()).collect();
            let arms = self
                .project
                .as_mut()
                .and_then(|project| lower::flag_arms(&whole, project, &conds));
            let Some(arms) = arms else {
                self.variable_request(
                    var,
                    kind,
                    ctx,
                    comment,
                    &format!("{var}: assignments depend on configure options in a way select() cannot express"),
                    &decisions,
                    false,
                )?;
                return Ok(());
            };
            let names = df::option_names(&whole);
            let [flag] = names.as_slice() else {
                panic!("too many values to unpack (expected 1)");
            };
            let flag = flag.clone();
            if arms.keys().map(String::as_str).eq([lower::DEFAULT_ARM]) {
                // The invocations agree: plain checks, the conditions read as for the option
                // not given.
                decisions = decisions
                    .iter()
                    .map(|d| df::Assignment {
                        cond: df::substitute_option(&d.cond, &flag, None),
                        value: d.value.clone(),
                        text: d.text.clone(),
                    })
                    .collect();
            } else {
                labels = arms.keys().cloned().collect();
                let settings = self.state_ref().option_settings.clone();
                // The invocation each arm stands for, as `flag_arms` split them: for an option on
                // by default the enabled arm is the option not given and the default arm
                // `--disable-x` (readline's `opt_bracketed_paste_default=$enableval`).
                let on_by_default = self
                    .project
                    .as_ref()
                    .is_some_and(|project| lower::OptionTable::default(project, &flag));
                split_fn = Some(Box::new(move |cond: &df::Cond, label: &str| {
                    if label == lower::DEFAULT_ARM {
                        df::substitute_option(cond, &flag, on_by_default.then_some("no"))
                    } else {
                        let (_, value) = settings.get(label).unwrap_or_else(|| panic!("KeyError: {label:?}"));
                        let given = (!(on_by_default && value == "yes")).then_some(value.as_str());
                        df::substitute_option(cond, &flag, given)
                    }
                }));
            }
        } else if lower::platform_atoms(&whole) {
            let (arms, reason) = self.arms(&whole);
            let Some(arms) = arms else {
                self.variable_request(var, kind, ctx, comment, &format!("{var}: {reason}"), &decisions, false)?;
                return Ok(());
            };
            labels = arms.keys().cloned().collect();
            if labels == [lower::DEFAULT_ARM] {
                // The patterns matched no modeled platform: one plain check.
                decisions = decisions
                    .iter()
                    .map(|d| df::Assignment {
                        cond: lower::default_residual(&d.cond),
                        value: d.value.clone(),
                        text: d.text.clone(),
                    })
                    .collect();
            } else {
                let family = family_of_labels(labels.iter().map(String::as_str));
                split_fn = Some(Box::new(move |cond: &df::Cond, label: &str| {
                    if label == lower::DEFAULT_ARM {
                        lower::default_residual(cond)
                    } else {
                        lower::residual(&family, label, cond)
                    }
                }));
            }
        }
        let split = split_fn.is_some();
        let family = family_of_labels(labels.iter().map(String::as_str));
        for label in &labels {
            let mut arm_decisions: Vec<(df::Cond, df::Assignment)> = Vec::new();
            for decision in &decisions {
                let cond = match &split_fn {
                    Some(split_fn) => split_fn(&decision.cond, label),
                    None => decision.cond.clone(),
                };
                if cond == df::Cond::FALSE {
                    continue;
                }
                arm_decisions.push((cond, decision.clone()));
            }
            if split {
                // The arm is opened here, as the Python takes `dest` before lowering.
                ctx.target.arm(label, Some(&family));
            }
            let (check, dropped) = self.lower_decisions(var, &arm_decisions, kind, guess);
            let Some(mut check) = check else {
                if !arm_decisions.is_empty() {
                    let assignments: Vec<df::Assignment> = arm_decisions.iter().map(|(_, d)| d.clone()).collect();
                    self.variable_request(
                        var,
                        kind,
                        ctx,
                        comment,
                        &format!("{var}: the assignments cannot be expressed as one check"),
                        &assignments,
                        false,
                    )?;
                }
                continue;
            };
            if !dropped.is_empty() {
                let assignments: Vec<df::Assignment> = arm_decisions.iter().map(|(_, d)| d.clone()).collect();
                let decided = self.variable_request(
                    var,
                    kind,
                    ctx,
                    comment,
                    &format!("{var}: some assignments have conditions that cannot be expressed"),
                    &assignments,
                    true,
                )?;
                match decided {
                    Some(decided) if decided.accept_partial() => {}
                    _ => continue,
                }
                check.comments.push(format!(
                    "partial: `{}` when {} is not expressed (accepted in the decisions file)",
                    dropped[0].1.text,
                    self.describe_cond(&dropped[0].0)
                ));
            }
            check.comments.insert(0, comment.to_string());
            let dest = if split {
                ctx.target.arm(label, Some(&family))
            } else {
                &mut ctx.target.checks
            };
            append_unique(dest, check);
        }
        if split {
            ctx.target.arm(lower::DEFAULT_ARM, Some(&family));
        }
        Ok(())
    }

    /// One check for a decision list; also the assignments it had to drop.
    ///
    /// Last assignment wins.  Supported shapes: an unconditional final value;
    /// one value under one or more (expressible) conditions, with or without
    /// an unconditional initial value; two values under complementary
    /// conditions.  Conditions that cannot be expressed are dropped and
    /// reported so the check stays right where it applies.
    pub(crate) fn lower_decisions(
        &mut self,
        var: &str,
        arm_decisions: &[(df::Cond, df::Assignment)],
        kind: &str,
        guess: bool,
    ) -> (Option<Call>, Vec<(df::Cond, df::Assignment)>) {
        let arm_decisions = last_wins(arm_decisions, |pair| &pair.0);
        let mut values: Vec<(df::Cond, dec::Scalar, df::Assignment)> = Vec::new();
        for (cond, decision) in arm_decisions {
            let value = if guess {
                lower::guess_value(&decision.value)
            } else {
                None
            };
            if guess {
                if let Some(value) = value {
                    values.push((cond, dec::Scalar::Int(if value == "yes" { 1 } else { 0 }), decision));
                } else if let df::Value::Lit { text } = &decision.value {
                    values.push((cond, literal(text), decision)); // `present` / `missing`
                } else {
                    return (None, Vec::new());
                }
            } else if let df::Value::Lit { text } = &decision.value {
                values.push((cond, literal(text), decision));
            } else {
                return (None, Vec::new());
            }
        }
        let Some(last) = values.last() else {
            return (None, Vec::new());
        };
        if last.0 == df::Cond::TRUE {
            return (Some(Call::new(kind).arg(var).arg(scalar_attr(&last.1))), Vec::new());
        }
        // Every branch assigns the same value: whether a condition holds
        // changes nothing once an unconditional assignment exists.
        if values.iter().all(|(_, v, _)| *v == values[0].1) && values.iter().any(|(c, _, _)| *c == df::Cond::TRUE) {
            return (
                Some(Call::new(kind).arg(var).arg(scalar_attr(&values[0].1))),
                Vec::new(),
            );
        }
        let unconditional: Vec<&dec::Scalar> = values
            .iter()
            .filter(|(c, _, _)| *c == df::Cond::TRUE)
            .map(|(_, v, _)| v)
            .collect();
        let conditional: Vec<&(df::Cond, dec::Scalar, df::Assignment)> =
            values.iter().filter(|(c, _, _)| *c != df::Cond::TRUE).collect();
        let default: Option<&dec::Scalar> = unconditional.last().copied();
        let mut distinct: Vec<&dec::Scalar> = Vec::new();
        for (_, v, _) in &conditional {
            if !distinct.contains(&v) {
                distinct.push(v);
            }
        }
        if distinct.len() == 2 && default.is_none() {
            let (first, second) = (distinct[0], distinct[1]);
            let cond_first = df::disj(
                conditional
                    .iter()
                    .filter(|(_, v, _)| v == first)
                    .map(|(c, _, _)| c.clone()),
            );
            let cond_second = df::disj(
                conditional
                    .iter()
                    .filter(|(_, v, _)| v == second)
                    .map(|(c, _, _)| c.clone()),
            );
            if lower::expression(&cond_first).ok()
                && lower::equivalent(&cond_second, &df::neg(cond_first.clone()))
                && let Some(expr) = lower::expression(&cond_first).expr
            {
                return (
                    Some(
                        Call::new(kind)
                            .arg(var)
                            .kwarg("condition", expr)
                            .kwarg("if_true", scalar_attr(first))
                            .kwarg("if_false", scalar_attr(second)),
                    ),
                    Vec::new(),
                );
            }
        }
        if distinct.len() != 1 {
            return (None, Vec::new());
        }
        let single = distinct[0];
        let kept: Vec<&(df::Cond, dec::Scalar, df::Assignment)> = conditional
            .iter()
            .copied()
            .filter(|(c, _, _)| lower::expression(c).ok())
            .collect();
        let dropped: Vec<(df::Cond, df::Assignment)> = conditional
            .iter()
            .filter(|(c, _, _)| !lower::expression(c).ok())
            .map(|(c, _, d)| (c.clone(), d.clone()))
            .collect();
        if kept.is_empty() {
            return (None, Vec::new());
        }
        let cond = df::disj(kept.iter().map(|(c, _, _)| c.clone()));
        let Some(expr) = lower::expression(&cond).expr else {
            return (Some(Call::new(kind).arg(var).arg(scalar_attr(single))), dropped);
        };
        match default {
            None => (
                Some(
                    Call::new(kind)
                        .arg(var)
                        .arg(scalar_attr(single))
                        .kwarg("requires", vec![expr]),
                ),
                dropped,
            ),
            Some(default) => (
                Some(
                    Call::new(kind)
                        .arg(var)
                        .kwarg("condition", expr)
                        .kwarg("if_true", scalar_attr(single))
                        .kwarg("if_false", scalar_attr(default)),
                ),
                dropped,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markers;

    /// A translator over an empty expansion in project mode, as the Python
    /// `Translator(markers.parse(""), index=None, selected_files=set(), m4_sources={}, options=Options(),
    /// project=ProjectState())`; built directly, as the constructor's helpers are stubs here.
    fn translator() -> Translator {
        Translator {
            tree: markers::parse("").unwrap(),
            index: None,
            selected: IndexSet::new(),
            selected_names: IndexSet::new(),
            sources: IndexMap::new(),
            analysis_target: String::new(),
            analysis_guard: df::Cond::TRUE,
            host_headers_found: IndexSet::new(),
            options: Options::default(),
            project: Some(<ProjectState as Default>::default()),
            decisions: Decisions::default(),
            anonymous_names: IndexMap::new(),
            pkg_verdicts: IndexMap::new(),
            anonymous_locs: IndexMap::new(),
            report: Report::default(),
            defun_files: IndexMap::new(),
            packages: IndexMap::new(),
            translated: IndexMap::new(),
            undefined_macros: IndexMap::new(),
            tarname: None,
            dropped_global: IndexSet::new(),
            toolchain_vars: IndexSet::new(),
            assigners: None,
            cache_vars_set: IndexSet::new(),
            decision_error: None,
        }
    }

    fn ctx(assigns: &[(&str, Vec<df::Assignment>)]) -> Ctx {
        let mut analysis = df::Analysis::default();
        for (var, assignments) in assigns {
            analysis.order.push(var.to_string());
            analysis.assigns.insert(var.to_string(), assignments.clone());
        }
        Ctx::new(Target::new("t"), "", vec!["c".to_string()], analysis)
    }

    fn assign(cond: df::Cond, value: df::Value, text: &str) -> df::Assignment {
        df::Assignment {
            cond,
            value,
            text: text.to_string(),
        }
    }

    fn lit(text: &str) -> df::Value {
        df::Value::lit(text)
    }

    fn unknown(text: &str) -> df::Value {
        df::Value::unknown(text)
    }

    fn eq(name: &str, value: &str) -> df::Cond {
        df::Cond::eq(name, value)
    }

    fn arms(pairs: &[(df::Cond, &str, &str)]) -> Vec<(df::Cond, df::Assignment)> {
        pairs
            .iter()
            .map(|(c, v, t)| (c.clone(), assign(c.clone(), lit(v), t)))
            .collect()
    }

    fn lower(arms: &[(df::Cond, df::Assignment)], guess: bool) -> (Option<Call>, Vec<(df::Cond, df::Assignment)>) {
        let kind = if guess { "checks.M4_VARIABLE" } else { "checks.AC_SUBST" };
        translator().lower_decisions("X", arms, kind, guess)
    }

    #[test]
    fn test_lower_decisions_unconditional_last() {
        let (check, dropped) = lower(&arms(&[(df::Cond::TRUE, "1", "X=1")]), false);
        assert_eq!(check, Some(Call::new("checks.AC_SUBST").arg("X").arg(1)));
        assert!(dropped.is_empty());
    }

    #[test]
    fn test_lower_decisions_same_value_everywhere() {
        let (check, _) = lower(
            &arms(&[(df::Cond::TRUE, "yes", "X=yes"), (eq("ac_cv_a", "yes"), "yes", "X=yes")]),
            false,
        );
        assert_eq!(check, Some(Call::new("checks.AC_SUBST").arg("X").arg("yes")));
    }

    #[test]
    fn test_lower_decisions_complementary() {
        let (check, _) = lower(
            &arms(&[
                (eq("ac_cv_a", "yes"), "1", "X=1"),
                (df::neg(eq("ac_cv_a", "yes")), "0", "X=0"),
            ]),
            false,
        );
        assert_eq!(
            check,
            Some(
                Call::new("checks.AC_SUBST")
                    .arg("X")
                    .kwarg("condition", "ac_cv_a")
                    .kwarg("if_true", 1)
                    .kwarg("if_false", 0)
            )
        );
    }

    #[test]
    fn test_lower_decisions_requires() {
        let (check, _) = lower(&arms(&[(eq("ac_cv_a", "yes"), "-lfoo", "X=-lfoo")]), false);
        assert_eq!(
            check,
            Some(
                Call::new("checks.AC_SUBST")
                    .arg("X")
                    .arg("-lfoo")
                    .kwarg("requires", vec!["ac_cv_a"])
            )
        );
    }

    #[test]
    fn test_lower_decisions_default_and_condition() {
        let (check, _) = lower(
            &arms(&[(df::Cond::TRUE, "no", "X=no"), (eq("ac_cv_a", "yes"), "yes", "X=yes")]),
            false,
        );
        assert_eq!(
            check,
            Some(
                Call::new("checks.AC_SUBST")
                    .arg("X")
                    .kwarg("condition", "ac_cv_a")
                    .kwarg("if_true", "yes")
                    .kwarg("if_false", "no")
            )
        );
    }

    #[test]
    fn test_lower_decisions_drops_inexpressible_conditions() {
        let (check, dropped) = lower(
            &arms(&[
                (eq("ac_cv_a", "yes"), "1", "X=1"),
                (df::Cond::unknown("test -x foo"), "1", "X=1"),
            ]),
            false,
        );
        assert_eq!(
            check,
            Some(
                Call::new("checks.AC_SUBST")
                    .arg("X")
                    .arg(1)
                    .kwarg("requires", vec!["ac_cv_a"])
            )
        );
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].0, df::Cond::unknown("test -x foo"));
        assert_eq!(dropped[0].1.text, "X=1");
    }

    #[test]
    fn test_lower_decisions_nothing_expressible() {
        let (check, dropped) = lower(&arms(&[(df::Cond::unknown("test -x foo"), "1", "X=1")]), false);
        assert_eq!(check, None);
        assert!(dropped.is_empty());
        let (check, _) = lower(
            &[(
                df::Cond::TRUE,
                assign(df::Cond::TRUE, df::Value::reference("Y"), "X=$Y"),
            )],
            false,
        );
        assert_eq!(check, None);
        let (check, _) = lower(
            &arms(&[
                (eq("a_cv_x", "1"), "a", "X=a"),
                (eq("a_cv_x", "2"), "b", "X=b"),
                (eq("a_cv_x", "3"), "c", "X=c"),
            ]),
            false,
        );
        assert_eq!(check, None);
    }

    #[test]
    fn test_lower_decisions_guess() {
        let (check, _) = lower(
            &arms(&[
                (eq("ac_cv_a", "yes"), "yes", "X=yes"),
                (df::neg(eq("ac_cv_a", "yes")), "guessing no", "X='guessing no'"),
            ]),
            true,
        );
        assert_eq!(
            check,
            Some(
                Call::new("checks.M4_VARIABLE")
                    .arg("X")
                    .kwarg("condition", "ac_cv_a")
                    .kwarg("if_true", 1)
                    .kwarg("if_false", 0)
            )
        );
        let (check, _) = lower(&arms(&[(df::Cond::TRUE, "present", "X=present")]), true);
        assert_eq!(check, Some(Call::new("checks.M4_VARIABLE").arg("X").arg("present")));
    }

    #[test]
    fn test_program_list() {
        let mut t = translator();
        t.state().shell_list_appends.insert(
            "optional_bin_progs".to_string(),
            vec![(
                "hostid".to_string(),
                eq("ac_cv_func_gethostid", "yes"),
                "AC_CHECK_FUNCS([gethostid]) action-if-found".to_string(),
            )],
        );
        let termios = eq("ac_cv_sys_posix_termios", "yes");
        let mut c = ctx(&[
            (
                "optional_bin_progs",
                vec![
                    assign(df::Cond::TRUE, lit("arch"), "optional_bin_progs=arch"),
                    assign(
                        termios.clone(),
                        unknown("\"$optional_bin_progs stty\""),
                        "optional_bin_progs=\"$optional_bin_progs stty\"",
                    ),
                    assign(
                        df::Cond::TRUE,
                        unknown("`echo $optional_bin_progs | sed x`"),
                        "optional_bin_progs=`echo $optional_bin_progs | sed x`",
                    ),
                ],
            ),
            (
                "bin_PROGRAMS",
                vec![
                    assign(
                        df::Cond::TRUE,
                        unknown("`for p in $optional_bin_progs; do echo src/\"$p\"'$(EXEEXT)'; done`"),
                        "bin_PROGRAMS=`for p in $optional_bin_progs; do echo src/\"$p\"'$(EXEEXT)'; done`",
                    ),
                    assign(df::Cond::FALSE, lit("x"), "bin_PROGRAMS=x"),
                    assign(
                        eq("ac_cv_func_gethostid", "yes"),
                        lit("src/hostid$(EXEEXT) src/arch"),
                        "bin_PROGRAMS='src/hostid$(EXEEXT) src/arch'",
                    ),
                ],
            ),
            (
                "pkglibexec_PROGRAMS",
                vec![
                    assign(
                        df::Cond::host_os(&["linux*"]),
                        lit("src/libstdbuf.so"),
                        "pkglibexec_PROGRAMS='src/libstdbuf.so'",
                    ),
                    assign(df::Cond::TRUE, unknown("`ls`"), "pkglibexec_PROGRAMS=`ls`"),
                ],
            ),
        ]);
        for var in ["bin_PROGRAMS", "pkglibexec_PROGRAMS"] {
            let decisions = c.analysis.decisions(var).to_vec();
            t.program_list(var, &decisions, &mut c);
        }
        let lists = &t.state_ref().program_lists;
        let listed = |var: &str| -> Vec<(String, df::Cond, String)> {
            lists[var]
                .iter()
                .map(|p| (p.name.clone(), p.cond.clone(), p.source.clone()))
                .collect()
        };
        assert_eq!(
            listed("bin_PROGRAMS"),
            vec![
                (
                    "arch".to_string(),
                    df::Cond::TRUE,
                    "optional_bin_progs=arch".to_string()
                ),
                (
                    "stty".to_string(),
                    termios,
                    "optional_bin_progs=\"$optional_bin_progs stty\"".to_string()
                ),
                (
                    "hostid".to_string(),
                    eq("ac_cv_func_gethostid", "yes"),
                    "AC_CHECK_FUNCS([gethostid]) action-if-found".to_string()
                ),
            ]
        );
        assert_eq!(
            listed("pkglibexec_PROGRAMS"),
            vec![(
                "libstdbuf.so".to_string(),
                df::Cond::host_os(&["linux*"]),
                "pkglibexec_PROGRAMS=src/libstdbuf.so".to_string()
            )]
        );
        assert_eq!(
            t.report.notes,
            vec![
                "bin_PROGRAMS: `bin_PROGRAMS='src/hostid$(EXEEXT) src/arch'` is not followed; the programs it names are unknown",
                "pkglibexec_PROGRAMS: `pkglibexec_PROGRAMS=`ls`` is not followed; the programs it names are unknown",
            ]
        );
    }

    #[test]
    fn test_source_words() {
        let mut t = translator();
        let linux = df::Cond::host_os(&["linux*"]);
        let mut c = ctx(&[
            (
                "PLATFORM_C_SRC",
                vec![
                    assign(linux.clone(), lit("pcap-linux.c"), "PLATFORM_C_SRC=\"pcap-linux.c\""),
                    assign(
                        df::neg(linux.clone()),
                        unknown("\"$PLATFORM_C_SRC pcap-bpf.c\""),
                        "PLATFORM_C_SRC=\"$PLATFORM_C_SRC pcap-bpf.c\"",
                    ),
                ],
            ),
            ("NOT_SRC", vec![assign(df::Cond::TRUE, lit("foo"), "NOT_SRC=foo")]),
            ("DOLLAR", vec![assign(df::Cond::TRUE, unknown("$x.c"), "DOLLAR=$x.c")]),
            ("EMPTY", vec![assign(df::Cond::TRUE, lit(""), "EMPTY=\"\"")]),
            ("OTHER_TEXT", vec![assign(df::Cond::TRUE, lit("a.c"), "echo")]),
        ]);
        assert_eq!(
            t.source_words("PLATFORM_C_SRC", &mut c),
            Some(vec![
                ("pcap-linux.c".to_string(), linux.clone()),
                ("pcap-bpf.c".to_string(), df::neg(linux))
            ])
        );
        for var in ["NOT_SRC", "DOLLAR", "EMPTY", "OTHER_TEXT", "MISSING"] {
            assert_eq!(t.source_words(var, &mut c), None, "{var}");
        }
    }

    #[test]
    fn test_value_option() {
        let mut t = translator();
        t.tarname = Some("ppp".to_string());
        let state = t.state();
        state.flags.insert(
            "runtime_dir".to_string(),
            FlagInfo {
                macro_: "AC_ARG_WITH".to_string(),
                option: "runtime-dir".to_string(),
                help: "help".to_string(),
                default: false,
                build_default: None,
                takes_value: false,
                value_default: String::new(),
            },
        );
        state.init_args = Some(vec!["ppp".to_string(), "2.5.2".to_string()]);
        state.literal_substs.insert("FOO".to_string(), "bar".to_string());
        let decisions = vec![
            assign(
                df::Cond::flag_value("runtime_dir", "no"),
                lit("\"${runstatedir}/pppd\""),
                "PPPD_RUNTIME_DIR=\"${runstatedir}/pppd\"",
            ),
            assign(
                df::Cond::flag("runtime_dir"),
                unknown("\"$with_runtime_dir\""),
                "PPPD_RUNTIME_DIR=\"$with_runtime_dir\"",
            ),
        ];
        assert!(t.value_option("PPPD_RUNTIME_DIR", &decisions));
        let info = &t.state_ref().flags["runtime_dir"];
        assert!(info.takes_value);
        assert_eq!(info.value_default, "/usr/local/var/run/pppd");
        assert_eq!(t.state_ref().template_vars["PPPD_RUNTIME_DIR"], "runtime_dir");
        assert_eq!(
            t.report.notes,
            vec![
                "PPPD_RUNTIME_DIR: takes --with-runtime-dir=VALUE: the string_flag `runtime_dir` (default \
                 `/usr/local/var/run/pppd`), a build setting of the main target; a Makefile's -DPPPD_RUNTIME_DIR \
                 reads it as $(PPPD_RUNTIME_DIR)"
            ]
        );
        let mut c = ctx(&[("PPPD_RUNTIME_DIR", decisions)]);
        assert!(t.subst_from_value_option("PPPD_PLUGIN_DIR", " \"$PPPD_RUNTIME_DIR\" ", &mut c));
        assert_eq!(t.state_ref().template_vars["PPPD_PLUGIN_DIR"], "runtime_dir");
        assert!(!t.subst_from_value_option("PPPD_PLUGIN_DIR", "$NOPE", &mut c));
        assert!(!t.subst_from_value_option("PPPD_PLUGIN_DIR", "x$y", &mut c));
        // An option no flag was registered for is not a value option.
        assert!(!t.value_option(
            "X",
            &[
                assign(df::Cond::flag_value("other", "no"), lit("a"), "X=a"),
                assign(df::Cond::flag("other"), unknown("$with_other"), "X=$with_other"),
            ]
        ));
    }
}
