//! `update_libraries`: refresh libraries.toml from a registry checkout.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(convert::update_libraries::main(&args));
}
