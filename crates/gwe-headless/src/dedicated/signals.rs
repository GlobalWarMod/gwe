use std::sync::atomic::{AtomicBool, Ordering};

use super::config::DedicatedOptions;
use super::server::DedicatedServer;
use super::summary::DedicatedSummary;

/// Win32/Unix Ctrl+C handler shared with the CLI loop.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Clears the stop flag (before a new [`run_until_signal`]).
pub fn reset_stop_flag() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
}

/// The stop flag set by Ctrl+C (CLI loop; tests set it directly with [`request_stop`]).
pub fn stop_flag() -> &'static AtomicBool {
    &STOP_REQUESTED
}

/// Requests a clean server shutdown (used by the console/signal handler and tests).
pub fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
mod signal {
    use super::{request_stop, STOP_REQUESTED};
    use std::sync::atomic::Ordering;

    type HandlerRoutine = unsafe extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;

    unsafe extern "system" fn handler(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            return 1;
        }
        0
    }

    /// Installs the Ctrl+C/Ctrl+Break/console-close handler (sets the stop flag).
    pub fn install() {
        // The handler only touches an atomic, so it is safe from the console control thread.
        request_stop(); // keep the module linked even if the handler is optimized out
        STOP_REQUESTED.store(false, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
}

#[cfg(unix)]
mod signal {
    use super::STOP_REQUESTED;
    use std::sync::atomic::Ordering;

    extern "C" fn handler(_signal: i32) {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
    }

    /// Installs the SIGINT/SIGTERM handler (sets the stop flag).
    pub fn install() {
        unsafe {
            let _ = libc::signal(libc::SIGINT, handler as usize);
            let _ = libc::signal(libc::SIGTERM, handler as usize);
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod signal {
    /// No signal hook on this platform (the server stops on `--frames`).
    pub fn install() {}
}

/// Installs the Ctrl+C handler so the CLI loop stops cleanly.
pub fn install_signal_handler() {
    reset_stop_flag();
    signal::install();
}

/// Convenience for the CLI: starts the dedicated server, runs it paced at 60 Hz until
/// `--frames` / Ctrl+C and returns the summary (exit code 0), a startup error (exit 2) or a
/// refused mandatory `--save` (error, exit 2; the final summary is already logged and the
/// previous slot file is left untouched — plan 66 §8 C6).
pub fn run_cli(options: &DedicatedOptions) -> Result<DedicatedSummary, String> {
    install_signal_handler();
    let mut server = DedicatedServer::start(options)?;
    let summary = server.run_paced(stop_flag());
    if let Some(failure) = &summary.save_failure {
        return Err(format!(
            "--save slot '{}' failed: {} (summary logged above)",
            failure.slot, failure.error
        ));
    }
    Ok(summary)
}
