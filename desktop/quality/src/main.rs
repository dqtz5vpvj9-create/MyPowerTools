//! CLI entrypoint for `mpt-quality`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = mpt_quality::cli::run(&args);
    std::process::exit(code.as_i32());
}
