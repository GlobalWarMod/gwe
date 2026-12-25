//! Tests of the global log capture sink (`src/log_capture.rs`): record tap,
//! levels, multiline splitting, ring wrap, incremental `since`, panic hook and
//! the env_logger filter interaction.
//!
//! One process-wide logger: [`init`] runs once (`Once`); the tests that touch
//! the global ring are serialized with a static mutex because Rust runs tests
//! in parallel.

#[path = "../src/log_capture.rs"]
mod log_capture;

mod tests {
    use super::log_capture::*;
    use std::sync::{Mutex, Once};

    static SERIAL: Mutex<()> = Mutex::new(());
    static INIT: Once = Once::new();

    fn ensure_init() {
        INIT.call_once(|| {
            init(Some("debug"));
            clear();
        });
    }

    fn lines_for(target: &str) -> Vec<LogLine> {
        snapshot()
            .0
            .into_iter()
            .filter(|l| l.target == target)
            .collect()
    }

    #[test]
    fn global_init_captures_info_warn_error_and_multiline() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ensure_init();
        clear();
        let seq0 = last_seq();
        log::info!(target: "lc_test_basic", "hello info {}", 42);
        log::warn!(target: "lc_test_basic", "be careful");
        log::error!(target: "lc_test_basic", "line one\nline two");
        let lines = lines_for("lc_test_basic");
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0].level, log::Level::Info);
        assert_eq!(lines[0].text, "hello info 42");
        assert_eq!(lines[1].level, log::Level::Warn);
        assert_eq!(lines[2].level, log::Level::Error);
        assert_eq!(lines[2].text, "line one");
        assert_eq!(lines[3].text, "line two");
        assert!(lines.windows(2).all(|w| w[1].seq == w[0].seq + 1), "monotonic seq");
        assert!(lines[0].seq > seq0);
        // Display text / UI mapping.
        let row = lines[2].to_window_line();
        assert!(row.text.contains("ERROR"), "{}", row.text);
        assert!(row.text.contains("lc_test_basic: line one"), "{}", row.text);
        assert_eq!(row.kind, gwe_ui::LogLineKind::Error);
        assert_eq!(lines[1].ui_kind(), gwe_ui::LogLineKind::Warn);
        assert!(lines[0].timestamp_ms > 1_600_000_000_000);
        // Incremental `since`.
        let (newer, last) = since(lines[1].seq);
        assert_eq!(newer.len(), 2, "{newer:?}");
        assert_eq!(newer[0].text, "line one");
        assert_eq!(last, lines[3].seq);
        let (none, last2) = since(last);
        assert!(none.is_empty());
        assert_eq!(last2, last);
    }

    #[test]
    fn debug_records_follow_the_filter() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ensure_init();
        // Installed filter is `debug`: debug records land in the ring.
        clear();
        log::debug!(target: "lc_test_debug", "debug detail");
        let lines = lines_for("lc_test_debug");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].level, log::Level::Debug);
        assert_eq!(lines[0].text, "debug detail");

        // A logger with an `info` filter does not tap DEBUG/TRACE, but still
        // taps INFO/WARN/ERROR even though its own filter drops them.
        let info_logger = CaptureLogger::with_filter("info");
        clear();
        let meta_debug = log::Metadata::builder()
            .level(log::Level::Debug)
            .target("lc_test_filter")
            .build();
        let meta_trace = log::Metadata::builder()
            .level(log::Level::Trace)
            .target("lc_test_filter")
            .build();
        let meta_info = log::Metadata::builder()
            .level(log::Level::Info)
            .target("lc_test_filter")
            .build();
        let meta_warn = log::Metadata::builder()
            .level(log::Level::Warn)
            .target("lc_test_filter")
            .build();
        let meta_error = log::Metadata::builder()
            .level(log::Level::Error)
            .target("lc_test_filter")
            .build();
        assert!(!log::Log::enabled(&info_logger, &meta_debug));
        assert!(!log::Log::enabled(&info_logger, &meta_trace));
        assert!(log::Log::enabled(&info_logger, &meta_info));
        assert!(log::Log::enabled(&info_logger, &meta_warn));
        assert!(log::Log::enabled(&info_logger, &meta_error));
        log::Log::log(
            &info_logger,
            &log::Record::builder()
                .metadata(meta_debug.clone())
                .args(format_args!("dropped debug"))
                .build(),
        );
        log::Log::log(
            &info_logger,
            &log::Record::builder()
                .metadata(meta_info.clone())
                .args(format_args!("kept info"))
                .build(),
        );
        log::Log::log(
            &info_logger,
            &log::Record::builder()
                .metadata(meta_error.clone())
                .args(format_args!("kept error"))
                .build(),
        );
        let lines = lines_for("lc_test_filter");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["kept info", "kept error"], "{texts:?}");
        // A `debug` filter enables debug records.
        let debug_logger = CaptureLogger::with_filter("debug");
        assert!(log::Log::enabled(&debug_logger, &meta_debug));
        clear();
        log::Log::log(
            &debug_logger,
            &log::Record::builder()
                .metadata(meta_debug)
                .args(format_args!("kept debug"))
                .build(),
        );
        assert_eq!(lines_for("lc_test_filter").len(), 1);
    }

    #[test]
    fn ring_wraps_and_clear_keeps_sequence_monotonic() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ensure_init();
        clear();
        let before = last_seq();
        for i in 0..(LOG_RING_CAPACITY + 50) {
            record(log::Level::Info, "lc_test_wrap", &format!("w{i}"));
        }
        let (lines, last) = snapshot();
        assert_eq!(lines.len(), LOG_RING_CAPACITY, "ring bounded");
        assert_eq!(last, before + (LOG_RING_CAPACITY + 50) as u64);
        let first = lines.first().unwrap();
        assert_eq!(first.text, "w50", "oldest 50 dropped");
        assert_eq!(lines.last().unwrap().text, format!("w{}", LOG_RING_CAPACITY + 49));
        // `since` beyond the retained window returns only what is kept.
        let (some, _) = since(before);
        assert_eq!(some.len(), LOG_RING_CAPACITY);
        clear();
        assert!(snapshot().0.is_empty());
        assert_eq!(last_seq(), last, "sequence keeps increasing after clear");
        let (none, _) = since(last);
        assert!(none.is_empty());
        record(log::Level::Info, "lc_test_wrap", "after clear");
        let again = lines_for("lc_test_wrap");
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].seq, last + 1);
        clear();
    }

    #[test]
    fn panic_hook_records_error_line_and_forwards() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ensure_init();
        clear();
        let result = std::panic::catch_unwind(|| {
            panic!("captured panic message");
        });
        assert!(result.is_err());
        let lines = lines_for("panic");
        assert!(!lines.is_empty(), "panic recorded: {:?}", snapshot().0);
        assert_eq!(lines[0].level, log::Level::Error);
        assert_eq!(lines[0].ui_kind(), gwe_ui::LogLineKind::Error);
        assert!(lines[0].text.starts_with("panic:"), "{}", lines[0].text);
        let joined: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("captured panic message"), "{joined}");
        clear();
    }
}
