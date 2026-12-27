use std::sync::atomic::{AtomicBool, Ordering};

use super::config::DedicatedOptions;
use super::server::DedicatedServer;
use super::summary::DedicatedSummary;

/// Win32/Unix Ctrl+C handler shared with the CLI loop.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// `true` after the platform signal handler was installed successfully.
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Clears the stop flag (before a new [`install_signal_handler`] / run).
pub fn reset_stop_flag() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
}

/// The stop flag set by Ctrl+C / SIGINT / SIGTERM (CLI loop; tests can also set it with
/// [`request_stop`]).
pub fn stop_flag() -> &'static AtomicBool {
    &STOP_REQUESTED
}

/// Independent orderly-shutdown command: requests a clean stop exactly like the signal
/// handler does (the paced loop turns the flag into a managed `Stopping` state and runs the
/// normal save/summary shutdown). Safe to call from any thread.
pub fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

/// `true` when the platform signal handler was installed successfully.
pub fn signal_handler_installed() -> bool {
    HANDLER_INSTALLED.load(Ordering::SeqCst)
}

#[cfg(windows)]
mod signal {
    use super::{HANDLER_INSTALLED, STOP_REQUESTED};
    use std::io::Error;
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
            // Only an atomic store: safe from the console control thread. The paced loop
            // converts it into the managed `Stopping` state before `finish`.
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            return 1;
        }
        0
    }

    /// Installs the Ctrl+C/Ctrl+Break/console-close handler (sets the stop flag). The Win32
    /// result is checked so a failed installation is reported instead of silently ignored.
    pub fn install() -> Result<(), String> {
        let ok = unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
        if ok == 0 {
            return Err(format!(
                "SetConsoleCtrlHandler failed: {}",
                Error::last_os_error()
            ));
        }
        HANDLER_INSTALLED.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(unix)]
mod signal {
    use super::{HANDLER_INSTALLED, STOP_REQUESTED};
    use std::io::Error;
    use std::sync::atomic::Ordering;

    extern "C" fn handler(_signal: i32) {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
    }

    /// Installs the SIGINT/SIGTERM handler (sets the stop flag). The `signal` return value is
    /// checked so a failed installation is reported instead of silently ignored.
    pub fn install() -> Result<(), String> {
        unsafe {
            for signal in [libc::SIGINT, libc::SIGTERM] {
                if libc::signal(signal, handler as libc::sighandler_t) == libc::SIG_ERR {
                    return Err(format!(
                        "installing signal {signal} handler failed: {}",
                        Error::last_os_error()
                    ));
                }
            }
        }
        HANDLER_INSTALLED.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(not(any(windows, unix)))]
mod signal {
    use super::HANDLER_INSTALLED;
    use std::sync::atomic::Ordering;

    /// No signal hook on this platform (the server stops on `--frames`).
    pub fn install() -> Result<(), String> {
        HANDLER_INSTALLED.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Installs the Ctrl+C / SIGINT / SIGTERM handler so the CLI loop stops cleanly; returns an
/// error when the platform refuses the installation (plan 100A/S2b).
pub fn install_signal_handler() -> Result<(), String> {
    reset_stop_flag();
    signal::install()
}

/// Convenience for the CLI: starts the dedicated server, runs it paced at 60 Hz until
/// `--frames` / Ctrl+C and returns the summary (exit code 0), a startup error (exit 2) or a
/// refused mandatory `--save` (error, exit 2; the final summary is already logged and the
/// previous slot file is left untouched — plan 66 §8 C6).
pub fn run_cli(options: &DedicatedOptions) -> Result<DedicatedSummary, String> {
    install_signal_handler()?;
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
