use std::{
    io::{self, Write},
    process::ExitCode,
    sync::mpsc,
    thread,
    time::Duration,
};

fn main() -> ExitCode {
    match keyboard_helper_mcp::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            // Even a redirected diagnostic stream must not keep the helper
            // executable open after the application's connection has closed.
            let (done, finished) = mpsc::channel();
            let _ = thread::Builder::new().spawn(move || {
                let _ = writeln!(io::stderr().lock(), "keyboard-helper-mcp: {message}");
                let _ = done.send(());
            });
            let _ = finished.recv_timeout(Duration::from_millis(100));
            ExitCode::FAILURE
        }
    }
}
