fn main() {
    let exit_code = mpt_updater::cli::run_from_env();
    std::process::exit(exit_code);
}
