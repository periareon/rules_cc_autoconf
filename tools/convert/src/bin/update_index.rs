//! `update_index`: rewrite index.toml and the ports mirror package from the hand ports.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(convert::update_index::main(&args));
}
