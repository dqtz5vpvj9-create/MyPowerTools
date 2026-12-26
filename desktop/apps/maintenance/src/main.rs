//! The enrolment UI and the fixed, on-demand Windows maintenance service.
#[cfg(windows)]
fn main() {
    std::process::exit(mpt_maintenance::run_cli());
}
#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
    std::process::exit(2);
}
