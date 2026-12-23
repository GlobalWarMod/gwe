//! Logging facade: re-exports the `log` macros and an `env_logger` initializer for binaries.

pub use log::{debug, error, info, trace, warn};

/// Initializes `env_logger` using `RUST_LOG`, falling back to `default_filter`.
///
/// Returns `true` when this call installed the global logger. Calling it more than once (or when
/// another logger is already installed) is safe and returns `false`.
///
/// ```
/// // In a binary entry point:
/// // gwe_core::logging::init("info");
/// assert!(true);
/// ```
pub fn init(default_filter: &str) -> bool {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_filter))
        .try_init()
        .is_ok()
}

/// Initializes logging with the default `info` filter.
pub fn init_default() -> bool {
    init("info")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_idempotent() {
        // The first call may or may not win depending on test ordering, but it must never panic.
        let first = init("warn");
        let second = init("warn");
        assert!(!(first && second), "only one logger installation can succeed");
        // Macros compile and are callable even at low levels.
        trace!("trace check");
        debug!("debug check");
        info!("info check");
        warn!("warn check");
        error!("error check");
    }
}
