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
}
