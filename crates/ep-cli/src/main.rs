use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    let code = ep_cli::run_with_args(std::env::args_os(), &mut out_lock, &mut err_lock);
    let _ = out_lock.flush();
    let _ = err_lock.flush();
    ExitCode::from(u8::try_from(code).unwrap_or(2))
}
