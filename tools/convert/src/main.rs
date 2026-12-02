//! `convert`: the command line of the converter (`bazel run //tools/convert -- <subcommand>`).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(convert::cli::main(&args));
}
