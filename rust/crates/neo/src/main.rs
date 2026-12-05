//! The `neo` binary: start the runtime, run one command, exit with its code.
#![forbid(unsafe_code)]

use std::process::ExitCode;

use neo::cli::io::Streams;
use neo::cli::{execute, Lifecycle};

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("neo: start async runtime: {err}");
            return ExitCode::from(1);
        }
    };
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let code = runtime.block_on(execute(args, Streams::from_process(), Lifecycle::logging()));
    // The command has reported its result. Anything still running in the
    // background (a tool whose child kept a pipe open, a signal listener) must
    // not delay the exit.
    runtime.shutdown_background();
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
