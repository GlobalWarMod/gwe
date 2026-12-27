//! Integration tests of the `gwe-ui` console + log window widgets/state.

use gwe_ui::console::{
    CONSOLE_FONT_SIZE, CONSOLE_ROW_HEIGHT, MAX_CONSOLE_FONT_SCALE, MIN_CONSOLE_FONT_SCALE,
};
use gwe_ui::log_window::{
    build_log_window, LogLineKind, LogWindowLine, LogWindowModel, LogWindowState,
};
use gwe_ui::{
    build_console, ConsoleInput, ConsoleLineKind, ConsoleMetrics, ConsoleModel, ConsoleOutcome,
    ConsoleUiState, NodeKind, StyleOverride, Suggestion, Theme, UiTree,
};

fn open_state() -> ConsoleUiState {
    let mut s = ConsoleUiState::new();
    s.open();
    s
}

fn sug(items: &[&str]) -> Vec<Suggestion> {
    items.iter().map(|t| Suggestion::new(*t, "")).collect()
}

#[test]
fn toggle_and_escape_change_visibility() {
    let mut s = ConsoleUiState::new();
    assert!(!s.is_visible());
    assert_eq!(
        s.handle_input(ConsoleInput::Text("x".into())),
        ConsoleOutcome::Ignored
    );
    assert_eq!(s.handle_input(ConsoleInput::Toggle), ConsoleOutcome::Changed);
    assert!(s.is_visible());
    assert_eq!(s.handle_input(ConsoleInput::Toggle), ConsoleOutcome::Close);
    assert!(!s.is_visible());
    s.open();
    assert_eq!(s.handle_input(ConsoleInput::Escape), ConsoleOutcome::Close);
    assert!(!s.is_visible());
}

#[test]
fn editing_moves_cursor_inserts_and_deletes() {
    let mut s = open_state();
    s.handle_input(ConsoleInput::Text("set r_exposure 1.5".into()));
    assert_eq!(s.buffer(), "set r_exposure 1.5");
    assert_eq!(s.cursor(), 18);
    s.handle_input(ConsoleInput::Home);
    assert_eq!(s.cursor(), 0);
    s.handle_input(ConsoleInput::Right);
    s.handle_input(ConsoleInput::Right);
    assert_eq!(s.cursor(), 2);
    s.handle_input(ConsoleInput::Backspace);
    assert_eq!(s.buffer(), "st r_exposure 1.5");
    assert_eq!(s.cursor(), 1);
    s.handle_input(ConsoleInput::Delete);
    assert_eq!(s.buffer(), "s r_exposure 1.5");
    s.handle_input(ConsoleInput::End);
    assert_eq!(s.cursor(), s.buffer().len());
    s.handle_input(ConsoleInput::Backspace);
    assert_eq!(s.buffer(), "s r_exposure 1.");
    s.handle_input(ConsoleInput::Backspace);
    s.handle_input(ConsoleInput::Backspace);
    assert_eq!(s.buffer(), "s r_exposure ");
    // Multi-byte characters delete by char, not byte.
    s.handle_input(ConsoleInput::Text("я".into()));
    assert_eq!(s.buffer(), "s r_exposure я");
    s.handle_input(ConsoleInput::Backspace);
    assert_eq!(s.buffer(), "s r_exposure ");
    assert_eq!(s.cursor(), s.buffer().len());
    // Control characters are dropped from text input.
    s.handle_input(ConsoleInput::Text("a\tb\u{7}".into()));
    assert_eq!(s.buffer(), "s r_exposure ab");
    // Left at 0 / Right at end clamp.
    s.handle_input(ConsoleInput::Home);
    s.handle_input(ConsoleInput::Left);
    assert_eq!(s.cursor(), 0);
    s.handle_input(ConsoleInput::End);
    s.handle_input(ConsoleInput::Right);
    assert_eq!(s.cursor(), s.buffer().len());
}

#[test]
fn enter_submits_and_feeds_history() {
    let mut s = open_state();
    assert_eq!(s.handle_input(ConsoleInput::Enter), ConsoleOutcome::Changed);
    s.handle_input(ConsoleInput::Text("  set r_sky 0  ".into()));
    assert_eq!(
        s.handle_input(ConsoleInput::Enter),
        ConsoleOutcome::Submit("set r_sky 0".into())
    );
    assert_eq!(s.buffer(), "");
    assert_eq!(s.cursor(), 0);
    assert_eq!(s.history(), &["set r_sky 0".to_owned()]);
    s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
    s.handle_input(ConsoleInput::Enter);
    assert_eq!(s.history().len(), 1, "consecutive duplicate not pushed");
    // History browsing: Up / Up / Down / Down restores the draft (empty).
    // Note: typed non-empty input switches Up/Down to the suggestion list
    // (see `up_down_history_to_suggestions_and_back`), so history browsing
    // starts from the empty input line.
    s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
    s.handle_input(ConsoleInput::Enter);
    s.handle_input(ConsoleInput::Text("toggle r_deferred".into()));
    s.handle_input(ConsoleInput::Enter);
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "toggle r_deferred");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "set r_sky 0");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "set r_sky 0", "clamped at the oldest entry");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "toggle r_deferred");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "", "past the newest -> draft");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "");
    // History capacity trims the oldest entries.
    let mut s = ConsoleUiState::new();
    s.set_history_limit(2);
    s.load_history(["a", "b", "c", "d"]);
    assert_eq!(s.history(), &["c".to_owned(), "d".to_owned()]);
}

#[test]
fn tab_completion_inserts_and_cycles() {
    let mut s = open_state();
    s.handle_input(ConsoleInput::Text("set r_sk".into()));
    s.set_completions(sug(&["r_sky", "r_sky_far"]));
    assert_eq!(s.handle_input(ConsoleInput::Tab), ConsoleOutcome::Changed);
    assert_eq!(s.buffer(), "set r_sky");
    assert_eq!(s.cursor(), s.buffer().len());
    assert_eq!(s.completion_index(), 1);
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "set r_sky_far");
    assert_eq!(s.completion_index(), 0);
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "set r_sky");
    // Token in the middle of a line completes in place.
    s.set_buffer("toggle r_def extra");
    s.handle_input(ConsoleInput::Home);
    for _ in 0..12 {
        s.handle_input(ConsoleInput::Right);
    }
    s.set_completions(sug(&["r_deferred"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "toggle r_deferred extra");
    assert_eq!(s.cursor(), "toggle r_deferred".len());
    // Tab without candidates is a no-op.
    s.clear_completions();
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "toggle r_deferred extra");
}

#[test]
fn tab_completion_handles_unicode_whitespace_cyrillic_and_mid_line_cursor() {
    // Plan 85 C2: multi-byte whitespace (U+00A0 no-break space, U+2003 EM
    // SPACE) is a token separator like U+0020; the old byte `rfind + 1`
    // index landed inside the character and panicked.
    for ws in [" ", "\u{00A0}", "\u{2003}"] {
        let code = ws.chars().next().unwrap() as u32;
        let mut s = open_state();
        s.set_buffer(&format!("set{ws}r_ex"));
        s.set_completions(sug(&["r_exposure"]));
        assert_eq!(s.handle_input(ConsoleInput::Tab), ConsoleOutcome::Changed);
        assert_eq!(
            s.buffer(),
            format!("set{ws}r_exposure"),
            "U+{code:04X}: only the token is replaced"
        );
        assert_eq!(s.cursor(), s.buffer().len());
    }
    // Token in the middle of a line after a multi-byte separator: the tail
    // stays untouched and the cursor lands right after the candidate.
    let mut s = open_state();
    s.set_buffer("set\u{2003}r_ex 5");
    s.handle_input(ConsoleInput::Left);
    s.handle_input(ConsoleInput::Left);
    s.set_completions(sug(&["r_exposure"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "set\u{2003}r_exposure 5");
    assert_eq!(s.cursor(), "set\u{2003}r_exposure".len());
    // Cyrillic token (multi-byte characters) is replaced as a whole.
    let mut s = open_state();
    s.set_buffer("echo привет");
    s.set_completions(sug(&["привет"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "echo привет");
    let mut s = open_state();
    s.set_buffer("set\u{2003}пр");
    s.set_completions(sug(&["привет"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "set\u{2003}привет");
    // Empty buffer: the candidate replaces from the start.
    let mut s = open_state();
    s.set_completions(sug(&["help"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "help");
    // Tab with no token and a trailing multi-byte separator appends.
    let mut s = open_state();
    s.set_buffer("echo\u{2003}");
    s.set_completions(sug(&["help"]));
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "echo\u{2003}help");
}

#[test]
fn scroll_and_log_window_clamp() {
    let mut s = open_state();
    assert_eq!(ConsoleUiState::window(0, 10, 0), (0, 0));
    assert_eq!(ConsoleUiState::window(5, 10, 0), (0, 5));
    assert_eq!(ConsoleUiState::window(100, 10, 0), (90, 100));
    assert_eq!(ConsoleUiState::window(100, 10, 3), (87, 97));
    assert_eq!(ConsoleUiState::window(100, 10, 500), (0, 10), "clamped");
    s.scroll_up(4);
    assert_eq!(s.scroll(), 4);
    s.scroll_by(-2);
    assert_eq!(s.scroll(), 2);
    s.scroll_down(100);
    assert_eq!(s.scroll(), 0);
    s.handle_input(ConsoleInput::PageUp);
    assert_eq!(s.scroll(), s.page_lines);
    s.handle_input(ConsoleInput::PageDown);
    assert_eq!(s.scroll(), 0);
    // Submitting a line returns to the tail.
    s.scroll_up(7);
    s.handle_input(ConsoleInput::Text("echo hi".into()));
    s.handle_input(ConsoleInput::Enter);
    assert_eq!(s.scroll(), 0);
}

#[test]
fn copy_and_paste_use_the_internal_clipboard() {
    let mut s = open_state();
    s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
    s.handle_input(ConsoleInput::Copy);
    s.set_buffer("");
    s.handle_input(ConsoleInput::Paste(String::new()));
    assert_eq!(s.buffer(), "set r_sky 0");
    s.handle_input(ConsoleInput::Paste(" 1".into()));
    assert_eq!(s.buffer(), "set r_sky 0 1");
}

/// History mode (empty input / recalled history line) vs suggestion mode
/// (typed text): Up/Down walk history in the first, highlight suggestions in
/// the second; clearing back to empty returns to history; the draft is
/// restored past the newest history entry.
#[test]
fn up_down_history_to_suggestions_and_back() {
    let mut s = open_state();
    s.load_history(["set r_sky 0", "echo two"]);
    // Empty input: Up/Down walk the history.
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "echo two");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "set r_sky 0");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "echo two");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "", "draft restored");
    // Typing switches Up/Down to the suggestion list; the buffer is kept.
    s.handle_input(ConsoleInput::Text("r_t".into()));
    s.set_completions(sug(&["r_tonemap", "r_tonemap_only", "r_tonemap_x"]));
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "r_t", "highlight moves, buffer unchanged");
    assert!(s.suggestion_selected());
    assert_eq!(s.completion_index(), 2, "Up enters at the last row");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.completion_index(), 1);
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.completion_index(), 2);
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.completion_index(), 0, "wraps to the first row");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.completion_index(), 2, "wraps to the last row");
    // Typing resets the highlight and leaves suggestion mode.
    s.handle_input(ConsoleInput::Text("o".into()));
    assert_eq!(s.buffer(), "r_to");
    assert!(!s.suggestion_selected());
    assert_eq!(s.completion_index(), 0);
    // Clearing the input returns to history mode.
    for _ in 0.."r_to".len() {
        s.handle_input(ConsoleInput::Backspace);
    }
    assert_eq!(s.buffer(), "");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "echo two", "history again on empty input");
    // A recalled history line is still history mode ...
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "echo two");
    s.handle_input(ConsoleInput::Up);
    assert_eq!(s.buffer(), "set r_sky 0", "recalled line: Up walks history");
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.buffer(), "echo two");
    // ... editing it (typing) switches to suggestion mode.
    s.handle_input(ConsoleInput::Text("x".into()));
    assert_eq!(s.buffer(), "echo twox");
    s.set_completions(sug(&["one", "two"]));
    s.handle_input(ConsoleInput::Down);
    assert!(s.suggestion_selected());
    assert_eq!(s.completion_index(), 0);
    assert_eq!(s.buffer(), "echo twox", "buffer unchanged in suggestion mode");
    // A history recall clears suggestion selection.
    s.handle_input(ConsoleInput::End);
    for _ in 0..20 {
        s.handle_input(ConsoleInput::Backspace);
    }
    assert_eq!(s.buffer(), "");
    s.handle_input(ConsoleInput::Up);
    assert!(!s.suggestion_selected());
    assert_eq!(s.buffer(), "echo two");
}

/// Enter applies a suggestion highlighted with Up/Down to the line first,
/// then submits the resulting line; without a highlight it submits verbatim.
#[test]
fn enter_applies_arrow_selected_suggestion() {
    let mut s = open_state();
    s.handle_input(ConsoleInput::Text("set r_deferred ".into()));
    s.set_completions(sug(&["0", "1"]));
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.completion_index(), 0);
    s.handle_input(ConsoleInput::Down);
    assert_eq!(s.completion_index(), 1);
    assert_eq!(
        s.handle_input(ConsoleInput::Enter),
        ConsoleOutcome::Submit("set r_deferred 1".into())
    );
    assert_eq!(s.buffer(), "");
    assert!(!s.suggestion_selected());
    // Tab advances the highlight and clears Up/Down selection: Enter then
    // submits the line as typed (already completed by Tab).
    s.handle_input(ConsoleInput::Text("set r_deferred ".into()));
    s.set_completions(sug(&["0", "1"]));
    s.handle_input(ConsoleInput::Up);
    assert!(s.suggestion_selected());
    s.handle_input(ConsoleInput::Tab);
    assert_eq!(s.buffer(), "set r_deferred 1");
    assert!(!s.suggestion_selected());
    assert_eq!(
        s.handle_input(ConsoleInput::Enter),
        ConsoleOutcome::Submit("set r_deferred 1".into())
    );
    // Enter without any suggestion submits the typed line unchanged.
    s.handle_input(ConsoleInput::Text("echo raw".into()));
    s.set_completions(sug(&["raw-ish"]));
    assert_eq!(
        s.handle_input(ConsoleInput::Enter),
        ConsoleOutcome::Submit("echo raw".into())
    );
}

#[test]
fn model_height_grows_with_rows_and_suggestions() {
    let mut model = ConsoleModel {
        title: "GWE console".into(),
        lines: vec![],
        rows: 10,
        input: "set ".into(),
        cursor: 4,
        completions: vec![],
        completion_index: 0,
        hints: "TAB complete".into(),
        font_scale: 1.0,
    };
    let base = model.panel_height();
    model.completions = vec![
        Suggestion::new("r_sky", "[bool] = 1"),
        Suggestion::new("r_sky_far", "[bool] = 0"),
    ];
    assert!(model.panel_height() > base);
    model.rows = 4;
    assert!(model.panel_height() < base + 2.0 * CONSOLE_ROW_HEIGHT + gwe_ui::console::CONSOLE_GAP);
}

#[test]
fn font_scale_changes_built_font_size_row_height_and_panel_height() {
    assert_eq!(ConsoleMetrics::sanitize_scale(0.0), 1.0);
    assert_eq!(ConsoleMetrics::sanitize_scale(f32::NAN), 1.0);
    assert_eq!(ConsoleMetrics::sanitize_scale(0.1), MIN_CONSOLE_FONT_SCALE);
    assert_eq!(ConsoleMetrics::sanitize_scale(99.0), MAX_CONSOLE_FONT_SCALE);
    let m1 = ConsoleMetrics::from_font_scale(1.0);
    assert_eq!(m1.font_size, CONSOLE_FONT_SIZE);
    assert_eq!(m1.row_height, CONSOLE_ROW_HEIGHT);
    let m2 = ConsoleMetrics::from_font_scale(2.0);
    assert_eq!(m2.font_size, CONSOLE_FONT_SIZE * 2.0);
    assert_eq!(m2.row_height, CONSOLE_ROW_HEIGHT * 2.0);

    let build = |scale: f32| {
        let mut tree = UiTree::new(Theme::default());
        let root = tree.root();
        let model = ConsoleModel {
            title: "GWE console".into(),
            lines: vec![gwe_ui::ConsoleLine::new("line", ConsoleLineKind::Info)],
            rows: 6,
            input: "set ".into(),
            cursor: 4,
            completions: vec![Suggestion::new("r_sky", "[bool] = 1 — sky")],
            completion_index: 0,
            hints: "hint".into(),
            font_scale: scale,
        };
        let panel_h = model.panel_height();
        let nodes = build_console(&mut tree, root, &model);
        let title_font = tree.node(nodes.title).style.font_size;
        let log_node = tree.node(nodes.log);
        let line_node = tree.node(log_node.children[0]);
        let popup = tree.node(nodes.completion.expect("popup"));
        let popup_row = tree.node(popup.children[0]);
        let panel = tree.node(nodes.panel);
        let texts: Vec<String> = [popup_row.id, line_node.id]
            .iter()
            .filter_map(|id| match &tree.node(*id).kind {
                NodeKind::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        (panel_h, title_font, line_node.style.font_size, line_node.flex.height, popup_row.style.font_size, texts, panel.flex.height)
    };
    let (h1, tf1, lf1, lh1, pf1, texts1, panel1) = build(1.0);
    let (h2, tf2, lf2, lh2, pf2, texts2, panel2) = build(2.0);
    assert_eq!(tf1, Some(14.0));
    assert_eq!(tf2, Some(28.0));
    assert_eq!(lf1, Some(14.0));
    assert_eq!(lf2, Some(28.0));
    assert_eq!(pf1, Some(14.0));
    assert_eq!(pf2, Some(28.0));
    assert_eq!(lh1, gwe_ui::Dimension::Dp(18.0));
    assert_eq!(lh2, gwe_ui::Dimension::Dp(36.0));
    assert!(h2 > h1, "panel height grows with font scale: {h1} vs {h2}");
    assert_eq!(panel1, gwe_ui::Dimension::Dp(h1));
    assert_eq!(panel2, gwe_ui::Dimension::Dp(h2));
    // Suggestion popup row shows candidate text + detail tag.
    assert!(texts1.iter().any(|t| t.contains("r_sky") && t.contains("[bool] = 1")));
    assert!(texts2.iter().any(|t| t.contains("r_sky") && t.contains("[bool] = 1")));
    // Clamped scale: 99 behaves like 2.5.
    let (_, tf_clamped, _, _, _, _, _) = build(99.0);
    assert_eq!(tf_clamped, Some(CONSOLE_FONT_SIZE * MAX_CONSOLE_FONT_SCALE));
}

#[test]
fn log_window_state_scrolls_and_clamps() {
    let mut st = LogWindowState::new();
    assert!(!st.is_visible());
    st.open();
    assert!(st.is_visible());
    assert_eq!(st.scroll(), 0);
    st.scroll_up(5);
    assert_eq!(st.scroll(), 5);
    st.scroll_down(2);
    assert_eq!(st.scroll(), 3);
    st.scroll_to_top(100, 10);
    assert_eq!(st.scroll(), 90);
    assert_eq!(st.window(100, 10), (0, 10), "oldest page");
    st.scroll_to_bottom();
    assert_eq!(st.scroll(), 0);
    assert_eq!(st.window(100, 10), (90, 100), "tail page");
    assert_eq!(st.window(5, 10), (0, 5));
    assert_eq!(st.window(0, 10), (0, 0));
    st.toggle();
    assert!(!st.is_visible());
    st.toggle();
    assert!(st.is_visible());
    st.close();
    assert!(!st.is_visible());
}

#[test]
fn log_window_builder_draws_title_and_level_colours() {
    let lines = vec![
        LogWindowLine::new("00:00:00.000 ERROR boom", LogLineKind::Error),
        LogWindowLine::new("00:00:00.001 WARN  careful", LogLineKind::Warn),
        LogWindowLine::new("00:00:00.002 INFO  ok", LogLineKind::Info),
        LogWindowLine::new("00:00:00.003 DEBUG detail", LogLineKind::Debug),
        LogWindowLine::new("00:00:00.004 TRACE deep", LogLineKind::Trace),
    ];
    let mut tree = UiTree::new(Theme::default());
    let root = tree.root();
    let model = LogWindowModel {
        title: "Log".into(),
        lines: lines.clone(),
        rows: 5,
        hints: "5 line(s)".into(),
        font_scale: 1.0,
    };
    let nodes = build_log_window(&mut tree, root, &model);
    assert!(tree.len() > 5);
    assert_eq!(tree.node(nodes.panel).children.len(), 2, "header + log");
    assert_eq!(tree.node(nodes.title).style.font_size, Some(14.0));
    let log_node = tree.node(nodes.log);
    assert_eq!(log_node.children.len(), 5);
    for (child, line) in log_node.children.iter().zip(&lines) {
        let node = tree.node(*child);
        assert_eq!(node.style.text_color, Some(line.kind.color()));
        assert_eq!(node.style.font_size, Some(14.0));
        assert_eq!(node.flex.height, gwe_ui::Dimension::Dp(18.0));
        match &node.kind {
            NodeKind::Text(text) => assert_eq!(text, &line.text),
            other => panic!("expected text node, got {other:?}"),
        }
    }
    // Colours are distinct per level (error red, warn amber, info normal, debug muted).
    assert_ne!(LogLineKind::Error.color(), LogLineKind::Warn.color());
    assert_ne!(LogLineKind::Warn.color(), LogLineKind::Info.color());
    assert_ne!(LogLineKind::Info.color(), LogLineKind::Debug.color());
    assert_eq!(LogLineKind::Error.label(), "ERROR");
    assert_eq!(LogLineKind::Warn.label(), "WARN");

    // Font scale scales the log window like the command console.
    let scaled = LogWindowModel {
        font_scale: 2.0,
        ..model.clone()
    };
    let mut tree2 = UiTree::new(Theme::default());
    let root2 = tree2.root();
    let nodes2 = build_log_window(&mut tree2, root2, &scaled);
    assert_eq!(tree2.node(nodes2.title).style.font_size, Some(28.0));
    let row = tree2.node(tree2.node(nodes2.log).children[0]);
    assert_eq!(row.style.font_size, Some(28.0));
    assert_eq!(row.flex.height, gwe_ui::Dimension::Dp(36.0));
    assert!(scaled.panel_height() > model.panel_height());
    assert_eq!(
        tree2.node(nodes2.panel).flex.height,
        gwe_ui::Dimension::Dp(scaled.panel_height())
    );
    // Type check helper to keep StyleOverride import used.
    let _ = StyleOverride::default();
}
