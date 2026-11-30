//! Automake's installation directories at configure's defaults, and shell values expanded at them.
//!
//! A leaf module: `translate` and `makefiles` both read it, and neither may import the other
//! for it.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::{Captures, Regex};

/// Automake's installation directories at configure's defaults (`--prefix=/usr/local`), in
/// the Python table's order.
pub static INSTALL_DIRS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("prefix", "/usr/local"),
        ("exec_prefix", "$(prefix)"),
        ("bindir", "$(exec_prefix)/bin"),
        ("sbindir", "$(exec_prefix)/sbin"),
        ("libexecdir", "$(exec_prefix)/libexec"),
        ("libdir", "$(exec_prefix)/lib"),
        ("datarootdir", "$(prefix)/share"),
        ("datadir", "$(datarootdir)"),
        ("sysconfdir", "$(prefix)/etc"),
        ("sharedstatedir", "$(prefix)/com"),
        ("localstatedir", "$(prefix)/var"),
        ("runstatedir", "$(localstatedir)/run"),
        ("includedir", "$(prefix)/include"),
        ("oldincludedir", "/usr/include"),
        ("localedir", "$(datarootdir)/locale"),
        ("infodir", "$(datarootdir)/info"),
        ("mandir", "$(datarootdir)/man"),
        ("docdir", "$(datarootdir)/doc/$(PACKAGE)"),
        ("pkgdatadir", "$(datadir)/$(PACKAGE)"),
        ("pkglibdir", "$(libdir)/$(PACKAGE)"),
        ("pkglibexecdir", "$(libexecdir)/$(PACKAGE)"),
        ("pkgincludedir", "$(includedir)/$(PACKAGE)"),
        ("htmldir", "$(docdir)"),
        ("dvidir", "$(docdir)"),
        ("pdfdir", "$(docdir)"),
        ("psdir", "$(docdir)"),
        ("lispdir", "$(datarootdir)/emacs/site-lisp"),
        ("PATH_SEPARATOR", ":"),
    ])
});

static DIR_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$\(([A-Za-z_][A-Za-z0-9_]*)\)|\$([A-Za-z_][A-Za-z0-9_]*)")
        .expect("the install directory reference pattern is valid")
});

/// A shell value at configure's defaults: `${runstatedir}/pppd` is `/usr/local/var/run/pppd`,
/// `${libdir}/pppd/$VERSION` is `/usr/local/lib/pppd/2.5.2` with `substs` (the literal
/// substitutions, VERSION among them).  A reference neither table knows stays as written.
pub fn expand_install_dirs(text: &str, substs: Option<&IndexMap<String, String>>) -> String {
    let mut text = text.to_string();
    for _ in 0..8 {
        let one = |m: &Captures| -> String {
            let name = m
                .get(1)
                .or_else(|| m.get(2))
                .or_else(|| m.get(3))
                .map(|g| g.as_str())
                .unwrap_or_default();
            if let Some(dir) = INSTALL_DIRS.get(name) {
                return (*dir).to_string();
            }
            if let Some(known) = substs.and_then(|known| known.get(name)) {
                return known.clone();
            }
            m[0].to_string()
        };
        let expanded = DIR_REF_RE.replace_all(&text, one).into_owned();
        if expanded == text {
            break;
        }
        text = expanded;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn substs(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// The `expand_install_dirs` assertions of `tests/translate_test.py`.
    #[test]
    fn test_expand_install_dirs() {
        assert_eq!(
            expand_install_dirs("${runstatedir}/pppd", None),
            "/usr/local/var/run/pppd"
        );
        assert_eq!(
            expand_install_dirs("${libdir}/pppd/$VERSION", Some(&substs(&[("VERSION", "2.5.2")]))),
            "/usr/local/lib/pppd/2.5.2"
        );
        assert_eq!(
            expand_install_dirs("$(datadir)/$(PACKAGE)/x", Some(&substs(&[("PACKAGE", "ppp")]))),
            "/usr/local/share/ppp/x"
        );
        assert_eq!(expand_install_dirs("${unknown}/y", None), "${unknown}/y");
    }
}
