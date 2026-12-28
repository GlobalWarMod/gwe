//! Data model for X-Ray dialogues: dialogs, phrases, replies, conditions,
//! actions, character links and load statistics.

use std::collections::BTreeMap;
use std::fmt;

/// A reference to a Lua script function from dialog XML (`module.func`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScriptCall {
    /// Full script function name (`"dialogs.break_dialog"`).
    pub name: String,
    /// Module part before the first `.` (`"dialogs"`), or the whole name.
    pub module: String,
    /// Function part after the first `.` (`"break_dialog"`), or empty.
    pub func: String,
}

impl ScriptCall {
    /// Split a raw XML call (`"module.func"`) into module and function parts.
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        match raw.split_once('.') {
            Some((module, func)) => ScriptCall {
                name: raw.to_string(),
                module: module.trim().to_string(),
                func: func.trim().to_string(),
            },
            None => ScriptCall {
                name: raw.to_string(),
                module: raw.to_string(),
                func: String::new(),
            },
        }
    }
}

impl fmt::Display for ScriptCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// Built-in predicate recognized in `{actor_...}` condition expressions.
///
/// None of these appear in the GW dialogue XML (which uses
/// `<precondition>`/`<has_info>`/`<dont_has_info>` only), but the X-Ray mod
/// dialect allows inline `cond`/`condlist` expressions.  Names that are not
/// listed here stay unresolved and are counted in [`DialogStats`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinCondition {
    /// `{actor_has_info(id)}` — actor has the info portion.
    HasInfo(String),
    /// `{actor_has_item(section[, count])}` — actor inventory contains the item.
    HasItem { section: String, count: u32 },
    /// `{actor_has_money(amount)}` — actor has at least `amount` money.
    MoneyAtLeast(i64),
    /// `{actor_relation_ge(value)}` — NPC relation to the actor is `>= value`.
    RelationAtLeast(i32),
    /// `{actor_faction_is(id)}` — NPC belongs to the faction `id`.
    FactionIs(String),
    /// `{actor_has_fact(name)}` — actor fact/stat flag is set.
    HasFact(String),
}

impl BuiltinCondition {
    /// Original expression kind name (`"actor_has_item"`, ...).
    pub fn kind_name(&self) -> &'static str {
        match self {
            BuiltinCondition::HasInfo(_) => "actor_has_info",
            BuiltinCondition::HasItem { .. } => "actor_has_item",
            BuiltinCondition::MoneyAtLeast(_) => "actor_has_money",
            BuiltinCondition::RelationAtLeast(_) => "actor_relation_ge",
            BuiltinCondition::FactionIs(_) => "actor_faction_is",
            BuiltinCondition::HasFact(_) => "actor_has_fact",
        }
    }
}

/// An inline condition expression parsed from `cond` / `condlist` (or a `{...}`
/// token inside `<precondition>` / `<next cond="...">`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConditionExpr {
    /// Original expression text with outer braces stripped and trimmed.
    pub raw: String,
    /// Predicate name (before `(`). A leading `=` marks a script call form.
    pub name: String,
    /// Comma-separated arguments, quotes stripped.
    pub args: Vec<String>,
    /// Built-in meaning when the name is recognized; `None` = unresolved name.
    pub builtin: Option<BuiltinCondition>,
}

impl ConditionExpr {
    /// Parse an inline condition expression.
    ///
    /// Accepts optional outer `{ ... }`, `name(args...)` and `{=module.func}`
    /// tokens. The `{=func}` (no arguments) form is usually turned into
    /// [`DialogCondition::Script`] by [`parse_condition_token`]; when it has
    /// arguments it stays an unresolved expression.
    pub fn parse(raw: &str) -> Self {
        let inner = strip_braces(raw);
        let (name, args) = split_call(inner);
        let builtin = builtin_condition(&name, &args);
        ConditionExpr {
            raw: inner.to_string(),
            name,
            args,
            builtin,
        }
    }

    /// True when this expression calls a script function (`{=module.func}`).
    pub fn is_script(&self) -> bool {
        self.name.starts_with('=')
    }

    /// True when the expression is understood by the engine.
    pub fn is_resolved(&self) -> bool {
        self.builtin.is_some() || (self.is_script() && self.args.is_empty())
    }

    /// Name reported in the unresolved-name statistics.
    pub fn unresolved_name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for ConditionExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Built-in action recognized in `{actor_...}` action expressions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinAction {
    /// `{actor_give_item(section[, count])}`.
    GiveItem { section: String, count: u32 },
    /// `{actor_take_item(section[, count])}`.
    TakeItem { section: String, count: u32 },
    /// `{actor_add_money(delta)}`.
    AddMoney(i64),
    /// `{actor_take_money(delta)}`.
    TakeMoney(i64),
    /// `{actor_give_info(id)}`.
    GiveInfo(String),
    /// `{actor_disable_info(id)}`.
    DisableInfo(String),
    /// `{actor_set_fact(name[, on])}` (default `on = true`).
    SetFact { name: String, value: bool },
    /// `{actor_change_relation(delta)}`.
    ChangeRelation(i32),
}

impl BuiltinAction {
    /// Original expression kind name (`"actor_give_item"`, ...).
    pub fn kind_name(&self) -> &'static str {
        match self {
            BuiltinAction::GiveItem { .. } => "actor_give_item",
            BuiltinAction::TakeItem { .. } => "actor_take_item",
            BuiltinAction::AddMoney(_) => "actor_add_money",
            BuiltinAction::TakeMoney(_) => "actor_take_money",
            BuiltinAction::GiveInfo(_) => "actor_give_info",
            BuiltinAction::DisableInfo(_) => "actor_disable_info",
            BuiltinAction::SetFact { .. } => "actor_set_fact",
            BuiltinAction::ChangeRelation(_) => "actor_change_relation",
        }
    }
}

/// An inline action expression parsed from `{...}`/`action` tokens.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActionExpr {
    /// Original expression text with outer braces stripped and trimmed.
    pub raw: String,
    /// Action name (before `(`); a leading `=` marks a script call form.
    pub name: String,
    /// Comma-separated arguments, quotes stripped.
    pub args: Vec<String>,
    /// Built-in meaning when the name is recognized; `None` = unresolved name.
    pub builtin: Option<BuiltinAction>,
}

impl ActionExpr {
    /// Parse an inline action expression.
    pub fn parse(raw: &str) -> Self {
        let inner = strip_braces(raw);
        let (name, args) = split_call(inner);
        let builtin = if inner.contains('(') && !inner.ends_with(')') {
            None
        } else {
            builtin_action(&name, &args)
        };
        ActionExpr {
            raw: inner.to_string(),
            name,
            args,
            builtin,
        }
    }

    /// True when this expression calls a script function (`{=module.func}`).
    pub fn is_script(&self) -> bool {
        self.name.starts_with('=')
    }

    /// True when the expression is understood by the engine.
    pub fn is_resolved(&self) -> bool {
        self.builtin.is_some() || (self.is_script() && self.args.is_empty())
    }

    /// Name reported in the unresolved-name statistics.
    pub fn unresolved_name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for ActionExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// A condition attached to a dialog, a phrase or a reply.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DialogCondition {
    /// `<has_info>id</has_info>` — actor must have the info portion.
    HasInfo(String),
    /// `<dont_has_info>id</dont_has_info>` — actor must not have the info portion.
    DontHasInfo(String),
    /// `<precondition>module.func</precondition>` (or a bare `{=module.func}`
    /// condition) — script predicate delegated to the host.
    Script(ScriptCall),
    /// Inline expression (`cond` / `condlist` / `{actor_...}`): built-in or
    /// unresolved.
    Expr(ConditionExpr),
}

impl DialogCondition {
    /// True when the condition can be evaluated by the engine without counting
    /// it as an unresolved condition.
    pub fn is_resolved(&self) -> bool {
        match self {
            DialogCondition::HasInfo(_) | DialogCondition::DontHasInfo(_) => true,
            DialogCondition::Script(_) => true,
            DialogCondition::Expr(e) => e.is_resolved(),
        }
    }

    /// Short kind tag used in logs and reports.
    pub fn kind(&self) -> &'static str {
        match self {
            DialogCondition::HasInfo(_) => "has_info",
            DialogCondition::DontHasInfo(_) => "dont_has_info",
            DialogCondition::Script(_) => "precondition",
            DialogCondition::Expr(_) => "expr",
        }
    }
}

/// An action attached to a dialog, a phrase or a reply.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DialogAction {
    /// `<give_info>id</give_info>` — enable the info portion.
    GiveInfo(String),
    /// `<disable_info>id</disable_info>` — disable the info portion.
    DisableInfo(String),
    /// `<action>module.func</action>` (or a bare `{=module.func}` action).
    Script(ScriptCall),
    /// Inline expression (`{actor_...}`): built-in or unresolved.
    Expr(ActionExpr),
}

impl DialogAction {
    /// True when the action can be executed by the engine without counting it
    /// as an unresolved action.
    pub fn is_resolved(&self) -> bool {
        match self {
            DialogAction::GiveInfo(_) | DialogAction::DisableInfo(_) => true,
            DialogAction::Script(_) => true,
            DialogAction::Expr(e) => e.is_resolved(),
        }
    }

    /// Short kind tag used in logs and reports.
    pub fn kind(&self) -> &'static str {
        match self {
            DialogAction::GiveInfo(_) => "give_info",
            DialogAction::DisableInfo(_) => "disable_info",
            DialogAction::Script(_) => "action",
            DialogAction::Expr(_) => "expr",
        }
    }
}

/// One outgoing link of a phrase (`<next>`).
///
/// GW files only use `<next>target_phrase_id</next>`.  The `to`, `tdisp` and
/// `cond`/`action` parts cover the wider X-Ray mod dialect and are not present
/// in the GW data.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Reply {
    /// Target phrase id within the same dialog (empty for a `to` jump).
    pub next: String,
    /// Target dialog id for a cross-dialog jump (`to`).
    pub to_dialog: Option<String>,
    /// Reply text override (`tdisp`).
    pub text: Option<String>,
    /// Inline condition on the link itself (`cond`), if any.
    pub cond: Option<DialogCondition>,
    /// Inline action executed when the reply is selected, if any.
    pub action: Option<DialogAction>,
}

impl Reply {
    /// Target phrase id when the reply stays inside the dialog.
    pub fn target_phrase(&self) -> Option<&str> {
        if self.to_dialog.is_some() || self.next.is_empty() {
            None
        } else {
            Some(self.next.as_str())
        }
    }
}

/// One phrase (graph node) of a dialog.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Phrase {
    /// Phrase id (`"0"` is the start phrase; ids are strings, numeric in GW).
    pub id: String,
    /// Localization key or literal text from `<text>` (`""` for dummy phrases).
    pub text: String,
    /// Script text callback id from `<script_text>` (`dialog_manager.create_bye_phrase`).
    pub script_text: Option<String>,
    /// Sound name from `<snd>` (not present in GW files).
    pub sound: Option<String>,
    /// `<is_final>1</is_final>` — the phrase is a dialog finalizer for the UI.
    pub is_final: bool,
    /// `<goodwill>` — reply ordering weight (default in the engine is -10000).
    pub goodwill: Option<i32>,
    /// Conditions that must hold before the phrase can be said.
    pub conditions: Vec<DialogCondition>,
    /// Actions executed when the phrase is said (infos transfer first, then
    /// script/built-in actions, as in `CDialogScriptHelper::Action`).
    pub actions: Vec<DialogAction>,
    /// Outgoing links (`next`) in XML order.
    pub replies: Vec<Reply>,
}

impl Phrase {
    /// A phrase without text and without a script text callback: X-Ray UI
    /// auto-says dummy phrases instead of showing them as questions.
    pub fn is_dummy(&self) -> bool {
        self.text.is_empty() && self.script_text.is_none()
    }

    /// Ids of the phrases reachable through `<next>` in XML order.
    pub fn next_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.replies.iter().filter_map(|r| r.target_phrase())
    }
}

/// A dialogue definition (`<dialog id="...">`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Dialog {
    /// Dialog id (`<dialog id="...">`).
    pub id: String,
    /// `<dialog priority="...">` attribute (default 0).
    pub priority: i32,
    /// `<caption>` localization key, if any.
    pub caption: Option<String>,
    /// `<init_func>` script that builds a dynamic dialog at runtime; such a
    /// dialog may have no static phrases.
    pub init_func: Option<String>,
    /// Dialog-level conditions (`precondition` / `has_info` / `dont_has_info`).
    pub conditions: Vec<DialogCondition>,
    /// Dialog-level actions (`action` / `give_info` / `disable_info`).
    pub actions: Vec<DialogAction>,
    /// Phrases in XML order.
    pub phrases: Vec<Phrase>,
    /// Source file name (for diagnostics).
    pub source: String,
}

impl Dialog {
    /// Phrase lookup by id.
    pub fn phrase(&self, id: &str) -> Option<&Phrase> {
        self.phrases.iter().find(|p| p.id == id)
    }

    /// The start phrase (`id="0"`).
    pub fn start_phrase(&self) -> Option<&Phrase> {
        self.phrase("0")
    }

    /// True when the dialog has a static start phrase.
    pub fn has_start_phrase(&self) -> bool {
        self.start_phrase().is_some()
    }

    /// True when the dialog has no static phrases and is built by `init_func`
    /// at runtime (e.g. `dm_universal_dialog` or `hello_dialog`).
    pub fn is_dynamic(&self) -> bool {
        self.phrases.is_empty() && self.init_func.is_some()
    }

    /// Caption text as the engine shows it in the topic list: `<caption>` when
    /// present, otherwise the text of phrase `"0"`.
    pub fn caption_text(&self) -> Option<&str> {
        match self.caption.as_deref() {
            Some(c) if !c.is_empty() => Some(c),
            _ => self
                .start_phrase()
                .map(|p| p.text.as_str())
                .filter(|t| !t.is_empty()),
        }
    }
}

/// `character_dialogs*.xml` fragment: the default topic list merged into an NPC
/// profile through `#include "gameplay\\character_dialogs.xml"`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CharacterDialogs {
    /// Source file name.
    pub source: String,
    /// `<start_dialog>` (the default `hello_dialog` in GW fragments).
    pub start_dialog: Option<String>,
    /// `<actor_dialog>` entries in document order.
    pub actor_dialogs: Vec<String>,
}

/// Dialog links of one NPC profile (`<specific_character id="...">` in
/// `character_desc*.xml`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileDialogs {
    /// Profile id (matches the `id` of `<specific_character>`).
    pub id: String,
    /// Source file name.
    pub source: String,
    /// `<start_dialog>` of the profile (own element wins over includes).
    pub start_dialog: Option<String>,
    /// `<actor_dialog>` entries: the profile's own ones followed by the entries
    /// pulled in from `#include`d `character_dialogs*.xml` fragments.
    pub actor_dialogs: Vec<String>,
    /// `#include` directives found inside the profile element.
    pub includes: Vec<String>,
}

impl ProfileDialogs {
    /// Start dialog followed by every actor dialog, in order.
    pub fn all_dialogs(&self) -> impl Iterator<Item = &str> {
        self.start_dialog
            .iter()
            .map(String::as_str)
            .chain(self.actor_dialogs.iter().map(String::as_str))
    }
}

/// Severity class of a [`Diagnostic`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    /// XML syntax or I/O error: the file/section could not be read.
    ParseError,
    /// File could not be read.
    IoError,
    /// `<dialog>` without an `id` attribute (skipped).
    MissingDialogId,
    /// `<phrase>` without an `id` attribute (skipped).
    MissingPhraseId,
    /// Duplicate `<dialog id>` across (or inside) files; the last one wins.
    DuplicateDialogId,
    /// Duplicate `<phrase id>` inside one dialog; the first one wins.
    DuplicatePhraseId,
    /// A static dialog has no phrase `"0"`.
    MissingStartPhrase,
    /// A `<next>` points to a phrase id that is not defined in the dialog.
    MissingPhraseRef,
    /// A `<next>` has neither a target phrase nor a `to` dialog.
    InvalidReply,
    /// The phrase graph contains a cycle (normal in GW data, the engine
    /// deduplicates vertices; reported for information).
    Cycle,
    /// A phrase is not reachable from phrase `"0"` (ignored by the engine).
    UnreachablePhrase,
    /// An inline condition expression name is not recognized.
    UnresolvedCondition,
    /// An inline action expression name is not recognized.
    UnresolvedAction,
    /// Unknown XML element inside a dialog/phrase.
    UnknownTag,
    /// Unknown XML attribute on a dialog/phrase/next element.
    UnknownAttribute,
    /// `character_dialogs` / profile references a dialog id that is not in the
    /// database.
    MissingDialogRef,
}

impl DiagnosticKind {
    /// True for problems that make data unusable, false for informational
    /// warnings (which include normal GW quirks like dialog cycles).
    pub fn is_error(self) -> bool {
        matches!(
            self,
            DiagnosticKind::ParseError
                | DiagnosticKind::IoError
                | DiagnosticKind::MissingDialogId
                | DiagnosticKind::MissingStartPhrase
                | DiagnosticKind::MissingPhraseRef
                | DiagnosticKind::InvalidReply
        )
    }

    /// Stable tag used in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            DiagnosticKind::ParseError => "parse_error",
            DiagnosticKind::IoError => "io_error",
            DiagnosticKind::MissingDialogId => "missing_dialog_id",
            DiagnosticKind::MissingPhraseId => "missing_phrase_id",
            DiagnosticKind::DuplicateDialogId => "duplicate_dialog_id",
            DiagnosticKind::DuplicatePhraseId => "duplicate_phrase_id",
            DiagnosticKind::MissingStartPhrase => "missing_start_phrase",
            DiagnosticKind::MissingPhraseRef => "missing_phrase_ref",
            DiagnosticKind::InvalidReply => "invalid_reply",
            DiagnosticKind::Cycle => "cycle",
            DiagnosticKind::UnreachablePhrase => "unreachable_phrase",
            DiagnosticKind::UnresolvedCondition => "unresolved_condition",
            DiagnosticKind::UnresolvedAction => "unresolved_action",
            DiagnosticKind::UnknownTag => "unknown_tag",
            DiagnosticKind::UnknownAttribute => "unknown_attribute",
            DiagnosticKind::MissingDialogRef => "missing_dialog_ref",
        }
    }
}

/// One load/validation diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Severity class.
    pub kind: DiagnosticKind,
    /// File name the diagnostic belongs to (or the source label).
    pub source: String,
    /// Human-readable description.
    pub message: String,
}

impl Diagnostic {
    /// True for error-class diagnostics.
    pub fn is_error(&self) -> bool {
        self.kind.is_error()
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}]{} {}: {}",
            self.kind.as_str(),
            if self.kind.is_error() { "!" } else { "" },
            self.source,
            self.message
        )
    }
}

/// Coverage counters for a loaded [`DialogDb`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DialogStats {
    /// Event/coverage report: dialogue XML files parsed.
    pub dialog_files: usize,
    /// Files that could not be read or parsed.
    pub failed_files: usize,
    /// `character_dialogs*.xml` fragments parsed.
    pub character_files: usize,
    /// `character_desc*.xml` profile files parsed.
    pub profile_files: usize,
    /// Dialogs in the database.
    pub dialogs: usize,
    /// Dialogs built at runtime by `init_func` (no static phrase graph).
    pub dynamic_dialogs: usize,
    /// Dialogs with a static phrase graph.
    pub static_dialogs: usize,
    /// Phrases across all dialogs.
    pub phrases: usize,
    /// Phrases with neither text nor script text (dummy lines).
    pub dummy_phrases: usize,
    /// `next` links across all phrases.
    pub replies: usize,
    /// Conditions of all kinds (dialog + phrase + reply).
    pub conditions: usize,
    /// Actions of all kinds (dialog + phrase + reply).
    pub actions: usize,
    /// Recognized built-in conditions (`has_info` / `dont_has_info`).
    pub info_conditions: usize,
    /// Script predicate conditions (`precondition`).
    pub script_conditions: usize,
    /// Inline condition expressions (`cond` / `condlist`), all.
    pub expr_conditions: usize,
    /// Inline condition expressions recognized as built-ins.
    pub resolved_expr_conditions: usize,
    /// Conditions that could not be recognized.
    pub unresolved_conditions: usize,
    /// Recognized built-in actions (`give_info` / `disable_info`).
    pub info_actions: usize,
    /// Script actions (`action`).
    pub script_actions: usize,
    /// Inline action expressions, all.
    pub expr_actions: usize,
    /// Inline action expressions recognized as built-ins.
    pub resolved_expr_actions: usize,
    /// Actions that could not be recognized.
    pub unresolved_actions: usize,
    /// `<init_func>` entries.
    pub init_funcs: usize,
    /// Unresolved condition names and their frequencies.
    pub unresolved_condition_names: BTreeMap<String, usize>,
    /// Unresolved action names and their frequencies.
    pub unresolved_action_names: BTreeMap<String, usize>,
    /// Script predicate names and their frequencies (all recognized as host
    /// callbacks; listed for the coverage report).
    pub script_condition_names: BTreeMap<String, usize>,
    /// Script action names and their frequencies.
    pub script_action_names: BTreeMap<String, usize>,
    /// Duplicate `<dialog id>` occurrences.
    pub duplicate_dialog_ids: usize,
    /// Dialogs without a static phrase `"0"`.
    pub missing_start_phrases: usize,
    /// `<next>` links to a missing phrase.
    pub missing_phrase_refs: usize,
    /// `<next>` entries without any target.
    pub invalid_replies: usize,
    /// Dialogs whose phrase graph contains a cycle.
    pub cycle_dialogs: usize,
    /// Phrases unreachable from phrase `"0"`.
    pub unreachable_phrases: usize,
    /// Unknown XML elements inside dialogs/phrases and their frequencies.
    pub unknown_tags: BTreeMap<String, usize>,
    /// Unknown XML attributes and their frequencies.
    pub unknown_attributes: BTreeMap<String, usize>,
    /// Number of `character_dialogs*.xml` fragments.
    pub character_dialogs: usize,
    /// Number of NPC profiles with dialog links.
    pub profiles: usize,
    /// Profile/fragment references to dialogs missing from the database.
    pub missing_dialog_refs: usize,
    /// Error-class diagnostics.
    pub errors: usize,
    /// Warning-class diagnostics.
    pub warnings: usize,
}

impl DialogStats {
    /// Total recognized conditions (`has_info`/`dont_has_info` + script
    /// predicates + recognized inline expressions).
    pub fn recognized_conditions(&self) -> usize {
        self.info_conditions + self.script_conditions + self.resolved_expr_conditions
    }

    /// Total recognized actions (`give_info`/`disable_info` + script actions +
    /// recognized inline expressions).
    pub fn recognized_actions(&self) -> usize {
        self.info_actions + self.script_actions + self.resolved_expr_actions
    }
}

/// The dialogue database: parsed dialogs, character links and diagnostics.
#[derive(Clone, Debug, Default)]
pub struct DialogDb {
    pub(crate) dialogs: BTreeMap<String, Dialog>,
    pub(crate) character_dialogs: Vec<CharacterDialogs>,
    pub(crate) profiles: BTreeMap<String, ProfileDialogs>,
    pub(crate) stats: DialogStats,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

/// Helper: strip optional outer `{ ... }` and whitespace.
pub(crate) fn strip_braces(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        inner.trim()
    } else {
        t
    }
}

/// Helper: split `name(arg1, arg2)` into `(name, args)`.
pub(crate) fn split_call(inner: &str) -> (String, Vec<String>) {
    let inner = inner.trim();
    if let Some(open) = inner.find('(') {
        if let Some(close) = inner.rfind(')') {
            if close > open {
                let name = inner[..open].trim().to_string();
                let args_src = &inner[open + 1..close];
                let args = args_src
                    .split(',')
                    .map(|a| {
                        a.trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                            .trim()
                            .to_string()
                    })
                    .filter(|_| !args_src.trim().is_empty())
                    .collect();
                return (name, args);
            }
        }
    }
    (inner.to_string(), Vec::new())
}

fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse::<u32>().ok()
}

fn parse_i64(s: &str) -> Option<i64> {
    s.trim().parse::<i64>().ok()
}

fn item_count(args: &[String]) -> Option<u32> {
    match args {
        [_] => Some(1),
        [_, value] => parse_u32(value).filter(|n| *n > 0),
        _ => None,
    }
}

fn builtin_condition(name: &str, args: &[String]) -> Option<BuiltinCondition> {
    match name {
        "actor_has_info" => args.first().map(|a| BuiltinCondition::HasInfo(a.clone())),
        "actor_has_item" => {
            let section = args.first().filter(|s| !s.is_empty())?.clone();
            let count = item_count(args)?;
            Some(BuiltinCondition::HasItem { section, count })
        }
        "actor_has_money" => args
            .first()
            .and_then(|a| parse_i64(a))
            .map(BuiltinCondition::MoneyAtLeast),
        "actor_relation_ge" => args
            .first()
            .and_then(|a| a.trim().parse::<i32>().ok())
            .map(BuiltinCondition::RelationAtLeast),
        "actor_faction_is" => args.first().map(|a| BuiltinCondition::FactionIs(a.clone())),
        "actor_has_fact" => args.first().map(|a| BuiltinCondition::HasFact(a.clone())),
        _ => None,
    }
}

fn builtin_action(name: &str, args: &[String]) -> Option<BuiltinAction> {
    match name {
        "actor_give_item" => {
            let section = args.first().filter(|s| !s.is_empty())?.clone();
            let count = item_count(args)?;
            Some(BuiltinAction::GiveItem { section, count })
        }
        "actor_take_item" => {
            let section = args.first().filter(|s| !s.is_empty())?.clone();
            let count = item_count(args)?;
            Some(BuiltinAction::TakeItem { section, count })
        }
        "actor_add_money" if args.len() == 1 => args
            .first()
            .and_then(|a| parse_i64(a))
            .map(BuiltinAction::AddMoney),
        "actor_take_money" if args.len() == 1 => parse_i64(&args[0])
            .filter(|value| *value >= 0)
            .map(BuiltinAction::TakeMoney),
        "actor_give_info" => args.first().map(|a| BuiltinAction::GiveInfo(a.clone())),
        "actor_disable_info" => args.first().map(|a| BuiltinAction::DisableInfo(a.clone())),
        "actor_set_fact" => {
            let name = args.first().filter(|s| !s.is_empty())?.clone();
            let value = args
                .get(1)
                .map(|v| {
                    let l = v.trim().to_ascii_lowercase();
                    !(l == "0" || l == "false" || l == "off" || l == "no")
                })
                .unwrap_or(true);
            Some(BuiltinAction::SetFact { name, value })
        }
        "actor_change_relation" => args
            .first()
            .and_then(|a| a.trim().parse::<i32>().ok())
            .map(BuiltinAction::ChangeRelation),
        _ => None,
    }
}

/// Parse a raw condition token from XML (`<precondition>`, `cond`-style text):
/// a bare `{=module.func}` becomes [`DialogCondition::Script`], everything
/// that looks like an expression or braces becomes [`DialogCondition::Expr`],
/// and any other text is a script predicate call as well.
pub(crate) fn parse_condition_token(raw: &str) -> Option<DialogCondition> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(inner) = t.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let inner = inner.trim();
        if let Some(func) = inner.strip_prefix('=') {
            let (name, args) = split_call(func);
            if args.is_empty() && !name.contains(char::is_whitespace) && !name.is_empty() {
                return Some(DialogCondition::Script(ScriptCall::parse(&name)));
            }
        }
        return Some(DialogCondition::Expr(ConditionExpr::parse(inner)));
    }
    if t.contains('(') {
        return Some(DialogCondition::Expr(ConditionExpr::parse(t)));
    }
    Some(DialogCondition::Script(ScriptCall::parse(t)))
}

/// Parse a raw action token from XML (`<action>` or `{...}` expression).
pub(crate) fn parse_action_token(raw: &str) -> Option<DialogAction> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(inner) = t.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let inner = inner.trim();
        if let Some(func) = inner.strip_prefix('=') {
            let (name, args) = split_call(func);
            if args.is_empty() && !name.contains(char::is_whitespace) && !name.is_empty() {
                return Some(DialogAction::Script(ScriptCall::parse(&name)));
            }
        }
        return Some(DialogAction::Expr(ActionExpr::parse(inner)));
    }
    if t.contains('(') {
        return Some(DialogAction::Expr(ActionExpr::parse(t)));
    }
    Some(DialogAction::Script(ScriptCall::parse(t)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_call_split() {
        let c = ScriptCall::parse(" dialogs.break_dialog ");
        assert_eq!(c.name, "dialogs.break_dialog");
        assert_eq!(c.module, "dialogs");
        assert_eq!(c.func, "break_dialog");
        let c = ScriptCall::parse("bare");
        assert_eq!(c.module, "bare");
        assert_eq!(c.func, "");
    }

    #[test]
    fn expression_parsing() {
        let e = ConditionExpr::parse("{actor_has_item(wpn_pm)}");
        assert_eq!(e.name, "actor_has_item");
        assert_eq!(e.args, vec!["wpn_pm"]);
        assert_eq!(
            e.builtin,
            Some(BuiltinCondition::HasItem {
                section: "wpn_pm".to_string(),
                count: 1
            })
        );
        assert!(e.is_resolved());

        let e = ConditionExpr::parse("actor_has_money(500)");
        assert_eq!(e.builtin, Some(BuiltinCondition::MoneyAtLeast(500)));

        let e = ConditionExpr::parse("{actor_mystery_flag}");
        assert_eq!(e.name, "actor_mystery_flag");
        assert!(!e.is_resolved());
        assert_eq!(e.unresolved_name(), "actor_mystery_flag");

        let e = ConditionExpr::parse("{=dialogs.foo}");
        assert!(e.is_script());
        assert!(e.is_resolved());
        let e = ConditionExpr::parse("{=dialogs.foo(1)}");
        assert!(e.is_script());
        assert!(!e.is_resolved());
    }

    #[test]
    fn token_parsing() {
        assert_eq!(
            parse_condition_token("dialogs.break_dialog"),
            Some(DialogCondition::Script(ScriptCall::parse(
                "dialogs.break_dialog"
            )))
        );
        assert_eq!(
            parse_condition_token("{=dialogs.foo}"),
            Some(DialogCondition::Script(ScriptCall::parse("dialogs.foo")))
        );
        assert!(matches!(
            parse_condition_token("{actor_unknown}"),
            Some(DialogCondition::Expr(_))
        ));
        assert!(parse_condition_token("  ").is_none());
        assert_eq!(
            parse_action_token("dialogs.rescue_hostage"),
            Some(DialogAction::Script(ScriptCall::parse(
                "dialogs.rescue_hostage"
            )))
        );
        let a = ActionExpr::parse("{actor_add_money(100)}");
        assert_eq!(a.builtin, Some(BuiltinAction::AddMoney(100)));
        let a = ActionExpr::parse("{actor_set_fact(done, 0)}");
        assert_eq!(
            a.builtin,
            Some(BuiltinAction::SetFact {
                name: "done".to_string(),
                value: false
            })
        );
    }
}
