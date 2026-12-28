//! Tests of the console glue (`src/console_app.rs`, plan 40 §2).
//!
//! The module is included with `#[path]` so these tests run without `main.rs`
//! declaring `mod console_app;` yet (nothing here depends on `main.rs`).

#[path = "../src/console_app.rs"]
mod console_app;

mod tests {
    use crate::console_app::*;
    use gwe_core::{register_engine_cvars, CVars, SharedCVars};
    use gwe_platform::{InputEvent, Key};
    use gwe_ui::{ConsoleLineKind, UiTree};
    use std::sync::{Arc, Mutex};

    struct FakeHost {
        lua_code: Option<String>,
        lua_reply: Result<String, String>,
        external: Option<Result<String, String>>,
        external_calls: Vec<String>,
        logs: Vec<String>,
        clipboard: Option<String>,
        copied: Option<String>,
        /// Typed mandatory failure reported to the dispatcher (plan 85 C1).
        mandatory_failure: Option<String>,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                lua_code: None,
                lua_reply: Err("lua: not available yet".to_owned()),
                external: None,
                external_calls: Vec::new(),
                logs: Vec::new(),
                clipboard: None,
                copied: None,
                mandatory_failure: None,
            }
        }
    }

    impl ConsoleHost for FakeHost {
        fn lua(&mut self, code: &str) -> Result<String, String> {
            self.lua_code = Some(code.to_owned());
            self.lua_reply.clone()
        }
        fn execute_external(&mut self, name: &str, args: &[String]) -> Option<Result<String, String>> {
            self.external_calls.push(format!("{name} {}", args.join(" ")).trim().to_owned());
            self.external.clone()
        }
        fn take_mandatory_failure(&mut self) -> Option<String> {
            self.mandatory_failure.take()
        }
        fn log(&mut self, line: &str, _kind: ConsoleLineKind) {
            self.logs.push(line.to_owned());
        }
        fn clipboard(&mut self) -> Option<String> {
            self.clipboard.clone()
        }
        fn set_clipboard(&mut self, text: &str) {
            self.copied = Some(text.to_owned());
        }
    }

    fn shared_cvars() -> SharedCVars {
        let mut cvars = CVars::new();
        register_engine_cvars(&mut cvars);
        Arc::new(Mutex::new(cvars))
    }

    fn app() -> (ConsoleApp, SharedCVars, FakeHost) {
        let shared = shared_cvars();
        (ConsoleApp::new(shared.clone()), shared, FakeHost::new())
    }

    fn error_lines(app: &ConsoleApp) -> Vec<String> {
        app.log()
            .iter()
            .filter(|l| l.kind == ConsoleLineKind::Error)
            .map(|l| l.text.clone())
            .collect()
    }

    #[test]
    fn tokenizer_handles_quotes_separators_and_comments() {
        assert!(tokenize_line("").is_empty());
        assert!(tokenize_line("   ; ;  ").is_empty());
        assert!(tokenize_line("// comment only").is_empty());
        assert_eq!(
            tokenize_line("set r_exposure 1.5"),
            vec![vec!["set", "r_exposure", "1.5"]]
        );
        assert_eq!(
            tokenize_line("echo \"hello world\" ; cvars r_sky"),
            vec![
                vec!["echo", "hello world"],
                vec!["cvars", "r_sky"],
            ]
        );
        assert_eq!(
            tokenize_line("set r_weather \"clear sky\" // trailing"),
            vec![vec!["set", "r_weather", "clear sky"]]
        );
        assert_eq!(tokenize_line("echo a;b;echo c"), vec![
            vec!["echo", "a"],
            vec!["b"],
            vec!["echo", "c"]
        ]);
        assert_eq!(
            tokenize_line("echo \"a; b // not a comment\" ; echo done"),
            vec![vec!["echo", "a; b // not a comment"], vec!["echo", "done"]]
        );
        assert_eq!(
            tokenize_line("echo \"a\\\"b\" \"c\\\\d\""),
            vec![vec!["echo", "a\"b", "c\\d"]]
        );
        // Unclosed quote: the rest of the line is one token.
        assert_eq!(
            tokenize_line("echo \"unclosed rest"),
            vec![vec!["echo", "unclosed rest"]]
        );
        // Empty quoted argument is kept.
        assert_eq!(tokenize_line("echo \"\""), vec![vec!["echo", ""]]);
    }

    #[test]
    fn cvars_set_get_toggle_reset_through_commands() {
        let (mut app, shared, mut host) = app();
        assert!(!app.execute_line("set r_exposure 1.5", &mut host));
        assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("1.5"));
        assert!(app
            .log()
            .iter()
            .any(|l| l.kind == ConsoleLineKind::Ok && l.text == "r_exposure = 1.5"));
        // `get` prints the value; `<cvar> <value>` is shorthand for set.
        app.execute_line("get r_exposure", &mut host);
        assert!(app.log().iter().any(|l| l.text == "r_exposure = 1.5"));
        app.execute_line("r_sky 0", &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_sky"), Some(false));
        app.execute_line("r_sky", &mut host);
        assert!(app.log().iter().any(|l| l.text == "r_sky = 0"));
        // toggle flips a bool cvar.
        app.execute_line("toggle r_deferred", &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_deferred"), Some(true));
        assert!(app.log().iter().any(|l| l.text == "r_deferred = 1"));
        // reset one and all.
        app.execute_line("reset r_exposure", &mut host);
        assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("1"));
        app.execute_line("reset all", &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_deferred"), Some(false));
        assert!(app
            .log()
            .iter()
            .any(|l| l.text.starts_with("reset 2 cvar(s) to defaults")));
        // cvars listing + filter.
        app.execute_line("cvars r_rain", &mut host);
        assert!(app
            .log()
            .iter()
            .any(|l| l.kind == ConsoleLineKind::Ok && l.text.starts_with("r_rain = 1  (default 1)")));
        // Errors land in the log as Error lines.
        app.execute_line("set r_exposure 99", &mut host);
        assert!(error_lines(&app)
            .iter()
            .any(|l| l.contains("bad value for r_exposure (expected float 0.05..8)")));
        app.execute_line("get nope", &mut host);
        assert!(error_lines(&app).iter().any(|l| l == "unknown cvar 'nope'"));
        app.execute_line("toggle r_exposure", &mut host);
        assert!(error_lines(&app).iter().any(|l| l.contains("not a bool")));
    }

    #[test]
    fn multi_command_lines_unknown_commands_and_echo_clear() {
        let (mut app, shared, mut host) = app();
        app.execute_line("set r_sky 0 ; toggle r_rain ; echo done", &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_sky"), Some(false));
        assert_eq!(shared.lock().unwrap().get_bool("r_rain"), Some(false));
        assert!(app.log().iter().any(|l| l.text == "done"));
        app.push_log("noise", ConsoleLineKind::Info);
        app.execute_line("clear", &mut host);
        assert_eq!(app.log().len(), 0, "clear empties the log");
        app.execute_line("frobnicate now", &mut host);
        assert!(error_lines(&app)
            .iter()
            .any(|l| l == "unknown command `frobnicate`. Type `help` for a list of commands."));
        app.execute_line("echo one ; echo two", &mut host);
        assert_eq!(app.log().iter().filter(|l| l.text == "one").count(), 1);
        assert_eq!(app.log().iter().filter(|l| l.text == "two").count(), 1);
    }

    #[test]
    fn help_lists_commands_and_externals_use_the_host() {
        let (mut app, _shared, mut host) = app();
        app.execute_line("help", &mut host);
        let text: String = app
            .log()
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for name in ["help", "cvars", "set", "toggle", "lua", "exec", "stats", "weather"] {
            assert!(text.contains(name), "help lists {name}: {text}");
        }
        app.execute_line("help toggle", &mut host);
        assert!(app.log().iter().any(|l| l.text.contains("flip a bool cvar")));
        app.execute_line("help r_exposure", &mut host);
        assert!(app
            .log()
            .iter()
            .any(|l| l.kind == ConsoleLineKind::Ok && l.text.contains("r_exposure = 1")));
        app.execute_line("help nothing_here", &mut host);
        assert!(error_lines(&app)
            .iter()
            .any(|l| l == "unknown command or cvar 'nothing_here'"));
        // External commands: placeholder without a host handler, real result with one.
        app.execute_line("stats", &mut host);
        assert!(error_lines(&app).iter().any(|l| l == "`stats` is not available yet"));
        assert_eq!(host.external_calls.last().map(String::as_str), Some("stats"));
        host.external = Some(Ok("60 fps".to_owned()));
        app.execute_line("profile metrics", &mut host);
        assert!(app.log().iter().any(|l| l.text == "60 fps"));
        assert_eq!(host.external_calls.last().map(String::as_str), Some("profile metrics"));
        assert!(host.logs.iter().any(|l| l == "60 fps"));
    }

    #[test]
    fn lua_and_application_commands_are_dispatched() {
        let (mut app, _shared, mut host) = app();
        app.execute_line("lua gwe.log(1 + 1)", &mut host);
        assert_eq!(host.lua_code.as_deref(), Some("gwe.log(1 + 1)"));
        assert!(error_lines(&app).iter().any(|l| l == "lua: not available yet"));
        host.lua_reply = Ok("2".to_owned());
        app.execute_line("lua print(2)", &mut host);
        assert!(app.log().iter().any(|l| l.kind == ConsoleLineKind::Ok && l.text == "2"));
        // Application-registered command.
        app.commands_mut().register("spawn", "spawn <npc>", |_host, args| {
            Ok(format!("spawned {}", args.join(" ")))
        });
        app.execute_line("spawn stalker", &mut host);
        assert!(app.log().iter().any(|l| l.text == "spawned stalker"));
        app.execute_line("help spawn", &mut host);
        assert!(app.log().iter().any(|l| l.text == "spawn — spawn <npc>"));
        // quit / exit stop the line and report it.
        assert!(app.execute_line("quit", &mut host));
        assert!(app.execute_line("exit", &mut host));
        assert!(!app.execute_line("echo still here", &mut host));
    }

    #[test]
    fn exec_runs_commands_from_a_file_with_depth_guard() {
        let dir = std::env::temp_dir().join(format!("gwe-console-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("batch.cfg");
        std::fs::write(
            &script,
            "// batch\nset r_exposure 2.0\necho from file\nset r_sky 0; echo second\n",
        )
        .unwrap();
        let (app, shared, mut host) = app();
        let mut app = app.with_exec_root(&dir);
        app.execute_line("exec batch.cfg", &mut host);
        assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("2"));
        assert_eq!(shared.lock().unwrap().get_bool("r_sky"), Some(false));
        assert!(app.log().iter().any(|l| l.text == "from file"));
        assert!(app.log().iter().any(|l| l.text == "second"));
        assert!(app
            .log()
            .iter()
            .any(|l| l.kind == ConsoleLineKind::Ok && l.text.starts_with("exec ")));
        // Missing file and missing root are reported, never panic.
        app.execute_line("exec missing.cfg", &mut host);
        assert!(error_lines(&app).iter().any(|l| l.starts_with("exec ")));
        let (mut app2, _shared2, mut host2) = self::app();
        app2.execute_line("exec batch.cfg", &mut host2);
        assert!(error_lines(&app2)
            .iter()
            .any(|l| l.contains("needs a configured root")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_writes_archive_cvars_and_history_roundtrips() {
        let dir = std::env::temp_dir().join(format!("gwe-console-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("appdata").join("gwe_settings.ltx");
        let history = dir.join("appdata").join("gwe_console_history.txt");
        let shared = shared_cvars();
        let mut app = ConsoleApp::new(shared.clone())
            .with_settings_path(&settings)
            .with_history_file(&history);
        let mut host = FakeHost::new();
        app.execute_line("set r_exposure 1.5", &mut host);
        app.execute_line("save", &mut host);
        let text = std::fs::read_to_string(&settings).expect("settings written");
        assert!(text.contains("[cvars]"), "{text}");
        assert!(text.contains("r_exposure = 1.5"), "{text}");
        // History file: loaded back on the next start (last 100 lines).
        app.ui().history();
        app.handle_input(
            &InputEvent::Key {
                key: Key::Backquote,
                pressed: true,
                repeat: false,
            },
            &mut host,
        );
        assert!(app.visible());
        app.handle_input(&InputEvent::Text("`".into()), &mut host);
        for ch in "echo persisted".chars() {
            app.handle_input(&InputEvent::Text(ch.to_string()), &mut host);
        }
        assert_eq!(
            app.handle_input(
                &InputEvent::Key {
                    key: Key::Enter,
                    pressed: true,
                    repeat: false,
                },
                &mut host
            ),
            ConsoleAction::Redraw
        );
        let saved = std::fs::read_to_string(&history).expect("history written");
        assert!(saved.contains("echo persisted"), "{saved}");
        let reloaded = ConsoleApp::new(shared).with_history_file(&history);
        assert_eq!(
            reloaded.ui().history().last().map(String::as_str),
            Some("echo persisted")
        );
        // `save` without a configured path reports an error.
        let (mut bare, _s, mut host2) = self::app();
        bare.execute_line("save", &mut host2);
        assert!(error_lines(&bare).iter().any(|l| l.starts_with("save: ")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn russian_toggle_does_not_eat_the_next_character_and_motion_is_free() {
        let (mut console, _, mut host) = app();
        let press = |key| InputEvent::Key { key, pressed: true, repeat: false };
        console.handle_input(&press(Key::Backquote), &mut host);
        console.handle_input(&InputEvent::Text("ё".into()), &mut host);
        assert!(console.ui().buffer().is_empty());
        console.handle_input(&press(Key::KeyF), &mut host);
        console.handle_input(&InputEvent::Text("Ё".into()), &mut host);
        assert_eq!(console.ui().buffer(), "Ё");
        let revision = console.revision();
        for x in 0..1000 {
            let motion = InputEvent::MouseMoved { x: x as f64, y: 1. };
            assert_ne!(console.handle_input(&motion, &mut host), ConsoleAction::None);
        }
        assert_eq!(console.revision(), revision);
    }

    #[test]
    fn input_events_open_type_complete_submit_and_close() {
        let (mut app, shared, mut host) = app();
        let key = |key: Key, pressed: bool| InputEvent::Key {
            key,
            pressed,
            repeat: false,
        };
        // Closed console: game keys pass through.
        assert_eq!(app.handle_input(&key(Key::KeyW, true), &mut host), ConsoleAction::None);
        assert_eq!(
            app.handle_input(&InputEvent::Text("w".into()), &mut host),
            ConsoleAction::None
        );
        // Backquote opens; its own text event is swallowed.
        assert_eq!(app.handle_input(&key(Key::Backquote, true), &mut host), ConsoleAction::Redraw);
        assert!(app.visible());
        assert_eq!(
            app.handle_input(&InputEvent::Text("`".into()), &mut host),
            ConsoleAction::Redraw
        );
        assert_eq!(app.ui().buffer(), "");
        // Type a command; every event while open is consumed.
        for ch in "set r_ex".chars() {
            assert_eq!(
                app.handle_input(&InputEvent::Text(ch.to_string()), &mut host),
                ConsoleAction::Redraw
            );
        }
        // Tab completes the cvar name from the registry.
        assert!(app
            .completion_candidates()
            .contains(&"r_exposure".to_owned()));
        assert_eq!(app.handle_input(&key(Key::Tab, true), &mut host), ConsoleAction::Redraw);
        assert_eq!(app.ui().buffer(), "set r_exposure");
        for ch in " 2.5".chars() {
            app.handle_input(&InputEvent::Text(ch.to_string()), &mut host);
        }
        assert_eq!(app.handle_input(&key(Key::Enter, true), &mut host), ConsoleAction::Redraw);
        assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("2.5"));
        assert_eq!(app.ui().buffer(), "");
        // Up recalls the history line.
        app.handle_input(&key(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_exposure 2.5");
        // Ctrl+C copies the line to the host clipboard, Ctrl+V pastes it back.
        app.handle_input(&key(Key::ControlLeft, true), &mut host);
        assert_eq!(app.handle_input(&key(Key::KeyC, true), &mut host), ConsoleAction::Redraw);
        assert_eq!(host.copied.as_deref(), Some("set r_exposure 2.5"));
        app.handle_input(&key(Key::Enter, true), &mut host);
        host.clipboard = Some("echo pasted".to_owned());
        assert_eq!(app.handle_input(&key(Key::KeyV, true), &mut host), ConsoleAction::Redraw);
        assert_eq!(app.ui().buffer(), "echo pasted");
        app.handle_input(&key(Key::ControlLeft, false), &mut host);
        // Escape closes; the next key goes to the game again.
        assert_eq!(
            app.handle_input(&key(Key::Escape, true), &mut host),
            ConsoleAction::CloseRequested
        );
        assert!(!app.visible());
        assert_eq!(app.handle_input(&key(Key::KeyW, true), &mut host), ConsoleAction::None);
        // F10 toggles open too.
        assert_eq!(app.handle_input(&key(Key::F10, true), &mut host), ConsoleAction::Redraw);
        assert!(app.visible());
        assert_eq!(app.handle_input(&key(Key::F10, true), &mut host), ConsoleAction::CloseRequested);
        assert!(!app.visible());
    }

    #[test]
    fn quit_command_reports_quit_requested_and_candidates_are_listed() {
        let (mut app, _shared, mut host) = app();
        app.open();
        for ch in "quit".chars() {
            app.handle_input(&InputEvent::Text(ch.to_string()), &mut host);
        }
        assert_eq!(
            app.handle_input(
                &InputEvent::Key {
                    key: Key::Enter,
                    pressed: true,
                    repeat: false,
                },
                &mut host
            ),
            ConsoleAction::QuitRequested
        );
        // Candidates in the first position mix commands and cvars.
        app.ui();
        let mut state_app = app;
        state_app.open();
        state_app.handle_input(&InputEvent::Text("r_w".into()), &mut host);
        let cands = state_app.completion_candidates();
        assert!(cands.contains(&"r_water".to_owned()), "{cands:?}");
        assert!(cands.contains(&"r_weather".to_owned()), "{cands:?}");
        state_app.handle_input(&InputEvent::Text("ea".into()), &mut host);
        let cands = state_app.completion_candidates();
        assert!(cands.contains(&"r_weather".to_owned()), "{cands:?}");
        assert!(cands.iter().all(|n| n.starts_with("r_weather")), "{cands:?}");
    }

    #[test]
    fn model_windows_the_log_and_build_ui_is_idle_when_closed() {
        let (mut app, _shared, mut host) = app();
        for i in 0..100 {
            app.push_log(format!("line {i}"), ConsoleLineKind::Info);
        }
        assert_eq!(app.log().len(), 100);
        let vp = [1920.0, 1080.0];
        let model = app.console_model(vp);
        assert!(model.rows >= 3 && model.rows <= 40, "rows {}", model.rows);
        assert_eq!(model.lines.len(), model.rows);
        assert_eq!(
            model.lines.last().map(|l| l.text.as_str()),
            Some("line 99")
        );
        let mut tree = UiTree::new(gwe_ui::Theme::default());
        let root = tree.root();
        assert!(app.build_ui(&mut tree, root, vp).is_none(), "closed = nothing built");
        assert_eq!(tree.len(), 1, "no nodes added while closed");
        app.open();
        let nodes = app.build_ui(&mut tree, root, vp).expect("built while open");
        assert!(tree.len() > 10);
        assert!(tree.node(nodes.panel).children.len() >= 2);
        // Scrolling up moves the window off the tail.
        app.ui_mut().scroll_up(5);
        let scrolled = app.console_model(vp);
        assert_eq!(
            scrolled.lines.last().map(|l| l.text.as_str()),
            Some("line 94")
        );
        // A tiny viewport still yields a buildable model.
        let small = app.console_model([320.0, 240.0]);
        assert!(small.rows >= 3);
        let _ = app.execute_line("echo tail", &mut host);
    }

    // ---- shift+backquote log window, live cvars, suggestions ----------------

    fn key_event(key: Key, pressed: bool) -> InputEvent {
        InputEvent::Key {
            key,
            pressed,
            repeat: false,
        }
    }

    fn type_text(app: &mut ConsoleApp, host: &mut FakeHost, text: &str) {
        for ch in text.chars() {
            assert_eq!(
                app.handle_input(&InputEvent::Text(ch.to_string()), host),
                ConsoleAction::Redraw,
                "typing {ch:?}"
            );
        }
    }

    fn mods(shift: bool, ctrl: bool) -> InputEvent {
        InputEvent::ModifiersChanged {
            shift,
            ctrl,
            alt: false,
            super_key: false,
        }
    }

    #[test]
    fn up_down_history_and_suggestions_through_app() {
        let (mut app, shared, mut host) = app();
        app.open();
        type_text(&mut app, &mut host, "echo one");
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        type_text(&mut app, &mut host, "echo two");
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        // Empty input: Up/Down walk the history and restore the draft.
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().buffer(), "echo two");
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().buffer(), "echo one");
        app.handle_input(&key_event(Key::ArrowDown, true), &mut host);
        assert_eq!(app.ui().buffer(), "echo two");
        app.handle_input(&key_event(Key::ArrowDown, true), &mut host);
        assert_eq!(app.ui().buffer(), "");
        // Typed text: Up/Down move the suggestion highlight instead.
        type_text(&mut app, &mut host, "toggle r_de");
        let cands = app.completion_candidates();
        assert_eq!(cands, vec!["r_deferred".to_owned(), "r_details".to_owned()], "{cands:?}");
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().buffer(), "toggle r_de", "buffer unchanged");
        assert!(app.ui().suggestion_selected());
        assert_eq!(app.ui().completion_index(), 1, "Up enters at the last row");
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().completion_index(), 0);
        app.handle_input(&key_event(Key::ArrowDown, true), &mut host);
        assert_eq!(app.ui().completion_index(), 1);
        // Enter applies the highlighted suggestion first, then submits.
        assert_eq!(shared.lock().unwrap().get_bool("r_details"), Some(true));
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_details"), Some(false));
        assert_eq!(app.ui().buffer(), "");
        assert!(app.log().iter().any(|l| l.text == "r_details = 0"));
        // Typing resets the highlight and leaves suggestion mode.
        type_text(&mut app, &mut host, "toggle r_de");
        app.handle_input(&key_event(Key::ArrowDown, true), &mut host);
        assert!(app.ui().suggestion_selected());
        type_text(&mut app, &mut host, "f");
        assert_eq!(app.ui().buffer(), "toggle r_def");
        assert!(!app.ui().suggestion_selected());
        assert_eq!(app.ui().completion_index(), 0);
        // Clear back to empty -> history mode again.
        for _ in 0.."toggle r_def".len() {
            app.handle_input(&key_event(Key::Backspace, true), &mut host);
        }
        assert_eq!(app.ui().buffer(), "");
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.ui().buffer(), "toggle r_details");
    }

    #[test]
    fn tab_completes_enum_bool_and_exec_candidates() {
        let (mut app, shared, mut host) = app();
        app.open();
        // Enum value domain in declaration order, cycling with Tab.
        type_text(&mut app, &mut host, "set r_tonemap ");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap none");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap reinhard");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap aces");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap xray");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap none", "cycles");
        // Bool value domain: 0 / 1.
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        type_text(&mut app, &mut host, "r_deferred ");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "r_deferred 0");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "r_deferred 1");
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        assert_eq!(shared.lock().unwrap().get_bool("r_deferred"), Some(true));
        // Prefix filtering of enum values.
        type_text(&mut app, &mut host, "set r_tonemap a");
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap aces");
        // Owning cvar name completion + suggestions carry a detail tag.
        app.handle_input(&key_event(Key::Enter, true), &mut host);
        type_text(&mut app, &mut host, "set r_to");
        let rows = app.suggestions();
        let tonemap = rows
            .iter()
            .find(|r| r.text == "r_tonemap")
            .expect("r_tonemap suggested");
        assert!(tonemap.detail.contains("enum"), "{}", tonemap.detail);
        assert!(tonemap.detail.contains("[enum ("), "{}", tonemap.detail);
        assert!(tonemap.detail.contains("] = "), "{}", tonemap.detail);
        assert!(tonemap.detail.contains("Tone mapping"), "{}", tonemap.detail);
        app.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(app.ui().buffer(), "set r_tonemap");
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        // toggle only suggests bool cvars; reset also offers `all`.
        app.open();
        app.ui_mut().set_buffer("");
        type_text(&mut app, &mut host, "toggle r_de");
        assert_eq!(
            app.completion_candidates(),
            vec!["r_deferred".to_owned(), "r_details".to_owned()]
        );
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        app.open();
        app.ui_mut().set_buffer("");
        type_text(&mut app, &mut host, "reset a");
        assert!(app.completion_candidates().contains(&"all".to_owned()));
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        // exec completes files of the root and appdata/.
        let dir = std::env::temp_dir().join(format!("gwe-console-exec-suggest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("appdata")).unwrap();
        std::fs::write(dir.join("batch.cfg"), "echo hi\n").unwrap();
        std::fs::write(dir.join("appdata").join("autoexec.cfg"), "echo hi\n").unwrap();
        std::fs::write(dir.join("other.bin"), "x").unwrap();
        let mut rooted = ConsoleApp::new(shared).with_exec_root(&dir);
        rooted.open();
        type_text(&mut rooted, &mut host, "exec ");
        let cands = rooted.completion_candidates();
        assert!(cands.contains(&"batch.cfg".to_owned()), "{cands:?}");
        assert!(cands.contains(&"appdata/autoexec.cfg".to_owned()), "{cands:?}");
        assert!(!cands.contains(&"other.bin".to_owned()), "{cands:?}");
        type_text(&mut rooted, &mut host, "b");
        assert_eq!(rooted.completion_candidates(), vec!["batch.cfg".to_owned()]);
        rooted.handle_input(&key_event(Key::Tab, true), &mut host);
        assert_eq!(rooted.ui().buffer(), "exec batch.cfg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hints_and_help_show_argument_domains_and_current_values() {
        let (mut app, _shared, mut host) = app();
        app.open();
        assert!(app.hint_line().is_none(), "empty input -> generic hints");
        type_text(&mut app, &mut host, "set r_exposure ");
        let hint = app.hint_line().expect("value hint");
        assert!(hint.contains("float 0.05..8"), "{hint}");
        assert!(hint.contains("current 1 (default 1)"), "{hint}");
        let model = app.console_model([1280.0, 720.0]);
        assert!(model.hints.contains("float 0.05..8"), "{}", model.hints);
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        app.open();
        app.ui_mut().set_buffer("");
        type_text(&mut app, &mut host, "r_deferred");
        let hint = app.hint_line().expect("cvar hint");
        assert!(hint.contains("bool"), "{hint}");
        assert!(hint.contains("current 0 (default 0)"), "{hint}");
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        app.open();
        app.ui_mut().set_buffer("");
        type_text(&mut app, &mut host, "echo ");
        let hint = app.hint_line().expect("usage hint");
        assert!(hint.contains("echo <text...>"), "{hint}");
        // `help set` prints usage + argument domains; `help toggle` keeps help.
        app.execute_line("help set", &mut host);
        let text: String = app.log().iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("usage: set <cvar> <value...>"), "{text}");
        assert!(text.contains("args:"), "{text}");
        assert!(text.contains("bool 0|1"), "{text}");
        app.execute_line("help toggle", &mut host);
        assert!(app.log().iter().any(|l| l.text.contains("flip a bool cvar")));
        // `help` listing includes usage.
        app.execute_line("help", &mut host);
        let text: String = app.log().iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("get <cvar>"), "{text}");
    }

    #[test]
    fn log_window_streams_engine_logs_and_scrolls() {
        let (mut app, _shared, mut host) = app();
        let log = crate::console_app::log_capture::clear;
        log();
        crate::console_app::log_capture::record(log::Level::Info, "unit_test", "first line");
        // Shift+Backquote opens the read-only log window (modifier event first).
        assert_eq!(app.handle_input(&mods(true, false), &mut host), ConsoleAction::None);
        assert_eq!(app.handle_input(&key_event(Key::Backquote, true), &mut host), ConsoleAction::Redraw);
        assert!(app.log_visible());
        assert!(!app.command_visible());
        assert!(app.visible());
        // Its own text event (`~`) and any later typing are swallowed.
        assert_eq!(app.handle_input(&InputEvent::Text("~".into()), &mut host), ConsoleAction::Redraw);
        assert_eq!(app.handle_input(&InputEvent::Text("set r_sky 0".into()), &mut host), ConsoleAction::Redraw);
        assert_eq!(app.ui().buffer(), "");
        // Multi-line error is split into one line per physical line.
        crate::console_app::log_capture::record(log::Level::Error, "unit_test", "boom\nsecond");
        let model = app.log_window_model([1280.0, 720.0]);
        assert_eq!(model.title, "Log");
        assert!(model.lines.iter().any(|l| l.text.contains("first line") && l.kind == gwe_ui::LogLineKind::Info));
        assert!(model.lines.iter().any(|l| l.text.contains("boom") && l.kind == gwe_ui::LogLineKind::Error));
        assert!(model.lines.iter().any(|l| l.text == "second" || l.text.contains(": second")), "{:?}", model.lines.iter().map(|l| &l.text).collect::<Vec<_>>());
        // Incremental update: a new record bumps the revision on sync.
        let rev = app.revision();
        crate::console_app::log_capture::record(log::Level::Warn, "unit_test", "careful");
        assert!(app.sync_log());
        assert!(app.revision() > rev);
        assert!(!app.sync_log(), "no new records -> no change");
        let model = app.log_window_model([1280.0, 720.0]);
        assert!(model.lines.iter().any(|l| l.text.contains("careful") && l.kind == gwe_ui::LogLineKind::Warn));
        // Wheel: 3 lines per notch; PageUp/PageDown; arrows; Home/End.
        assert_eq!(
            app.handle_input(&InputEvent::MouseWheel { delta_y: -1.0 }, &mut host),
            ConsoleAction::Redraw
        );
        assert_eq!(app.log_window().scroll(), 3);
        app.handle_input(&key_event(Key::PageUp, true), &mut host);
        assert_eq!(app.log_window().scroll(), 3 + app.log_window().page_lines);
        app.handle_input(&InputEvent::MouseWheel { delta_y: 1.0 }, &mut host);
        assert_eq!(app.log_window().scroll(), app.log_window().page_lines);
        app.handle_input(&key_event(Key::PageDown, true), &mut host);
        assert_eq!(app.log_window().scroll(), 0);
        app.handle_input(&key_event(Key::ArrowUp, true), &mut host);
        assert_eq!(app.log_window().scroll(), 1);
        app.handle_input(&key_event(Key::End, true), &mut host);
        assert_eq!(app.log_window().scroll(), 0);
        // Enough lines to scroll: Home jumps to the oldest page.
        for i in 0..80 {
            crate::console_app::log_capture::record(log::Level::Info, "unit_test", &format!("bulk {i}"));
        }
        let model = app.log_window_model([1280.0, 720.0]);
        assert!(model.lines.len() >= 3 && model.lines.len() <= 40, "rows {}", model.rows);
        app.handle_input(&key_event(Key::Home, true), &mut host);
        assert!(app.log_window().scroll() > 0, "scrolled to the top");
        let top = app.log_window_model([1280.0, 720.0]);
        assert!(top.lines[0].text.contains("first line"), "{:?}", top.lines[0].text);
        app.handle_input(&key_event(Key::End, true), &mut host);
        assert_eq!(app.log_window().scroll(), 0);
        // Escape closes the log window.
        assert_eq!(
            app.handle_input(&key_event(Key::Escape, true), &mut host),
            ConsoleAction::CloseRequested
        );
        assert!(!app.visible());
        // Shift+Backquote toggles it closed/open; plain Backquote switches to
        // the command console; F10 toggles the command console.
        app.handle_input(&key_event(Key::Backquote, true), &mut host);
        assert!(app.log_visible());
        assert_eq!(
            app.handle_input(&key_event(Key::Backquote, true), &mut host),
            ConsoleAction::CloseRequested
        );
        assert!(!app.visible());
        assert_eq!(app.handle_input(&mods(true, false), &mut host), ConsoleAction::None);
        app.handle_input(&key_event(Key::Backquote, true), &mut host);
        assert!(app.log_visible());
        assert_eq!(app.handle_input(&mods(false, false), &mut host), ConsoleAction::Redraw);
        app.handle_input(&key_event(Key::Backquote, true), &mut host);
        assert!(app.command_visible());
        assert!(!app.log_visible());
        app.handle_input(&key_event(Key::F10, true), &mut host);
        assert!(!app.visible());
        // Shift key event also sets the modifier (fallback when the platform
        // does not send ModifiersChanged).
        app.handle_input(&key_event(Key::ShiftLeft, true), &mut host);
        app.handle_input(&key_event(Key::Backquote, true), &mut host);
        assert!(app.log_visible());
        app.handle_input(&key_event(Key::ShiftLeft, false), &mut host);
        app.handle_input(&key_event(Key::Escape, true), &mut host);
        crate::console_app::log_capture::clear();
    }

    #[test]
    fn mouse_wheel_scrolls_command_console_and_is_consumed() {
        let (mut app, _shared, mut host) = app();
        // Closed: wheel is not consumed.
        assert_eq!(
            app.handle_input(&InputEvent::MouseWheel { delta_y: 1.0 }, &mut host),
            ConsoleAction::None
        );
        app.open();
        for i in 0..60 {
            app.push_log(format!("L{i}"), ConsoleLineKind::Info);
        }
        assert_eq!(
            app.handle_input(&InputEvent::MouseWheel { delta_y: -1.0 }, &mut host),
            ConsoleAction::Redraw,
            "wheel consumed while open"
        );
        assert_eq!(app.ui().scroll(), 3, "3 lines per notch");
        app.handle_input(&InputEvent::MouseWheel { delta_y: -2.0 }, &mut host);
        assert_eq!(app.ui().scroll(), 9);
        app.handle_input(&InputEvent::MouseWheel { delta_y: 1.0 }, &mut host);
        assert_eq!(app.ui().scroll(), 6);
        app.handle_input(&key_event(Key::PageDown, true), &mut host);
        assert_eq!(app.ui().scroll(), 0);
        // Clicks and motion are consumed while open too.
        assert_eq!(
            app.handle_input(&InputEvent::MouseMoved { x: 1.0, y: 2.0 }, &mut host),
            ConsoleAction::Redraw
        );
    }

    #[test]
    fn font_scale_and_height_cvars_apply_live() {
        let (mut app, shared, mut host) = app();
        app.open();
        let vp = [1280.0, 720.0];
        let base = app.console_model(vp);
        assert_eq!(base.font_size(), 14.0);
        assert_eq!(base.row_height(), 18.0);
        let rows_base = base.rows;
        let height_base = base.panel_height();
        // con_font_scale scales the font, the rows and the panel.
        app.execute_line("set con_font_scale 2", &mut host);
        let scaled = app.console_model(vp);
        assert_eq!(scaled.font_size(), 28.0);
        assert_eq!(scaled.row_height(), 36.0);
        assert!(scaled.rows < rows_base, "bigger rows fit fewer lines");
        // The panel still targets con_height of the viewport (within a row).
        assert!(
            scaled.panel_height() <= height_base + 1.0 && scaled.panel_height() >= height_base - 72.0,
            "{} vs {height_base}",
            scaled.panel_height()
        );
        let mut tree = UiTree::new(gwe_ui::Theme::default());
        let root = tree.root();
        let nodes = app.build_ui(&mut tree, root, vp).expect("built");
        assert_eq!(tree.node(nodes.title).style.font_size, Some(28.0));
        // Clamp: cvar accepts 0.5..3.0, console clamps to 0.6..2.5.
        shared.lock().unwrap().set("con_font_scale", "3").unwrap();
        assert_eq!(app.font_scale(), 2.5);
        shared.lock().unwrap().set("con_font_scale", "0.5").unwrap();
        assert_eq!(app.font_scale(), 0.6);
        shared.lock().unwrap().set("con_font_scale", "1").unwrap();
        // con_height fraction changes the panel height / row count live.
        app.execute_line("set con_height 0.8", &mut host);
        let tall = app.console_model(vp);
        assert!(tall.rows > rows_base, "{} vs {rows_base}", tall.rows);
        assert!(tall.panel_height() > height_base);
        app.execute_line("set con_height 0.15", &mut host);
        let short = app.console_model(vp);
        assert!(short.rows < rows_base && short.rows >= 3, "rows {}", short.rows);
        assert_eq!(app.height_fraction(), 0.15);
        // The log window uses the same scale / height cvars.
        app.close();
        app.open_log();
        let log_model = app.log_window_model(vp);
        assert_eq!(log_model.font_scale, 1.0);
        shared.lock().unwrap().set("con_font_scale", "2").unwrap();
        let log_scaled = app.log_window_model(vp);
        assert_eq!(log_scaled.font_size(), 28.0);
        assert_eq!(log_scaled.row_height(), 36.0);
        let mut tree = UiTree::new(gwe_ui::Theme::default());
        let root = tree.root();
        let nodes = app.build_log_ui(&mut tree, root, vp).expect("log built");
        assert_eq!(tree.node(nodes.title).style.font_size, Some(28.0));
    }

    // ---- plan 85 C1: typed command outcome / stop after a failure ----------

    #[test]
    fn c1_interactive_policy_keeps_running_after_errors_and_nested_quit_stops() {
        let (mut app, shared, mut host) = app();
        // Interactive policy (unchanged): a failed command prints its error
        // and the rest of the typed line still runs.
        app.execute_line("frobnicate now ; echo still runs ; set r_sky 0", &mut host);
        assert!(error_lines(&app)
            .iter()
            .any(|l| l.contains("unknown command `frobnicate`")));
        assert!(app.log().iter().any(|l| l.text == "still runs"));
        assert_eq!(shared.lock().unwrap().get_bool("r_sky"), Some(false));
        // A nested `quit` inside an exec file stops the outer tail of the
        // line (plan 85 C1: the outcome propagates through every level).
        let dir = std::env::temp_dir().join(format!("gwe84-c1-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sub.cfg"), "quit\n").unwrap();
        let mut app = app.with_exec_root(&dir);
        assert!(
            app.execute_line("exec sub.cfg ; echo outer tail", &mut host),
            "nested quit is reported as quit"
        );
        assert!(
            !app.log().iter().any(|l| l.text == "outer tail"),
            "the outer tail after a nested quit does not run"
        );
        assert!(app.log().iter().any(|l| l.text.contains("quit requested")));
        // A nested failing command keeps the interactive policy: the outer
        // tail still runs (only the strict batch policy stops).
        std::fs::write(dir.join("bad.cfg"), "frobnicate\n").unwrap();
        assert!(!app.execute_line("exec bad.cfg ; echo after file", &mut host));
        assert!(app.log().iter().any(|l| l.text == "after file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c1_strict_line_stops_on_the_first_failure_and_on_typed_mandatory_failure() {
        let (mut app, shared, mut host) = app();
        // A failed command stops the strict line: the following builtin
        // (cvar change) is not executed.
        let outcome = app.execute_line_strict("frobnicate now ; set r_exposure 1.5", &mut host);
        match outcome {
            LineOutcome::Failed(reason) => {
                assert!(reason.contains("unknown command `frobnicate`"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            shared.lock().unwrap().get("r_exposure"),
            Some("1"),
            "the command after the failure did not run"
        );
        assert!(error_lines(&app)
            .iter()
            .any(|l| l.contains("unknown command `frobnicate`")));
        // A successful strict line is unchanged: Continue and every command runs.
        let outcome = app.execute_line_strict("set r_exposure 1.5 ; echo ok", &mut host);
        assert_eq!(outcome, LineOutcome::Continue);
        assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("1.5"));
        assert!(app.log().iter().any(|l| l.text == "ok"));
        // Typed mandatory failure from the host (loader data): the command
        // output is a plain `Ok` line with no failure text in it, yet the
        // strict line stops on the typed signal (no text parsing).
        host.external = Some(Ok("load: all good".to_owned()));
        host.mandatory_failure = Some(
            "mandatory load reported failed Lua on_load hook(s): typed failure".to_owned(),
        );
        let outcome = app.execute_line_strict("load slot ; echo never", &mut host);
        assert_eq!(
            outcome,
            LineOutcome::Failed(
                "mandatory load reported failed Lua on_load hook(s): typed failure".to_owned()
            )
        );
        assert!(!app.log().iter().any(|l| l.text == "never"));
        assert!(app.log().iter().any(|l| l.text == "load: all good"));
        // Interactive policy only clears the typed signal: next command runs.
        host.external = Some(Ok("load: all good".to_owned()));
        host.mandatory_failure = Some("typed".to_owned());
        assert!(!app.execute_line("load slot ; echo after", &mut host));
        assert!(app.log().iter().any(|l| l.text == "after"));
        assert!(host.mandatory_failure.is_none(), "the signal was taken");
    }

    // ---- plan 85 C2: Unicode token boundaries ------------------------------

    #[test]
    fn c2_token_start_uses_char_boundaries() {
        use crate::console_app::console_suggest::token_start;
        // ASCII separator: same as the old `rfind + 1`.
        assert_eq!(token_start("set r_ex", 8), Some(4));
        // Multi-byte separators advance by the character's UTF-8 length.
        assert_eq!(token_start("set\u{00A0}r_ex", 9), Some(5));
        assert_eq!(token_start("set\u{2003}r_ex", 10), Some(6));
        assert_eq!(token_start("set\u{2003}", 6), Some(6));
        // No separator / empty buffer / empty token.
        assert_eq!(token_start("", 0), Some(0));
        assert_eq!(token_start("set", 3), Some(0));
        assert_eq!(token_start("привет", 12), Some(0));
        assert_eq!(token_start("echo привет", 17), Some(5));
        // Cursor past the end or inside a character is refused, never sliced.
        assert_eq!(token_start("set\u{2003}r", 4), None, "inside U+2003");
        assert_eq!(token_start("привет", 5), None, "inside a Cyrillic char");
        assert_eq!(token_start("set", 99), None, "past the end");
    }

    #[test]
    fn c2_unicode_whitespace_cyrillic_and_cursor_clipping_never_panic() {
        let (mut app, _shared, mut host) = app();
        app.open();
        // U+0020, U+00A0 (no-break space) and U+2003 (EM SPACE) must behave
        // the same in suggestions, the hint line and Tab completion; the
        // multi-byte separators used to panic on the byte `rfind + 1` index.
        let mut full_token_rows: Option<Vec<String>> = None;
        for ws in [" ", "\u{00A0}", "\u{2003}"] {
            let code = ws.chars().next().unwrap() as u32;
            let buffer = format!("set{ws}");
            app.ui_mut().set_buffer(&buffer);
            let rows = app.suggestions();
            assert!(!rows.is_empty(), "U+{code:04X}: cvar names after `set `");
            assert_eq!(rows.len(), 32, "U+{code:04X}: capped at MAX_SUGGESTIONS");
            assert!(
                rows.windows(2).all(|w| w[0].text < w[1].text),
                "U+{code:04X}: sorted: {rows:?}"
            );
            let texts: Vec<String> = rows.iter().map(|r| r.text.clone()).collect();
            match &full_token_rows {
                None => full_token_rows = Some(texts),
                Some(baseline) => assert_eq!(&texts, baseline, "U+{code:04X}: same rows as U+0020"),
            }
            let hint = app.hint_line().expect("usage hint after `set `");
            assert!(hint.contains("set <cvar> <value>"), "U+{code:04X}: {hint}");
            app.ui_mut().set_buffer(&buffer);
            app.ui_mut()
                .set_completions(vec![gwe_ui::Suggestion::new("r_exposure", "x")]);
            let _ = app.ui_mut().handle_input(gwe_ui::ConsoleInput::Tab);
            assert_eq!(
                app.ui().buffer(),
                format!("set{ws}r_exposure"),
                "U+{code:04X} Tab keeps the separator and fills the token"
            );
            // Partial token after the multi-byte separator.
            let buffer = format!("set{ws}r_ex");
            app.ui_mut().set_buffer(&buffer);
            let rows = app.suggestions();
            assert!(
                rows.iter().any(|r| r.text == "r_exposure"),
                "U+{code:04X} partial: {rows:?}"
            );
            assert!(
                rows.iter().all(|r| r.text.starts_with("r_ex")),
                "U+{code:04X} partial filter: {rows:?}"
            );
        }
        // Cyrillic token after a multi-byte separator: no panic, no match.
        app.ui_mut().set_buffer("set\u{2003}привет");
        assert!(app.suggestions().is_empty());
        assert!(app.hint_line().is_some(), "unknown cvar token -> usage hint");
        // Cyrillic as the first word: no panic in suggestions or the hint.
        app.ui_mut().set_buffer("привет");
        assert!(app.suggestions().is_empty());
        assert!(app.hint_line().is_none());
        // Mixed input keeps the whole Cyrillic token out of the cvars.
        app.ui_mut().set_buffer("echo привет");
        assert!(app.suggestions().is_empty());
        assert!(app
            .hint_line()
            .is_some_and(|h| h.contains("echo <text...>")));
        // Cursor inside a character / past the end is refused, never sliced.
        app.ui_mut().set_buffer("set\u{2003}r_ex");
        let inside = "set".len() + 1;
        let cvars = shared_cvars();
        let registry = CommandRegistry::with_builtins();
        let cvars_ref = cvars.lock().unwrap();
        assert!(crate::console_app::console_suggest::suggestions(
            &registry,
            &cvars_ref,
            None,
            "set\u{2003}r_ex",
            inside
        )
        .is_empty());
        assert!(crate::console_app::console_suggest::hint(
            &registry,
            &cvars_ref,
            "set\u{2003}r_ex",
            inside
        )
        .is_none());
        // Empty buffer and an empty token.
        assert!(!crate::console_app::console_suggest::suggestions(
            &registry,
            &cvars_ref,
            None,
            "",
            0
        )
        .is_empty());
        assert!(crate::console_app::console_suggest::hint(&registry, &cvars_ref, "", 0).is_none());
        drop(cvars_ref);
        let _ = &mut host;
    }
}
