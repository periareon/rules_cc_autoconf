//! The converter from autoconf projects to rules_cc_autoconf targets.
//!
//! A port of the Python modules of `tools/convert`, one Rust module per Python module under
//! the same name, so the two can be read side by side while the port is checked against the
//! published registry entries.

pub mod automake;
pub mod autotools;
pub mod bcr;
pub mod bzl;
pub mod check;
pub mod cli;
pub mod common;
pub mod dataflow;
pub mod decisions;
pub mod emit;
pub mod expand;
pub mod gnulib_lib;
pub mod gnulibmk;
pub mod index;
pub mod install_dirs;
pub mod ir;
pub mod libraries;
pub mod licenses;
pub mod lower;
pub mod m4args;
pub mod m4loc;
pub mod makefiles;
pub mod markers;
pub mod modulebazel;
pub mod ownership;
pub mod paths;
pub mod ports;
pub mod project;
pub mod results;
pub mod sedtext;
pub mod shparse;
pub mod source;
pub mod sources;
pub mod starlark;
pub mod tomlout;
pub mod translate;
pub mod update_index;
pub mod update_libraries;
pub mod vendor;
