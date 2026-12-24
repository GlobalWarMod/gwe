//! Integration tests for `gwe-dialogs`: synthetic XML for every parser and
//! engine path plus the real `D:\Games\GlobalWarRust` dialogue files (skipped
//! when the game directory is absent).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_dialogs::{
    BuiltinAction, BuiltinCondition, ConditionFailure, DiagnosticKind, DialogAction,
    DialogCondition, DialogDb, DialogError, DialogEvent, DialogHost, DialogSession, FinishReason,
    ScriptCall, ScriptedHost, MAX_SESSION_STEPS,
};

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// Temporary directory removed on drop.
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-dialogs-test-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn gameplay(&self) -> PathBuf {
        self.root.join("configs").join("gameplay")
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn real_game() -> Option<PathBuf> {
    let p = Path::new(REAL_GAME);
    if p.join("gamedata").join("configs").join("gameplay").is_dir() {
        Some(p.to_path_buf())
    } else {
        None
    }
}

fn kind_count(db: &DialogDb, kind: DiagnosticKind) -> usize {
    db.diagnostics().iter().filter(|d| d.kind == kind).count()
}

// ---------------------------------------------------------------------------
// Parser: synthetic XML
// ---------------------------------------------------------------------------

const FULL_XML: &str = r#"<?xml version="1.0" encoding="windows-1251" ?>
<game_dialogs>
    <!-- synthetic dialog covering every supported tag/attribute -->
    <dialog id="full_dialog" priority="-5">
        <caption>full_dialog_caption</caption>
        <precondition>dialogs.full_precond</precondition>
        <has_info>dlg_start</has_info>
        <dont_has_info>dlg_blocked</dont_has_info>
        <cond>{actor_has_money(100)}</cond>
        <give_info>dlg_entered</give_info>
        <action>dialogs.on_enter</action>
        <phrase_list>
            <phrase id="0">
                <text>full_0</text>
                <next>1</next>
                <next>2</next>
                <next>3</next>
            </phrase>
            <phrase id="1">
                <text>full_1</text>
                <script_text>dialog_manager.script_line</script_text>
                <snd>hello</snd>
                <is_final>1</is_final>
                <goodwill>10</goodwill>
                <precondition>dialogs.p1</precondition>
                <has_info>info_a</has_info>
                <dont_has_info>info_b</dont_has_info>
                <cond>{actor_has_item(wpn_pm, 2)}</cond>
                <condlist>{actor_mystery_cond}, {=dialogs.from_condlist}</condlist>
                <give_info>info_given</give_info>
                <disable_info>info_b</disable_info>
                <action>dialogs.a1</action>
                <action>{actor_add_money(50)}</action>
                <action>{actor_mystery_act}</action>
            </phrase>
            <phrase id="2"><text/></phrase>
            <phrase id="3">
                <text>full_3</text>
                <next>1</next>
            </phrase>
        </phrase_list>
    </dialog>
    <dialog id="dynamic_dialog">
        <precondition>dialogs.gw_task_precond</precondition>
        <init_func>dialog_manager.build_dynamic</init_func>
    </dialog>
    <dialog id="captioned">
        <caption>cap_key</caption>
        <phrase_list>
            <phrase id="0"><text>ignored</text></phrase>
        </phrase_list>
    </dialog>
</game_dialogs>
"#;

#[test]
fn parses_every_supported_tag_and_attribute() {
    let db = DialogDb::parse_str(FULL_XML, "full.xml");
    let s = db.stats();
    assert_eq!(db.len(), 3);
    assert_eq!(s.dialogs, 3);
    assert_eq!(s.static_dialogs, 2);
    assert_eq!(s.dynamic_dialogs, 1);
    assert_eq!(s.phrases, 5);
    assert_eq!(s.dummy_phrases, 1);
    assert_eq!(s.replies, 4);
    assert_eq!(s.errors, 0, "{:?}", db.diagnostics());

    let full = db.dialog("full_dialog").unwrap();
    assert_eq!(full.priority, -5);
    assert_eq!(full.caption.as_deref(), Some("full_dialog_caption"));
    assert_eq!(full.caption_text(), Some("full_dialog_caption"));
    assert_eq!(full.source, "full.xml");
    assert_eq!(full.conditions.len(), 4);
    assert!(matches!(full.conditions[0], DialogCondition::Script(_)));
    assert!(matches!(full.conditions[1], DialogCondition::HasInfo(_)));
    assert!(matches!(
        full.conditions[2],
        DialogCondition::DontHasInfo(_)
    ));
    assert!(matches!(full.conditions[3], DialogCondition::Expr(_)));
    assert_eq!(full.actions.len(), 2);
    assert!(matches!(full.actions[0], DialogAction::GiveInfo(_)));
    assert!(matches!(full.actions[1], DialogAction::Script(_)));

    let p0 = full.phrase("0").unwrap();
    assert_eq!(p0.text, "full_0");
    assert_eq!(p0.next_ids().collect::<Vec<_>>(), vec!["1", "2", "3"]);
    assert!(full.start_phrase().is_some());

    let p1 = full.phrase("1").unwrap();
    assert_eq!(p1.text, "full_1");
    assert_eq!(
        p1.script_text.as_deref(),
        Some("dialog_manager.script_line")
    );
    assert_eq!(p1.sound.as_deref(), Some("hello"));
    assert!(p1.is_final);
    assert_eq!(p1.goodwill, Some(10));
    assert!(!p1.is_dummy());
    assert_eq!(p1.conditions.len(), 6);
    assert_eq!(p1.actions.len(), 5);
    assert_eq!(
        p1.conditions[3],
        DialogCondition::Expr(gwe_dialogs::ConditionExpr {
            raw: "actor_has_item(wpn_pm, 2)".to_string(),
            name: "actor_has_item".to_string(),
            args: vec!["wpn_pm".to_string(), "2".to_string()],
            builtin: Some(BuiltinCondition::HasItem {
                section: "wpn_pm".to_string(),
                count: 2
            }),
        })
    );
    assert!(matches!(
        p1.actions[0],
        DialogAction::GiveInfo(ref id) if id == "info_given"
    ));
    assert!(matches!(
        p1.actions[1],
        DialogAction::DisableInfo(ref id) if id == "info_b"
    ));
    assert!(matches!(p1.actions[2], DialogAction::Script(_)));
    assert!(matches!(
        p1.actions[3],
        DialogAction::Expr(ref e) if e.builtin == Some(BuiltinAction::AddMoney(50))
    ));
    assert!(matches!(p1.actions[4], DialogAction::Expr(ref e) if !e.is_resolved()));

    let p2 = full.phrase("2").unwrap();
    assert!(p2.is_dummy());
    assert_eq!(p2.text, "");

    let dynamic = db.dialog("dynamic_dialog").unwrap();
    assert!(dynamic.is_dynamic());
    assert_eq!(
        dynamic.init_func.as_deref(),
        Some("dialog_manager.build_dynamic")
    );
    assert!(!dynamic.has_start_phrase());

    let captioned = db.dialog("captioned").unwrap();
    assert_eq!(captioned.caption_text(), Some("cap_key"));

    // Stats: unresolved / resolved counts and names with frequencies.
    assert_eq!(s.unresolved_conditions, 1);
    assert_eq!(
        s.unresolved_condition_names.get("actor_mystery_cond"),
        Some(&1)
    );
    assert_eq!(s.unresolved_actions, 1);
    assert_eq!(s.unresolved_action_names.get("actor_mystery_act"), Some(&1));
    assert_eq!(s.expr_conditions, 3);
    assert_eq!(s.resolved_expr_conditions, 2);
    assert_eq!(s.expr_actions, 2);
    assert_eq!(s.resolved_expr_actions, 1);
    assert_eq!(s.info_conditions, 4);
}

#[test]
fn stats_condition_breakdown() {
    let db = DialogDb::parse_str(FULL_XML, "full.xml");
    let s = db.stats();
    // dialog: precondition, has_info, dont_has_info, cond = 4 (1 script, 2 info, 1 expr)
    // p1: precondition, has_info, dont_has_info, cond, condlist x2 = 6 (2 script, 2 info, 2 expr)
    // dynamic_dialog: precondition = 1 script
    assert_eq!(s.conditions, 11);
    assert_eq!(s.info_conditions, 4);
    assert_eq!(s.script_conditions, 4);
    assert_eq!(s.expr_conditions, 3);
    assert_eq!(s.resolved_expr_conditions, 2);
    assert_eq!(s.unresolved_conditions, 1);
    assert_eq!(s.actions, 7); // dialog: give_info, action; p1: give_info, disable_info, action, 2 exprs
    assert_eq!(s.info_actions, 3);
    assert_eq!(s.script_actions, 2);
    assert_eq!(s.expr_actions, 2);
    assert_eq!(s.resolved_expr_actions, 1);
    assert_eq!(s.unresolved_actions, 1);
    assert_eq!(s.recognized_conditions(), 10);
    assert_eq!(s.recognized_actions(), 6);
    assert!(db.report().contains("unresolved conditions"));
    assert!(db.report().contains("actor_mystery_cond x1"));
    assert!(db.report().contains("actor_mystery_act x1"));
}

#[test]
fn unknown_tags_and_attributes_are_diagnosed_not_fatal() {
    let xml = r#"<game_dialogs>
        <dialog id="weird" unknown_attr="1">
            <mystery_tag>x</mystery_tag>
            <phrase_list>
                <phrase id="0" extra="1">
                    <on_activate>foo</on_activate>
                    <text>ok</text>
                    <next bogus="x">1</next>
                </phrase>
                <phrase id="1"><text>end</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "weird.xml");
    assert_eq!(db.stats().errors, 0);
    assert_eq!(kind_count(&db, DiagnosticKind::UnknownTag), 2); // mystery_tag, on_activate
    let s = db.stats();
    assert_eq!(s.unknown_tags.get("mystery_tag"), Some(&1));
    assert_eq!(s.unknown_tags.get("on_activate"), Some(&1));
    assert_eq!(s.unknown_attributes.get("dialog@unknown_attr"), Some(&1));
    assert_eq!(s.unknown_attributes.get("phrase@extra"), Some(&1));
    assert_eq!(s.unknown_attributes.get("next@bogus"), Some(&1));
    // dialog is still usable
    assert!(db.dialog("weird").is_some());
    assert_eq!(db.dialog("weird").unwrap().phrases.len(), 2);
}

#[test]
fn broken_references_missing_start_and_duplicates_are_diagnostics() {
    let xml = r#"<game_dialogs>
        <dialog id="dangling">
            <phrase_list>
                <phrase id="0"><text>a</text><next>99</next><next/></phrase>
                <phrase id="orphan"><text>b</text></phrase>
                <phrase id="0"><text>dup</text></phrase>
            </phrase_list>
        </dialog>
        <dialog id="no_start">
            <phrase_list><phrase id="5"><text>x</text></phrase></phrase_list>
        </dialog>
        <dialog id="dup_dialog"><phrase_list><phrase id="0"><text>first</text></phrase></phrase_list></dialog>
        <dialog id="dup_dialog"><phrase_list><phrase id="0"><text>again</text></phrase></phrase_list></dialog>
        <dialog><phrase_list><phrase id="0"><text>no id</text></phrase></phrase_list></dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "broken.xml");
    let s = db.stats();
    assert_eq!(kind_count(&db, DiagnosticKind::DuplicateDialogId), 1);
    assert_eq!(kind_count(&db, DiagnosticKind::DuplicatePhraseId), 1);
    assert_eq!(kind_count(&db, DiagnosticKind::MissingDialogId), 1);
    assert_eq!(kind_count(&db, DiagnosticKind::MissingStartPhrase), 1);
    assert_eq!(kind_count(&db, DiagnosticKind::MissingPhraseRef), 1);
    assert_eq!(kind_count(&db, DiagnosticKind::InvalidReply), 1);
    assert_eq!(s.missing_phrase_refs, 1);
    assert_eq!(s.invalid_replies, 1);
    assert_eq!(s.missing_start_phrases, 1);
    assert_eq!(s.duplicate_dialog_ids, 1);
    assert_eq!(s.unreachable_phrases, 1); // `orphan`
    assert_eq!(kind_count(&db, DiagnosticKind::UnreachablePhrase), 1);
    assert!(s.errors > 0);
    // later definition of `dup_dialog` wins
    assert_eq!(
        db.dialog("dup_dialog").unwrap().phrase("0").unwrap().text,
        "again"
    );
    assert_eq!(db.dialog("no_start").unwrap().phrases.len(), 1);
    // no panic
    let mut host = ScriptedHost::new();
    assert!(matches!(
        DialogSession::start(&db, &mut host, "no_start"),
        Err(DialogError::MissingStartPhrase(_))
    ));
    assert!(matches!(
        DialogSession::start(&db, &mut host, "absent"),
        Err(DialogError::UnknownDialog(_))
    ));
}

#[test]
fn cycle_is_diagnosed_and_session_step_limit_prevents_hang() {
    let xml = r#"<game_dialogs>
        <dialog id="loop">
            <phrase_list>
                <phrase id="0"><text>0</text><next>1</next></phrase>
                <phrase id="1"><text>1</text><next>2</next></phrase>
                <phrase id="2"><text>2</text><next>1</next><next>3</next></phrase>
                <phrase id="3"><text>end</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "loop.xml");
    assert_eq!(db.stats().errors, 0);
    assert_eq!(kind_count(&db, DiagnosticKind::Cycle), 1);
    assert_eq!(db.stats().cycle_dialogs, 1);
    let diag = db
        .diagnostics()
        .iter()
        .find(|d| d.kind == DiagnosticKind::Cycle)
        .unwrap();
    assert!(diag.message.contains("->"), "{}", diag.message);

    // Walk the loop: every select revisits the cycle, but the session caps at
    // MAX_SESSION_STEPS instead of looping forever.
    let mut host = ScriptedHost::new();
    let mut session = DialogSession::start(&db, &mut host, "loop").unwrap();
    assert_eq!(session.current_phrase_id(), Some("0"));
    session.select_phrase(&mut host, "1").unwrap(); // phrase 1
    session.select_phrase(&mut host, "2").unwrap(); // phrase 2
    for _ in 0..MAX_SESSION_STEPS + 4 {
        if session.is_finished() {
            break;
        }
        // Ping-pong between phrase 1 (only link -> 2) and phrase 2 (first
        // link -> 1): the session caps at MAX_SESSION_STEPS.
        let _ = session.select(&mut host, 0);
    }
    assert!(session.is_finished());
    assert_eq!(session.finish_reason(), Some(&FinishReason::StepLimit));
    assert_eq!(session.steps(), MAX_SESSION_STEPS);
}

#[test]
fn encoding_cp1251_and_utf8_bom_are_supported() {
    let cp1251: Vec<u8> = {
        let mut v = Vec::new();
        v.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"windows-1251\" ?>\n<game_dialogs><dialog id=\"enc\"><phrase_list><phrase id=\"0\"><text>");
        // "Privet" (six Cyrillic letters) in windows-1251
        v.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
        v.extend_from_slice(b"</text></phrase></phrase_list></dialog></game_dialogs>");
        v
    };
    let tree = TempTree::new("enc");
    tree.write("configs/gameplay/dialogs_enc.xml", "");
    let path = tree.gameplay().join("dialogs_enc.xml");
    fs::write(&path, &cp1251).unwrap();
    let db = DialogDb::parse_file(&path);
    assert_eq!(db.stats().errors, 0);
    assert_eq!(
        db.dialog("enc").unwrap().start_phrase().unwrap().text,
        "\u{041f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}"
    );

    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(b"<game_dialogs><dialog id=\"b\"><phrase_list><phrase id=\"0\"><text>bom</text></phrase></phrase_list></dialog></game_dialogs>");
    let path2 = tree.gameplay().join("dialogs_bom.xml");
    fs::write(&path2, &bom).unwrap();
    let db2 = DialogDb::parse_file(&path2);
    assert_eq!(db2.stats().errors, 0);
    assert!(db2.contains("b"));
}

// ---------------------------------------------------------------------------
// Loader: directory, system.ltx list, character links
// ---------------------------------------------------------------------------

#[test]
fn loads_directory_with_character_dialogs_profiles_and_ltx_list() {
    let tree = TempTree::new("dir");
    tree.write(
        "configs/system.ltx",
        "[dialogs]\nfiles = dialogs_a, dialogs_missing\n",
    );
    tree.write(
        "configs/gameplay/dialogs_a.xml",
        r#"<game_dialogs>
            <dialog id="hello_dialog">
                <init_func>dialog_manager.init_hello</init_func>
            </dialog>
            <dialog id="npc_talk">
                <phrase_list>
                    <phrase id="0"><text>npc_talk_0</text><next>1</next></phrase>
                    <phrase id="1"><text>npc_talk_1</text></phrase>
                </phrase_list>
            </dialog>
            <dialog id="extra_topic">
                <precondition>dialogs.extra_ok</precondition>
                <phrase_list><phrase id="0"><text>extra_0</text></phrase></phrase_list>
            </dialog>
        </game_dialogs>"#,
    );
    // Not listed in system.ltx, must be ignored (the engine only loads the list).
    tree.write(
        "configs/gameplay/dialogs_unlisted.xml",
        r#"<game_dialogs><dialog id="unlisted"><phrase_list><phrase id="0"><text>x</text></phrase></phrase_list></dialog></game_dialogs>"#,
    );
    tree.write(
        "configs/gameplay/character_dialogs.xml",
        "<start_dialog>hello_dialog</start_dialog>\n<actor_dialog>extra_topic</actor_dialog>\n<actor_dialog>extra_topic</actor_dialog>\n",
    );
    tree.write(
        "configs/gameplay/character_dialogs_alt.xml",
        "<start_dialog>hello_dialog</start_dialog>\n<actor_dialog>missing_topic</actor_dialog>\n",
    );
    tree.write(
        "configs/gameplay/character_desc_x.xml",
        r#"<?xml version="1.0" encoding="utf-8"?>
<xml>
    <specific_character id="npc_one" team_default="1">
        <name>npc_one_name</name>
        <start_dialog>npc_talk</start_dialog>
        <actor_dialog>extra_topic</actor_dialog>
        #include "gameplay\character_dialogs.xml"
    </specific_character>
    <specific_character id="npc_two">
        <name>npc_two_name</name>
        #include "gameplay\character_dialogs_alt.xml"
    </specific_character>
    <specific_character id="npc_no_dialogs">
        <name>silent</name>
    </specific_character>
</xml>"#,
    );

    let db = DialogDb::load_gamedata(&tree.root);
    let s = db.stats();
    assert_eq!(s.dialog_files, 1);
    assert_eq!(s.failed_files, 1, "dialogs_missing.xml is reported");
    assert_eq!(kind_count(&db, DiagnosticKind::IoError), 1);
    assert_eq!(s.character_files, 2);
    assert_eq!(s.character_dialogs, 2);
    assert_eq!(s.profile_files, 1);
    assert_eq!(s.profiles, 2);
    assert_eq!(s.errors, 1);
    // unlisted file was not loaded
    assert!(!db.contains("unlisted"));
    assert!(db.contains("npc_talk"));
    assert!(db.contains("hello_dialog"));
    assert!(db.dialog("hello_dialog").unwrap().is_dynamic());

    // character_dialogs fragments
    let frag = &db.character_dialogs()[0];
    assert_eq!(frag.start_dialog.as_deref(), Some("hello_dialog"));
    assert_eq!(frag.actor_dialogs, vec!["extra_topic", "extra_topic"]);

    // profile own start dialog wins over the include; actor dialogs are merged
    let npc = db.profile("npc_one").unwrap();
    assert_eq!(npc.start_dialog.as_deref(), Some("npc_talk"));
    assert_eq!(
        npc.actor_dialogs,
        vec!["extra_topic", "extra_topic", "extra_topic"]
    );
    assert_eq!(npc.includes, vec!["gameplay\\character_dialogs.xml"]);
    assert_eq!(
        npc.all_dialogs().collect::<Vec<_>>(),
        vec!["npc_talk", "extra_topic", "extra_topic", "extra_topic"]
    );
    // profile without own start dialog gets the fragment's start dialog
    let npc2 = db.profile("npc_two").unwrap();
    assert_eq!(npc2.start_dialog.as_deref(), Some("hello_dialog"));
    assert_eq!(npc2.actor_dialogs, vec!["missing_topic"]);
    // character_dialogs_alt references an undefined dialog
    assert!(kind_count(&db, DiagnosticKind::MissingDialogRef) >= 2);
    assert_eq!(s.missing_dialog_refs, 2);
    // a profile without dialog links is not stored
    assert!(db.profile("npc_no_dialogs").is_none());

    // dialog-level availability
    let mut host = ScriptedHost::new();
    assert!(db.dialog_available("npc_talk", &mut host));
    assert!(!db.dialog_available("extra_topic", &mut host));
    host.set_predicate("dialogs.extra_ok", true);
    assert!(db.dialog_available("extra_topic", &mut host));
    assert!(!db.dialog_available("no_such_dialog", &mut host));
    assert!(matches!(
        db.check_dialog("no_such_dialog", &mut host),
        Err(DialogError::UnknownDialog(_))
    ));
}

#[test]
fn missing_directory_is_a_diagnostic_not_a_panic() {
    let db = DialogDb::load_gamedata(Path::new(r"Z:\definitely\missing\gwe-dialogs"));
    assert!(db.is_empty());
    assert_eq!(db.stats().failed_files, 1);
    assert_eq!(kind_count(&db, DiagnosticKind::IoError), 1);
    let db = DialogDb::load_dir(Path::new(r"Z:\definitely\missing\gwe-dialogs"));
    assert!(db.is_empty());
    assert!(!db.diagnostics().is_empty());
}

#[test]
fn malformed_xml_does_not_panic() {
    let db = DialogDb::parse_str(
        "<game_dialogs><dialog id=\"x\"><phrase_list>",
        "truncated.xml",
    );
    assert!(!db.diagnostics().is_empty());
    assert_eq!(db.stats().failed_files, 1);
    assert!(kind_count(&db, DiagnosticKind::ParseError) >= 1);
    let db = DialogDb::parse_str("not xml at all", "junk.xml");
    assert!(db.is_empty());
    assert!(kind_count(&db, DiagnosticKind::ParseError) >= 1);
}

// ---------------------------------------------------------------------------
// Engine: synthetic branches
// ---------------------------------------------------------------------------

const BRANCH_XML: &str = r#"<game_dialogs>
    <dialog id="trader">
        <precondition>xr_conditions.same_faction</precondition>
        <phrase_list>
            <phrase id="0">
                <text>trader_0</text>
                <action>dialogs.on_open</action>
                <next>1</next>
                <next>2</next>
                <next>3</next>
            </phrase>
            <phrase id="1">
                <text>trader_trade</text>
                <give_info>asked_trade</give_info>
                <action>dialogs.open_trade</action>
            </phrase>
            <phrase id="2">
                <has_info>met_trader</has_info>
                <dont_has_info>already_asked</dont_has_info>
                <text>trader_quest</text>
                <give_info>quest_taken</give_info>
                <next>4</next>
            </phrase>
            <phrase id="3">
                <precondition>dialogs.has_special_task</precondition>
                <text>trader_special</text>
            </phrase>
            <phrase id="4">
                <text>trader_bye</text>
            </phrase>
        </phrase_list>
    </dialog>
</game_dialogs>"#;

fn branch_db() -> DialogDb {
    DialogDb::parse_str(BRANCH_XML, "branch.xml")
}

#[test]
fn session_walks_a_branch_with_conditions_and_actions() {
    let db = branch_db();
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new()
        .with_info("met_trader")
        .with_predicate("xr_conditions.same_faction", true)
        .with_predicate("dialogs.has_special_task", false)
        .with_action("dialogs.on_open")
        .with_action("dialogs.open_trade");

    assert!(db.dialog_available("trader", &mut host));
    let mut session = DialogSession::start(&db, &mut host, "trader").unwrap();
    assert_eq!(session.current_phrase_id(), Some("0"));
    assert_eq!(session.current_phrase().unwrap().text, "trader_0");
    assert_eq!(session.steps(), 1);
    assert!(!session.is_finished());

    // Phrase 0's own action ran on start.
    assert_eq!(host.executed_actions(), ["dialogs.on_open".to_string()]);

    // Reply list: 1 available, 2 available (has_info ok, dont_has_info ok),
    // 3 blocked by script predicate.
    let replies = session.replies();
    assert_eq!(replies.len(), 3);
    assert_eq!(
        replies
            .iter()
            .map(|r| r.phrase_id.as_str())
            .collect::<Vec<_>>(),
        vec!["1", "2", "3"]
    );
    assert_eq!(
        replies.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
        vec!["trader_trade", "trader_quest", "trader_special"]
    );
    assert!(replies[0].available);
    assert!(replies[1].available);
    assert!(!replies[2].available);
    assert_eq!(
        replies[2].blocked_by,
        vec![ConditionFailure::PredicateFalse(
            "dialogs.has_special_task".to_string()
        )]
    );
    assert_eq!(session.available_replies().count(), 2);

    // Selecting the blocked reply is an error and does not change state.
    let err = session.select(&mut host, 2).unwrap_err();
    assert!(matches!(
        err,
        DialogError::ReplyUnavailable { index: 2, .. }
    ));
    assert_eq!(session.current_phrase_id(), Some("0"));
    // Out-of-range index.
    assert!(matches!(
        session.select(&mut host, 9),
        Err(DialogError::InvalidReplyIndex { index: 9, count: 3 })
    ));

    // Select "trader_quest" (index 1): gives an info and has one follow-up.
    let step = session.select(&mut host, 1).unwrap();
    assert_eq!(step.phrase_id, "2");
    assert_eq!(step.text, "trader_quest");
    assert!(!step.finished);
    assert!(host.has_info_now("quest_taken"));
    assert_eq!(session.current_phrase_id(), Some("2"));
    assert_eq!(session.replies().len(), 1);
    assert_eq!(session.replies()[0].phrase_id, "4");

    // Say the final phrase: no outgoing links -> finished.
    let step = session.select(&mut host, 0).unwrap();
    assert_eq!(step.phrase_id, "4");
    assert!(step.finished);
    assert_eq!(step.finish_reason, Some(FinishReason::NoReplies));
    assert!(session.is_finished());
    assert_eq!(session.finish_reason(), Some(&FinishReason::NoReplies));
    assert!(matches!(
        session.select(&mut host, 0),
        Err(DialogError::Finished)
    ));

    // Log: phrases, info transfer and action names in order.
    let log = session.log();
    assert_eq!(log.phrases(), vec!["0", "2", "4"]);
    assert_eq!(log.info_changes(), vec![("quest_taken", true)]);
    assert_eq!(log.actions(), vec!["dialogs.on_open"]);
    assert_eq!(log.finished(), Some(&FinishReason::NoReplies));
    assert!(log
        .events()
        .iter()
        .any(|e| matches!(e, DialogEvent::ConditionFailed { .. })));
}

#[test]
fn session_executes_trade_action_and_ends() {
    let db = branch_db();
    let mut host = ScriptedHost::new()
        .with_predicate("xr_conditions.same_faction", true)
        .with_action("dialogs.on_open")
        .with_action("dialogs.open_trade");
    let mut session = DialogSession::start(&db, &mut host, "trader").unwrap();
    // reply 1 -> "trader_trade": gives info, runs action, no further replies
    let step = session.select_phrase(&mut host, "1").unwrap();
    assert_eq!(step.phrase_id, "1");
    assert!(step.finished);
    assert!(host.has_info_now("asked_trade"));
    assert_eq!(
        host.executed_actions(),
        [
            "dialogs.on_open".to_string(),
            "dialogs.open_trade".to_string()
        ]
    );
    // unknown target phrase
    let db2 = branch_db();
    let mut host2 = ScriptedHost::new().with_predicate("xr_conditions.same_faction", true);
    let mut session2 = DialogSession::start(&db2, &mut host2, "trader").unwrap();
    assert!(matches!(
        session2.select_phrase(&mut host2, "999"),
        Err(DialogError::MissingPhrase { .. })
    ));
}

#[test]
fn no_available_replies_finishes_instead_of_asserting() {
    let xml = r#"<game_dialogs>
        <dialog id="dead_end">
            <phrase_list>
                <phrase id="0"><text>0</text><next>1</next><next>2</next></phrase>
                <phrase id="1"><has_info>never</has_info><text>1</text></phrase>
                <phrase id="2"><precondition>dialogs.nope</precondition><text>2</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "dead.xml");
    let mut host = ScriptedHost::new();
    let session = DialogSession::start(&db, &mut host, "dead_end").unwrap();
    assert!(session.is_finished());
    assert_eq!(
        session.finish_reason(),
        Some(&FinishReason::NoAvailableReplies)
    );
    // Blocked options are still exposed and explained.
    assert_eq!(session.replies().len(), 2);
    assert_eq!(
        session.replies()[0].blocked_by,
        vec![ConditionFailure::MissingInfo("never".to_string())]
    );
    assert_eq!(
        session.replies()[1].blocked_by,
        vec![ConditionFailure::PredicateUnknown(
            "dialogs.nope".to_string()
        )]
    );
}

#[test]
fn refresh_re_evaluates_replies_after_host_changes() {
    let db = branch_db();
    let mut host = ScriptedHost::new()
        .with_info("met_trader")
        .with_predicate("xr_conditions.same_faction", true)
        .with_predicate("dialogs.has_special_task", false);
    let mut session = DialogSession::start(&db, &mut host, "trader").unwrap();
    assert!(!session.replies()[2].available);
    host.set_predicate("dialogs.has_special_task", true);
    session.refresh(&mut host);
    assert!(session.replies()[2].available);
}

#[test]
fn dangling_reply_is_blocked_not_panicking() {
    let xml = r#"<game_dialogs>
        <dialog id="broken_ref">
            <phrase_list>
                <phrase id="0"><text>0</text><next>1</next><next>42</next></phrase>
                <phrase id="1"><text>1</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "broken_ref.xml");
    assert_eq!(db.stats().missing_phrase_refs, 1);
    let mut host = ScriptedHost::new();
    let mut session = DialogSession::start(&db, &mut host, "broken_ref").unwrap();
    assert_eq!(session.replies().len(), 2);
    assert!(session.replies()[0].available);
    assert!(!session.replies()[1].available);
    assert_eq!(
        session.replies()[1].blocked_by,
        vec![ConditionFailure::MissingPhrase("42".to_string())]
    );
    assert!(matches!(
        session.select(&mut host, 1),
        Err(DialogError::ReplyUnavailable { .. })
    ));
    // the healthy branch still works
    session.select(&mut host, 0).unwrap();
    assert!(session.is_finished());
}

#[test]
fn builtin_and_script_expressions_are_evaluated() {
    let xml = r#"<game_dialogs>
        <dialog id="expr">
            <phrase_list>
                <phrase id="0"><text>0</text><next>1</next><next>2</next><next>3</next><next>4</next><next>5</next><next>6</next></phrase>
                <phrase id="1">
                    <cond>{actor_has_item(wpn_pm, 2)}</cond>
                    <text>item</text>
                    <action>{actor_take_item(wpn_pm, 2)}</action>
                    <action>{actor_add_money(500)}</action>
                    <action>{actor_set_fact(met_dealer)}</action>
                    <action>{actor_change_relation(10)}</action>
                </phrase>
                <phrase id="2">
                    <cond>{actor_has_money(1000)}</cond>
                    <text>money</text>
                    <action>{actor_take_money(300)}</action>
                </phrase>
                <phrase id="3">
                    <cond>{actor_relation_ge(50)}</cond>
                    <text>relation</text>
                </phrase>
                <phrase id="4">
                    <cond>{actor_faction_is(stalker)}</cond>
                    <text>faction</text>
                </phrase>
                <phrase id="5">
                    <cond>{actor_has_fact(met_dealer)}</cond>
                    <text>fact</text>
                </phrase>
                <phrase id="6">
                    <cond>{actor_mystery_flag}</cond>
                    <text>mystery</text>
                    <action>{actor_mystery_action}</action>
                </phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "expr.xml");
    assert_eq!(db.stats().unresolved_conditions, 1);
    assert_eq!(db.stats().unresolved_actions, 1);
    let mut host = ScriptedHost::new()
        .with_money(1200)
        .with_relation(60)
        .with_faction("stalker")
        .with_item("wpn_pm", 2);
    let mut session = DialogSession::start(&db, &mut host, "expr").unwrap();
    let avail: Vec<bool> = session.replies().iter().map(|r| r.available).collect();
    // 1 item, 2 money, 3 relation, 4 faction ok; 5 fact not set yet; 6 unknown
    assert_eq!(avail, vec![true, true, true, true, false, false]);
    assert_eq!(
        session.replies()[5].blocked_by,
        vec![ConditionFailure::ExprUnknown(
            "actor_mystery_flag".to_string()
        )]
    );
    assert_eq!(
        session.replies()[4].blocked_by,
        vec![ConditionFailure::ExprFalse(
            "actor_has_fact(met_dealer)".to_string()
        )]
    );

    // Say phrase 1: items taken, money +500, fact set, relation +10.
    // Phrase 1 has no `next` links, so the dialog ends with this step.
    let step = session.select_phrase(&mut host, "1").unwrap();
    assert!(step.finished);
    assert_eq!(host.item_count_now("wpn_pm"), 0);
    assert_eq!(host.money_now(), 1700);
    assert!(host.fact_now("met_dealer"));
    assert_eq!(host.relation_now(), 70);
    assert!(session
        .log()
        .events()
        .iter()
        .any(|e| matches!(e, DialogEvent::BuiltinAction { ok: true, .. })));

    // Money condition fails now: spend down below 1000 via phrase 2 (3000-700=...)
    let mut host2 = ScriptedHost::new().with_money(1500);
    let mut s2 = DialogSession::start(&db, &mut host2, "expr").unwrap();
    assert!(s2.replies()[1].available);
    s2.select_phrase(&mut host2, "2").unwrap();
    assert_eq!(host2.money_now(), 1200);
}

#[test]
fn cross_dialog_jump_finishes_with_jump_reason() {
    let xml = r#"<game_dialogs>
        <dialog id="first">
            <phrase_list>
                <phrase id="0"><text>first_0</text><next>1</next><next to="second" tdisp="go_second">0</next></phrase>
                <phrase id="1"><text>first_1</text></phrase>
            </phrase_list>
        </dialog>
        <dialog id="second">
            <phrase_list>
                <phrase id="0"><text>second_0</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "jump.xml");
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new();
    let mut session = DialogSession::start(&db, &mut host, "first").unwrap();
    assert_eq!(session.replies().len(), 2);
    let jump = &session.replies()[1];
    assert_eq!(jump.to_dialog.as_deref(), Some("second"));
    assert_eq!(jump.text, "go_second");
    assert!(jump.available);
    let step = session.select(&mut host, 1).unwrap();
    assert_eq!(step.jump_to.as_deref(), Some("second"));
    assert!(session.is_finished());
    assert_eq!(
        session.finish_reason(),
        Some(&FinishReason::JumpToDialog("second".to_string()))
    );
    // the target dialog starts a new session
    let next = DialogSession::start(&db, &mut host, "second").unwrap();
    assert_eq!(next.current_phrase().unwrap().text, "second_0");

    // Jump without tdisp uses the target dialog caption (phrase 0 text).
    let xml2 = r#"<game_dialogs>
        <dialog id="first">
            <phrase_list>
                <phrase id="0"><text>first_0</text><next to="second">0</next><next to="ghost">0</next></phrase>
            </phrase_list>
        </dialog>
        <dialog id="second">
            <phrase_list><phrase id="0"><text>second_0</text></phrase></phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db2 = DialogDb::parse_str(xml2, "jump2.xml");
    let mut host2 = ScriptedHost::new();
    let mut s2 = DialogSession::start(&db2, &mut host2, "first").unwrap();
    assert_eq!(s2.replies()[0].text, "second_0");
    // jumping to an unknown dialog is an error, not a panic
    assert!(matches!(
        s2.select(&mut host2, 1),
        Err(DialogError::UnknownDialog(ref d)) if d == "ghost"
    ));
}

#[test]
fn reply_level_condition_and_action_are_supported() {
    let xml = r#"<game_dialogs>
        <dialog id="reply_cond">
            <phrase_list>
                <phrase id="0"><text>0</text><next cond="{actor_has_money(10)}" tdisp="only_rich">1</next><next cond="{actor_has_money(1000)}">2</next></phrase>
                <phrase id="1"><text>1</text><action>dialogs.poor</action></phrase>
                <phrase id="2"><text>2</text><action>dialogs.rich</action></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "reply_cond.xml");
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new().with_money(50);
    let session = DialogSession::start(&db, &mut host, "reply_cond").unwrap();
    assert_eq!(session.replies()[0].text, "only_rich");
    assert!(session.replies()[0].available);
    assert!(!session.replies()[1].available);
    assert_eq!(
        session.replies()[1].blocked_by,
        vec![ConditionFailure::ExprFalse(
            "actor_has_money(1000)".to_string()
        )]
    );
}

#[test]
fn action_order_is_info_first_then_scripts() {
    let xml = r#"<game_dialogs>
        <dialog id="order">
            <phrase_list>
                <phrase id="0"><text>0</text><next>1</next></phrase>
                <phrase id="1">
                    <text>1</text>
                    <action>dialogs.after_info</action>
                    <disable_info>old_info</disable_info>
                    <give_info>new_info</give_info>
                    <action>dialogs.last</action>
                </phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "order.xml");
    let mut host = ScriptedHost::new()
        .with_info("old_info")
        .with_action("dialogs.after_info")
        .with_action("dialogs.last");
    let mut session = DialogSession::start(&db, &mut host, "order").unwrap();
    session.select_phrase(&mut host, "1").unwrap();
    assert!(host.has_info_now("new_info"));
    assert!(!host.has_info_now("old_info"));
    let log = session.log();
    // give_info first, then disable_info, then script actions in XML order
    assert_eq!(
        log.info_changes(),
        vec![("new_info", true), ("old_info", false)]
    );
    assert_eq!(log.actions(), vec!["dialogs.after_info", "dialogs.last"]);
}

#[test]
fn condition_failure_display_and_labels() {
    assert_eq!(
        ConditionFailure::MissingInfo("x".into()).label(),
        "has_info:x"
    );
    assert_eq!(
        ConditionFailure::PresentInfo("x".into()).to_string(),
        "actor already has info 'x'"
    );
    assert_eq!(
        ConditionFailure::PredicateUnknown("m.f".into()).label(),
        "predicate_unknown:m.f"
    );
    let c = DialogCondition::Script(ScriptCall::parse("m.f"));
    assert!(c.is_resolved());
    assert_eq!(c.kind(), "precondition");
    let a = DialogAction::GiveInfo("x".into());
    assert_eq!(a.kind(), "give_info");
    assert!(a.is_resolved());
}

// ---------------------------------------------------------------------------
// Real GW data (guarded by D:\Games\GlobalWarRust presence)
// ---------------------------------------------------------------------------

#[test]
fn real_global_war_dialog_files_parse_without_errors() {
    let Some(game) = real_game() else {
        eprintln!("skipping: {REAL_GAME} is not available");
        return;
    };
    let db = DialogDb::load_gamedata(&game);
    let s = db.stats();
    eprintln!("{}", db.report());
    assert_eq!(s.failed_files, 0, "no dialogue file may fail to load");
    assert_eq!(s.errors, 0, "no error-class diagnostics expected");
    assert!(s.dialog_files >= 80, "dialog_files = {}", s.dialog_files);
    assert!(s.dialogs >= 800, "dialogs = {}", s.dialogs);
    assert!(s.phrases >= 4300, "phrases = {}", s.phrases);
    assert!(s.replies >= 4700, "replies = {}", s.replies);
    assert!(s.dynamic_dialogs >= 100, "dynamic = {}", s.dynamic_dialogs);
    assert!(s.static_dialogs >= 700, "static = {}", s.static_dialogs);
    // GW data uses only has_info/dont_has_info and script preconditions/actions
    assert_eq!(s.expr_conditions, 0);
    assert_eq!(s.expr_actions, 0);
    assert_eq!(s.unresolved_conditions, 0);
    assert_eq!(s.unresolved_actions, 0);
    assert!(
        s.script_conditions >= 800,
        "script conditions = {}",
        s.script_conditions
    );
    assert!(
        s.script_actions >= 600,
        "script actions = {}",
        s.script_actions
    );
    assert!(
        s.info_conditions >= 2000,
        "info conditions = {}",
        s.info_conditions
    );
    assert!(s.info_actions >= 900, "info actions = {}", s.info_actions);
    assert!(s
        .script_condition_names
        .contains_key("dialog_manager.precondition_is_phrase_disabled"));
    assert!(s.script_action_names.contains_key("dialogs.break_dialog"));
    // All `next` links resolve and every static dialog has phrase "0".
    assert_eq!(s.missing_phrase_refs, 0);
    assert_eq!(s.invalid_replies, 0);
    assert_eq!(s.missing_start_phrases, 0);
    assert_eq!(s.duplicate_dialog_ids, 0);
    // Character links
    assert!(
        s.character_files >= 3,
        "character files = {}",
        s.character_files
    );
    assert!(s.character_dialogs >= 3);
    assert!(s.profile_files >= 10, "profile files = {}", s.profile_files);
    assert!(s.profiles >= 100, "profiles = {}", s.profiles);
    // GW profiles reference a handful of dialogs that are not defined in the
    // loaded XML at all (legacy data), so a few missing refs are expected.
    assert!(
        s.missing_dialog_refs <= 20,
        "missing dialog refs = {}",
        s.missing_dialog_refs
    );

    // Known dialogs and links
    assert!(db.contains("hello_dialog"));
    assert!(db.dialog("hello_dialog").unwrap().is_dynamic());
    assert!(db.contains("dialogs_spawn_trader"));
    let profile = db
        .profile("bar_visitors_barman_stalker_trader")
        .expect("barman profile");
    assert_eq!(
        profile.start_dialog.as_deref(),
        Some("bar_visitors_barman_stalker_trader_start_dialog")
    );
    assert!(profile
        .actor_dialogs
        .iter()
        .any(|d| d == "gw_checkers_dialog"));
    assert!(profile
        .actor_dialogs
        .iter()
        .any(|d| d == "actor_break_dialog"));
    // Everything the profile references exists in the database.
    for id in profile.all_dialogs() {
        assert!(db.contains(id), "profile references missing dialog '{id}'");
    }
}

#[test]
fn real_spawn_trader_branch_walks_end_to_end() {
    let Some(game) = real_game() else {
        eprintln!("skipping: {REAL_GAME} is not available");
        return;
    };
    let db = DialogDb::load_gamedata(&game);
    let dialog = db
        .dialog("dialogs_spawn_trader")
        .expect("dialogs_spawn_trader");
    assert_eq!(dialog.conditions.len(), 10);
    assert_eq!(
        dialog.phrase("0").unwrap().text,
        "dialogs_spawn_trader_actor_ask"
    );
    assert_eq!(
        dialog.phrase("1").unwrap().next_ids().collect::<Vec<_>>(),
        vec!["11", "12"]
    );
    assert_eq!(
        dialog.phrase("44").unwrap().text,
        "dialogs_spawn_trader_reject"
    );
    assert!(dialog.phrase("31").unwrap().replies.is_empty());

    let mut host = ScriptedHost::new()
        .with_predicate("xr_conditions.sameFaction", true)
        .with_predicate("dialogs_axr_companion.is_non_story", true)
        .with_predicate("dialogs_axr_companion.is_not_actor_companion", true)
        .with_predicate("dialogs_axr_companion.is_actor_friend", true)
        .with_predicate("dialogs_axr_companion.is_room_in_actor_squad", true)
        .with_predicate("dialogs_axr_companion.is_not_hostage_task_giver", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_squad_camping", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_non_unique_smart", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_not_lair", true)
        .with_predicate("xr_conditions.is_squad_commander", true)
        .with_predicate("dialogs_spawn_trader_on_smart.smart_has_not_trader", true)
        .with_predicate("dialogs_spawn_trader_on_smart.smart_has_not_mechanic", true)
        .with_predicate("dialogs_spawn_trader_on_smart.has_money_for_trader", true)
        .with_action("dialogs_spawn_trader_on_smart.allow_spawn_tarder_for_smart");
    assert!(db.dialog_available("dialogs_spawn_trader", &mut host));

    let mut session = DialogSession::start(&db, &mut host, "dialogs_spawn_trader").unwrap();
    // phrase 0 -> only phrase 1
    assert_eq!(session.replies().len(), 1);
    assert_eq!(session.replies()[0].phrase_id, "1");
    session.select_phrase(&mut host, "1").unwrap();
    // phrase 1 -> both trader and mechanic offers are available
    assert_eq!(
        session
            .replies()
            .iter()
            .map(|r| r.phrase_id.as_str())
            .collect::<Vec<_>>(),
        vec!["11", "12"]
    );
    assert!(session.replies().iter().all(|r| r.available));
    session.select_phrase(&mut host, "11").unwrap();
    assert_eq!(
        session.current_phrase().unwrap().text,
        "dialogs_spawn_trader_actor_asktrade"
    );
    assert_eq!(
        session
            .replies()
            .iter()
            .map(|r| r.phrase_id.as_str())
            .collect::<Vec<_>>(),
        vec!["21"]
    );
    session.select_phrase(&mut host, "21").unwrap();
    // phrase 21 -> trade accept (31) and reject (44)
    assert_eq!(
        session
            .replies()
            .iter()
            .map(|r| r.phrase_id.as_str())
            .collect::<Vec<_>>(),
        vec!["31", "44"]
    );
    // take the reject branch, then walk again for the accept branch
    session.select_phrase(&mut host, "44").unwrap();
    assert!(session.is_finished());
    assert_eq!(
        session.current_phrase().unwrap().text,
        "dialogs_spawn_trader_reject"
    );
    assert_eq!(session.finish_reason(), Some(&FinishReason::NoReplies));

    // Accept branch executes the trader action and finishes.
    let mut host2 = ScriptedHost::new()
        .with_predicate("xr_conditions.sameFaction", true)
        .with_predicate("dialogs_axr_companion.is_non_story", true)
        .with_predicate("dialogs_axr_companion.is_not_actor_companion", true)
        .with_predicate("dialogs_axr_companion.is_actor_friend", true)
        .with_predicate("dialogs_axr_companion.is_room_in_actor_squad", true)
        .with_predicate("dialogs_axr_companion.is_not_hostage_task_giver", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_squad_camping", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_non_unique_smart", true)
        .with_predicate("dialogs_spawn_trader_on_smart.is_not_lair", true)
        .with_predicate("xr_conditions.is_squad_commander", true)
        .with_predicate("dialogs_spawn_trader_on_smart.smart_has_not_trader", true)
        .with_predicate("dialogs_spawn_trader_on_smart.smart_has_not_mechanic", true)
        .with_predicate("dialogs_spawn_trader_on_smart.has_money_for_trader", true)
        .with_action("dialogs_spawn_trader_on_smart.allow_spawn_tarder_for_smart");
    let mut s2 = DialogSession::start(&db, &mut host2, "dialogs_spawn_trader").unwrap();
    s2.select_phrase(&mut host2, "1").unwrap();
    s2.select_phrase(&mut host2, "11").unwrap();
    s2.select_phrase(&mut host2, "21").unwrap();
    let step = s2.select_phrase(&mut host2, "31").unwrap();
    assert!(step.finished);
    assert_eq!(
        s2.current_phrase().unwrap().text,
        "dialogs_spawn_trader_accept"
    );
    assert_eq!(
        host2.executed_actions(),
        ["dialogs_spawn_trader_on_smart.allow_spawn_tarder_for_smart".to_string()]
    );

    // Without the predicates the dialog is not offered at all.
    let mut bare = ScriptedHost::new();
    assert!(!db.dialog_available("dialogs_spawn_trader", &mut bare));
    let blockers = db.check_dialog("dialogs_spawn_trader", &mut bare).unwrap();
    assert_eq!(blockers.len(), 10);
    assert!(blockers
        .iter()
        .all(|b| matches!(b, ConditionFailure::PredicateUnknown(_))));
    // Starting the dialog directly ignores dialog-level preconditions (the
    // caller is responsible for checking dialog_available first).
    let _ = DialogSession::start(&db, &mut bare, "dialogs_spawn_trader").unwrap();
}

#[test]
fn real_every_static_dialog_can_start_and_list_replies_without_panicking() {
    let Some(game) = real_game() else {
        eprintln!("skipping: {REAL_GAME} is not available");
        return;
    };
    let db = DialogDb::load_gamedata(&game);
    // Deterministic host where every script predicate returns false: the
    // session must still start (or report MissingStartPhrase for dynamic
    // dialogs) and never panic.
    struct AllFalseHost;
    impl DialogHost for AllFalseHost {
        fn predicate(&mut self, _name: &str, _args: &[&str]) -> Option<bool> {
            Some(false)
        }
    }
    let mut host = AllFalseHost;
    let mut started = 0usize;
    let mut dynamic = 0usize;
    for dialog in db.dialogs() {
        if dialog.is_dynamic() {
            dynamic += 1;
            assert!(matches!(
                DialogSession::start(&db, &mut host, &dialog.id),
                Err(DialogError::MissingStartPhrase(_))
            ));
            continue;
        }
        let session = DialogSession::start(&db, &mut host, &dialog.id)
            .unwrap_or_else(|e| panic!("dialog '{}' failed to start: {e}", dialog.id));
        started += 1;
        // Every listed reply must be checkable: blocked ones carry a reason.
        for reply in session.replies() {
            if !reply.available {
                assert!(!reply.blocked_by.is_empty());
            }
        }
    }
    assert!(started >= 700, "started = {started}");
    assert!(dynamic >= 100, "dynamic = {dynamic}");
}

// ---------------------------------------------------------------------------
// Review wave 19 fixes (reply-action index, extreme money, missing phrase id)
// ---------------------------------------------------------------------------

#[test]
fn two_next_links_to_one_phrase_run_the_selected_reply_action() {
    // Both `<next>` entries point at phrase "1"; their reply-level actions
    // differ. The action must come from the *selected* index, not from a
    // lookup by target phrase id (which always found the first one).
    let xml = r#"<game_dialogs>
        <dialog id="two_next">
            <phrase_list>
                <phrase id="0">
                    <text>q</text>
                    <next><action>dialogs.first</action>1</next>
                    <next><action>dialogs.second</action>1</next>
                </phrase>
                <phrase id="1"><text>a</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "two_next.xml");
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new()
        .with_action("dialogs.first")
        .with_action("dialogs.second");
    let mut session = DialogSession::start(&db, &mut host, "two_next").unwrap();
    assert_eq!(session.replies().len(), 2);
    assert_eq!(session.replies()[0].phrase_id, "1");
    assert_eq!(session.replies()[1].phrase_id, "1");
    // Selecting the second reply runs the second action only.
    let step = session.select(&mut host, 1).unwrap();
    assert_eq!(step.phrase_id, "1");
    assert_eq!(host.executed_actions(), ["dialogs.second".to_string()]);
    // Selecting the first reply runs the first action only.
    let mut host = ScriptedHost::new()
        .with_action("dialogs.first")
        .with_action("dialogs.second");
    let mut session = DialogSession::start(&db, &mut host, "two_next").unwrap();
    session.select(&mut host, 0).unwrap();
    assert_eq!(host.executed_actions(), ["dialogs.first".to_string()]);
}

#[test]
fn to_reply_runs_its_reply_action_before_the_jump() {
    let xml = r#"<game_dialogs>
        <dialog id="jump_src">
            <phrase_list>
                <phrase id="0">
                    <text>q</text>
                    <next to="jump_dst">plain</next>
                    <next to="jump_dst"><action>dialogs.on_jump</action>acted</next>
                </phrase>
            </phrase_list>
        </dialog>
        <dialog id="jump_dst">
            <phrase_list>
                <phrase id="0"><text>target</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "jump_action.xml");
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new().with_action("dialogs.on_jump");
    let mut session = DialogSession::start(&db, &mut host, "jump_src").unwrap();
    assert_eq!(session.replies().len(), 2);
    // The plain jump runs no action.
    let step = session.select(&mut host, 0).unwrap();
    assert_eq!(step.jump_to.as_deref(), Some("jump_dst"));
    assert!(host.executed_actions().is_empty());
    // The second `to` reply has an action: it runs and the session finishes
    // with the jump reason.
    let mut host = ScriptedHost::new().with_action("dialogs.on_jump");
    let mut session = DialogSession::start(&db, &mut host, "jump_src").unwrap();
    let step = session.select(&mut host, 1).unwrap();
    assert_eq!(step.jump_to.as_deref(), Some("jump_dst"));
    assert_eq!(step.finish_reason, Some(FinishReason::JumpToDialog("jump_dst".into())));
    assert_eq!(host.executed_actions(), ["dialogs.on_jump".to_string()]);
    assert!(session.log().actions().contains(&"dialogs.on_jump"));
}

#[test]
fn extreme_money_and_relation_deltas_do_not_panic() {
    let xml = r#"<game_dialogs>
        <dialog id="extremes">
            <phrase_list>
                <phrase id="0">
                    <text>0</text>
                    <action>{actor_take_money(-9223372036854775808)}</action>
                    <action>{actor_add_money(9223372036854775807)}</action>
                    <action>{actor_change_relation(2147483647)}</action>
                    <action>{actor_change_relation(2147483647)}</action>
                </phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "extremes.xml");
    assert_eq!(db.stats().errors, 0);
    let mut host = ScriptedHost::new()
        .with_money(100)
        .with_relation(i32::MAX - 1);
    // Starting the dialog says phrase "0" and executes the actions: none of
    // them may panic or wrap around.
    let session = DialogSession::start(&db, &mut host, "extremes").unwrap();
    assert_eq!(host.money_now(), 100, "impossible money deltas are refused");
    assert_eq!(host.relation_now(), i32::MAX, "relation saturates");
    let builtin: Vec<_> = session
        .log()
        .events()
        .iter()
        .filter_map(|e| match e {
            DialogEvent::BuiltinAction { action, ok, .. } => Some((action.clone(), *ok)),
            _ => None,
        })
        .collect();
    assert_eq!(builtin.len(), 4);
    assert_eq!(builtin[0].0, "actor_take_money(-9223372036854775808)");
    assert!(!builtin[0].1, "i64::MIN cannot be negated");
    assert_eq!(builtin[1].0, "actor_add_money(9223372036854775807)");
    assert!(!builtin[1].1, "overflowing add is refused");
    assert!(builtin[2].1 && builtin[3].1, "relation saturation succeeds");
}

#[test]
fn phrase_without_id_is_reported_as_a_warning_diagnostic() {
    let xml = r#"<game_dialogs>
        <dialog id="no_phrase_id">
            <phrase_list>
                <phrase><text>lost</text></phrase>
                <phrase id="0"><text>start</text></phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;
    let db = DialogDb::parse_str(xml, "no_phrase_id.xml");
    assert_eq!(kind_count(&db, DiagnosticKind::MissingPhraseId), 1);
    assert_eq!(db.stats().errors, 0, "missing phrase id is a warning");
    assert!(db.stats().warnings >= 1);
    assert!(!DiagnosticKind::MissingPhraseId.is_error());
    // The rest of the dialog still parses and starts.
    let dialog = db.dialog("no_phrase_id").expect("dialog");
    assert_eq!(dialog.phrases.len(), 1);
    assert_eq!(dialog.phrase("0").map(|p| p.text.as_str()), Some("start"));
    let mut host = ScriptedHost::new();
    let session = DialogSession::start(&db, &mut host, "no_phrase_id").unwrap();
    assert_eq!(session.current_phrase_id(), Some("0"));
}
