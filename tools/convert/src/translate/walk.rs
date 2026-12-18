//! Analysis of a body's shell, placement of checks under guards and select() arms, nested
//! DEFUNs, gnulib project macros and the per-call dispatch (translate.py lines 1109-1805 and
//! 1983-2462).
//!
//! The Python passes the destination list of a placement (`ctx.target.checks` or a select()
//! arm) by reference; here `Dest` names it and it is resolved against the context's target
//! when the checks are appended.

use std::path::Path;

use super::*;
use crate::dataflow::Cond;
use crate::index::Reason;
use crate::ir::{DEFAULT_ARM, PLATFORM_FAMILIES, family_of_labels, select_family, strings};
use crate::libraries;
use crate::lower;
use crate::markers::Kind;
use crate::results;
use crate::shparse as sh;

/// A call's placeholder in shell text.
static NESTED_PLACEHOLDER_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"__RCCAC_NODE_\d+__").expect("a valid pattern"));

/// The checks list `place_arm` / `apply_guard_decision` append to: the Python passes the list
/// itself (`ctx.target.checks`, `ctx.target.arm(label, family)`, or a list lent out of the
/// target, as `variables.rs` does).
#[derive(Debug)]
pub(crate) enum Dest<'a> {
    /// The target's plain checks.
    Checks,
    /// The select() arm `label` of `family`.
    Arm {
        /// The arm's configuration label.
        label: String,
        /// The select() family the arm belongs to.
        family: String,
    },
    /// A list held outside the target for the duration.
    List(&'a mut Vec<CheckItem>),
}

impl<'a> From<&'a mut Vec<CheckItem>> for Dest<'a> {
    fn from(list: &'a mut Vec<CheckItem>) -> Self {
        Dest::List(list)
    }
}

impl Dest<'_> {
    /// The list this destination names in `target`.
    fn list<'b>(&'b mut self, target: &'b mut Target) -> &'b mut Vec<CheckItem> {
        match self {
            Dest::Checks => &mut target.checks,
            Dest::Arm { label, family } => target.arm(label, Some(family)),
            Dest::List(list) => list,
        }
    }
}

/// A decision's select() arms, plus the host-OS arms other conditions already opened in
/// the same family: they win over the default arm on their platform, so they take the
/// default arm's value (a new arm copies the default arm when it is opened; an existing
/// one would miss it).  Port of `translate.py:2775` (`_decided_arms`), generic over the arm
/// value as the Python is (`GuardArm` here, `Scalar` in `place_decided_values`).
pub(crate) fn decided_arms<V: Clone>(values: &IndexMap<String, V>, ctx: &Ctx) -> (String, IndexMap<String, V>) {
    let family = family_of_labels(values.keys().map(String::as_str));
    let mut arms = values.clone();
    if PLATFORM_FAMILIES.contains(&family.as_str())
        && let Some(default) = arms.get(DEFAULT_ARM).cloned()
        && let Some(opened) = ctx.target.selects.get(&family)
    {
        for label in opened.keys() {
            arms.entry(label.clone()).or_insert_with(|| default.clone());
        }
    }
    (family, arms)
}

/// `ir.strings` where the Python would raise a TypeError on anything but a list.
fn strs(value: Option<&AttrValue>) -> Vec<String> {
    strings(value).unwrap_or_else(|e| panic!("{e}"))
}

/// Python's `str()` of an optional string (`None` when absent), for messages that interpolate one.
fn py_opt(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "None".to_string())
}

static NOT_WITNESS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Z0-9_]").expect("a valid pattern"));
static OPTVAL_COMPARE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""?x?\$\{?(?:enable|with)val\}?"?\s*(?:=|==|!=)\s*"?x?([A-Za-z0-9_.+/-]+)"?"#)
        .expect("a valid pattern")
});
static OPTVAL_COPY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*([A-Za-z_][A-Za-z0-9_]*)="?\$\{?(?:enable|with)val\}?"?\s*$"#).expect("a valid pattern")
});
static INDICATOR_ONE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Z0-9_]*GNULIB_[A-Z0-9_]+=1\b").expect("a valid pattern"));
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").expect("a valid pattern"));
static BRACE_CLOSE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r";\s*\}").expect("a valid pattern"));
static BRACE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\s+").expect("a valid pattern"));

/// `^\s*<variable>="?([A-Za-z0-9_.+/-]+)"?\s*$` in multi-line mode: a literal assignment of `variable`.
fn literal_assignment_re(variable: &str) -> Regex {
    Regex::new(&format!(
        r#"(?m)^\s*{}="?([A-Za-z0-9_.+/-]+)"?\s*$"#,
        regex::escape(variable)
    ))
    .expect("a valid pattern")
}

/// What an option's not-given action assigns to say "use it where the host has it".
const AUTO_VALUES: [&str; 3] = ["auto", "autodetect", "detect"];

impl Translator {
    /// `Decisions::optional` for the handlers here, which return plain values: a malformed
    /// entry is recorded in `decision_error` (the first one wins) and reads as no decision, as
    /// `request_or_defer` does; `translate` raises it afterwards.
    fn optional_or_defer(&mut self, key: &str, kind: &str) -> Option<dec::Decision> {
        match self.decisions.optional(key, kind) {
            Ok(decision) => decision,
            Err(error) => {
                self.decision_error.get_or_insert(error);
                None
            }
        }
    }

    /// The same for a `Result` of a call that returns nothing: the error is recorded and the
    /// walk goes on, as the Python's exception would have ended it with the same message.
    fn defer(&mut self, result: Result<(), dec::DecisionError>) {
        if let Err(error) = result {
            self.decision_error.get_or_insert(error);
        }
    }

    /// The dataflow of `node`'s shell; `outer` is the caller's analysis, whose settled literals
    /// (`M4tests_WITNESS=IN_M4_GNULIB_TESTS` at the top level) the body sees as configure would
    /// at the call.
    pub(crate) fn analyze(&mut self, node: NodeRef, outer: Option<&df::Analysis>) -> df::Analysis {
        let placeholder = self.placeholder_text(node);
        let (mut text, undefined, unattributed) = m4args::neutralize_unexpanded(&placeholder);
        let (node_name, node_id) = {
            let data = &self.tree[node];
            (data.name.clone(), data.id)
        };
        for name in &unattributed {
            self.report.note(&format!(
                "{node_name}: a call of {name} the expansion did not attribute (an unbracketed call \
                 in a case arm, or text m4 expanded that the shell never ran); left out"
            ));
        }
        if let Some(tarname) = &self.tarname
            && text.contains("_GNULIB_TESTS")
        {
            let witness = format!(
                "IN_{}_GNULIB_TESTS",
                NOT_WITNESS_RE.replace_all(&tarname.to_uppercase(), "_")
            );
            text = TESTS_WITNESS_RE
                .replace_all(&text, regex::NoExpand(&witness))
                .into_owned();
        }
        for name in &undefined {
            self.undefined_macros
                .entry(name.clone())
                .or_insert_with(|| node_name.clone());
        }
        // NOTE(port): the Python lets the parser's ValueError escape; so does this.
        let seq = sh::parse(&text).unwrap_or_else(|e| panic!("{e}"));
        let mut bindings: IndexMap<String, df::Value> = IndexMap::new();
        if let Some(outer) = outer
            && let Some(evaluator) = &outer.evaluator
        {
            for (var, value) in &evaluator.state {
                let Some(value) = value else { continue };
                let self_reference = matches!(value, df::Value::Ref { name } if name == var);
                if matches!(
                    value,
                    df::Value::Lit { .. } | df::Value::Probe { .. } | df::Value::Ref { .. }
                ) && !self_reference
                {
                    bindings.insert(var.clone(), value.clone());
                }
            }
            // A literal the caller assigned conditionally, on a path the call itself sits on
            // (`X=""` a few lines before a macro, in the same branch, whose expansion appends to
            // `$X`): the body sees it as configure would at the call.
            if let Some(guard) = outer.guards.get(&node_id) {
                for (var, (cond, value)) in &evaluator.branch_state {
                    if !bindings.contains_key(var)
                        && evaluator.state.get(var).is_none_or(Option::is_none)
                        && matches!(value, df::Value::Lit { .. })
                        && df::tautology(&df::disj([df::neg(guard.clone()), cond.clone()]))
                    {
                        bindings.insert(var.clone(), value.clone());
                    }
                }
            }
        }
        bindings.extend(self.probe_bindings(node));
        let toolchain = self.toolchain_decided_vars(node);
        self.toolchain_vars.extend(toolchain.iter().cloned());
        for var in &toolchain {
            bindings.insert(var.clone(), df::Value::lit("no"));
        }
        for (var, word) in self.decided_words(node) {
            bindings.entry(var).or_insert_with(|| df::Value::lit(&word));
        }
        let by_value = self.literal_decided();
        let fatal = self.fatal_ids(node);
        let value_words = self.index.as_ref().map(PortIndex::variables).unwrap_or_default();
        let unset_empty = self.unset_empty(node);
        let mut analysis = df::Evaluator::new(bindings.clone())
            .with_by_value(by_value)
            .with_fatal(fatal)
            .with_value_words(value_words)
            .with_pinned(toolchain)
            .with_unset_empty(move |name| unset_empty(name))
            .run(&seq);
        if let Some(project) = self.project.as_mut() {
            // Where the shell links a registry library by hand, and what that says about the
            // options it sits under (`results::library_assignment_arm`).
            let spelled = analysis
                .assigns
                .values()
                .flatten()
                .map(|assignment| (&assignment.cond, assignment.text.as_str()))
                .chain(analysis.loops.iter().map(|(cond, words)| (cond, words.as_str())));
            for (cond, text) in spelled {
                // Within the call's own condition, for a macro expanded in place.
                let cond = df::conj([self.analysis_guard.clone(), cond.clone()]);
                for label in results::linked_registry_labels(text) {
                    let conds = project.library_assignments.entry(label).or_default();
                    if !conds.contains(&cond) {
                        conds.push(cond.clone());
                    }
                }
            }
            // `LIBS="$LIBS $X_LIBS"`: the script links a package pkg-config found into
            // everything, as it would an `-l` flag of its own, unless a probe only borrowed it.
            let appended = results::appended_to_libs(&text);
            for assignment in analysis.assigns.get("LIBS").into_iter().flatten() {
                let cond = df::conj([self.analysis_guard.clone(), assignment.cond.clone()]);
                for (variable, labels) in project.pkg_libs.clone() {
                    if !appended.contains(&variable) || !results::reads_variable(&assignment.text, &variable) {
                        continue;
                    }
                    for label in labels {
                        project
                            .configure_libs
                            .insert(results::label_library(&label).to_string(), label.clone());
                        project.pkg_in_libs.insert(label.clone());
                        let conds = project.library_assignments.entry(label).or_default();
                        if !conds.contains(&cond) {
                            conds.push(cond.clone());
                        }
                    }
                }
            }
            // What runs between `LIBS="$X_LIBS $LIBS"` and its restore links the library.
            let known_headers = crate::libraries::headers();
            for (id, values) in results::linked_while(&text) {
                let mut labels: Vec<String> = Vec::new();
                for value in &values {
                    labels.extend(results::linked_registry_labels(value));
                    for variable in results::variable_reads(value) {
                        for assignment in analysis.assigns.get(&variable).into_iter().flatten() {
                            labels.extend(results::linked_registry_labels(&assignment.text));
                        }
                    }
                }
                if labels.is_empty() {
                    continue;
                }
                let Some(child) = node
                    .children(&self.tree)
                    .into_iter()
                    .find(|child| self.tree[*child].id == id)
                else {
                    continue;
                };
                let data = &self.tree[child];
                let mut symbols: Vec<String> = Vec::new();
                if ["AC_CHECK_FUNC", "AC_CHECK_FUNCS", "AC_CHECK_DECL", "AC_CHECK_DECLS"].contains(&data.name.as_str())
                    && let Some(names) = data.args.first()
                {
                    symbols.extend(
                        names
                            .split(|c: char| c.is_whitespace() || c == ',')
                            .map(|name| name.trim_matches(|c| c == '[' || c == ']'))
                            .filter(|name| !name.is_empty())
                            .map(str::to_string),
                    );
                }
                for label in &labels {
                    let repository = label.split("//").next().unwrap_or_default();
                    let mut words = symbols.clone();
                    // A probe including a header of the library's module compiles against it.
                    for header in data.prog.as_deref().map(results::included_headers).unwrap_or_default() {
                        let same_module = known_headers
                            .get(&header)
                            .and_then(|library| crate::libraries::known(library))
                            .is_some_and(|library| library.label.split("//").next() == Some(repository));
                        if same_module {
                            words.push(header);
                        }
                    }
                    project
                        .library_symbols
                        .entry(results::label_library(label).to_string())
                        .or_default()
                        .extend(words);
                }
            }
            // `CPPFLAGS="$CPPFLAGS -D_GNU_SOURCE"`: the probes after it compile with the define.
            let defines = results::appended_defines(&text);
            for assignment in analysis.assigns.get("CPPFLAGS").into_iter().flatten() {
                let cond = df::conj([self.analysis_guard.clone(), assignment.cond.clone()]);
                for word in results::define_words(&assignment.text) {
                    if !defines.contains(&word) {
                        continue;
                    }
                    let conds = project.probe_defines.entry(word).or_default();
                    if !conds.contains(&cond) {
                        conds.push(cond.clone());
                    }
                }
            }
            for note in results::library_option_defaults(project) {
                self.report.note(&note);
            }
        }
        // The program lookups' stand-in values win over the lookups' own
        // expansion (`ac_cv_path_M4=$ac_path_M4` inside the loop).
        let program_vars = Self::program_vars(&self.tree, node);
        analysis.program_literals = bindings
            .iter()
            .filter_map(|(var, value)| match value {
                df::Value::Lit { text } if program_vars.contains(var) => Some((var.clone(), text.clone())),
                _ => None,
            })
            .collect();
        analysis.placeholders = self.placeholder_ids(node);
        if !seq.errors.is_empty() {
            let mut unknowns: Vec<String> = seq
                .errors
                .iter()
                .map(|e| format!("shell syntax not understood at {e}"))
                .collect();
            unknowns.append(&mut analysis.unknowns);
            analysis.unknowns = unknowns;
        }
        if let Ok(debug_dir) = std::env::var("RCCAC_DEBUG_DIR")
            && !debug_dir.is_empty()
        {
            let dir = Path::new(&debug_dir);
            std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(dir.join(format!("{}.placeholder.sh", slug(&node_name))), &text)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        analysis
    }

    /// The node's shell with every child macro call replaced by a placeholder.
    ///
    /// Configure options are modeled as `if <flag given>; then <action-if-given>
    /// else <action-if-not-given> fi` around their placeholder.
    pub(crate) fn placeholder_text(&mut self, node: NodeRef) -> String {
        let mut parts: Vec<String> = Vec::new();
        let items = self.tree[node].items.clone();
        for item in &items {
            let child = match item {
                Item::Text(text) => {
                    parts.push(text.text.clone());
                    continue;
                }
                Item::Node(child) => *child,
            };
            let (kind, name, id) = {
                let data = &self.tree[child];
                (data.kind, data.name.clone(), data.id)
            };
            if kind == Kind::Call && TRANSPARENT.contains(&name.as_str()) && !self.decided_probe(child) {
                // The cache commands are the body's own shell: a cache variable
                // assigned on several paths is then known to the tests that
                // follow (`test $bash_cv_signal_vintage = posix`), the way
                // configure knows it.  A decided probe keeps its decision.
                let text = self.placeholder_text(child);
                parts.push(text);
                continue;
            }
            let taken = self.pkg_taken(child);
            if let Some(taken) = taken {
                // The node's own placeholder first: its guard is the condition the macro ran
                // under (grep's PKG_CHECK_MODULES behind --enable-perl-regexp), which the
                // dependency on the library follows.
                parts.push(format!("\n{}\n", sh::placeholder(id)));
                // A pkg-config macro: the action its verdict picks is the body's shell (what it
                // assigns, `FUSE_CFLAGS=...` or `grub_mount_excuse=...`, is known to the tests
                // that follow); the other action is not there at all.
                if taken {
                    let text = self.placeholder_text(child);
                    parts.push(text);
                }
                continue;
            }
            if kind == Kind::Call && self.sees_through(child) {
                // AC_CHECK_FUNC(getifaddrs, [actions]) and the other singular checks with
                // actions: configure's own expansion (`if test "x$ac_cv_func_getifaddrs" = xyes;
                // then <actions> else ...`) is the body's shell, nested checks included, so the
                // actions' assignments and the nested calls sit under the check's result.
                parts.push(format!("\n{}\n", sh::placeholder(id)));
                let text = self.placeholder_text(child);
                parts.push(text);
                continue;
            }
            parts.push(format!("\n{}\n", sh::placeholder(id)));
            if self.project.is_some() && kind == Kind::Call && (name == "AC_ARG_ENABLE" || name == "AC_ARG_WITH") {
                let before = parts.concat();
                let shell = self.flag_shell(child, &before);
                parts.push(shell);
            } else if self.project.is_some() {
                // An option a macro declares is still the script's: where this body reads its
                // variable (ppp's `test "x${with_openssl}" != "xno"` after AX_CHECK_OPENSSL), the
                // option's shell stands at the call, without the calls its actions make (the
                // macro's own analysis places those).
                for option in self.nested_options(child) {
                    let variable = {
                        let data = &self.tree[option];
                        let prefix = if data.name == "AC_ARG_ENABLE" { "enable" } else { "with" };
                        format!(
                            "{prefix}_{}",
                            flag_bool_name(data.args.first().map_or("", |a| a.trim()))
                        )
                    };
                    let read = items
                        .iter()
                        .any(|item| matches!(item, Item::Text(text) if results::reads_variable(&text.text, &variable)));
                    if !read {
                        continue;
                    }
                    let before = parts.concat();
                    let shell = self.flag_shell(option, &before);
                    parts.push(NESTED_PLACEHOLDER_RE.replace_all(&shell, ":").into_owned());
                }
            }
            if self.project.is_some() && name == "AM_COND_IF" {
                // The AM_CONDITIONALs are recorded when translated, after this analysis: read
                // the ones of this body ahead of it.
                // (`gl_CONDITIONAL` is gnulib-comp.m4's spelling of AM_CONDITIONAL.)
                for sibling in &items {
                    let Item::Node(sibling) = sibling else { continue };
                    let data = &self.tree[*sibling];
                    if (data.name == "AM_CONDITIONAL" || data.name == "gl_CONDITIONAL") && !data.args.is_empty() {
                        let key = data.args[0].trim().to_string();
                        let test = data.args.get(1).cloned().unwrap_or_default();
                        self.state().am_conditional_tests.entry(key).or_insert(test);
                    }
                }
                let shell = self.cond_if_shell(child);
                parts.push(shell);
            }
            if kind == Kind::Call {
                let see_through = self.sees_through(child);
                parts.push(action_shell(&self.tree, child, see_through));
            }
            if let Some(shell) = self.decided_run_probe(child) {
                parts.push(shell);
            }
            if let Some((var, yes, no)) = self.assigning_probe(child) {
                // An anonymous probe whose actions assign literals: the assignments are the
                // body's shell under the probe's result.
                let or_colon = |text: &str| {
                    if text.is_empty() {
                        ":".to_string()
                    } else {
                        text.to_string()
                    }
                };
                parts.push(format!(
                    "\nif test \"${var}\" = yes; then\n{}\nelse\n{}\nfi\n",
                    or_colon(&yes.shell),
                    or_colon(&no.shell)
                ));
            }
        }
        parts.concat()
    }

    /// The AC_ARG_ENABLE / AC_ARG_WITH calls below `node`, in order.
    pub(crate) fn nested_options(&self, node: NodeRef) -> Vec<NodeRef> {
        let mut out: Vec<NodeRef> = Vec::new();
        for child in node.children(&self.tree) {
            let data = &self.tree[child];
            if data.kind == Kind::Call && (data.name == "AC_ARG_ENABLE" || data.name == "AC_ARG_WITH") {
                out.push(child);
            } else {
                out.extend(self.nested_options(child));
            }
        }
        out
    }

    /// The placeholders of AC_MSG_ERROR / AC_MSG_FAILURE: configure stops there, so a variable
    /// assigned on every other path is assigned on every path that continues.
    pub(crate) fn fatal_ids(&mut self, node: NodeRef) -> IndexSet<u64> {
        let mut out: IndexSet<u64> = IndexSet::new();
        for item in node.children(&self.tree) {
            let taken = self.pkg_taken(item);
            if taken == Some(false) {
                continue;
            }
            let (kind, name, id) = {
                let data = &self.tree[item];
                (data.kind, data.name.clone(), data.id)
            };
            let is_call = kind == Kind::Call;
            if taken == Some(true)
                || is_call
                    && (TRANSPARENT.contains(&name.as_str()) && !self.decided_probe(item) || self.sees_through(item))
            {
                out.extend(self.fatal_ids(item));
            } else if is_call && (name == "AC_MSG_ERROR" || name == "AC_MSG_FAILURE") {
                out.insert(id);
            }
        }
        out
    }

    /// The ids `placeholder_text` put into the text (through cache bodies).
    pub(crate) fn placeholder_ids(&mut self, node: NodeRef) -> IndexSet<u64> {
        let mut out: IndexSet<u64> = IndexSet::new();
        for item in node.children(&self.tree) {
            let taken = self.pkg_taken(item);
            let (kind, name, id) = {
                let data = &self.tree[item];
                (data.kind, data.name.clone(), data.id)
            };
            if taken.is_some() {
                out.insert(id); // the macro's own placeholder (`_shell_text`)
            }
            if taken == Some(false) {
                continue;
            }
            let is_call = kind == Kind::Call;
            if taken == Some(true) || is_call && TRANSPARENT.contains(&name.as_str()) && !self.decided_probe(item) {
                out.extend(self.placeholder_ids(item));
            } else if is_call && self.sees_through(item) {
                out.insert(id);
                out.extend(self.placeholder_ids(item));
            } else {
                out.insert(id);
                if self.project.is_some()
                    && is_call
                    && (name == "AC_ARG_ENABLE" || name == "AC_ARG_WITH" || name == "AM_COND_IF")
                {
                    // `flag_shell` / `cond_if_shell`: every call and macro body of the actions.
                    out.extend(item.children(&self.tree).into_iter().map(|child| self.tree[child].id));
                }
            }
        }
        out
    }

    /// None for anything but pkg-config's nodes; for PKG_CHECK_MODULES itself True (its body
    /// is the two action nodes); for RCCAC_PKG_FOUND / RCCAC_PKG_MISSING whether the verdict on
    /// the package list picks it.  A found verdict registers the registry modules.
    pub(crate) fn pkg_taken(&mut self, node: NodeRef) -> Option<bool> {
        let (kind, name, mut args) = {
            let data = &self.tree[node];
            (data.kind, data.name.clone(), data.args.clone())
        };
        if kind != Kind::Defun {
            return None;
        }
        if PKG_MACROS.contains(&name.as_str()) {
            return Some(true);
        }
        if name != PKG_FOUND && name != PKG_MISSING {
            return None;
        }
        args.extend(["".to_string(), "".to_string()]);
        let (found, libs, _) = self.pkg_verdict(&args[1]);
        if name == PKG_FOUND && found {
            let variable = args[0].trim();
            if let Some(project) = self.project.as_mut() {
                for library in &libs {
                    project
                        .external_modules
                        .insert(library.module.clone(), library.version.clone());
                    project.pkg_cc_deps.insert(library.label.clone());
                    if !variable.is_empty() {
                        let labels = project.pkg_libs.entry(format!("{variable}_LIBS")).or_default();
                        if !labels.contains(&library.label) {
                            labels.push(library.label.clone());
                            self.report.notes.push(format!(
                                "pkg-config: $({variable}_LIBS) on an LDADD line is a dependency on {}",
                                library.label
                            ));
                        }
                    }
                }
            }
        }
        Some(if name == PKG_FOUND { found } else { !found })
    }

    /// Whether the registry provides every package of a PKG_CHECK_MODULES list at a version
    /// satisfying its constraint, decided from tools/convert/libraries.toml: (verdict, the
    /// libraries, the reason), reported once per list.
    pub(crate) fn pkg_verdict(&mut self, specs: &str) -> (bool, Vec<libraries::Library>, String) {
        let specs = m4args::quadrigraphs(&m4args::strip_m4(specs)).trim().to_string();
        if let Some(verdict) = self.pkg_verdicts.get(&specs) {
            return verdict.clone();
        }
        let mut libs: Vec<libraries::Library> = Vec::new();
        let mut reason = String::new();
        let mut found = true;
        let mut unchecked: Vec<String> = Vec::new();
        let scope = self
            .project
            .as_ref()
            .map(|p| p.package_path.clone())
            .unwrap_or_else(|| ".".to_string());
        let parsed = libraries::parse_specs(&specs);
        if parsed.is_empty()
            || parsed.iter().any(|(name, _, _)| name.contains('$'))
            || (specs.contains('$') && parsed.is_empty())
        {
            // `guile-$v`, `$X11_REQUIRES`: the package is named by a shell variable (make's loop
            // over guile versions); no table answers that.
            found = false;
            reason = format!("`{specs}` names a package through a shell variable");
        }
        if found {
            for (name, mut operator, mut version) in parsed {
                let Some(found_libraries) = libraries::known_pkg(&name) else {
                    found = false;
                    reason = format!("no registry module provides {name}");
                    break;
                };
                if let Some(v) = &version
                    && v.contains('$')
                {
                    unchecked.push(format!("{name} {} {v}", py_opt(&operator))); // a constraint spelled by a shell variable
                    operator = None;
                    version = None;
                }
                let library = found_libraries[0].clone();
                // `library:<package>:<name>` IGNORE, by the pkg-config name or the module: the project is
                // built as on a host without the package (the not-found action runs).
                let mut excluded: Option<String> = None;
                for key in [name.as_str(), library.module.as_str()] {
                    if let Some(decided) = self.optional_or_defer(&format!("library:{scope}:{key}"), "library")
                        && decided.ignore()
                    {
                        excluded = Some(key.to_string());
                        break;
                    }
                }
                if let Some(excluded) = excluded.filter(|key| !key.is_empty()) {
                    found = false;
                    reason = format!("library:{scope}:{excluded} is IGNORE");
                    break;
                }
                let registry_version = libraries::upstream_version(&library.version);
                if !libraries::version_satisfies(&registry_version, operator.as_deref(), version.as_deref()) {
                    found = false;
                    reason = format!(
                        "the registry's {} {registry_version} does not satisfy {name} {} {}",
                        library.module,
                        py_opt(&operator),
                        py_opt(&version)
                    );
                    break;
                }
                let additions: Vec<libraries::Library> = found_libraries
                    .iter()
                    .filter(|lib| !libs.contains(lib))
                    .cloned()
                    .collect();
                libs.extend(additions);
            }
        }
        if found && !specs.is_empty() {
            let provided = libs
                .iter()
                .map(|lib| format!("{} {}", lib.module, libraries::upstream_version(&lib.version)))
                .collect::<Vec<_>>()
                .join(", ");
            let keys = libs
                .iter()
                .map(|lib| format!("`library:{scope}:{}`", lib.module))
                .collect::<Vec<_>>()
                .join(", ");
            let unchecked_text = if unchecked.is_empty() {
                String::new()
            } else {
                format!("; the constraint {} is not checked either", unchecked.join(", "))
            };
            self.report.note(&format!(
                "pkg-config [{specs}]: the registry's {provided} provides it; taken as found \
                 (an override to another version is not checked{unchecked_text}); {keys} IGNORE leaves it out"
            ));
        } else if !specs.is_empty() {
            self.report.note(&format!(
                "pkg-config [{specs}]: {reason}; taken as not found (the not-found action runs)"
            ));
        }
        let verdict = (found, libs, reason);
        self.pkg_verdicts.insert(specs, verdict.clone());
        verdict
    }

    /// The decisions file has a value for this cache check's variable.
    pub(crate) fn decided_probe(&mut self, node: NodeRef) -> bool {
        let var = cache_node_var(&self.tree, node, "c");
        !var.is_empty() && self.decisions.lookup(&format!("probe:{var}")).is_some()
    }

    /// The shell that stands in for `AM_COND_IF([COND], [if-true], [if-false])` in the
    /// analysis: `if <COND's AM_CONDITIONAL test>; then <if-true> else <if-false> fi`, the
    /// branches' calls kept as placeholders, so they are translated under the conditional's
    /// condition (ppp's Linux-only header checks).
    pub(crate) fn cond_if_shell(&mut self, node: NodeRef) -> String {
        let mut args = self.tree[node].args.clone();
        args.extend(["".to_string(), "".to_string(), "".to_string()]);
        let name = args[0].trim().to_string();
        let test = self
            .project
            .as_ref()
            .and_then(|p| p.am_conditional_tests.get(&name).cloned());
        let test = match test {
            Some(test) => test,
            None => {
                self.report.note(&format!(
                    "AM_COND_IF([{name}]): no AM_CONDITIONAL of that name before it; its branches are \
                     translated unconditionally"
                ));
                "true".to_string()
            }
        };
        let mut placeholders: Vec<(String, String)> = node
            .children(&self.tree)
            .into_iter()
            .map(|child| (self.tree[child].name.clone(), sh::placeholder(self.tree[child].id)))
            .collect();
        let neutral = m4args::neutralize_macros(&m4args::quadrigraphs(&m4args::strip_m4(&test)), None);
        let shell_test = if neutral.trim().is_empty() {
            "true"
        } else {
            neutral.trim()
        };
        let if_true = action_text(&args[1], &mut placeholders);
        let if_false = action_text(&args[2], &mut placeholders);
        format!("\nif {shell_test}; then\n{if_true}\n:\nelse\n{if_false}\n:\nfi\n")
    }

    /// The shell that stands in for an AC_ARG_ENABLE / AC_ARG_WITH in the analysis: `if <flag
    /// command>` running the given-branch actions with the option's value as the symbolic
    /// `$__rccac_optval_<flag>`, else the not-given actions, so later tests of `$enable_x`
    /// resolve to option atoms. Registers the option as a flag, records the literal values its
    /// actions compare it with and the default the not-given branch assigns, and honours a
    /// `flag:` decision (IGNORE drops the option and its actions; NEVER runs the given actions
    /// with the value `no`, as `--without-x` would, and declares no flag).
    ///
    /// The flag's default is what configure does when the option is not given: the value the
    /// not-given action assigns (`enable_usb=yes`), else the value the given action's variable
    /// held before the call (`opt_multibyte=yes` ahead of `opt_multibyte=$enableval`, in
    /// `before`, the body's shell so far), else what the help string's `--enable-` /
    /// `--disable-` spelling says.
    pub(crate) fn flag_shell(&mut self, node: NodeRef, before: &str) -> String {
        let (node_name, mut args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        args.extend(["".to_string(), "".to_string(), "".to_string(), "".to_string()]);
        let option = args[0].trim().to_string();
        if TOOLING_OPTIONS.contains(&option.as_str()) {
            return String::new(); // automake / libtool machinery, not a build option
        }
        let flag_name = flag_bool_name(&option);
        let var_prefix = if node_name == "AC_ARG_ENABLE" { "enable" } else { "with" };
        // The calls the actions expand to (an AC_DEFINE under `test "$enableval" = no`) keep
        // their place in the shell as placeholders, in expansion order: given, then not given.
        let mut placeholders: Vec<(String, String)> = node
            .children(&self.tree)
            .into_iter()
            .map(|child| (self.tree[child].name.clone(), sh::placeholder(self.tree[child].id)))
            .collect();
        let given = action_text(&args[2], &mut placeholders);
        let not_given = action_text(&args[3], &mut placeholders);
        let (default_value, default_from) = Self::option_default(&flag_name, var_prefix, &given, &not_given, before);
        let info_default = match default_value {
            Some(value) => value,
            None => default_from_help(&args[1]),
        };
        let help = help_text(&args[1]);
        let state = self.state();
        let info = state.flags.entry(flag_name.clone()).or_insert_with(|| FlagInfo {
            macro_: node_name.clone(),
            option: option.clone(),
            help,
            default: info_default,
            build_default: None,
            takes_value: false,
            value_default: String::new(),
        });
        let info_on = info.default;
        let offered = !self
            .decisions
            .lookup(&format!("flag:{flag_name}"))
            .is_some_and(|value| matches!(value, dec::DecisionValue::Word(word) if word.name == "NEVER"));
        if !default_from.is_empty() && offered {
            self.report.note(&format!(
                "--{var_prefix}-{option}: {} by default, from {default_from}",
                if info_on { "on" } else { "off" }
            ));
        }
        let decision = self.optional_or_defer(&format!("flag:{flag_name}"), "flag");
        if let Some(decision) = decision {
            let state = self.state();
            let info = state.flags.get_mut(&flag_name).expect("the flag was registered above");
            match &decision.value {
                // a value option's default, if it turns out to be one
                Some(dec::Scalar::Str(value)) => info.value_default = value.clone(),
                _ => info.build_default = Some(decision.default.unwrap_or(false)),
            }
            if decision.ignore() {
                state.flags.shift_remove(&flag_name);
                return String::new();
            }
            if decision.never() {
                // The build does not offer the option (no registry module for what it asks
                // for): configure as run with `--without-x`, and no flag.
                state.flags.shift_remove(&flag_name);
                self.report.note(&format!(
                    "--{var_prefix}-{option}: not offered (flag:{flag_name} is NEVER); configure reads as run with \
                     --{}-{option}",
                    if var_prefix == "enable" { "disable" } else { "without" }
                ));
                return format!("\n{var_prefix}val=no\n{var_prefix}_{flag_name}=no\n{given}\n");
            }
        }
        // `$enableval` / `$withval` inside the option's own actions compare its value.
        for captures in OPTVAL_COMPARE_RE.captures_iter(&given) {
            let value = &captures[1];
            if !df::YES.contains(&value) && !df::NO.contains(&value) {
                self.state()
                    .flag_values
                    .entry(flag_name.clone())
                    .or_default()
                    .insert(value.to_string());
            }
        }
        // The literal the not-given action assigns: to the option variable, or to the variable
        // the given action copies the value into (libssh2's `use_crypto=$withval` / `use_crypto=auto`).
        let copies: Vec<String> = OPTVAL_COPY_RE.captures_iter(&given).map(|c| c[1].to_string()).collect();
        let mut default: Option<String> = None;
        for variable in std::iter::once(format!("{var_prefix}_{flag_name}")).chain(copies) {
            if let Some(captures) = literal_assignment_re(&variable).captures(&not_given) {
                default = Some(captures[1].to_string());
                break;
            }
        }
        if let Some(default) = &default {
            self.state().flag_defaults.insert(flag_name.clone(), default.clone());
        }
        let optval = format!("${}{flag_name}", df::OPTVAL_PREFIX);
        // Not given: autoconf leaves `with_x` unset (libpcap tests `! -z "$with_pcap"`); an
        // action-if-not-given that assigns it sets what the script asked for.
        let unset = if default.is_none() {
            format!("  {var_prefix}_{flag_name}=\n")
        } else {
            String::new()
        };
        format!(
            "\nif {}; then\n  {var_prefix}val={optval}\n  {var_prefix}_{flag_name}={optval}\n{given}\nelse\n{unset}{not_given}\nfi\n",
            df::flag_command(&flag_name)
        )
    }

    /// (the option's default as configure sets it, where it was read from): the not-given
    /// action's assignment of the option variable (`enable_x=yes`) or of the variable the given
    /// action copies the value into (`use_x=$enableval` then `use_x=auto`), else that variable's
    /// last assignment before the call; (None, "") when neither says.
    pub(crate) fn option_default(
        flag_name: &str,
        var_prefix: &str,
        given: &str,
        not_given: &str,
        before: &str,
    ) -> (Option<bool>, String) {
        let mut variables: Vec<String> = vec![format!("{var_prefix}_{flag_name}")];
        for captures in OPTVAL_COPY_RE.captures_iter(given) {
            let variable = captures[1].to_string();
            if !variables.contains(&variable) {
                variables.push(variable);
            }
        }
        for variable in &variables {
            if let Some(captures) = literal_assignment_re(variable).captures(not_given) {
                let value = &captures[1];
                if df::YES.contains(&value) || df::NO.contains(&value) {
                    return (
                        Some(df::YES.contains(&value)),
                        format!("`{variable}={value}` in the action-if-not-given"),
                    );
                }
                if AUTO_VALUES.contains(&value) {
                    // Not given, the script uses what it finds: on, as on a host that has it.
                    return (
                        Some(true),
                        format!("`{variable}={value}` in the action-if-not-given (used where found)"),
                    );
                }
            }
        }
        for variable in &variables {
            let presets: Vec<String> = literal_assignment_re(variable)
                .captures_iter(before)
                .map(|c| c[1].to_string())
                .collect();
            if let Some(last) = presets.last()
                && (df::YES.contains(&last.as_str()) || df::NO.contains(&last.as_str()))
            {
                return (
                    Some(df::YES.contains(&last.as_str())),
                    format!("`{variable}={last}` before the option"),
                );
            }
        }
        (None, String::new())
    }

    /// The variables the body's own program lookups set.
    pub(crate) fn program_vars(tree: &Tree, node: NodeRef) -> IndexSet<String> {
        let mut out: IndexSet<String> = IndexSet::new();
        for child in node.walk(tree) {
            let data = &tree[child];
            if data.kind == Kind::Call
                && PROGRAM_LOOKUPS.contains(&data.name.as_str())
                && !data.args.is_empty()
                && directly_in(tree, child, node)
            {
                out.insert(program_lookup_value(&data.name, &data.args).0);
            }
        }
        out
    }

    /// Cache variables the decisions file answers with a literal (or a select of literals):
    /// plain variables compared by value, not probes compared by success.  (The M4 variables
    /// the ports provide, `gl_cv_have_unlimited_file_name_length` set to "no" or "yes", are the
    /// evaluator's `value_words`: by value too, unless the body assigns them itself.)
    pub(crate) fn literal_decided(&mut self) -> IndexSet<String> {
        let mut out: IndexSet<String> = IndexSet::new();
        for (key, value) in self.decisions.items() {
            let Some(var) = key.strip_prefix("probe:") else {
                continue;
            };
            // NOTE(port): the Python excludes a bool at the top level but not inside a select's
            // arms (`isinstance(v, (str, int))` admits bools); kept.
            let literal = match value {
                dec::DecisionValue::Str(_) | dec::DecisionValue::Int(_) => true,
                dec::DecisionValue::Select(select) => select.arms.values().all(|v| {
                    matches!(
                        v,
                        dec::DecisionValue::Str(_) | dec::DecisionValue::Int(_) | dec::DecisionValue::Bool(_)
                    )
                }),
                _ => false,
            };
            if literal {
                // A probe without a cache variable is keyed `probe:<target>:<name>`; its shell
                // reads the name.
                out.insert(var.rsplit(':').next().unwrap_or(var).to_string());
                out.insert(var.to_string());
            }
        }
        out
    }

    /// The variables compiler-option tests in `node`'s shell set: the cache variable of an
    /// AC_CACHE_CHECK / AC_CACHE_VAL whose probes all compile an empty program (nasm's PA_ADD_CFLAGS,
    /// autoconf-archive's AX_CHECK_COMPILE_FLAG: the flag under test is in CFLAGS around the probe),
    /// or the action variable of such a probe outside a cache.  Bazel's toolchain owns the options, so
    /// the test reads "no" (the flag is not added) whatever the shell around the probe assigns.
    pub(crate) fn toolchain_decided_vars(&mut self, node: NodeRef) -> IndexSet<String> {
        let tree = &self.tree;
        let mut out: IndexSet<String> = IndexSet::new();
        for child in node.walk(tree) {
            let data = &tree[child];
            if data.kind != Kind::Call {
                continue;
            }
            if data.name == "AC_CACHE_CHECK" || data.name == "AC_CACHE_VAL" {
                let var = cache_node_var(tree, child, "c");
                let probes: Vec<NodeRef> = child
                    .walk(tree)
                    .into_iter()
                    .filter(|p| *p != child && tree[*p].kind == Kind::Call && PROBES.contains(&tree[*p].name.as_str()))
                    .collect();
                if !var.is_empty()
                    && !var.contains('$')
                    && !probes.is_empty()
                    && probes.iter().all(|p| compiler_option_test(tree, *p))
                {
                    out.insert(var);
                }
            } else if PROBES.contains(&data.name.as_str())
                && child.enclosing(tree, &["AC_CACHE_CHECK", "AC_CACHE_VAL"]).is_none()
                && compiler_option_test(tree, child)
            {
                let mut padded = data.args.clone();
                padded.extend(["".to_string(), "".to_string(), "".to_string()]);
                let action = action_var(&padded[1]).or_else(|| action_var(&padded[2]));
                if let Some(action) = action.filter(|a| !a.is_empty()) {
                    out.insert(action);
                }
            }
        }
        out
    }

    /// `helpers::assigning_probe` with the probe's name, unless the decisions file answers the
    /// probe: a decision stands in for it as before.
    pub(crate) fn assigning_probe(&mut self, node: NodeRef) -> Option<(String, ProbeArm, ProbeArm)> {
        let (yes, no) = assigning_probe(&self.tree, node)?;
        let target = self.analysis_target.clone();
        let var = self.anonymous_name_in(node, &target, "probe");
        if self.decisions.lookup(&format!("probe:{var}")).is_some() {
            return None;
        }
        Some((var, yes, no))
    }

    /// The shell a runtime probe without a cache variable leaves once the decisions file answers
    /// it: its literal assignments under the answer (`"yes"` takes the found action, a `select()`
    /// each action where its value says), or the cross-compiling action for `ACCEPT`.
    pub(crate) fn decided_run_probe(&mut self, node: NodeRef) -> Option<String> {
        let Some((yes, no, cross)) = assigning_run_probe(&self.tree, node) else {
            // One action does more than assign: a plain answer still picks the other.
            if run_probe_action(&self.tree, node, true).is_none() && run_probe_action(&self.tree, node, false).is_none()
            {
                return None;
            }
            let target = self.analysis_target.clone();
            let var = self.anonymous_name_in(node, &target, "run");
            let Some(dec::DecisionValue::Str(value)) = self.decisions.lookup(&format!("probe:{target}:{var}")) else {
                return None;
            };
            let value = value.clone();
            let shell = run_probe_action(&self.tree, node, value == "yes")?;
            self.decisions.answer(&format!("probe:{target}:{var}"), "probe")?;
            return Some(format!("\n{var}={value}\n{shell}\n"));
        };
        let target = self.analysis_target.clone();
        let var = self.anonymous_name_in(node, &target, "run");
        let decision = self.decisions.answer(&format!("probe:{target}:{var}"), "probe")?;
        let or_colon = |text: &str| {
            if text.is_empty() {
                ":".to_string()
            } else {
                text.to_string()
            }
        };
        let arms = format!(
            "if test \"${var}\" = yes; then\n{}\nelse\n{}\nfi\n",
            or_colon(&yes.shell),
            or_colon(&no.shell)
        );
        match decision {
            dec::DecisionValue::Word(word) if word.name == "ACCEPT" && !cross.is_empty() => {
                Some(format!("\n{cross}\n"))
            }
            dec::DecisionValue::Str(value) => Some(format!("\n{var}={value}\n{arms}")),
            dec::DecisionValue::Select(_) => Some(format!("\n{arms}")),
            _ => None,
        }
    }

    /// Cache variables set by probes with synthesized check names.
    pub(crate) fn probe_bindings(&mut self, node: NodeRef) -> IndexMap<String, df::Value> {
        let mut bindings: IndexMap<String, df::Value> = IndexMap::new();
        for child in node.walk(&self.tree) {
            let (kind, name, args) = {
                let data = &self.tree[child];
                (data.kind, data.name.clone(), data.args.clone())
            };
            let is_call = kind == Kind::Call;
            if is_call
                && let Some((macro_var, standard_cache)) = STANDARD_MACRO_VARIABLES.get(name.as_str())
                && directly_in(&self.tree, child, node)
            {
                // `ac_cv_prog_cc_c99` is `no` when the macro could not switch the compiler: the
                // standard check's failure (`test "$ac_cv_prog_cc_c99" = no` -> `!ac_cv_std_c99`).
                bindings.insert(macro_var.to_string(), df::Value::probe(standard_cache));
            }
            if is_call
                && directly_in(&self.tree, child, node)
                && let Some((var, _, _)) = self.assigning_probe(child)
            {
                bindings.insert(var.clone(), df::Value::probe(&var));
            } else if is_call && PROBES.contains(&name.as_str()) && name != "AC_RUN_IFELSE" {
                let cache = child.enclosing(&self.tree, &["AC_CACHE_CHECK", "AC_CACHE_VAL"]);
                if cache.is_none() {
                    let var = action_var(args.get(1).map(String::as_str).unwrap_or(""));
                    if let Some(var) = var.filter(|v| !v.is_empty()) {
                        bindings.insert(var.clone(), df::Value::probe(&var));
                    }
                }
            } else if is_call
                && directly_in(&self.tree, child, node)
                && (action_probe_cache(&self.tree, child).is_some_and(|c| !c.is_empty()) || self.sees_through(child))
            {
                // Its actions were rendered as `if test "$cache" = yes` around the placeholder,
                // or its expansion tests the cache variable itself.
                let probe_cache = action_probe_cache(&self.tree, child)
                    .filter(|c| !c.is_empty())
                    .or_else(|| subject_cache(&self.tree, child));
                if let Some(probe_cache) = probe_cache.filter(|c| !c.is_empty()) {
                    bindings
                        .entry(probe_cache.clone())
                        .or_insert_with(|| df::Value::probe(&probe_cache));
                }
            } else if is_call
                && directly_in(&self.tree, child, node)
                && !plural_assignment_caches(&self.tree, child).is_empty()
            {
                for probe_cache in plural_assignment_caches(&self.tree, child) {
                    bindings
                        .entry(probe_cache.clone())
                        .or_insert_with(|| df::Value::probe(&probe_cache));
                }
            } else if is_call
                && PROGRAM_LOOKUPS.contains(&name.as_str())
                && !args.is_empty()
                && directly_in(&self.tree, child, node)
            {
                // Program lookups are not modeled: the shell sees the program's
                // plain name (flex: `AC_DEFINE_UNQUOTED([M4], ["$M4"])` after
                // AC_PATH_PROGS_FEATURE_CHECK([M4], [gm4 gnum4 m4], ...)).  Only
                // the body's own lookups: AC_PROG_CXX's internal
                // AC_CHECK_TOOLS(CXX, $ac_tool_prefix$ac_prog) is not a value.
                let (var, value) = program_lookup_value(&name, &args);
                if !var.is_empty() && !value.is_empty() && !value.contains('$') && !value.contains('`') {
                    bindings.insert(var, df::Value::lit(&value));
                }
            }
        }
        bindings
    }

    /// Translate the body's items in order: calls through `call`, nested DEFUNs through
    /// `nested_defun`; the shell text is covered by the dataflow pass.
    pub(crate) fn walk(&mut self, items: &[Item], ctx: &mut Ctx) {
        for item in items {
            let Item::Node(node) = item else { continue }; // covered by the dataflow pass
            if self.tree[*node].kind == Kind::Call {
                self.call(*node, ctx);
            } else {
                self.nested_defun(*node, ctx);
            }
        }
    }

    /// The condition under which `node` runs: the context's guard and the analysis' path
    /// condition for its placeholder, variables nothing sets read as empty.
    pub(crate) fn guard(&mut self, node: NodeRef, ctx: &mut Ctx) -> df::Cond {
        let id = self.tree[node].id;
        let guard = match ctx.analysis.guards.get(&id) {
            Some(guard) => guard.clone(),
            // A placeholder the shell parse never reached (a parse error
            // swallowed it): its condition is not known, not "always".
            None if ctx.analysis.placeholders.contains(&id) => {
                Cond::unknown("shell around the call could not be parsed")
            }
            None => Cond::TRUE,
        };
        let guard = df::substitute_unset(&df::conj([ctx.guard.clone(), guard]), &|name| self.never_set(name));
        let guard = self.host_searches(&guard);
        match &self.project {
            Some(project) => results::package_libs(project, &guard),
            None => guard,
        }
    }

    /// The shell variables the body of `node` does not assign itself and a `variable:<name>`
    /// decision gives one word, with the word: libtool's `pic_mode` (`default` unless
    /// `--with-pic` says otherwise) is set inside a macro the body does not see through, so
    /// what it holds when the script reads it is the entry's to say, once for every test of it.
    pub(crate) fn decided_words(&mut self, node: NodeRef) -> IndexMap<String, String> {
        let node_id = self.tree[node].id;
        let names: Vec<String> = self
            .decisions
            .items()
            .into_iter()
            .filter(|(_, value)| matches!(value, dec::DecisionValue::Str(_)))
            .filter_map(|(key, _)| key.strip_prefix("variable:").map(str::to_string))
            .collect();
        let mut out: IndexMap<String, String> = IndexMap::new();
        for name in names {
            let own = self
                .bodies_assigning()
                .get(&name)
                .is_some_and(|ids| ids.contains(&node_id));
            if self.project.is_none() || own {
                continue;
            }
            if let Ok(Some(decision)) = self.decisions.optional(&format!("variable:{name}"), "variable")
                && let Some(dec::Scalar::Str(word)) = decision.value
            {
                out.insert(name, word);
            }
        }
        out
    }

    /// `guard` with the script's searches of host directories for a registry library's header
    /// taken as successful (`df::substitute_host_headers`), in project mode: the module is the
    /// library here, so what is left of the condition is the option the search sits under.
    pub(crate) fn host_searches(&mut self, guard: &df::Cond) -> df::Cond {
        if self.project.is_none() {
            return guard.clone();
        }
        let found: Vec<(String, String)> = df::host_headers(guard)
            .into_iter()
            .filter_map(|header| libraries::library_of_header(&header).map(|library| (header, library)))
            .collect();
        if found.is_empty() {
            return guard.clone();
        }
        for (header, library) in &found {
            if self.host_headers_found.insert(header.clone()) {
                self.report.note(&format!(
                    "configure.ac: a search of host directories for <{header}>, which the registry's -l{library} \
                     provides; taken as found"
                ));
            }
        }
        df::substitute_host_headers(guard, &|header| found.iter().any(|(known, _)| known == header))
    }

    // -- placing checks under their condition ---------------------------------

    /// `select()` arms for a guard, or None with a reason when it cannot be
    /// split: one dimension at a time (an option, the host OS, the host CPU
    /// or the compiler), since Bazel's select() matches one key.
    pub(crate) fn arms(&mut self, guard: &df::Cond) -> (Option<IndexMap<String, df::Cond>>, String) {
        if !df::flag_atoms(guard).is_empty() {
            let Some(project) = self.project.as_mut() else {
                return (None, "configure option outside project mode".to_string());
            };
            return match lower::flag_arms(guard, project, &[]) {
                None => (
                    None,
                    "condition mixes configure options with each other or with the platform".to_string(),
                ),
                Some(arms) => (Some(arms), String::new()),
            };
        }
        let dimensions: Vec<&str> = [
            ("host OS", !df::host_os_atoms(guard).is_empty()),
            ("host CPU", !df::host_cpu_atoms(guard).is_empty()),
            ("compiler", !df::gnuc_atoms(guard).is_empty()),
        ]
        .into_iter()
        .filter_map(|(name, atoms)| atoms.then_some(name))
        .collect();
        if dimensions.len() > 1 {
            return (
                None,
                format!(
                    "condition mixes {} (one select() dimension at a time)",
                    dimensions.join(" and ")
                ),
            );
        }
        if !df::host_cpu_atoms(guard).is_empty() {
            return (Some(lower::cpu_arms(guard)), String::new());
        }
        if !df::gnuc_atoms(guard).is_empty() {
            return (Some(lower::compiler_arms(guard)), String::new());
        }
        (Some(lower::os_arms(guard)), String::new())
    }

    /// Append checks to the target under `guard` (requires and/or select arms).
    pub(crate) fn place(&mut self, items: &[CheckItem], guard: &df::Cond, ctx: &mut Ctx) {
        let mut calls: Vec<Call> = items.iter().filter_map(|i| i.as_call().cloned()).collect();
        for item in items {
            if let CheckItem::Raw(raw) = item {
                ctx.target.checks.push(CheckItem::Raw(raw.clone()));
            }
        }
        if calls.is_empty() || *guard == Cond::FALSE {
            return;
        }
        if *guard == Cond::TRUE {
            calls = self.volunteered_guards(&calls, ctx);
            if calls.is_empty() {
                return;
            }
        }
        if !lower::platform_atoms(guard) && df::flag_atoms(guard).is_empty() {
            self.place_arm(&calls, Dest::Checks, guard, ctx);
            return;
        }
        let (arms, reason) = self.arms(guard);
        let Some(mut arms) = arms else {
            // Hosts no Bazel platform is hold in no arm of a select() either: without them the
            // condition is often one dimension (BIND's `*-sco3.2v4*` and `mips-sgi-irix*`
            // beside `*-linux*`, or `--enable-threads` under a dozen such hosts).
            let known = lower::on_known_hosts(guard);
            let key = format!("guard:{}:{}", ctx.target.name, check_key(&calls[0]));
            if known != *guard && self.decisions.lookup(&key).is_none() {
                let unmatched: IndexSet<String> = lower::unmatched_patterns(guard).into_iter().collect();
                let unmatched: Vec<String> = unmatched.into_iter().collect();
                self.report.note(&format!(
                    "{}: its condition names hosts no Bazel platform matches ({}); read as never there",
                    check_key(&calls[0]),
                    unmatched.join(", ")
                ));
                let items: Vec<CheckItem> = calls.iter().cloned().map(CheckItem::Call).collect();
                self.place(&items, &known, ctx);
                return;
            }
            if let Some(published) = self.option_variables(&calls, guard, ctx) {
                let items: Vec<CheckItem> = calls.iter().cloned().map(CheckItem::Call).collect();
                self.place(&items, &published, ctx);
                return;
            }
            match self.guard_decision(&calls, guard, ctx, &reason) {
                Some(decision) => self.apply_guard_decision(&calls, &decision, ctx, None),
                None => self.drop(&calls, ctx),
            }
            return;
        };
        if !df::flag_atoms(guard).is_empty() && arms.keys().map(String::as_str).eq([DEFAULT_ARM]) {
            // The option's invocations agree on the condition: plain checks (none, for a
            // condition no invocation meets, as the arms would have been empty).
            if arms[DEFAULT_ARM] != Cond::FALSE {
                let residual = arms[DEFAULT_ARM].clone();
                self.place_arm(&calls, Dest::Checks, &residual, ctx);
            }
            return;
        }
        let unmatched = lower::unmatched_patterns(guard);
        let family = family_of_labels(arms.keys().map(String::as_str));
        if PLATFORM_FAMILIES.contains(&family.as_str()) {
            // Arms other conditions already opened (`case $host_os in linux*)`
            // elsewhere) win over the default arm on their platform, so a
            // check that does not mention their OS has to be in them too.
            let opened: Vec<String> = ctx
                .target
                .selects
                .get(&family)
                .map(|arms| arms.keys().cloned().collect())
                .unwrap_or_default();
            for label in opened {
                if !arms.contains_key(&label) && label != DEFAULT_ARM {
                    let residual = lower::residual(&family, &label, guard);
                    arms.insert(label, residual);
                }
            }
        }
        for (label, residual) in &arms {
            if *residual == Cond::FALSE {
                ctx.target.arm(label, Some(&family)); // keep an (empty) default arm
                continue;
            }
            ctx.target.arm(label, Some(&family));
            let mut copies: Vec<Call> = calls.iter().map(clone).collect();
            if label == DEFAULT_ARM && !unmatched.is_empty() {
                for call in &mut copies {
                    call.comments.push(format!(
                        "host_os patterns without a Bazel constraint: {}",
                        unmatched.join(", ")
                    ));
                }
            }
            let dest = Dest::Arm {
                label: label.clone(),
                family: family.clone(),
            };
            self.place_arm(&copies, dest, residual, ctx);
        }
        ctx.target.arm(DEFAULT_ARM, Some(&family));
    }

    /// A guard over several configure options, or over options and the platform, with the
    /// options read off variables (`lower::option_variables`): each option publishes its state
    /// as an `M4_VARIABLE` in the arms of its own `select()`, and the guard's `requires`
    /// compare against them (BIND's OpenSSL checks, under `--with-openssl`
    /// unless `--enable-native-pkcs11`).  None when the guard has terms the rules cannot
    /// express anyway, when what is left still mixes platform dimensions, or when a `guard:`
    /// decision already answers for these checks.
    pub(crate) fn option_variables(&mut self, calls: &[Call], guard: &df::Cond, ctx: &mut Ctx) -> Option<df::Cond> {
        self.project.as_ref()?;
        if df::flag_atoms(guard).is_empty() || df::has_unknown(guard) {
            return None;
        }
        let key = format!("guard:{}:{}", ctx.target.name, check_key(&calls[0]));
        if self.decisions.lookup(&key).is_some() {
            return None;
        }
        let published = lower::option_variables(guard, self.project.as_ref()?)?;
        self.arms(&published).0.as_ref()?;
        let project = self.project.as_mut()?;
        for name in df::option_names(guard) {
            let variable = lower::option_variable(&name);
            for (state, _) in lower::option_invocations(guard, &name, &*project) {
                let label = if state == DEFAULT_ARM {
                    DEFAULT_ARM.to_string()
                } else {
                    project.label(&name, &state)
                };
                let family = select_family(&project.label(&name, "yes"));
                let call = Call::new("checks.M4_VARIABLE")
                    .arg(variable.as_str())
                    .arg(lower::option_state(&state));
                append_unique(ctx.target.arm(&label, Some(&family)), call);
            }
        }
        Some(published)
    }

    /// Append `calls` to `dest` under `cond`: the condition becomes `requires` entries when the
    /// rules' grammar can express it, otherwise a `guard` decision decides (ALWAYS, NEVER, a
    /// requires list or a select); calls already in `dest` are not repeated.
    pub(crate) fn place_arm(&mut self, calls: &[Call], mut dest: Dest<'_>, cond: &df::Cond, ctx: &mut Ctx) {
        let Some(reqs) = lower::requires_list(cond) else {
            let reason = lower::expression(cond).unknown.unwrap_or_else(|| "?".to_string());
            let Some(decision) = self.guard_decision(calls, cond, ctx, &reason) else {
                self.drop(calls, ctx);
                return;
            };
            self.apply_guard_decision(calls, &decision, ctx, Some(dest));
            return;
        };
        for call in calls {
            let mut call = call.clone();
            if !reqs.is_empty() {
                let existing = strs(call.kwargs.get("requires"));
                let mut requires = existing.clone();
                requires.extend(reqs.iter().filter(|r| !existing.contains(r)).cloned());
                call.kwargs.insert("requires".to_string(), AttrValue::from(requires));
            }
            append_unique(dest.list(&mut ctx.target), call);
        }
    }

    /// Unconditional checks a `guard:` decision nobody asked for applies to: the entry adds a
    /// condition the script lacks (ppp's `<crypt.h>` check after `AC_CHECK_LIB([crypt])`, so a
    /// sysroot with the header and no library does not compile crypt() calls it cannot link).
    /// The key names one check, `guard:<target>:AC_CHECK_HEADER:crypt_h`; a header or function
    /// of a grouped `macros.AC_CHECK_HEADERS([...])` call is split out of the group under its
    /// singular key.  Returns the calls left to place as they were.
    pub(crate) fn volunteered_guards(&mut self, calls: &[Call], ctx: &mut Ctx) -> Vec<Call> {
        let mut remaining: Vec<Call> = Vec::new();
        for call in calls {
            let short = call.fn_name.rsplit('.').next().unwrap_or("").to_string();
            let first = call.args.first();
            if call.fn_name.starts_with("macros.")
                && short.ends_with('S')
                && let Some(first @ AttrValue::List(_)) = first
            {
                let subjects = strs(Some(first));
                let mut kept: Vec<String> = Vec::new();
                for subject in &subjects {
                    let key = format!(
                        "guard:{}:{}:{}",
                        ctx.target.name,
                        &short[..short.len() - 1],
                        slug(subject)
                    );
                    let Some(decision) = self.optional_or_defer(&key, "guard") else {
                        kept.push(subject.clone());
                        continue;
                    };
                    let mut single = clone(call);
                    single.args = std::iter::once(AttrValue::from(vec![subject.clone()]))
                        .chain(call.args.iter().skip(1).cloned())
                        .collect();
                    self.apply_guard_decision(&[single], &decision, ctx, None);
                }
                if !kept.is_empty() {
                    let mut call = call.clone();
                    if kept.len() != subjects.len() {
                        call = clone(&call);
                        call.args = std::iter::once(AttrValue::from(kept))
                            .chain(call.args.iter().skip(1).cloned())
                            .collect();
                    }
                    remaining.push(call);
                }
                continue;
            }
            let key = format!("guard:{}:{}", ctx.target.name, check_key(call));
            match self.optional_or_defer(&key, "guard") {
                None => remaining.push(call.clone()),
                Some(decision) => self.apply_guard_decision(std::slice::from_ref(call), &decision, ctx, None),
            }
        }
        remaining
    }

    /// The `guard:` request for `calls` under a condition the rules cannot express.
    pub(crate) fn guard_decision(
        &mut self,
        calls: &[Call],
        cond: &df::Cond,
        ctx: &mut Ctx,
        reason: &str,
    ) -> Option<dec::Decision> {
        let key = format!("guard:{}:{}", ctx.target.name, check_key(&calls[0]));
        let context: IndexMap<String, dec::ContextValue> = IndexMap::from([
            (
                "checks".to_string(),
                dec::ContextValue::from(calls.iter().map(check_key).collect::<Vec<String>>()),
            ),
            (
                "condition".to_string(),
                dec::ContextValue::from(self.describe_cond(cond)),
            ),
        ]);
        let summary = format!(
            "the condition under which {} runs cannot be expressed ({reason})",
            check_key(&calls[0])
        );
        self.request_or_defer(&key, "guard", ctx, &summary, Some(&context), None, None, None)
    }

    /// Checks left out: what they would have produced is known to be missing,
    /// so conditions over it become decisions instead of dangling requires.
    pub(crate) fn drop(&mut self, calls: &[Call], ctx: &mut Ctx) {
        for call in calls {
            ctx.dropped.extend(provided_names(call));
        }
    }

    /// Apply a `guard` decision to `calls`: NEVER drops them (recording what they would have
    /// produced), a select() puts copies in each arm (platform arms other conditions opened take
    /// the default arm's value), a requires list is attached to them, ALWAYS appends them as
    /// they are.
    pub(crate) fn apply_guard_decision(
        &mut self,
        calls: &[Call],
        decision: &dec::Decision,
        ctx: &mut Ctx,
        dest: Option<Dest<'_>>,
    ) {
        if decision.never() {
            self.drop(calls, ctx);
            return;
        }
        if let Some(arms) = &decision.arms {
            // The default arm is "every other platform": host-OS arms other
            // conditions opened take the default value too (`decided_arms`).
            let (family, select) = decided_arms(arms, ctx);
            for (label, value) in &select {
                ctx.target.arm(label, Some(&family));
                let dec::GuardArm::Requires(value) = value else {
                    continue; // the arm exists; the checks stay out of it
                };
                let mut copies: Vec<Call> = calls.iter().map(clone).collect();
                for call in &mut copies {
                    let mut requires = strs(call.kwargs.get("requires"));
                    requires.extend(value.iter().cloned());
                    if !requires.is_empty() {
                        // ALWAYS as an arm's value is an empty list: no attribute
                        call.kwargs.insert("requires".to_string(), AttrValue::from(requires));
                    }
                }
                let produced: IndexSet<(String, String)> = ctx
                    .target
                    .arm(label, Some(&family))
                    .iter()
                    .filter_map(CheckItem::as_call)
                    .flat_map(produced_keys)
                    .collect();
                for call in copies {
                    if produced_keys(&call).iter().any(|key| produced.contains(key)) {
                        // libpcap checks linux/usbdevice_fs.h twice, with and without
                        // linux/compiler.h, on complementary paths; one decision covers both
                        // calls, and a second producer of the define would be rejected.
                        self.report.note(&format!(
                            "{}: a check producing the same result is already in the {label} arm; this copy is left out",
                            check_key(&call)
                        ));
                        continue;
                    }
                    append_unique(ctx.target.arm(label, Some(&family)), call);
                }
            }
            ctx.target.arm(DEFAULT_ARM, Some(&family));
            return;
        }
        let mut dest = dest.unwrap_or(Dest::Checks);
        for call in calls {
            let mut call = call.clone();
            if let Some(requires) = &decision.requires
                && !requires.is_empty()
            {
                let mut all = strs(call.kwargs.get("requires"));
                all.extend(requires.iter().cloned());
                call.kwargs.insert("requires".to_string(), AttrValue::from(all));
            }
            append_unique(dest.list(&mut ctx.target), call);
        }
    }

    /// A macro call expanded inside the body being translated, dispatched by what it is: libtool
    /// noise, a gnulib module macro in project mode (a dep on its port or inlined), warning-flag
    /// macros (noted), shared probe helpers (their own target or a port), inline helper macros
    /// (list calls with the guard as condition), a ported macro (a dep), a selected macro (a
    /// dep, or inlined in project mode), anything else a `macro` decision.
    pub(crate) fn nested_defun(&mut self, node: NodeRef, ctx: &mut Ctx) {
        let (name, is_internal, loc_file, args) = {
            let data = &self.tree[node];
            (
                data.name.clone(),
                data.is_internal(),
                data.loc_file(),
                data.args.clone(),
            )
        };
        if is_internal {
            return;
        }
        if let Some(taken) = self.pkg_taken(node) {
            if taken {
                // the action the verdict picked: its calls are the caller's own
                if name == PKG_FOUND && self.project.is_some() && args.first().is_some_and(|a| !a.trim().is_empty()) {
                    // Looked for on several paths (`--with-x` given as `auto`, or as `yes`): found
                    // on any of them.
                    let guard = self.guard(node, ctx);
                    let variable = format!("{}_LIBS", args[0].trim());
                    let state = self.state();
                    let known = state.pkg_conditions.get(&variable).cloned().unwrap_or(Cond::FALSE);
                    state.pkg_conditions.insert(variable, df::disj([known, guard]));
                }
                let items = self.tree[node].items.clone();
                self.walk(&items, ctx);
            }
            return;
        }
        if let Some(file) = &loc_file
            && LIBTOOL_FILES.contains(&basename(file).as_str())
        {
            self.libtool_note(&name);
            return;
        }
        let guard = self.guard(node, ctx);
        if (name == "AC_LIB_HAVE_LINKFLAGS" || name == "AC_LIB_LINKFLAGS") && self.project.is_some() {
            let items = self.lib_linkflags(node, &name);
            self.place(&items, &guard, ctx);
            return;
        }
        if self.project.is_some() && self.gnulib_project_macro(node, ctx, &guard) {
            return;
        }
        if WARNING_MACROS.contains(&name.as_str()) {
            self.report.note(&format!(
                "{name}: compiler warning flags are not modeled (set copts instead)"
            ));
            return;
        }
        if HELPER_TARGET_MACROS.contains_key(name.as_str()) {
            self.helper_target(node, ctx, &guard);
            return;
        }
        if let Some(fn_name) = HELPER_INLINE_MACROS.get(name.as_str()) {
            let mut call = Call::new(*fn_name);
            call.args = vec![AttrValue::from(
                args.first().map(|a| m4args::words(a)).unwrap_or_default(),
            )];
            call.comments = vec![self.source_comment(node, ctx)];
            call.returns_list = true;
            let lowered = lower::expression(&guard);
            if lowered.ok()
                && let Some(expr) = lowered.expr.as_ref().filter(|e| !e.is_empty())
            {
                call.kwargs
                    .insert("condition".to_string(), AttrValue::from(expr.clone()));
            } else if !lowered.ok() {
                let reason = lowered.unknown.clone().unwrap_or_else(|| "?".to_string());
                let Some(decision) = self.guard_decision(std::slice::from_ref(&call), &guard, ctx, &reason) else {
                    return;
                };
                if decision.never() {
                    return;
                }
                if let Some(requires) = &decision.requires {
                    call.kwargs
                        .insert("condition".to_string(), AttrValue::from(requires.join(" && ")));
                }
            }
            ctx.target.checks.push(CheckItem::Call(call));
            let result = self.harvest_requires(node, ctx);
            self.defer(result);
            return;
        }
        let comment = when(&self.source_comment(node, ctx), &guard);
        let resolution = if self.index.is_some() {
            let library = self.gnulib_file(loc_file.as_deref());
            self.ports().resolve(&name, loc_file.as_deref(), library)
        } else {
            None
        };
        if self.is_flattened(node) {
            self.inline(node, ctx, &guard);
            return;
        }
        if let Some(resolution) = &resolution
            && resolution.exact()
            && (!self.is_selected(node) || self.gnulib_file(loc_file.as_deref()))
        {
            self.add_port_dep(resolution, ctx, &comment);
            return;
        }
        if self.project.is_some() && self.is_selected(node) {
            // The project's own macro: its checks see everything configure
            // defined before the call, so it expands into the caller.
            self.report.inlined.insert(name.clone());
            self.inline(node, ctx, &guard);
            return;
        }
        if self.is_selected(node) && (self.project.is_none() || args.is_empty()) {
            let target_name = self.target_name(node);
            let label = self.local_label(&target_name, loc_file.as_deref(), ctx);
            ctx.target.add_dep(&label, Some(&comment));
            return;
        }
        if resolution.is_none() && BUILTIN_RE.is_match(&name) && !self.is_selected(node) {
            // automake / autoconf machinery defined after the prelude
            // (AM_COND_IF, AM_MISSING_PROG, ...): nothing a port needs.
            self.report.note(&format!("{name}: autotools machinery; dropped"));
            return;
        }
        let Some(resolution) = resolution.filter(|_| args.is_empty()) else {
            // A parameterized helper (or an unknown macro): expand it in place.
            self.report.inlined.insert(name.clone());
            self.inline(node, ctx, &guard);
            return;
        };
        self.add_port_dep(
            &resolution,
            ctx,
            &format!("{name} (not ported individually; package aggregate)"),
        );
    }

    /// Expand a nested macro in place: its own analysis, seeded by the caller's, its items
    /// walked in an inner context under `guard`, and what it assigned settled into the caller's
    /// analysis.
    pub(crate) fn inline(&mut self, node: NodeRef, ctx: &mut Ctx, guard: &df::Cond) {
        let id = self.tree[node].id;
        self.analysis_target = ctx.target.name.clone();
        self.analysis_guard = guard.clone();
        let analysis = self.analyze(node, Some(&ctx.analysis));
        let cache = ctx.cache.clone();
        let call_guard = ctx.analysis.guards.get(&id).cloned().unwrap_or(Cond::TRUE);
        self.with_inner(ctx, cache, None, guard.clone(), |translator, inner| {
            let outer = std::mem::replace(&mut inner.analysis, analysis);
            if translator.project.is_some() {
                translator.record_list_appends(node, &inner.analysis, guard);
            }
            let items = translator.tree[node].items.clone();
            translator.walk(&items, inner);
            let inner_analysis = std::mem::replace(&mut inner.analysis, outer);
            Self::settle(&inner_analysis, &mut inner.analysis, &call_guard);
        });
    }

    /// What an inlined macro assigned, as the caller's later calls see it: the caller's analysis ran
    /// before the macro's, so its state is updated by hand (nasm's PA_FIND_FUNC: each `_PA_FIND_FUNC`
    /// copies the probe's result into `pa_find_func_found`, which the next one tests).  An unconditional
    /// assignment under an unconditional call is the new value; anything else voids a literal the
    /// caller held, so a test consults nothing stale.  `guard` is the call's condition within the
    /// caller's own body (the caller's enclosing conditions apply to both alike).
    pub(crate) fn settle(inner: &df::Analysis, outer: &mut df::Analysis, guard: &df::Cond) {
        if outer.evaluator.is_none() || inner.evaluator.is_none() {
            return;
        }
        for (var, assignments) in &inner.assigns {
            outer
                .inherited
                .entry(var.clone())
                .or_default()
                .extend(assignments.iter().map(|a| df::Assignment {
                    cond: df::conj([guard.clone(), a.cond.clone()]),
                    value: a.value.clone(),
                    text: a.text.clone(),
                }));
            let Some(last) = assignments.last() else { continue };
            let evaluator = outer.evaluator.as_mut().expect("checked above");
            if *guard == Cond::TRUE && last.cond == Cond::TRUE && !matches!(last.value, df::Value::UnknownValue { .. })
            {
                evaluator.state.insert(var.clone(), Some(last.value.clone()));
            } else {
                if matches!(evaluator.state.get(var), Some(Some(df::Value::Lit { .. }))) {
                    evaluator.state.insert(var.clone(), None);
                }
                // The conditional literal stays known under its path, for a later call on the
                // same path (a pkg-config found action appending to the variable the macro set).
                if matches!(last.value, df::Value::Lit { .. }) {
                    evaluator.branch_state.insert(
                        var.clone(),
                        (df::conj([guard.clone(), last.cond.clone()]), last.value.clone()),
                    );
                }
            }
        }
    }

    /// Literal words an inlined macro assigns or appends to a shell variable, under the call's
    /// guard: an inlined macro's analysis is its own, so the caller's program lists (coreutils'
    /// `optional_bin_progs`, fed by `gl_ADD_PROG([optional_bin_progs], [cat])`) read them from here.
    pub(crate) fn record_list_appends(&mut self, node: NodeRef, analysis: &df::Analysis, guard: &df::Cond) {
        let (name, args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let first = args
            .first()
            .map(|a| a.split('\n').next().unwrap_or("").trim().to_string())
            .unwrap_or_default();
        let where_ = if first.is_empty() {
            name
        } else {
            format!(
                "{name}([{}])",
                args.iter().take(2).map(|a| a.trim()).collect::<Vec<_>>().join(", ")
            )
        };
        for (var, assignments) in &analysis.assigns {
            for assignment in assignments {
                let Some(value) = assignment_value(&assignment.text, var) else {
                    continue;
                };
                let rest = without_self_reference(&value, var);
                if rest.trim().is_empty() || rest.contains('$') || rest.contains('`') {
                    continue;
                }
                let cond = df::conj([guard.clone(), df::substitute_empty(&assignment.cond, var)]);
                if cond == Cond::FALSE {
                    continue;
                }
                let words: Vec<&str> = rest.split_whitespace().collect();
                if STDC_INDICATOR_RE.is_match(var) && words == ["1"] && cond == Cond::TRUE {
                    // gl_INIT's `GL_STDC_BIT_WIDTH=1` (see `variables`).
                    let state = self.state();
                    if !state.indicator_substs.contains(var) {
                        state.indicator_substs.push(var.clone());
                    }
                    continue;
                }
                self.state()
                    .shell_list_appends
                    .entry(var.clone())
                    .or_default()
                    .extend(words.iter().map(|w| (w.to_string(), cond.clone(), where_.clone())));
            }
        }
    }

    /// Record the @GNULIB_X@ substitution an indicator macro of gl_INIT turns on.
    ///
    /// In the tests' gl_INIT the indicator is $gl_module_indicator_condition
    /// (= IN_<PKG>_GNULIB_TESTS): the library's headers must not enable the
    /// module (sed's lib/stdio.h would call rpl_fopen with no fopen.c).
    /// gl_MODULE_INDICATOR_SET_VARIABLE expands to `GL_GNULIB_X=1` (or
    /// `GL_M4_GNULIB_X=1` under gl_MODULE_INDICATOR_PREFIX) in the library's
    /// gl_INIT and to the `|| $gl_module_indicator_condition` form in the
    /// tests' (gnulib-common.m4); the expanded shell says which.
    pub(crate) fn indicator_subst(&mut self, subst: &str, node: NodeRef, ctx: Option<&mut Ctx>) {
        let shell: String = node
            .walk(&self.tree)
            .into_iter()
            .map(|n| self.tree[n].shell())
            .collect();
        let in_tests = !INDICATOR_ONE_RE.is_match(&shell);
        let condition = match ctx {
            Some(ctx) => self.shell_literal("$gl_module_indicator_condition", ctx, 0),
            None => None,
        };
        let state = self.state();
        if in_tests && let Some(condition) = condition.filter(|c| !c.is_empty() && c != "1") {
            if !state.indicator_substs.iter().any(|s| s == subst) {
                // a module of the library stays 1
                state.indicator_test_substs.insert(subst.to_string(), condition);
            }
        } else {
            state.indicator_substs.push(subst.to_string());
            state.indicator_test_substs.shift_remove(subst);
        }
    }

    /// gl_INIT conventions: conditionals, conditional headers, indicators.
    pub(crate) fn gnulib_project_macro(&mut self, node: NodeRef, ctx: &mut Ctx, guard: &df::Cond) -> bool {
        let (name, mut args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        args.extend(["".to_string(), "".to_string()]);
        if name == "gl_CONDITIONAL" {
            let cond_name = args[0].trim().to_string();
            let cond = self.test_condition(&args[1], Some(ctx), guard);
            self.state()
                .src_conditions
                .entry(cond_name)
                .or_default()
                .push(df::conj([guard.clone(), cond]));
            return true;
        }
        if name == "gl_CONDITIONAL_HEADER" {
            self.conditional_header(args[0].trim(), ctx, guard);
            return true;
        }
        if self.indicator_macro(node, ctx, guard) {
            return true;
        }
        if ["gl_LIBOBJ", "gl_REPLACE_FUNCS", "AC_LIBOBJ", "AC_REPLACE_FUNCS"].contains(&name.as_str()) {
            // Inside gl_INIT, AC_LIBOBJ is pushdef'd to gl_LIBOBJ: the range is
            // named after the macro as called.
            let words = m4args::words(&args[0]);
            if name.ends_with("REPLACE_FUNCS") && !words.is_empty() {
                // AC_CHECK_FUNCS, plus AC_LIBOBJ for each function found missing (tcpdump's
                // `AC_REPLACE_FUNCS(... getopt_long)`: HAVE_GETOPT_LONG picks the getopt.h
                // tcpdump.c includes, and missing/getopt_long.c is compiled only without it).
                // A member a `check:` / `define:` IGNORE decision names is probed by a port
                // already (bash's strnlen, through printf-posix): the probe goes, the
                // replacement keeps following the port's cache variable.
                let mut probed: Vec<String> = Vec::new();
                for word in &words {
                    if !self.dropped_by_decision("check", &cache_var("AC_CHECK_FUNCS", word))
                        && !self.dropped_by_decision("define", &define_of("AC_CHECK_FUNCS", word))
                    {
                        probed.push(word.clone());
                    }
                }
                if !probed.is_empty() {
                    let mut call = Call::new("macros.AC_CHECK_FUNCS");
                    call.args = vec![AttrValue::from(probed)];
                    call.returns_list = true;
                    self.place(&[CheckItem::Call(call)], guard, ctx);
                }
                for word in &words {
                    let cond = df::conj([guard.clone(), df::neg(Cond::truthy(&cache_var("AC_CHECK_FUNCS", word)))]);
                    self.libobj(word, &cond);
                }
                return true;
            }
            for word in &words {
                self.libobj(word, guard);
            }
            return true;
        }
        if name == "AM_INIT_AUTOMAKE" {
            self.state().automake = true;
            return true;
        }
        if name == "AM_CONDITIONAL" {
            if !args[0].trim().is_empty() {
                let cond = self.test_condition(&args[1], Some(ctx), guard);
                let state = self.state();
                state
                    .am_conditionals
                    .insert(args[0].trim().to_string(), df::conj([guard.clone(), cond]));
                state
                    .am_conditional_tests
                    .insert(args[0].trim().to_string(), args[1].clone());
            }
            return true;
        }
        if name == "AM_COND_IF" {
            // ppp's `AM_COND_IF([LINUX], [AC_CHECK_HEADERS([linux/if_packet.h ...])])`: the
            // synthesized `if <LINUX's test>` (`cond_if_shell`) guards the children.
            let items = self.tree[node].items.clone();
            self.walk(&items, ctx);
            return true;
        }
        [
            "gl_COMMON",
            "gl_COMMON_BODY",
            "gl_ASSERT_NO_GNULIB_POSIXCHECK",
            "gl_ASSERT_NO_GNULIB_TESTS",
            "gl_PROG_AR_RANLIB",
            "gl_FILE_LIST",
            "gl_LIBSOURCES",
            "AM_MISSING_PROG",
            "AM_SILENT_RULES",
            "AM_MAINTAINER_MODE",
        ]
        .contains(&name.as_str())
    }

    /// gl_CONDITIONAL_HEADER([stdckdint.h]): GL_GENERATE_STDCKDINT_H is true when the shell
    /// variable STDCKDINT_H is non-empty (a module whose code gnulib-comp.m4 carries inline, as the
    /// newer header modules do: no m4 file, so no port provides the variable).
    pub(crate) fn conditional_header(&mut self, header: &str, ctx: &mut Ctx, guard: &df::Cond) {
        let shell_var = shell_ident(header);
        let var = format!("GL_GENERATE_{shell_var}");
        self.state().cond_headers.insert(header.to_string(), var.clone());
        // The module's code sets GL_GENERATE_X_H=true/false (older code
        // set X_H to the header's name); a variable the body never assigns
        // belongs to a ported macro, whose port provides the result.
        let mut cond = self.test_condition(&format!("test \"${var}\" = true"), Some(ctx), guard);
        if !Self::settles(&cond, &var) {
            cond = self.test_condition(&format!("test -n \"${shell_var}\""), Some(ctx), guard);
        }
        if Self::settles(&cond, &shell_var) && Self::settles(&cond, &var) {
            let cond = df::conj([guard.clone(), cond]);
            let state = self.state();
            let combined = match state.header_conditions.get(&var) {
                Some(existing) => df::disj([existing.clone(), cond]),
                None => cond,
            };
            state.header_conditions.insert(var, combined);
        }
    }

    /// The module indicator macros of gl_INIT (gl_MODULE_INDICATOR and its variants,
    /// gl_<HEADER>_MODULE_INDICATOR): the GNULIB_* defines and substitutions they turn on.
    pub(crate) fn indicator_macro(&mut self, node: NodeRef, ctx: &mut Ctx, guard: &df::Cond) -> bool {
        let (name, mut args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        args.extend(["".to_string(), "".to_string()]);
        if name == "gl_MODULE_INDICATOR" || name == "gl_MODULE_INDICATOR_FOR_TESTS" {
            // GNULIB_<MODULE> is 1 for a module of the library; called from the
            // tests' gl_INIT it is IN_<PACKAGE>_GNULIB_TESTS (0 in the library,
            // 1 in the tests), and gl_MODULE_INDICATOR_FOR_TESTS defines
            // GNULIB_TEST_<MODULE>.  The expanded AC_DEFINE carries name and
            // value; the last definition wins in config.h, as in configure.
            let mut defined = false;
            let mut defines = node.calls(&self.tree, Some("AC_DEFINE_UNQUOTED"));
            defines.extend(node.calls(&self.tree, Some("AC_DEFINE")));
            for define in defines {
                let Some((define_name, mut value)) = expanded_define(&self.tree, define) else {
                    continue;
                };
                defined = true;
                // In the tests part of gl_INIT the value is the shell variable
                // gl_module_indicator_condition (= $<pkg>tests_WITNESS =
                // IN_<PKG>_GNULIB_TESTS); the body's assignments say what.
                if value.starts_with('$') {
                    value = self
                        .shell_literal(&value, ctx, 0)
                        .filter(|v| !v.is_empty())
                        .unwrap_or(value);
                }
                let state = self.state();
                if name == "gl_MODULE_INDICATOR" && value == "1" {
                    state.indicator_defines.push(define_name);
                } else {
                    state.indicator_test_defines.insert(define_name, literal(&value));
                }
            }
            if !defined && name == "gl_MODULE_INDICATOR" {
                let define_name = format!("GNULIB_{}", shell_ident(args[0].trim()));
                self.state().indicator_defines.push(define_name);
            }
            return true;
        }
        if name == "gl_MODULE_INDICATOR_INIT_VARIABLE" || name == "gl_MODULE_INDICATOR_SET_VARIABLE" {
            // Called directly from gl_INIT (`gl_MODULE_INDICATOR_INIT_VARIABLE([GNULIB_STDIO_H_SIGPIPE],
            // [1])`, `gl_MODULE_INDICATOR_SET_VARIABLE([GNULIB_UNISTD_H_GETOPT])`): a wrapper header's
            // @GNULIB_X@ that no gl_<HEADER>_MODULE_INDICATOR spells.  sigpipe turns on three headers'
            // SIGPIPE indicators this way: stdio.h then renames printf to the EPIPE-emulating
            // replacement and signal.h defines SIGPIPE where the system lacks it.  A 0 is what the
            // ports' defaults hold already, and so are the header ports' own `_MODULE_INDICATOR_DEFAULTS`
            // initializations (`GNULIB_MDA_GCVT` 1 in stdlib_h.m4), which m4_require hoists out of
            // gl_INIT to configure's top level: only the calls inside gl_INIT's body (gnulib-comp.m4,
            // expanded inline; an AM_COND_IF block may lie between) are a module's.  Under a
            // condition (getopt-posix's, inside `AM_COND_IF([GL_COND_OBJ_GETOPT])`) the
            // substitution carries it; the default stands where it fails.
            let mut value = "1".to_string();
            if name == "gl_MODULE_INDICATOR_INIT_VARIABLE" {
                value = if args.len() > 1 && !args[1].trim().is_empty() {
                    args[1].trim().to_string()
                } else {
                    "0".to_string()
                };
            }
            let defuns: Vec<NodeRef> = node
                .ancestors(&self.tree)
                .filter(|a| self.tree[*a].kind == Kind::Defun)
                .collect();
            let in_gl_init = defuns.iter().any(|a| self.is_flattened(*a));
            if value != "0" && in_gl_init {
                let subst = NON_ALNUM_RE.replace_all(args[0].trim(), "_").into_owned();
                if *guard == Cond::TRUE {
                    self.indicator_subst(&subst, node, Some(ctx));
                } else if !self.state_ref().indicator_substs.contains(&subst) {
                    let mut call = Call::new("checks.AC_SUBST");
                    call.args = vec![AttrValue::from(subst), AttrValue::from(1i64)];
                    call.comments.push(format!(
                        "{}: a header indicator under its module's condition; the port's default 0 stands where it fails",
                        self.source_comment(node, ctx)
                    ));
                    self.place(&[CheckItem::Call(call)], guard, ctx);
                }
            }
            return true;
        }
        if MODULE_INDICATOR_RE.is_match(&name) {
            let subst = format!("GNULIB_{}", shell_ident(args[0].trim()));
            self.indicator_subst(&subst, node, Some(ctx));
            // gl_<HEADER>_MODULE_INDICATOR also runs gl_MODULE_INDICATOR_FOR_TESTS:
            // GNULIB_TEST_<MODULE> in config.h.
            let mut defines = node.calls(&self.tree, Some("AC_DEFINE"));
            defines.extend(node.calls(&self.tree, Some("AC_DEFINE_UNQUOTED")));
            for define in defines {
                if let Some((define_name, value)) = expanded_define(&self.tree, define)
                    && define_name.starts_with("GNULIB_TEST_")
                {
                    self.state().indicator_test_defines.insert(define_name, literal(&value));
                }
            }
            return true;
        }
        false
    }

    /// True when `cond` is known and does not still hang on `var` itself.
    pub(crate) fn settles(cond: &df::Cond, var: &str) -> bool {
        !matches!(cond, Cond::Unknown { .. }) && !describe(cond).contains(var)
    }

    /// The condition of a `gl_CONDITIONAL([..], [test ...])` second argument,
    /// evaluated against the enclosing body's variables when `ctx` is given.
    pub(crate) fn test_condition(&mut self, test: &str, ctx: Option<&mut Ctx>, guard: &df::Cond) -> df::Cond {
        let mut shell = m4args::neutralize_macros(&m4args::quadrigraphs(&m4args::strip_m4(test)), None)
            .trim()
            .to_string();
        if shell.is_empty() {
            return Cond::TRUE;
        }
        if shell == "false" {
            return Cond::FALSE;
        }
        if shell.contains("! {") {
            // tree-sitter-bash reads `! { a || b; }` as a command named `{`;
            // the groups mean the same as subshells in a condition.
            shell = BRACE_OPEN_RE
                .replace_all(&BRACE_CLOSE_RE.replace_all(&shell, "; )"), "( ")
                .into_owned();
        }
        let joined = shell.split_whitespace().collect::<Vec<_>>().join(" ");
        let has_evaluator = |ctx: &Option<&mut Ctx>| ctx.as_ref().is_some_and(|c| c.analysis.evaluator.is_some());
        if let Some(case) = CASE_CONDITION_RE.captures(&joined)
            && case[3] != case[4]
        {
            let var = case[1].to_string();
            let patterns: Vec<String> = case[2].split('|').map(|p| p.trim().to_string()).collect();
            let cond = if var == "host_os" || var == "host" {
                Cond::HostOs { patterns }
            } else if has_evaluator(&ctx) {
                let ctx = ctx.expect("checked above");
                ctx.analysis
                    .with_evaluator(|evaluator| evaluator.match_(&var, &patterns))
                    .expect("the analysis has an evaluator")
            } else {
                df::Evaluator::default().match_(&var, &patterns)
            };
            return if &case[3] == "true" || &case[3] == ":" {
                cond
            } else {
                df::neg(cond)
            };
        }
        // NOTE(port): the Python lets the parser's ValueError escape; so does this.
        let seq = sh::parse(&format!("if {shell}; then :; fi\n")).unwrap_or_else(|e| panic!("{e}"));
        if seq.stmts.len() == 1
            && let sh::Stmt::If(if_statement) = &seq.stmts[0]
            && let Some((Some(expr), _)) = if_statement.branches.first()
        {
            if has_evaluator(&ctx) {
                let ctx = ctx.expect("checked above");
                return ctx
                    .analysis
                    .with_evaluator(|evaluator| evaluator.condition_of(expr, guard.clone()))
                    .expect("the analysis has an evaluator");
            }
            return df::Evaluator::default().expr(expr);
        }
        Cond::unknown(&shell)
    }

    /// Record `GL_COND_OBJ_<NAME>` for an AC_LIBOBJ / gl_LIBOBJ argument under `guard`.
    pub(crate) fn libobj(&mut self, name: &str, guard: &df::Cond) {
        let cond_name = format!("GL_COND_OBJ_{}", shell_ident(name.trim()));
        let state = self.state();
        state
            .src_conditions
            .entry(cond_name.clone())
            .or_default()
            .push(guard.clone());
        state
            .libobj_names
            .entry(cond_name)
            .or_insert_with(|| name.trim().to_string());
    }

    /// A hand port whose target is named after the check it carries.
    ///
    /// Shared probes (`gl_CHECK_FUNCS_ANDROID([newlocale])`, `AC_CHECK_DECLS_ONCE
    /// ([alarm])`) live in exactly one port each, under the define, the cache
    /// variable or the `MACRO_subject` name; a project that repeats the call
    /// at its top level must depend on that port, not probe again.
    pub(crate) fn port_for_check(&mut self, candidates: &[String]) -> Option<Resolution> {
        if self.index.is_none() || self.project.is_none() {
            return None;
        }
        let index = self.ports();
        for candidate in candidates {
            if let Some(resolution) = index.resolve(candidate, None, false)
                && resolution.exact()
            {
                return Some(resolution);
            }
            let ports = index.by_name.get(candidate).map(Vec::as_slice).unwrap_or(&[]);
            if ports.len() == 1 {
                // The target itself is usually private to its package: depend
                // on the package aggregate, which carries it.
                let port = &index.ports[ports[0]];
                return Some(Resolution {
                    label: port.label(None),
                    package: port.package.clone(),
                    target: None,
                    reason: Reason::File,
                });
            }
        }
        None
    }

    /// A shared probe macro (HELPER_TARGET_MACROS, AC_FUNC_X style): a dep on the port that
    /// carries the probe when one does, else one helper target per (macro, function) in the
    /// package, so several modules can depend on the same probe and define.
    pub(crate) fn helper_target(&mut self, node: NodeRef, ctx: &mut Ctx, guard: &df::Cond) {
        let (node_name, args, loc_file, loc_line) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone(), data.loc_file(), data.loc_line())
        };
        let func = args.first().map(|a| a.trim()).unwrap_or("").to_string();
        let name = format!("{node_name}_{}", slug(&func));
        let port = self.port_for_check(&[
            name.clone(),
            format!("HAVE_{}", cache_name(&func).to_uppercase()),
            format!("ac_cv_func_{}", cache_name(&func)),
        ]);
        if let Some(port) = port {
            let comment = when(
                &format!("{} (the port's shared probe)", self.source_comment(node, ctx)),
                guard,
            );
            self.add_port_dep(&port, ctx, &comment);
            return;
        }
        let package = self
            .packages
            .get_mut(&ctx.package)
            .expect("the context's package is registered in the translator's packages");
        if package.target(&name).is_none() {
            let mut kwargs: IndexMap<String, AttrValue> = IndexMap::new();
            if args.len() > 1 && !args[1].trim().is_empty() {
                kwargs.insert("includes".to_string(), AttrValue::from(includes_arg(&args[1])));
            }
            let mut call = Call::new(HELPER_TARGET_MACROS[node_name.as_str()]);
            call.args = vec![AttrValue::from(vec![func.clone()])];
            call.kwargs = kwargs;
            call.returns_list = true;
            let mut helper = Target::new(name.clone());
            helper.checks = vec![CheckItem::Call(call)];
            helper.loc = Some(Loc::new(
                loc_file.unwrap_or_else(|| "?".to_string()),
                loc_line.and_then(|line| u32::try_from(line).ok()),
            ));
            helper.helper = true;
            helper.comments.push(format!(
                "{node_name}([{func}]{}): shared probe and define; its own target so other modules can depend on it.",
                if args.len() > 1 { ", [...]" } else { "" }
            ));
            package.targets.push(helper);
        }
        let comment = when(&self.source_comment(node, ctx), guard);
        ctx.target.add_dep(&format!(":{name}"), Some(&comment));
    }

    // -- leaf calls -----------------------------------------------------------

    /// Dispatch for one macro call of the body: AC_REQUIRE, the cache and transparent wrappers,
    /// AC_LANG_*, project-mode structural macros, ignored macros, then a `m_<NAME>` handler
    /// when the translator has one, a dep on the port when the index knows the macro, a builtin
    /// translation, or a `macro` decision.
    pub(crate) fn call(&mut self, node: NodeRef, ctx: &mut Ctx) {
        let (name, args, loc_file) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone(), data.loc_file())
        };
        if name == "AC_REQUIRE" {
            if !args.is_empty() {
                let when = self.guard(node, ctx);
                let result = self.require(&args[0], ctx, None, &when);
                self.defer(result);
            }
            return;
        }
        if TRANSPARENT.contains(&name.as_str()) {
            self.cache_check(node, ctx);
            return;
        }
        if self.project.is_some() {
            let guard = self.guard(node, ctx);
            if self.gnulib_project_macro(node, ctx, &guard) {
                return;
            }
        }
        let language = |args: &[String]| {
            let key = args.first().map(|a| a.trim()).unwrap_or("C");
            LANGUAGES.get(key).copied().unwrap_or("c").to_string()
        };
        if name == "AC_LANG_PUSH" {
            ctx.lang.push(language(&args));
            return;
        }
        if name == "AC_LANG_POP" {
            if ctx.lang.len() > 1 {
                ctx.lang.pop();
            }
            return;
        }
        if name == "AC_LANG" {
            *ctx.lang.last_mut().expect("the AC_LANG stack is never empty") = language(&args);
            return;
        }
        if self.project.is_some() && self.project_call(node, ctx) {
            return;
        }
        if IGNORED.contains(&name.as_str())
            || ["AC_INIT", "AC_CONFIG_HEADERS", "AC_CONFIG_FILES", "AM_INIT_AUTOMAKE"].contains(&name.as_str())
        {
            return;
        }

        let comment = self.source_comment(node, ctx);
        // The Python's `getattr(self, "_m_" + name)`, its alias assignments
        // (`_m_AC_ARG_WITH = _m_AC_ARG_ENABLE`) spelled as the same arm.
        let handled: Option<Vec<CheckItem>> = match name.as_str() {
            "AC_DEFINE" => Some(self.m_AC_DEFINE(node, ctx, false)),
            "AC_DEFINE_UNQUOTED" => Some(self.m_AC_DEFINE_UNQUOTED(node, ctx)),
            "AC_SUBST" => Some(self.m_AC_SUBST(node, ctx)),
            "AC_CHECK_HEADERS" | "AC_CHECK_HEADERS_ONCE" => Some(self.m_AC_CHECK_HEADERS(node, ctx)),
            "AC_CHECK_FUNCS" | "AC_CHECK_FUNCS_ONCE" => Some(self.m_AC_CHECK_FUNCS(node, ctx)),
            "AC_REPLACE_FUNCS" => Some(self.m_AC_REPLACE_FUNCS(node, ctx)),
            "AC_CHECK_DECLS" | "AC_CHECK_DECLS_ONCE" => Some(self.m_AC_CHECK_DECLS(node, ctx)),
            "AC_CHECK_TYPES" => Some(self.m_AC_CHECK_TYPES(node, ctx)),
            "AC_CHECK_MEMBERS" => Some(self.m_AC_CHECK_MEMBERS(node, ctx)),
            "AC_CHECK_HEADER" => Some(self.m_AC_CHECK_HEADER(node, ctx)),
            "AC_CHECK_FUNC" => Some(self.m_AC_CHECK_FUNC(node, ctx)),
            "AC_CHECK_DECL" => Some(self.m_AC_CHECK_DECL(node, ctx)),
            "AC_CHECK_MEMBER" => Some(self.m_AC_CHECK_MEMBER(node, ctx)),
            "AC_CHECK_TYPE" => Some(self.m_AC_CHECK_TYPE(node, ctx)),
            "AX_CXX_COMPILE_STDCXX" => Some(self.m_AX_CXX_COMPILE_STDCXX(node, ctx)),
            "AX_CXX_COMPILE_STDCXX_11" => Some(self.m_AX_CXX_COMPILE_STDCXX_11(node, ctx)),
            "AX_CXX_COMPILE_STDCXX_14" => Some(self.m_AX_CXX_COMPILE_STDCXX_14(node, ctx)),
            "AX_CXX_COMPILE_STDCXX_17" => Some(self.m_AX_CXX_COMPILE_STDCXX_17(node, ctx)),
            "AC_PROG_CC_C99" => Some(self.m_AC_PROG_CC_C99(node, ctx)),
            "AC_PROG_CC_STDC" => Some(self.m_AC_PROG_CC_STDC(node, ctx)),
            "AC_CHECK_SIZEOF" => Some(self.m_AC_CHECK_SIZEOF(node, ctx)),
            "AC_CHECK_ALIGNOF" => Some(self.m_AC_CHECK_ALIGNOF(node, ctx)),
            "AC_COMPUTE_INT" => Some(self.m_AC_COMPUTE_INT(node, ctx)),
            "AC_CHECK_LIB" => Some(self.m_AC_CHECK_LIB(node, ctx)),
            "AC_SEARCH_LIBS" => Some(self.m_AC_SEARCH_LIBS(node, ctx)),
            "AC_PATH_PROGS_FEATURE_CHECK" => Some(self.m_AC_PATH_PROGS_FEATURE_CHECK(node, ctx)),
            "AC_CHECK_PROG" => Some(self.m_AC_CHECK_PROG(node, ctx)),
            "AC_CHECK_TOOL" | "AC_PATH_PROG" | "AC_PATH_TOOL" => Some(self.m_AC_CHECK_TOOL(node, ctx)),
            "AC_CHECK_PROGS" | "AC_PATH_PROGS" => Some(self.m_AC_CHECK_PROGS(node, ctx)),
            "AC_COMPILE_IFELSE" => Some(self.m_AC_COMPILE_IFELSE(node, ctx)),
            "AC_LINK_IFELSE" => Some(self.m_AC_LINK_IFELSE(node, ctx)),
            "AC_PREPROC_IFELSE" => Some(self.m_AC_PREPROC_IFELSE(node, ctx)),
            "AC_RUN_IFELSE" => Some(self.m_AC_RUN_IFELSE(node, ctx)),
            "AC_EGREP_CPP" => Some(self.m_AC_EGREP_CPP(node, ctx)),
            "AC_EGREP_HEADER" => Some(self.m_AC_EGREP_HEADER(node, ctx)),
            "AC_C_BIGENDIAN" => Some(self.m_AC_C_BIGENDIAN(node, ctx)),
            "AC_LIBOBJ" => Some(self.m_AC_LIBOBJ(node, ctx)),
            "AC_MSG_ERROR" => Some(self.m_AC_MSG_ERROR(node, ctx)),
            "AC_MSG_FAILURE" => Some(self.m_AC_MSG_FAILURE(node, ctx)),
            "AC_ARG_ENABLE" => Some(self.m_AC_ARG_ENABLE(node, ctx)),
            "AC_ARG_WITH" => Some(self.m_AC_ARG_WITH(node, ctx)),
            "AM_CONDITIONAL" => Some(self.m_AM_CONDITIONAL(node, ctx)),
            _ => None,
        };
        let Some(mut items) = handled else {
            let resolution = if self.index.is_some() {
                let library = self.gnulib_file(loc_file.as_deref());
                self.ports().resolve(&name, None, library)
            } else {
                None
            };
            if let Some(resolution) = &resolution
                && resolution.exact()
            {
                let guard = self.guard(node, ctx);
                self.add_port_dep(resolution, ctx, &when(&comment, &guard));
                return;
            }
            if let Some((calls, note)) = BUILTIN_CHECKS.get(name.as_str()) {
                let copies: Vec<CheckItem> = calls
                    .iter()
                    .map(|c| {
                        let mut copy = clone(c);
                        copy.comments.insert(
                            0,
                            format!("{comment}: GNU autoconf builtin, translated by the converter"),
                        );
                        CheckItem::Call(copy)
                    })
                    .collect();
                if let Some(note) = note
                    && !note.is_empty()
                {
                    self.report.note(note);
                }
                let guard = self.guard(node, ctx);
                self.place(&copies, &guard, ctx);
                return;
            }
            if BUILTIN_RE.is_match(&name) && !CHECK_BUILTIN_RE.is_match(&name) {
                // A library macro without a port (AC_PROG_CPP, AC_PROG_GREP...):
                // its internals were recorded under this call and are not
                // the project's own checks.
                self.report
                    .note(&format!("{name}: no port in rules_cc_autoconf; dropped ({comment})"));
                return;
            }
            let summary = if BUILTIN_RE.is_match(&name) {
                format!("{name} is an autoconf builtin without a port in rules_cc_autoconf ({comment})")
            } else {
                format!("no translation for {comment}")
            };
            let context: IndexMap<String, dec::ContextValue> =
                IndexMap::from([("arguments".to_string(), dec::ContextValue::from(args.clone()))]);
            let result = self.macro_decision(
                &name,
                ctx,
                &summary,
                &context,
                Some((name.clone(), args.first().cloned())),
            );
            self.defer(result);
            return;
        };
        for item in &mut items {
            let CheckItem::Call(call) = item else { continue };
            call.comments.insert(0, comment.clone());
            if ctx.cache_comment.as_deref().is_some_and(|c| !c.is_empty()) {
                let cache_comment = ctx.cache_comment.take().expect("checked above");
                call.comments.insert(0, cache_comment);
            }
        }
        let items = self.expand_program_shell(&items, node, ctx);
        let guard = self.guard(node, ctx);
        self.place(&items, &guard, ctx);
        let result = self.harvest_requires(node, ctx);
        self.defer(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analysis(text: &str) -> df::Analysis {
        let seq = sh::parse(text).expect("parses");
        df::Evaluator::new(IndexMap::new()).run(&seq)
    }

    #[test]
    fn option_default_reads_the_not_given_action() {
        let (value, from) = Translator::option_default("usb", "enable", "", "  enable_usb=yes\n", "");
        assert_eq!(value, Some(true));
        assert_eq!(from, "`enable_usb=yes` in the action-if-not-given");
    }

    #[test]
    fn option_default_follows_the_copied_variable() {
        let given = "use_crypto=$withval\n";
        let (value, from) = Translator::option_default("crypto", "with", given, "use_crypto=no\n", "");
        assert_eq!(value, Some(false));
        assert_eq!(from, "`use_crypto=no` in the action-if-not-given");
        // `auto`: used where the host has it, so on.
        let (value, from) = Translator::option_default("crypto", "with", given, "use_crypto=auto\n", "");
        assert_eq!(value, Some(true));
        assert_eq!(from, "`use_crypto=auto` in the action-if-not-given (used where found)");
        // Any other literal says nothing.
        let (value, from) = Translator::option_default("crypto", "with", given, "use_crypto=openssl\n", "");
        assert_eq!((value, from.as_str()), (None, ""));
    }

    #[test]
    fn option_default_reads_the_preset_before_the_option() {
        let before = "opt_multibyte=no\nopt_multibyte=yes\n";
        let (value, from) = Translator::option_default("multibyte", "enable", "opt_multibyte=$enableval\n", "", before);
        assert_eq!(value, Some(true));
        assert_eq!(from, "`opt_multibyte=yes` before the option");
        assert_eq!(
            Translator::option_default("x", "enable", "", "", ""),
            (None, String::new())
        );
    }

    #[test]
    fn settles_rejects_unknown_and_self_reference() {
        assert!(Translator::settles(&Cond::truthy("ac_cv_func_x"), "GL_GENERATE_X_H"));
        assert!(!Translator::settles(&Cond::unknown("test -n \"$X\""), "X"));
        assert!(!Translator::settles(
            &Cond::truthy("GL_GENERATE_X_H"),
            "GL_GENERATE_X_H"
        ));
    }

    #[test]
    fn settle_updates_the_callers_state() {
        let mut outer = analysis("found=no\n");
        let inner = analysis("found=yes\n");
        Translator::settle(&inner, &mut outer, &Cond::TRUE);
        let state = outer.evaluator.as_ref().expect("an evaluator").state.clone();
        assert_eq!(state.get("found"), Some(&Some(df::Value::lit("yes"))));
        assert_eq!(outer.inherited["found"].len(), 1);
        assert_eq!(outer.inherited["found"][0].cond, Cond::TRUE);

        // A conditional call voids the caller's literal and keeps the branch value.
        let mut outer = analysis("found=no\n");
        let guard = Cond::truthy("ac_cv_func_x");
        Translator::settle(&inner, &mut outer, &guard);
        let evaluator = outer.evaluator.as_ref().expect("an evaluator");
        assert_eq!(evaluator.state.get("found"), Some(&None));
        assert_eq!(
            evaluator.branch_state.get("found"),
            Some(&(guard.clone(), df::Value::lit("yes")))
        );
        assert_eq!(outer.inherited["found"][0].cond, guard);
    }

    #[test]
    fn decided_arms_fills_opened_platform_arms() {
        let mut target = Target::new("x");
        target.arm("@platforms//os:linux", None);
        let ctx = Ctx::new(target, ".", vec!["c".to_string()], df::Analysis::default());
        let values: IndexMap<String, i32> =
            IndexMap::from([("@platforms//os:macos".to_string(), 1), (DEFAULT_ARM.to_string(), 2)]);
        let (family, arms) = decided_arms(&values, &ctx);
        assert_eq!(family, "@platforms//os:");
        assert_eq!(
            arms.into_iter().collect::<Vec<_>>(),
            vec![
                ("@platforms//os:macos".to_string(), 1),
                (DEFAULT_ARM.to_string(), 2),
                ("@platforms//os:linux".to_string(), 2),
            ]
        );
    }
}
