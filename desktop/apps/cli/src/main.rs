use std::io::Write;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let code = mpt_cli::run(&args, &mut stdout, &mut stderr).await;
    let _ = stdout.flush();
    let _ = stderr.flush();
    let clamped = code.clamp(0, 255) as u8;
    ExitCode::from(clamped)
}
