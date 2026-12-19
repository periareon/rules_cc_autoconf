//! The translator's set-up, decision requests and excerpts, and the per-DEFUN and configure.ac
//! top-level entry points (translate.py lines 616-1108 and 1806-1982).
//!
//! The set-up statics (`tarname`, the `collect_*` scans) run from `Translator::new`; the
//! decision requests (`request`, `excerpt`, `shell_lines`) lead a request's context with the m4
//! text being decided; `translate` / `translate_root` / `translate_defun` are the entry points
//! that turn a DEFUN body (or the configure.ac top level) into a `Target`; and the deps section
//! (`require`, `add_port_dep`, `macro_decision`) turns AC_REQUIREs into deps or decisions.

use super::*;
use crate::index::Reason;
use crate::markers::{INTERNAL_DEFUN_RE, Kind, Node};

/// Python's `items[start:end]`: both bounds clamped to the length.
fn py_slice<T>(items: &[T], start: usize, end: usize) -> &[T] {
    let end = end.min(items.len());
    let start = start.min(end);
    &items[start..end]
}

/// Python's `" ".join(args[start:end])`.
fn join_args(args: &[String], start: usize, end: usize) -> String {
    py_slice(args, start, end).join(" ")
}

/// One item of a node's `items` as `bodies_assigning` reads it: the names a text run assigns,
/// or a nested node.
enum AssignStep {
    /// The shell variables a `Text` item assigns.
    Names(IndexSet<String>),
    /// A nested node.
    Node(NodeRef),
}

impl Translator {
    /// Port of `translate.py:631` (`tarname`): PACKAGE_TARNAME as AC_INIT defaults it, from
    /// the first AC_INIT call of the expansion.
    pub(crate) fn tarname(tree: &Tree) -> Option<String> {
        for node in tree.walk() {
            let data = &tree[node];
            if data.kind == Kind::Call && data.name == "AC_INIT" {
                let mut args: Vec<String> = data
                    .args
                    .iter()
                    .map(|a| m4args::quadrigraphs(a).trim().to_string())
                    .collect();
                args.extend(["", "", "", ""].map(String::from));
                if !args[3].is_empty() {
                    return Some(args[3].clone());
                }
                return if args[0].is_empty() {
                    None
                } else {
                    Some(default_tarname(&args[0]))
                };
            }
        }
        None
    }

    /// Port of `translate.py:639` (`collect_cache_vars`).
    ///
    /// Every cache variable (`*_cv_*`) and ALLCAPS shell variable something in the expanded
    /// script sets: literal assignments in the shell text, plus the variables the check macros
    /// set implicitly (AC_CACHE_CHECK's, the probes' action variables, the `ac_cv_header_x_h` of
    /// AC_CHECK_HEADERS and friends).  `never_set` reads a name outside this set as empty, the
    /// way configure would.
    pub(crate) fn collect_cache_vars(tree: &Tree) -> IndexSet<String> {
        let mut out: IndexSet<String> = IndexSet::new();
        for text in iter_texts(tree, &tree.items) {
            out.extend(assigned_names(&text.text));
        }
        for node in tree.walk() {
            let data = &tree[node];
            if data.kind != Kind::Call {
                continue;
            }
            let mut args = data.args.clone();
            args.extend(["", "", ""].map(String::from));
            let name = data.name.as_str();
            match name {
                "AC_CACHE_CHECK" | "AC_CACHE_VAL" => {
                    for lang in ["c", "cpp"] {
                        out.insert(cache_node_var(tree, node, lang));
                    }
                }
                _ if PROBES.contains(&name) => {
                    for arg in [&args[1], &args[2]] {
                        if let Some(var) = action_var(&m4args::m4sh_to_shell(arg))
                            && !var.is_empty()
                        {
                            out.insert(var);
                        }
                    }
                }
                "AC_CHECK_HEADERS"
                | "AC_CHECK_HEADERS_ONCE"
                | "AC_CHECK_FUNCS"
                | "AC_CHECK_FUNCS_ONCE"
                | "AC_REPLACE_FUNCS"
                | "AC_CHECK_DECLS"
                | "AC_CHECK_DECLS_ONCE"
                | "AC_CHECK_TYPES"
                | "AC_CHECK_MEMBERS" => {
                    let words: Vec<String> = if matches!(
                        name,
                        "AC_CHECK_DECLS" | "AC_CHECK_DECLS_ONCE" | "AC_CHECK_TYPES" | "AC_CHECK_MEMBERS"
                    ) {
                        args[0].split(',').map(str::to_string).collect()
                    } else {
                        m4args::words(&args[0])
                    };
                    for word in words.iter().filter(|w| !w.trim().is_empty()) {
                        out.insert(cache_var(name, word));
                    }
                }
                "AC_CHECK_HEADER" | "AC_CHECK_FUNC" | "AC_CHECK_DECL" | "AC_CHECK_TYPE" | "AC_CHECK_MEMBER" => {
                    out.insert(cache_var(name, &args[0]));
                }
                "AC_CHECK_LIB" => {
                    out.insert(format!("ac_cv_lib_{}_{}", cache_name(&args[0]), cache_name(&args[1])));
                }
                "AC_SEARCH_LIBS" => {
                    out.insert(format!("ac_cv_search_{}", cache_name(&args[0])));
                }
                "AC_CHECK_SIZEOF" | "AC_CHECK_ALIGNOF" => {
                    let what = if name == "AC_CHECK_SIZEOF" { "sizeof" } else { "alignof" };
                    out.insert(format!("ac_cv_{what}_{}", cache_name(&args[0])));
                }
                _ => {}
            }
        }
        out.shift_remove("");
        out
    }

    /// Port of `translate.py:690` (`collect_option_values`): the literals the script compares
    /// `$enable_x` / `$with_x` with, other than yes and no: the values of a string-valued option.
    pub(crate) fn collect_option_values(tree: &Tree) -> IndexMap<String, IndexSet<String>> {
        let mut out: IndexMap<String, IndexSet<String>> = IndexMap::new();
        for text in iter_texts(tree, &tree.items) {
            for caps in OPTION_COMPARE_RE.captures_iter(&text.text) {
                let (option, value) = (&caps[1], &caps[2]);
                if !df::YES.contains(&value) && !df::NO.contains(&value) {
                    out.entry(option.to_string()).or_default().insert(value.to_string());
                }
            }
        }
        out
    }

    /// Port of `translate.py:701` (`collect_standard_flags`): `CFLAGS="$CFLAGS -std=gnu99"` in
    /// the script: a language standard every later check (and the project's compiles) runs under.
    pub(crate) fn collect_standard_flags(tree: &Tree) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for text in iter_texts(tree, &tree.items) {
            for caps in STANDARD_FLAG_RE.captures_iter(&text.text) {
                let entry = (caps[1].to_string(), caps[2].to_string());
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
        out
    }

    /// Port of `translate.py:711` (`unset_empty`).
    ///
    /// Whether a variable nothing bound before `node`'s body ran is empty where the body does
    /// not assign it: a plain shell variable of the project's own configure script that only this
    /// body assigns, under one condition, and tests for emptiness afterwards (`excuse="explicitly
    /// disabled"` under `--disable-tool`, then `if test x"$excuse" = x` around the tool's checks,
    /// which run unless it was disabled).  Not one the environment or configure's own prelude
    /// (`ac_*`) may have set, nor an option's (`enable_*` / `with_*`: configure takes any
    /// `--enable-x` from the command line, and a macro the expansion does not spell out, such
    /// as libtool's LT_INIT, may declare it), nor one another body's shell assigns
    /// (AC_CANONICAL_TARGET's `target_cpu`, which the script then only renames in a `case`) or
    /// another module's macros provide; and not in a single m4 file's expansion, which lacks the
    /// script around it.
    ///
    /// The predicate is the evaluator's `unset_empty` (`df::UnsetEmpty`, `'static`), so it owns
    /// what it reads instead of borrowing the translator: `assigners.get(name, set()) <= {node.id}`
    /// fails exactly for the names some other body assigns, kept as `others`.
    pub(crate) fn unset_empty(&mut self, node: NodeRef) -> df::UnsetEmpty {
        let node_id = self.tree[node].id;
        let assigners = self.bodies_assigning();
        let others: IndexSet<String> = assigners
            .iter()
            .filter(|(_, ids)| ids.iter().any(|id| *id != node_id))
            .map(|(name, _)| name.clone())
            .collect();
        let project = self.project.is_some();
        let index_variables: IndexSet<String> = self.index.as_ref().map(PortIndex::variables).unwrap_or_default();
        Rc::new(move |name: &str| {
            project
                && !ENVIRONMENT_VARIABLES.contains(&name)
                && !["ac_", "as_", "am_", "enable_", "with_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                && !others.contains(name)
                && !index_variables.contains(name)
        })
    }

    /// Port of `translate.py:736` (`bodies_assigning`).
    ///
    /// Variable -> the ids of the bodies whose own shell assigns it, over the whole expansion.
    /// A macro's text counts as its caller's where `placeholder_text` inlines it (cache commands,
    /// see-through checks, pkg-config's actions, the one the verdict rules out included: it is
    /// dead, not hidden), and so do the action arguments it renders around a placeholder (a
    /// check's plain actions, an option's given / not-given actions, AM_COND_IF's branches),
    /// wherever the expansion places them.  Anything else a placeholder's expansion assigns is
    /// the macro's own, which the body never sees assigned: AC_CANONICAL_TARGET's `target_cpu`,
    /// the variable a probe's actions set (the probe's result, in the rules), the cache variable
    /// of a cache check a decision answers.  The top level is the root body, id 0
    /// (`translate_root`).
    pub(crate) fn bodies_assigning(&mut self) -> &IndexMap<String, IndexSet<u64>> {
        if self.assigners.is_none() {
            let mut out: IndexMap<String, IndexSet<u64>> = IndexMap::new();
            let steps = Self::assign_steps(&self.tree.items);
            self.visit_assigning(&steps, 0, &IndexMap::new(), &mut out);
            self.assigners = Some(out);
        }
        self.assigners.as_ref().expect("computed just above")
    }

    /// `items` as `visit_assigning` reads them, so the tree is not borrowed while visiting.
    fn assign_steps(items: &[Item]) -> Vec<AssignStep> {
        items
            .iter()
            .map(|item| match item {
                Item::Text(text) => AssignStep::Names(shell_assigned(&text.text)),
                Item::Node(node) => AssignStep::Node(*node),
            })
            .collect()
    }

    /// The `visit` of `bodies_assigning`: `owner` owns the assignments of `steps`' text, except
    /// the names `rendered` attributes to an outer caller.
    fn visit_assigning(
        &mut self,
        steps: &[AssignStep],
        owner: u64,
        rendered: &IndexMap<String, u64>,
        out: &mut IndexMap<String, IndexSet<u64>>,
    ) {
        for step in steps {
            match step {
                AssignStep::Names(names) => {
                    for name in names {
                        out.entry(name.clone())
                            .or_default()
                            .insert(*rendered.get(name).unwrap_or(&owner));
                    }
                }
                AssignStep::Node(node) => {
                    let node = *node;
                    if self.inlined_shell(node) {
                        let children = Self::assign_steps(&self.tree[node].items);
                        self.visit_assigning(&children, owner, rendered, out);
                    } else {
                        // The outermost caller rendering an assignment owns it; the inner calls
                        // only pass it on.
                        let own = shell_assigned(&self.rendered_args(node));
                        let mut merged: IndexMap<String, u64> = own.into_iter().map(|name| (name, owner)).collect();
                        merged.extend(rendered.iter().map(|(name, id)| (name.clone(), *id)));
                        let id = self.tree[node].id;
                        let children = Self::assign_steps(&self.tree[node].items);
                        self.visit_assigning(&children, id, &merged, out);
                    }
                }
            }
        }
    }

    /// Port of `translate.py:767` (`inlined_shell`): whether `placeholder_text` makes `node`'s
    /// shell its caller's own.
    pub(crate) fn inlined_shell(&mut self, node: NodeRef) -> bool {
        let (kind, name) = {
            let data = &self.tree[node];
            (data.kind, data.name.clone())
        };
        if kind == Kind::Defun && (PKG_MACROS.contains(&name.as_str()) || name == PKG_FOUND || name == PKG_MISSING) {
            return true;
        }
        kind == Kind::Call
            && ((TRANSPARENT.contains(&name.as_str()) && !self.decided_probe(node)) || self.sees_through(node))
    }

    /// Port of `translate.py:775` (`rendered_args`): the action arguments `placeholder_text`
    /// renders as shell around `node`'s placeholder.
    pub(crate) fn rendered_args(&self, node: NodeRef) -> String {
        let data = &self.tree[node];
        if data.kind != Kind::Call {
            return String::new();
        }
        if self.project.is_some() && (data.name == "AC_ARG_ENABLE" || data.name == "AC_ARG_WITH") {
            return join_args(&data.args, 2, 4);
        }
        if self.project.is_some() && data.name == "AM_COND_IF" {
            return join_args(&data.args, 1, 3);
        }
        if action_probe_cache(&self.tree, node).is_some() || !plural_assignment_caches(&self.tree, node).is_empty() {
            let index = ACTION_PROBES[data.name.as_str()];
            return join_args(&data.args, index, index + 2);
        }
        String::new()
    }

    /// Port of `translate.py:788` (`never_set`): a cache variable or ALLCAPS variable (`$ISC`)
    /// nothing in the configure script sets (project mode: the expansion is the whole script; a
    /// single m4 file's expansion lacks the other modules that set its inputs).  Variables of
    /// the environment stay unknown.
    pub(crate) fn never_set(&self, name: &str) -> bool {
        if self.project.is_none() || self.cache_vars_set.contains(name) || ENVIRONMENT_VARIABLES.contains(&name) {
            return false;
        }
        if name.starts_with("ac_cv_std_") {
            return false; // a standard check's result (`STANDARD_MACRO_VARIABLES`), set by the rules
        }
        name.contains("_cv_") || ALLCAPS_RE.is_match(name)
    }

    // -- decisions ------------------------------------------------------------

    /// Port of `translate.py:801` (`request`): the decision for `key`, or None after recording
    /// the request.
    ///
    /// `node` or `macro_` (name, first argument) names the m4 call the decision replaces; `shell`
    /// lists shell statements of the m4 to point at.  Their source text leads the request's
    /// context so the decisions file shows what is being decided.  A malformed decision is the
    /// Python's `DecisionError`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request(
        &mut self,
        key: &str,
        kind: &str,
        ctx: &mut Ctx,
        summary: &str,
        context: Option<&IndexMap<String, dec::ContextValue>>,
        node: Option<NodeRef>,
        macro_: Option<(String, Option<String>)>,
        shell: Option<&Vec<String>>,
    ) -> Result<Option<dec::Decision>, dec::DecisionError> {
        if kind == "variable" {
            let (_, var) = key.split_once(':').expect("a decision key is `<kind>:<name>`");
            if RULES_PROVIDED_SUBSTS.contains(&var) {
                // `autoconf_package_info` produces these from AC_INIT; a decision would be a second
                // producer, which the rules reject.
                self.report.note(&format!(
                    "{var}: provided by autoconf_package_info from AC_INIT; the configure.ac assignment is left out"
                ));
                let mut decision = dec::Decision::new(kind, key);
                decision.word = Some("IGNORE".to_string());
                return Ok(Some(decision));
            }
        }
        let mut full: IndexMap<String, dec::ContextValue> = IndexMap::new();
        let macro_ = match node {
            Some(node) => {
                let data = &self.tree[node];
                Some((data.name.clone(), data.args.first().cloned()))
            }
            None => macro_,
        };
        let excerpt = match &macro_ {
            Some((name, first_arg)) => self.excerpt(ctx, name, first_arg.as_deref()),
            None => None,
        };
        if let Some((label, lines)) = &excerpt {
            full.insert(label.clone(), Self::context_lines(lines));
        }
        if let Some(shell) = shell
            && !shell.is_empty()
        {
            let lines = self.shell_lines(ctx, shell);
            if !lines.is_empty() {
                full.insert("m4 (shell)".to_string(), Self::context_lines(&lines));
            }
        }
        for (name, value) in context.into_iter().flatten() {
            if name == "commands" && excerpt.is_some() {
                continue; // the m4 excerpt already shows the macro's commands argument
            }
            full.insert(name.clone(), value.clone());
        }
        let request = dec::Request {
            key: key.to_string(),
            kind: kind.to_string(),
            where_: ctx.where_(),
            summary: summary.to_string(),
            context: full,
        };
        self.decisions.resolve(&request)
    }

    /// A list of text lines as a request's context value.
    fn context_lines(lines: &[String]) -> dec::ContextValue {
        dec::ContextValue::List(lines.iter().map(|line| dec::ContextValue::Str(line.clone())).collect())
    }

    /// Port of `translate.py:844` (`source_span`): the context's m4 source and the span to
    /// search, the DEFUN's when the context has a locator (whose cursor the callers then use
    /// through `ctx.locator` itself), the whole file otherwise.
    pub(crate) fn source_span(&self, ctx: &Ctx) -> Option<(Rc<M4Source>, Span)> {
        let source = self.sources.get(ctx.file.as_deref().unwrap_or(""))?.clone();
        let span = match &ctx.locator {
            Some(locator) => locator.span.clone(),
            None => Span::new(1, source.lines.len()),
        };
        Some((source, span))
    }

    /// Port of `translate.py:852` (`other_sources`): the m4 files other than the context's:
    /// where flattened text (gl_INIT) comes from.
    pub(crate) fn other_sources(&self, ctx: &Ctx) -> Vec<(String, Rc<M4Source>)> {
        self.sources
            .iter()
            .filter(|(file, _)| Some(*file) != ctx.file.as_ref())
            .map(|(file, source)| (file.clone(), source.clone()))
            .collect()
    }

    /// Port of `translate.py:856` (`excerpt`): (`file:lines`, text) of the `macro(...)` call
    /// in the m4 source, if found.
    pub(crate) fn excerpt(
        &mut self,
        ctx: &mut Ctx,
        macro_: &str,
        first_arg: Option<&str>,
    ) -> Option<(String, Vec<String>)> {
        let found = self.source_span(ctx);
        // (file, source, locator); None stands for the DEFUN's own locator, `ctx.locator`, which
        // keeps its cursor (the same order the comments use); configure.ac itself is searched
        // from the top each time.
        let mut candidates: Vec<(String, Rc<M4Source>, Option<CallLocator>)> = Vec::new();
        if let Some((source, span)) = found {
            let locator = if ctx.locator.is_some() {
                None
            } else {
                Some(CallLocator::new(source.clone(), span))
            };
            candidates.push((ctx.file.clone().unwrap_or_default(), source, locator));
        }
        if first_arg.is_some_and(|arg| !arg.is_empty()) {
            for (file, source) in self.other_sources(ctx) {
                let span = Span::new(1, source.lines.len());
                candidates.push((file, source.clone(), Some(CallLocator::new(source, span))));
            }
        }
        // A probe is found by its program: its first argument often opens like every other
        // probe's (`AC_LANG_PROGRAM([[`), and the source may spell it `AC_TRY_*`.
        let by_program = first_arg.and_then(|arg| {
            candidates.iter().enumerate().find_map(|(at, (_, source, locator))| {
                let span = match locator {
                    Some(locator) => locator.span.clone(),
                    None => ctx.locator.as_ref()?.span.clone(),
                };
                Some((at, source.find_probe(&span, macro_, arg)?))
            })
        });
        for (at, (file, source, locator)) in candidates.iter_mut().enumerate() {
            let call = match (&by_program, locator) {
                (Some((found, call)), _) if *found == at => Some(call.clone()),
                (Some(_), _) => None,
                (None, Some(locator)) => locator.find(macro_, first_arg).map(|line| source.defun_span(line)),
                (None, None) => ctx
                    .locator
                    .as_mut()
                    .expect("None stands for the context's own locator")
                    .find(macro_, first_arg)
                    .map(|line| source.defun_span(line)),
            };
            let Some(call) = call else {
                continue;
            };
            let mut label = format!("{file}:{}", call.start);
            if call.end != call.start {
                label.push_str(&format!("-{}", call.end));
            }
            let lines = py_slice(&source.lines, call.start.saturating_sub(1), call.end)
                .iter()
                .map(|line| line.trim_end().to_string())
                .collect();
            return Some((label, lines));
        }
        None
    }

    /// Port of `translate.py:879` (`shell_lines`): `file:~N: text` for shell statements of the
    /// m4 (first line of each).
    pub(crate) fn shell_lines(&self, ctx: &Ctx, statements: &[String]) -> Vec<String> {
        let mut places: Vec<(String, Rc<M4Source>, Span)> = Vec::new();
        if let Some((source, span)) = self.source_span(ctx) {
            places.push((ctx.file.clone().unwrap_or_default(), source, span));
        }
        for (file, source) in self.other_sources(ctx) {
            let span = Span::new(1, source.lines.len());
            places.push((file, source, span));
        }
        let mut out: Vec<String> = Vec::new();
        for statement in statements {
            let first = statement
                .trim()
                .split('\n')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if first.chars().count() < 4 {
                continue;
            }
            // The analyzed shell may differ from the m4 (backticks rewritten,
            // macros expanded): fall back to the `NAME=` prefix of an assignment.
            let mut needles = vec![first.clone()];
            if let Some((name, _)) = first.split_once('=') {
                needles.push(format!("{name}="));
            }
            let mut entry: Option<String> = None;
            'needles: for needle in &needles {
                for (file, source, span) in &places {
                    let hit = (span.start..=span.end).find(|n| {
                        n.checked_sub(1)
                            .and_then(|at| source.lines.get(at))
                            .is_some_and(|line| {
                                line.split_whitespace()
                                    .collect::<Vec<_>>()
                                    .join(" ")
                                    .contains(needle.as_str())
                            })
                    });
                    if let Some(hit) = hit {
                        entry = Some(format!("{file}:~{hit}: {}", source.lines[hit - 1].trim()));
                        break 'needles;
                    }
                }
            }
            if let Some(entry) = entry
                && !out.contains(&entry)
            {
                out.push(entry);
            }
        }
        out
    }

    // -- selection ----------------------------------------------------------

    /// Port of `translate.py:912` (`gnulib_file`): whether gnulib-tool wrote `file`
    /// (gl_FILE_LIST): its macros are the ports', not the project's.
    pub(crate) fn gnulib_file(&self, file: Option<&str>) -> bool {
        match (&self.project, file) {
            (Some(project), Some(file)) => project.gnulib_files.contains(&basename(file)),
            _ => false,
        }
    }

    /// Port of `translate.py:916` (`is_flattened`).
    pub(crate) fn is_flattened(&self, node: NodeRef) -> bool {
        match (&self.project, self.tree[node].loc_file()) {
            (Some(project), Some(file)) => project.flatten_files.contains(&basename(&file)),
            _ => false,
        }
    }

    /// Port of `translate.py:923` (`is_selected`).
    pub(crate) fn is_selected(&self, node: NodeRef) -> bool {
        let data = &self.tree[node];
        let Some(loc_file) = data.loc_file().filter(|file| !file.is_empty()) else {
            return false;
        };
        if data.is_internal() || self.is_flattened(node) {
            return false;
        }
        if LIBTOOL_FILES.contains(&basename(&loc_file).as_str()) {
            return false;
        }
        self.selected.contains(&loc_file) || self.selected_names.contains(&basename(&loc_file))
    }

    /// Port of `translate.py:930` (`package_for`): the path key of `file`'s package in
    /// `self.packages`, created with its docstring when new.
    pub(crate) fn package_for(&mut self, file: &str) -> String {
        let key = if self.options.layout == "package" {
            String::new()
        } else {
            format!("{}{}", self.options.package_prefix, stem(file))
        };
        if !self.packages.contains_key(&key) {
            let docstring = self.docstring(file);
            self.packages.insert(key.clone(), Package::new(key.clone(), docstring));
        }
        key
    }

    /// Port of `translate.py:938` (`docstring`).
    pub(crate) fn docstring(&self, file: &str) -> String {
        if let Some(index) = &self.index
            && let Some(port) = index.file_port(file)
            && let Some(url) = port.url.as_deref().filter(|url| !url.is_empty())
        {
            return url.to_string();
        }
        if let Some(commit) = self
            .options
            .gnulib_commit
            .as_deref()
            .filter(|commit| !commit.is_empty())
            && file.starts_with("m4/")
        {
            return format!("https://github.com/coreutils/gnulib/blob/{commit}/{file}");
        }
        format!("Generated from {file} by rules_cc_autoconf convert.")
    }

    // -- entry points ---------------------------------------------------------

    /// Port of `translate.py:949` (`translate`).
    ///
    /// Translate the selected DEFUN bodies into packages (port mode, one target per macro).  In
    /// project mode nothing is translated here: configure expands each macro where it is called,
    /// so `translate_root` inlines them in call order instead.  Each distinct (name, args) is
    /// translated once; the per-file layout gets an aggregator target per package.
    pub fn translate(&mut self) -> Result<Vec<Package>, dec::DecisionError> {
        for node in self.tree.defuns(false) {
            if !self.is_selected(node) {
                continue;
            }
            if self.project.is_some() {
                continue; // expanded where it is called: configure defines things in sequence
            }
            let key = (self.tree[node].name.clone(), self.tree[node].args.clone());
            if self.translated.contains_key(&key) {
                continue;
            }
            let file = self.tree[node].loc_file().unwrap_or_default();
            let package = self.package_for(&file);
            let target = self.translate_defun(node, &package, false)?;
            self.translated.insert(key, (package.clone(), target.name.clone()));
            self.packages[&package].targets.push(target);
        }
        let keys: Vec<String> = self.packages.keys().cloned().collect();
        for key in &keys {
            self.add_aggregator(key);
        }
        if let Some(error) = self.decision_error.take() {
            return Err(error);
        }
        let mut sorted = keys;
        sorted.sort();
        Ok(sorted.iter().map(|key| self.packages[key].clone()).collect())
    }

    /// Port of `translate.py:971` (`translate_root`): the configure.ac top level as one target
    /// (project mode).
    ///
    /// Only the region between `AC_INIT` and `AC_OUTPUT` is the project's own: what precedes
    /// AC_INIT's marker is the script preamble and AC_INIT's expansion (shell functions,
    /// PACKAGE_* substitutions).
    pub fn translate_root(&mut self, name: &str, loc_file: &str) -> Result<Target, dec::DecisionError> {
        let mut items: Vec<Item> = self.tree.items.clone();
        let is_call = |item: &Item, macro_name: &str| match item {
            Item::Node(node) => self.tree[*node].kind == Kind::Call && self.tree[*node].name == macro_name,
            Item::Text(_) => false,
        };
        let start = items.iter().position(|item| is_call(item, "AC_INIT"));
        let end = items.iter().position(|item| is_call(item, "AC_OUTPUT"));
        let mut prelude: Vec<String> = Vec::new();
        if let Some(start) = start {
            // `m4_divert_text([INIT_PREPARE], [gl_printf_safe=yes])` lands ahead
            // of the body: keep such plain assignments as the body's prelude.
            for item in &items[..start] {
                if let Item::Text(text) = item {
                    prelude.extend(PRELUDE_ASSIGN_RE.captures_iter(&text.text).map(|caps| {
                        caps.expect("the prelude pattern does not hit a backtracking limit")
                            .get(1)
                            .expect("the assignment group always takes part")
                            .as_str()
                            .to_string()
                    }));
                }
            }
            items = match end {
                Some(end) if end > start => items[start..end].to_vec(),
                _ => items[start..].to_vec(),
            };
        }
        if !prelude.is_empty() {
            items.insert(
                0,
                Item::Text(Text {
                    text: prelude.join("\n") + "\n",
                    line: 0,
                }),
            );
        }
        let root = Node {
            kind: Kind::Defun,
            id: 0,
            name: name.to_string(),
            loc: Some(format!("{loc_file}:1")),
            args: Vec::new(),
            prog: None,
            items,
            line: 0,
            end_line: 0,
            parent: None,
        };
        let root = self.tree.add_node(root);
        let package = self.package_for(loc_file);
        let mut target = self.translate_defun(root, &package, true)?;
        if let Some(error) = self.decision_error.take() {
            return Err(error);
        }
        target.loc = None;
        target.settle_decided();
        Ok(target)
    }

    /// Port of `translate.py:1003` (`add_aggregator`): per-file layout: a target named after
    /// the package that depends on every target of it but helpers and `_DEFAULTS`, the label
    /// consumers depend on.
    pub(crate) fn add_aggregator(&mut self, package: &str) {
        if self.options.layout != "per-file" {
            return;
        }
        let package = &mut self.packages[package];
        if package.targets.is_empty() {
            return;
        }
        let name = package.path.rsplit('/').next().unwrap_or_default().to_string();
        if package.target(&name).is_some() {
            return;
        }
        let mut aggregator = Target::new(name);
        for target in &package.targets {
            if target.name.ends_with("_DEFAULTS") || target.helper {
                continue;
            }
            aggregator.add_dep(&format!(":{}", target.name), None);
        }
        // The header's defaults: a public `:defaults` over the `_REQUIRE_DEFAULTS`
        // (which composes the `_DEFAULTS`), read by the aggregator and by every
        // consumer whose m4 AC_REQUIREs them.
        let defaults_targets: Vec<String> = package
            .targets
            .iter()
            .filter(|target| target.kind == "autoconf_defaults")
            .map(|target| target.name.clone())
            .collect();
        if !defaults_targets.is_empty() && package.target("defaults").is_none() {
            let mut defaults = Target::new("defaults");
            defaults.kind = "autoconf_defaults".to_string();
            let require_defaults: Vec<&String> = defaults_targets
                .iter()
                .filter(|name| name.ends_with("_REQUIRE_DEFAULTS"))
                .collect();
            let roots = if require_defaults.is_empty() {
                defaults_targets.iter().collect()
            } else {
                require_defaults
            };
            for target in roots {
                defaults.add_default_dep(&format!(":{target}"), None);
            }
            package.targets.push(defaults);
            aggregator.add_default_dep(":defaults", Some("the header's own defaults, as its m4 requires"));
        }
        if !aggregator.deps.is_empty() || !aggregator.default_deps.is_empty() {
            package.targets.push(aggregator);
        }
    }

    // -- one DEFUN ----------------------------------------------------------

    /// Port of `translate.py:1033` (`target_name`).
    pub(crate) fn target_name(&self, node: NodeRef) -> String {
        let data = &self.tree[node];
        match data.args.first() {
            None => data.name.clone(),
            Some(first) => format!("{}_{}", data.name, slug(first)),
        }
    }

    /// Port of `translate.py:1038` (`translate_defun`).
    ///
    /// One AC_DEFUN body (or the configure.ac top level when `root_level`) as an `autoconf`
    /// target: analyze its shell, walk its macro calls and placeholders, emit the variables the
    /// shell assigns, validate the conditions, and turn calls to macros nothing defines into
    /// `macro` decisions.  `package` is the path key of the target's package.
    pub(crate) fn translate_defun(
        &mut self,
        node: NodeRef,
        package: &str,
        root_level: bool,
    ) -> Result<Target, dec::DecisionError> {
        let (name, args, loc_file, loc_line) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone(), data.loc_file(), data.loc_line())
        };
        let mut target = Target::new(self.target_name(node));
        target.loc = Some(Loc::new(
            loc_file.clone().unwrap_or_else(|| "?".to_string()),
            loc_line.and_then(|line| u32::try_from(line).ok()),
        ));
        if name.ends_with("_DEFAULTS") {
            // gnulib's `*_H_DEFAULTS` / `*_H_REQUIRE_DEFAULTS`: literal values a
            // probe may override, an autoconf_defaults target (see finish_defaults).
            target.visibility = "//visibility:private".to_string();
            target.kind = "autoconf_defaults".to_string();
        }
        if !args.is_empty() {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| format!("[{}]", a.split_whitespace().collect::<Vec<_>>().join(" ")))
                .collect();
            target.comments.push(format!("{name}({})", rendered.join(", ")));
        }

        self.analysis_target = target.name.clone();
        self.analysis_guard = df::Cond::TRUE;
        let analysis = self.analyze(node, None);
        let mut ctx = Ctx::new(target, package, vec!["c".to_string()], analysis);
        ctx.file = loc_file.clone();
        ctx.auto_variables = !root_level;
        ctx.root = root_level;
        if let Some(source) = self.sources.get(loc_file.as_deref().unwrap_or(""))
            && let Some(line) = loc_line
                .and_then(|line| usize::try_from(line).ok())
                .filter(|line| *line != 0)
            && !root_level
        {
            ctx.locator = Some(CallLocator::new(source.clone(), source.defun_span(line)));
        }

        let items = self.tree[node].items.clone();
        self.walk(&items, &mut ctx);
        self.variables(&mut ctx)?;
        self.validate_conditions(&mut ctx);
        let undefined: Vec<(String, String)> = self
            .undefined_macros
            .iter()
            .map(|(macro_name, where_)| (macro_name.clone(), where_.clone()))
            .collect();
        for (macro_name, where_) in undefined {
            if where_ != name {
                continue;
            }
            self.macro_decision(
                &macro_name,
                &mut ctx,
                &format!(
                    "{macro_name} is not defined by any m4 file the expansion saw (a missing macro directory, an \
                     autoconf-archive macro, or a tool's .m4 not shipped with the project); its calls were left out"
                ),
                &IndexMap::new(),
                None,
            )?;
        }
        for unknown in ctx.analysis.unknowns.clone() {
            self.report
                .note(&format!("{}: shell not followed: {unknown}", ctx.where_()));
        }
        self.script_aborts(&ctx.analysis, &mut ctx.target);
        if ctx.target.kind == "autoconf_defaults" {
            self.finish_defaults(&mut ctx.target);
        }
        Ok(ctx.target)
    }

    /// Port of `translate.py:1087` (`finish_defaults`): a `_DEFAULTS` macro assigns literals:
    /// an `autoconf_defaults` target, whose `deps` are the other defaults it AC_REQUIREs.  A
    /// probe, a conditional value or an ordinary dependency in it makes it a plain `autoconf`
    /// target instead (its values are then results, not defaults), with a note.
    pub(crate) fn finish_defaults(&mut self, target: &mut Target) {
        let literal = std::iter::once(&target.checks)
            .chain(target.arm_lists())
            .flatten()
            .all(|item| {
                item.as_call().is_some_and(|call| {
                    ["checks.AC_SUBST", "checks.M4_VARIABLE", "checks.AC_DEFINE"].contains(&call.fn_name.as_str())
                    && call.args.len() == 2
                    && call.kwargs.is_empty()
                    // NOTE(port): Python's `isinstance(x, (str, int))` is true for a bool too.
                    && matches!(call.args[1], AttrValue::Str(_) | AttrValue::Int(_) | AttrValue::Bool(_))
                })
            });
        if literal && target.deps.is_empty() && target.deps_suffix.is_empty() {
            return;
        }
        self.report.note(&format!(
            "{}: not only literal defaults (a probe, a conditional value or an \
             ordinary dependency): an autoconf target, its values results rather than defaults",
            target.name
        ));
        target.kind = "autoconf".to_string();
    }

    // -- deps -----------------------------------------------------------------

    /// Port of `translate.py:1806` (`loc`): the approximate location of the next `macro(` call
    /// of the context's DEFUN, advancing its locator.
    pub(crate) fn loc(&self, ctx: &mut Ctx, macro_: &str, first_arg: Option<&str>) -> Option<Loc> {
        let file = ctx.file.clone()?;
        let line = ctx.locator.as_mut()?.find(macro_, first_arg)?;
        let mut loc = Loc::new(
            file,
            Some(u32::try_from(line).expect("a source line number fits in u32")),
        );
        loc.approx = true;
        Some(loc)
    }

    /// Port of `translate.py:1814` (`anonymous_name`).
    ///
    /// The result name of a probe with no cache variable: the call's place in the source
    /// (`autoconf_probe_configure_1234`), the same across converter versions, so a decision
    /// keyed by it holds.  Calls at one source line (a macro expanded several times, nested
    /// identical calls) are numbered `_2`, `_3` in expansion order.  Nothing here depends on
    /// the walk or on the decisions file: the name of a call is a function of the tree.
    pub(crate) fn anonymous_name(&mut self, node: NodeRef, ctx: &mut Ctx, kind: &str) -> String {
        let target = ctx.target.name.clone();
        self.anonymous_name_in(node, &target, kind)
    }

    /// `anonymous_name` for a call of the target named `target`.
    pub(crate) fn anonymous_name_in(&mut self, node: NodeRef, target: &str, kind: &str) -> String {
        let (name, line) = {
            let data = &self.tree[node];
            (data.name.clone(), data.line)
        };
        let key = (name.clone(), line as i64);
        if let Some(known) = self.anonymous_names.get(&key) {
            return known.clone();
        }
        let loc = self.anonymous_loc(node);
        let where_ = match &loc {
            None => format!("x{line}"),
            Some(loc) => {
                let mut same: Vec<usize> = Vec::new();
                for other in self.tree.walk() {
                    if self.tree[other].kind == Kind::Call
                        && self.tree[other].name == name
                        && self.anonymous_loc(other).as_ref() == Some(loc)
                    {
                        same.push(self.tree[other].line);
                    }
                }
                same.sort_unstable();
                let rank = same
                    .iter()
                    .position(|l| *l == line)
                    .expect("the call's own line is among them")
                    + 1;
                let mut where_ = format!("{}_{}", slug(&stem(&basename(&loc.0))), loc.1);
                if rank > 1 {
                    where_.push_str(&format!("_{rank}"));
                }
                where_
            }
        };
        let result = if kind == "probe" {
            format!("{}_{kind}_{where_}", target.to_lowercase())
        } else {
            format!("{kind}_{where_}")
        };
        self.anonymous_names.insert(key, result.clone());
        result
    }

    /// Port of `translate.py:1838` (`anonymous_loc`): (file, line) of the `AC_*_IFELSE(` call
    /// in the m4 source: the first line naming the macro (or its obsolete spelling,
    /// `AC_TRY_LINK`) whose next lines carry the program's first distinctive text; the enclosing
    /// macro's file is searched first.
    pub(crate) fn anonymous_loc(&mut self, node: NodeRef) -> Option<(String, i64)> {
        let (name, line, first_arg) = {
            let data = &self.tree[node];
            (data.name.clone(), data.line, data.args.first().cloned())
        };
        let key = (name.clone(), line as i64);
        if let Some(found) = self.anonymous_locs.get(&key) {
            return found.clone();
        }
        let needle = probe_needle(first_arg.as_deref().unwrap_or(""));
        let mut names: Vec<String> = vec![name.clone()];
        if let Some(spellings) = IFELSE_SPELLINGS.get(name.as_str()) {
            names.extend(spellings.iter().map(|s| s.to_string()));
        }
        let escaped: Vec<String> = names.iter().map(|n| regex::escape(n)).collect();
        let pattern = Regex::new(&format!(r"\b(?:{})\b", escaped.join("|")))
            .expect("escaped macro names between word boundaries are a valid pattern");
        let first = node.defun(&self.tree).and_then(|defun| self.tree[defun].loc_file());
        let mut order: Vec<String> = self.sources.keys().cloned().collect();
        order.sort_by_key(|file| (Some(file) != first.as_ref(), file != "configure.ac", file.clone()));
        let mut found: Option<(String, i64)> = None;
        'files: for file in order {
            let source = self.sources[&file].clone();
            for number in 1..=source.lines.len() {
                if !pattern.is_match(&source.lines[number - 1]) {
                    continue;
                }
                let window = py_slice(&source.lines, number - 1, number + 8).join("\n");
                if (!needle.is_empty() && window.contains(&needle))
                    || (needle.is_empty() && EMPTY_PROGRAM_RE.is_match(&window))
                {
                    found = Some((file.clone(), number as i64));
                    break 'files;
                }
            }
        }
        self.anonymous_locs.insert(key, found.clone());
        found
    }

    /// Port of `translate.py:1868` (`source_comment`).
    pub(crate) fn source_comment(&self, node: NodeRef, ctx: &mut Ctx) -> String {
        let (name, args) = {
            let data = &self.tree[node];
            (data.name.clone(), data.args.clone())
        };
        let mut head = name.clone();
        if !args.is_empty() {
            let rendered: Vec<String> = args
                .iter()
                .map(|a| format!("[{}]", a.split('\n').next().unwrap_or("").trim()))
                .collect();
            head.push_str(&format!("({})", rendered.join(", ")));
        }
        if head.chars().count() > 96 {
            head = head.chars().take(93).collect::<String>() + "...";
        }
        let loc = self.loc(ctx, &name, args.first().map(String::as_str));
        if loc.is_none() && ctx.root {
            return format!("{}: {head}", ctx.file.as_deref().unwrap_or("None"));
        }
        match loc {
            Some(loc) => format!("{loc}: {head}"),
            None => head,
        }
    }

    /// Port of `translate.py:1879` (`port_label`).
    pub(crate) fn port_label(&self, resolution: &Resolution) -> String {
        format!("{}{}", self.options.repo, resolution.label)
    }

    /// Port of `translate.py:1882` (`local_label`).
    pub(crate) fn local_label(&self, name: &str, file: Option<&str>, ctx: &Ctx) -> String {
        let file = file.filter(|file| !file.is_empty());
        if self.options.layout == "package"
            || file.is_some_and(|file| stem(file) == stem(ctx.file.as_deref().unwrap_or("")))
        {
            return format!(":{name}");
        }
        format!("//{}{}:{name}", self.options.package_prefix, stem(file.unwrap_or(name)))
    }

    /// Port of `translate.py:1887` (`local_names`): names of DEFUNs defined in selected files
    /// (translated locally).
    pub(crate) fn local_names(&self, file: Option<&str>) -> IndexSet<String> {
        let Some(file) = file else {
            return IndexSet::new();
        };
        if self.selected.contains(file) || self.selected_names.contains(&basename(file)) {
            return self
                .defun_files
                .iter()
                .filter(|(name, defined_in)| defined_in.as_str() == file && !INTERNAL_DEFUN_RE.is_match(name))
                .map(|(name, _)| name.clone())
                .collect();
        }
        IndexSet::new()
    }

    /// Port of `translate.py:1895` (`add_port_dep`): a dep on a port; gnulib modules collapse
    /// to GNULIB_M4_DEPS in project mode.  A port's `:defaults` (reason "defaults") is a
    /// `default_deps` entry, GNULIB_M4_DEFAULT_DEPS in project mode: read beneath the results,
    /// never a producer.
    pub(crate) fn add_port_dep(&mut self, resolution: &Resolution, ctx: &mut Ctx, comment: &str) {
        let gnulib = self.project.is_some() && resolution.package.starts_with("gnulib/m4/");
        if resolution.reason == Reason::Defaults {
            if gnulib {
                let label = self.port_label(resolution);
                self.state().gnulib_defaults.insert(resolution.package.clone(), label);
                return;
            }
            ctx.target.add_default_dep(&self.port_label(resolution), Some(comment));
            return;
        }
        if gnulib {
            let ports = self.ports();
            let port = &ports.ports[ports.by_package[&resolution.package]];
            let variant = port.variant(port.basename(), |name| self.expands(name));
            let label = format!("{}{}", self.options.repo, port.label(variant));
            self.state().gnulib_packages.insert(resolution.package.clone(), label);
            return;
        }
        let ports = self.ports();
        let port = &ports.ports[ports.by_package[&resolution.package]];
        let target = resolution.target.as_deref().unwrap_or_else(|| port.basename());
        let label = match port.variant(target, |name| self.expands(name)) {
            Some(variant) => format!("{}{}", self.options.repo, port.label(Some(variant))),
            None => self.port_label(resolution),
        };
        ctx.target.add_dep(&label, Some(comment));
    }

    /// Whether the project's configure expands macro `name` anywhere: what an
    /// `m4_ifdef([name], [name ...])` of a ported macro tests, the port's own body not being
    /// expanded here (`Port::variant`).
    pub(crate) fn expands(&self, name: &str) -> bool {
        !self.tree.find(name).is_empty()
    }

    /// Port of `translate.py:1911` (`macro_decision`): apply the `macro:<name>` decision (dep /
    /// checks / ignore) or record the request.
    pub(crate) fn macro_decision(
        &mut self,
        name: &str,
        ctx: &mut Ctx,
        summary: &str,
        context: &IndexMap<String, dec::ContextValue>,
        macro_: Option<(String, Option<String>)>,
    ) -> Result<(), dec::DecisionError> {
        let macro_ = macro_.unwrap_or_else(|| (name.to_string(), None));
        let decision = self.request(
            &format!("macro:{name}"),
            "macro",
            ctx,
            summary,
            Some(context),
            None,
            Some(macro_),
            None,
        )?;
        let Some(decision) = decision else {
            self.report.unresolved.insert(name.to_string());
            return Ok(());
        };
        if decision.ignore() {
            return Ok(());
        }
        if let Some(dep) = &decision.dep {
            ctx.target.add_dep(dep, Some(&format!("{name} (decisions file)")));
        }
        ctx.target
            .checks
            .extend(decision.checks.unwrap_or_default().into_iter().map(CheckItem::from));
        Ok(())
    }

    /// Port of `translate.py:1930` (`require`).
    ///
    /// AC_REQUIRE([name]) as a dependency: libtool machinery is dropped with a note; a macro of
    /// the selected m4 files becomes a `:name` dep (port mode) or nothing (project mode, where
    /// m4 already hoisted its expansion); a ported macro becomes a dep on its port (`_DEFAULTS`
    /// macros a `default_deps` entry on the package's `:defaults`); a macro with no port is a
    /// `macro` decision, unless it was only reached transitively (`via`).
    pub(crate) fn require(
        &mut self,
        name: &str,
        ctx: &mut Ctx,
        via: Option<&str>,
        cond: &df::Cond,
    ) -> Result<(), dec::DecisionError> {
        let file = self.defun_files.get(name).cloned();
        if let Some(file) = &file
            && LIBTOOL_FILES.contains(&basename(file).as_str())
        {
            self.libtool_note(name);
            return Ok(());
        }
        let via_text = via.map(|via| format!(" via {via}")).unwrap_or_default();
        let mut comment = when(&format!("AC_REQUIRE([{name}]){via_text}"), cond);
        if self.local_names(file.as_deref()).contains(name) {
            if self.project.is_none() {
                let label = self.local_label(name, file.as_deref(), ctx);
                if name.ends_with("_DEFAULTS") {
                    ctx.target.add_default_dep(&label, Some(&comment));
                } else {
                    ctx.target.add_dep(&label, Some(&comment));
                }
            }
            return Ok(()); // project mode: the required body is expanded where m4 hoisted it
        }
        if let Some(project) = &self.project
            && let Some(file) = &file
            && project.flatten_files.contains(&basename(file))
        {
            return Ok(()); // gl_EARLY / gl_INIT: expanded inline where they are called
        }
        let resolution = match &self.index {
            Some(index) => index.resolve(name, file.as_deref(), self.gnulib_file(file.as_deref())),
            None => None,
        };
        let Some(mut resolution) = resolution else {
            if via.is_some() {
                return Ok(());
            }
            if BUILTIN_RE.is_match(name) {
                self.report.note(&format!(
                    "{}: AC_REQUIRE([{name}]) has no port (autoconf builtin); dropped",
                    ctx.target.name
                ));
            } else {
                let defined_in = match &file {
                    Some(file) => dec::ContextValue::Str(file.clone()),
                    None => dec::ContextValue::None,
                };
                let context = IndexMap::from([("defined_in".to_string(), defined_in)]);
                self.macro_decision(
                    name,
                    ctx,
                    &format!("AC_REQUIRE([{name}]) has no port"),
                    &context,
                    Some(("AC_REQUIRE".to_string(), Some(name.to_string()))),
                )?;
            }
            return Ok(());
        };
        if via.is_some() && !(resolution.exact() || resolution.reason == Reason::File) {
            return Ok(());
        }
        if name.ends_with("_DEFAULTS") {
            // The `_DEFAULTS` targets are private to their package: its public
            // `:defaults`, read through default_deps, stands for them.
            let ports = self.ports();
            resolution = ports.ports[ports.by_package[&resolution.package]].defaults_resolution();
            comment.push_str(if resolution.reason == Reason::Defaults {
                " (the header's defaults)"
            } else {
                " (package aggregate)"
            });
        } else if resolution.reason == Reason::File {
            comment.push_str(" (not ported individually; package aggregate)");
        }
        self.add_port_dep(&resolution, ctx, &comment);
        Ok(())
    }

    /// Port of `translate.py:1973` (`harvest_requires`): the AC_REQUIREs nested in `node`'s
    /// expansion, each required via `node`.
    pub(crate) fn harvest_requires(&mut self, node: NodeRef, ctx: &mut Ctx) -> Result<(), dec::DecisionError> {
        let via = self.tree[node].name.clone();
        for req in node.calls(&self.tree, Some("AC_REQUIRE")) {
            if let Some(required) = self.tree[req].args.first().cloned() {
                self.require(&required, ctx, Some(&via), &df::Cond::TRUE)?;
            }
        }
        Ok(())
    }

    // -- nested DEFUN calls ---------------------------------------------------

    /// Port of `translate.py:1980` (`libtool_note`).
    pub(crate) fn libtool_note(&mut self, name: &str) {
        self.report.note(&format!(
            "{name}: libtool machinery (Bazel's C++ toolchain links the libraries); dropped"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markers;

    const T: &str = "\t";

    fn marker(kind: &str, fields: &[&str]) -> String {
        format!("#RCCAC{T}{kind}{T}{}", fields.join(T))
    }

    fn call(id: u64, macro_: &str, args: &[&str]) -> Vec<String> {
        let mut lines = vec![marker("CALL", &[&format!("id={id}"), &format!("macro={macro_}")])];
        for (index, arg) in args.iter().enumerate() {
            let mut parts = arg.split('\n');
            let first = parts.next().unwrap_or("");
            lines.push(marker(
                "ARG",
                &[&format!("id={id}"), &format!("n={}", index + 1), first],
            ));
            lines.extend(parts.map(|rest| format!("#RCCAC|{rest}")));
        }
        lines.push(marker("ENDCALL", &[&format!("id={id}"), &format!("macro={macro_}")]));
        lines
    }

    fn parse(lines: &[String]) -> Tree {
        markers::parse(&(lines.join("\n") + "\n")).unwrap()
    }

    fn translator(tree: &Tree, selected: &[&str], options: Options, project: Option<ProjectState>) -> Translator {
        let selected: IndexSet<String> = selected.iter().map(|s| s.to_string()).collect();
        Translator::new(tree.clone(), None, &selected, &IndexMap::new(), options, project, None)
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// The expansion of one DEFUN over the option tests, flags and checks the `collect_*` scans read.
    fn scan_tree() -> Tree {
        scan_tree_with(true)
    }

    /// `scan_tree`, without the `-std=` flags when `standards` is false (project mode's
    /// `Translator::new` pins them through `set_standard`).
    fn scan_tree_with(standards: bool) -> Tree {
        let mut lines = strs(&["#! /bin/sh"]);
        lines.push(marker("BEGIN", &["id=1", "name=gl_U", "loc=m4/u.m4:1"]));
        lines.extend(strs(&["if test \"$with_ssl\" = openssl; then"]));
        if standards {
            lines.extend(strs(&["CFLAGS=\"$CFLAGS -std=gnu99\""]));
        }
        lines.extend(strs(&[
            "fi",
            "case $enable_x in gnutls) ;; esac",
            "test \"x$enable_y\" != xno",
        ]));
        if standards {
            lines.extend(strs(&[
                "CXXFLAGS=\"-std=c++17 $CXXFLAGS\"",
                "CFLAGS=\"$CFLAGS -std=gnu99\"",
            ]));
        }
        lines.extend(strs(&["gl_cv_foo=yes", "ISC=yes", "for X in a b; do :; done"]));
        lines.extend(call(2, "AC_CHECK_FUNCS", &["strdup strlcpy"]));
        lines.extend(call(
            3,
            "AC_CACHE_CHECK",
            &["for x", "ac_cv_x_[]_AC_LANG_ABBREV[]_y", "ac_cv_x=yes"],
        ));
        lines.extend(call(4, "AC_CHECK_LIB", &["m", "sqrt"]));
        lines.extend(call(5, "AC_CHECK_TYPES", &["struct stat, off_t"]));
        lines.extend(call(6, "AC_COMPILE_IFELSE", &["prog", "have_z=yes", "have_z=no"]));
        lines.extend(call(7, "AC_CHECK_SIZEOF", &["long long"]));
        lines.extend(call(8, "AC_SEARCH_LIBS", &["getaddrinfo", "socket"]));
        lines.extend(call(9, "AC_CHECK_HEADER", &["foo/bar.h"]));
        lines.push(marker("END", &["id=1", "name=gl_U"]));
        parse(&lines)
    }

    #[test]
    fn test_tarname() {
        let of = |args: &[&str]| {
            let mut lines = strs(&["#! /bin/sh"]);
            lines.extend(call(1, "AC_INIT", args));
            Translator::tarname(&parse(&lines))
        };
        assert_eq!(of(&["GNU Foo", "1.0", "bugs@x", "foo-tar"]).as_deref(), Some("foo-tar"));
        assert_eq!(of(&["GNU Foo Bar", "1.0"]).as_deref(), Some("foo-bar"));
        assert_eq!(of(&["", "1.0"]), None);
        assert_eq!(of(&[]), None);
        assert_eq!(Translator::tarname(&parse(&strs(&["#! /bin/sh"]))), None);
    }

    #[test]
    fn test_collect_option_values() {
        let values = Translator::collect_option_values(&scan_tree());
        let got: Vec<(String, Vec<String>)> = values
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
            .collect();
        assert_eq!(got, vec![("ssl".to_string(), strs(&["openssl"]))]);
    }

    #[test]
    fn test_collect_standard_flags() {
        assert_eq!(
            Translator::collect_standard_flags(&scan_tree()),
            vec![
                ("C".to_string(), "-std=gnu99".to_string()),
                ("CXX".to_string(), "-std=c++17".to_string())
            ]
        );
    }

    #[test]
    fn test_collect_cache_vars() {
        let mut got: Vec<String> = Translator::collect_cache_vars(&scan_tree()).into_iter().collect();
        got.sort();
        assert_eq!(
            got,
            strs(&[
                "CFLAGS",
                "CXXFLAGS",
                "ISC",
                "X",
                "ac_cv_func_strdup",
                "ac_cv_func_strlcpy",
                "ac_cv_header_foo_bar_h",
                "ac_cv_lib_m_sqrt",
                "ac_cv_search_getaddrinfo",
                "ac_cv_sizeof_long_long",
                "ac_cv_type_off_t",
                "ac_cv_type_struct_stat",
                "ac_cv_x_c_y",
                "ac_cv_x_cxx_y",
                "gl_cv_foo",
                "have_z",
            ])
        );
    }

    #[test]
    fn test_docstring() {
        let tree = scan_tree();
        let plain = translator(&tree, &["m4/u.m4"], Options::default(), None);
        assert_eq!(
            plain.docstring("m4/u.m4"),
            "Generated from m4/u.m4 by rules_cc_autoconf convert."
        );
        let options = Options {
            gnulib_commit: Some("abc123".to_string()),
            ..Options::default()
        };
        let gnulib = translator(&tree, &[], options, None);
        assert_eq!(
            gnulib.docstring("m4/u.m4"),
            "https://github.com/coreutils/gnulib/blob/abc123/m4/u.m4"
        );
        assert_eq!(
            gnulib.docstring("configure.ac"),
            "Generated from configure.ac by rules_cc_autoconf convert."
        );
    }

    #[test]
    fn test_never_set() {
        let tree = scan_tree();
        let port = translator(&tree, &[], Options::default(), None);
        assert!(!port.never_set("gl_cv_bar"));
        let options = Options {
            layout: "package".to_string(),
            ..Options::default()
        };
        let project = translator(&scan_tree_with(false), &[], options, Some(Default::default()));
        for (name, expected) in [
            ("gl_cv_foo", false),
            ("gl_cv_bar", true),
            ("ISC", false),
            ("ZZZ", true),
            ("CC", false),
            ("ac_cv_std_c99", false),
            ("have_z", false),
            ("lower", false),
        ] {
            assert_eq!(project.never_set(name), expected, "{name}");
        }
        let flag_values: Vec<(String, Vec<String>)> = project
            .state_ref()
            .flag_values
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
            .collect();
        assert_eq!(flag_values, vec![("ssl".to_string(), strs(&["openssl"]))]);
    }

    #[test]
    fn test_target_name_and_local_label() {
        let tree = scan_tree();
        let port = translator(&tree, &["m4/u.m4"], Options::default(), None);
        let defun = tree.defuns(false)[0];
        assert_eq!(port.target_name(defun), "gl_U");
        let mut ctx = Ctx::new(Target::new("x"), "m4/u", vec!["c".to_string()], df::Analysis::default());
        ctx.file = Some("m4/u.m4".to_string());
        assert_eq!(port.local_label("gl_A", Some("m4/u.m4"), &ctx), ":gl_A");
        assert_eq!(port.local_label("gl_A", Some("m4/v.m4"), &ctx), "//m4/v:gl_A");
        assert_eq!(port.local_label("gl_A", None, &ctx), "//m4/gl_A:gl_A");
        let options = Options {
            layout: "package".to_string(),
            ..Options::default()
        };
        let packaged = translator(&tree, &[], options, None);
        assert_eq!(packaged.local_label("gl_A", Some("m4/v.m4"), &ctx), ":gl_A");
    }

    #[test]
    fn test_rendered_args() {
        let mut lines = strs(&["#! /bin/sh"]);
        lines.extend(call(
            1,
            "AC_CHECK_FUNCS",
            &["strdup", "have_strdup=yes", "have_strdup=no"],
        ));
        lines.extend(call(
            2,
            "AC_ARG_ENABLE",
            &["x", "help", "enable_x=$enableval", "enable_x=no"],
        ));
        lines.extend(call(3, "AC_CHECK_FUNC", &["foo", "AC_DEFINE([HAVE_FOO])"]));
        let tree = parse(&lines);
        let nodes = tree.walk();
        let port = translator(&tree, &[], Options::default(), None);
        let rendered: Vec<String> = nodes.iter().map(|n| port.rendered_args(*n)).collect();
        assert_eq!(rendered, strs(&["have_strdup=yes have_strdup=no", "", ""]));
        let project = translator(&tree, &[], Options::default(), Some(Default::default()));
        let rendered: Vec<String> = nodes.iter().map(|n| project.rendered_args(*n)).collect();
        assert_eq!(
            rendered,
            strs(&["have_strdup=yes have_strdup=no", "enable_x=$enableval enable_x=no", ""])
        );
        let scan = scan_tree();
        let port = translator(&scan, &[], Options::default(), None);
        assert_eq!(port.rendered_args(scan.walk()[1]), "");
        assert_eq!(port.rendered_args(scan.find("AC_COMPILE_IFELSE")[0]), "");
    }

    #[test]
    fn test_add_aggregator() {
        let tree = scan_tree();
        let mut port = translator(&tree, &[], Options::default(), None);
        let mut package = Package::new("m4/foo", "");
        package.targets.push(Target::new("gl_FOO"));
        let mut helper = Target::new("gl_HELP");
        helper.helper = true;
        package.targets.push(helper);
        for name in ["gl_FOO_H_DEFAULTS", "gl_FOO_H_REQUIRE_DEFAULTS"] {
            let mut defaults = Target::new(name);
            defaults.kind = "autoconf_defaults".to_string();
            package.targets.push(defaults);
        }
        port.packages.insert("m4/foo".to_string(), package);
        port.add_aggregator("m4/foo");
        let package = &port.packages["m4/foo"];
        let names: Vec<&str> = package.targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "gl_FOO",
                "gl_HELP",
                "gl_FOO_H_DEFAULTS",
                "gl_FOO_H_REQUIRE_DEFAULTS",
                "defaults",
                "foo"
            ]
        );
        let defaults = package.target("defaults").unwrap();
        assert_eq!(defaults.kind, "autoconf_defaults");
        assert_eq!(defaults.default_deps.len(), 1);
        assert_eq!(defaults.default_deps[0].label, ":gl_FOO_H_REQUIRE_DEFAULTS");
        assert_eq!(defaults.default_deps[0].comment, None);
        let aggregator = package.target("foo").unwrap();
        assert_eq!(aggregator.deps.len(), 1);
        assert_eq!(
            (aggregator.deps[0].label.as_str(), aggregator.deps[0].comment.as_deref()),
            (":gl_FOO", None)
        );
        assert_eq!(aggregator.default_deps.len(), 1);
        assert_eq!(
            (
                aggregator.default_deps[0].label.as_str(),
                aggregator.default_deps[0].comment.as_deref()
            ),
            (":defaults", Some("the header's own defaults, as its m4 requires"))
        );
        // A second call finds the aggregator and leaves the package alone.
        port.add_aggregator("m4/foo");
        assert_eq!(port.packages["m4/foo"].targets.len(), 6);
    }

    #[test]
    fn test_finish_defaults() {
        let tree = scan_tree();
        let mut port = translator(&tree, &[], Options::default(), None);
        let mut target = Target::new("gl_X_DEFAULTS");
        target.kind = "autoconf_defaults".to_string();
        target
            .checks
            .push(Call::new("checks.AC_SUBST").arg("HAVE_X").arg(1i64).into());
        target
            .checks
            .push(Call::new("checks.M4_VARIABLE").arg("Y").arg("z").into());
        port.finish_defaults(&mut target);
        assert_eq!(target.kind, "autoconf_defaults");
        assert!(port.report.notes.is_empty());
        target.checks.push(
            Call::new("checks.AC_SUBST")
                .arg("W")
                .arg("v")
                .kwarg("requires", vec!["a"])
                .into(),
        );
        port.finish_defaults(&mut target);
        assert_eq!(target.kind, "autoconf");
        assert_eq!(
            port.report.notes,
            strs(&[
                "gl_X_DEFAULTS: not only literal defaults (a probe, a conditional value or an ordinary dependency): \
                 an autoconf target, its values results rather than defaults"
            ])
        );
    }
}
