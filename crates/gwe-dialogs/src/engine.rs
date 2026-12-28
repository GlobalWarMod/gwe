//! Dialog graph engine: session state, available replies, conditions and
//! actions.
//!
//! # Semantics (mirrors `CPhraseDialog` / `CDialogScriptHelper` in xray-16)
//!
//! * A dialog starts at phrase `"0"`.  Saying phrase `"0"` runs its actions
//!   (info transfer first, then script/built-in actions, as in
//!   `CDialogScriptHelper::Action`), and the outgoing `<next>` links of the
//!   current phrase become the reply options for the actor.
//! * A reply is available when the reply-level condition and all conditions of
//!   the target phrase pass (`has_info` / `dont_has_info` / `<precondition>`
//!   script predicates / inline `{actor_...}` expressions).  Unavailable
//!   replies are still listed and carry the failed conditions in
//!   [`ReplyOption::blocked_by`] so the UI can grey them out.
//! * Selecting a reply that has no further `<next>` links finishes the dialog
//!   ([`FinishReason::NoReplies`]); a phrase whose links all fail their
//!   conditions also finishes the dialog ([`FinishReason::NoAvailableReplies`])
//!   instead of asserting like the engine does (`R_ASSERT2` in debug builds).
//! * `next to="other_dialog"` is not used by GW files; when present it jumps to
//!   another dialog and finishes this session with
//!   [`FinishReason::JumpToDialog`] â€” the caller starts a new session for the
//!   target dialog.
//! * Unknown script predicates fail their condition (`PredicateUnknown`); the
//!   session never panics on missing data.
//! * Cycles in the phrase graph are allowed (GW data contains them); a session
//!   caps the number of said phrases at [`MAX_SESSION_STEPS`] and finishes with
//!   [`FinishReason::StepLimit`] instead of looping forever.

use std::fmt;

use crate::model::{
    BuiltinAction, BuiltinCondition, ConditionExpr, Dialog, DialogAction, DialogCondition,
    DialogDb, Phrase, ScriptCall,
};

/// Maximum number of phrases a single session may say before it is finished
/// with [`FinishReason::StepLimit`] (cycle protection).
pub const MAX_SESSION_STEPS: usize = 512;

/// Host context for a dialog session: the game state the dialogue engine reads
/// and mutates.  All methods have neutral defaults so a host only overrides
/// what it supports.
///
/// The crate does not depend on `gwe-app`, `gwe-items` or `gwe-lua-api`: the
/// application wires its actor/NPC state (money, relation, faction, infos,
/// facts/stats, inventory) and its Lua script bridge into this trait.
pub trait DialogHost {
    /// Whether the actor has the info portion (`has_info` / `give_info`).
    fn has_info(&self, id: &str) -> bool {
        let _ = id;
        false
    }

    /// Enable (`true`, `give_info`) or disable (`false`, `disable_info`) an
    /// info portion.
    fn set_info(&mut self, id: &str, enabled: bool) {
        let _ = (id, enabled);
    }

    /// Actor money (`{actor_has_money(...)}` / `{actor_add_money(...)}`).
    fn money(&self) -> i64 {
        0
    }

    /// NPC relation (goodwill) to the actor (`{actor_relation_ge(...)}`).
    fn relation(&self) -> i32 {
        0
    }

    /// Faction id of the NPC or actor (`{actor_faction_is(...)}`).
    fn faction(&self) -> Option<&str> {
        None
    }

    /// Actor fact / stat flag (`{actor_has_fact(...)}`).
    fn fact(&self, name: &str) -> bool {
        let _ = name;
        false
    }

    /// Number of items of the section in the actor inventory
    /// (`{actor_has_item(section[, count])}`).
    fn item_count(&self, section: &str) -> u32 {
        let _ = section;
        0
    }

    /// Add (`delta > 0`) or remove (`delta < 0`) money; returns `false` when
    /// the change is not possible (e.g. not enough money).
    fn add_money(&mut self, delta: i64) -> bool {
        let _ = delta;
        false
    }

    /// Add items to the actor inventory (`{actor_give_item(...)}`).
    fn give_item(&mut self, section: &str, count: u32) -> bool {
        let _ = (section, count);
        false
    }

    /// Remove items from the actor inventory (`{actor_take_item(...)}`).
    fn take_item(&mut self, section: &str, count: u32) -> bool {
        let _ = (section, count);
        false
    }

    /// Set or clear a fact / stat flag (`{actor_set_fact(...)}`).
    fn set_fact(&mut self, name: &str, value: bool) {
        let _ = (name, value);
    }

    /// Change the NPC relation by `delta` (`{actor_change_relation(...)}`).
    fn change_relation(&mut self, delta: i32) {
        let _ = delta;
    }

    /// Script predicate callback (`<precondition>module.func</precondition>` or
    /// a bare `{=module.func}` condition).
    ///
    /// Returns `Some(true)` / `Some(false)`, or `None` when the function is not
    /// registered in the host â€” the condition then fails with
    /// [`ConditionFailure::PredicateUnknown`].
    fn predicate(&mut self, name: &str, args: &[&str]) -> Option<bool> {
        let _ = (name, args);
        None
    }

    /// Script action callback (`<action>module.func</action>` or a bare
    /// `{=module.func}` action).  Returns `false` when the function is not
    /// registered in the host.
    fn action(&mut self, name: &str, args: &[&str]) -> bool {
        let _ = (name, args);
        false
    }
}

/// Why a reply is not available (or why a dialog is not offered).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionFailure {
    /// `has_info(id)` failed: the actor does not have the info portion.
    MissingInfo(String),
    /// `dont_has_info(id)` failed: the actor already has the info portion.
    PresentInfo(String),
    /// Script predicate returned `false`.
    PredicateFalse(String),
    /// Script predicate is not registered in the host.
    PredicateUnknown(String),
    /// Built-in expression evaluated to `false`.
    ExprFalse(String),
    /// Inline expression name is not recognized by the engine.
    ExprUnknown(String),
    /// The reply points to a phrase id that does not exist in the dialog.
    MissingPhrase(String),
}

impl ConditionFailure {
    /// Short condition label (`has_info:foo`, `predicate:dialogs.foo`, ...).
    pub fn label(&self) -> String {
        match self {
            ConditionFailure::MissingInfo(id) => format!("has_info:{id}"),
            ConditionFailure::PresentInfo(id) => format!("dont_has_info:{id}"),
            ConditionFailure::PredicateFalse(name) => format!("predicate_false:{name}"),
            ConditionFailure::PredicateUnknown(name) => format!("predicate_unknown:{name}"),
            ConditionFailure::ExprFalse(raw) => format!("expr_false:{raw}"),
            ConditionFailure::ExprUnknown(name) => format!("expr_unknown:{name}"),
            ConditionFailure::MissingPhrase(id) => format!("missing_phrase:{id}"),
        }
    }
}

impl fmt::Display for ConditionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConditionFailure::MissingInfo(id) => write!(f, "actor has no info '{id}'"),
            ConditionFailure::PresentInfo(id) => write!(f, "actor already has info '{id}'"),
            ConditionFailure::PredicateFalse(name) => {
                write!(f, "predicate '{name}' returned false")
            }
            ConditionFailure::PredicateUnknown(name) => {
                write!(f, "predicate '{name}' is not registered")
            }
            ConditionFailure::ExprFalse(raw) => write!(f, "expression '{raw}' is false"),
            ConditionFailure::ExprUnknown(name) => {
                write!(f, "expression '{name}' is not recognized")
            }
            ConditionFailure::MissingPhrase(id) => write!(f, "target phrase '{id}' does not exist"),
        }
    }
}

/// Why a dialog session ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishReason {
    /// The last said phrase has no outgoing `<next>` links.
    NoReplies,
    /// The last said phrase has links, but none passed its conditions.
    NoAvailableReplies,
    /// A `next to="dialog"` reply finished this dialog and requests starting
    /// the target dialog.
    JumpToDialog(String),
    /// [`MAX_SESSION_STEPS`] phrases were said (cyclic dialog protection).
    StepLimit,
}

impl fmt::Display for FinishReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FinishReason::NoReplies => write!(f, "no more replies"),
            FinishReason::NoAvailableReplies => write!(f, "no available replies"),
            FinishReason::JumpToDialog(d) => write!(f, "jump to dialog '{d}'"),
            FinishReason::StepLimit => write!(f, "step limit reached"),
        }
    }
}

/// Errors returned by session operations (no operation panics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogError {
    /// Dialog id is not in the database.
    UnknownDialog(String),
    /// The dialog has no static phrase `"0"` (dynamic `init_func` dialogs have
    /// no static graph and must be built by the script layer).
    MissingStartPhrase(String),
    /// Phrase id is not part of the dialog graph.
    MissingPhrase { dialog: String, phrase: String },
    /// Reply index is out of range.
    InvalidReplyIndex { index: usize, count: usize },
    /// Reply exists but its conditions are not satisfied.
    ReplyUnavailable {
        index: usize,
        phrase_id: String,
        blocked_by: Vec<ConditionFailure>,
    },
    /// The session already finished.
    Finished,
}

impl fmt::Display for DialogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DialogError::UnknownDialog(id) => write!(f, "unknown dialog '{id}'"),
            DialogError::MissingStartPhrase(id) => {
                write!(f, "dialog '{id}' has no start phrase '0'")
            }
            DialogError::MissingPhrase { dialog, phrase } => {
                write!(f, "dialog '{dialog}' has no phrase '{phrase}'")
            }
            DialogError::InvalidReplyIndex { index, count } => {
                write!(f, "reply index {index} is out of range (0..{count})")
            }
            DialogError::ReplyUnavailable {
                index,
                phrase_id,
                blocked_by,
            } => {
                let reasons: Vec<String> = blocked_by.iter().map(|b| b.to_string()).collect();
                write!(
                    f,
                    "reply {index} ('{phrase_id}') is not available: {}",
                    reasons.join("; ")
                )
            }
            DialogError::Finished => write!(f, "dialog session already finished"),
        }
    }
}

impl std::error::Error for DialogError {}

/// One entry of the session event log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogEvent {
    /// Session started for a dialog.
    DialogStarted { dialog: String },
    /// A phrase was said (start phrase or a selected reply).
    PhraseSaid {
        dialog: String,
        phrase: String,
        text: String,
    },
    /// An info portion was enabled or disabled by `give_info` / `disable_info`.
    InfoChanged {
        dialog: String,
        phrase: String,
        info: String,
        enabled: bool,
    },
    /// A script action was invoked through the host.
    ScriptAction {
        dialog: String,
        phrase: String,
        name: String,
        ok: bool,
    },
    /// A built-in action (`{actor_add_money(...)}` etc.) was executed.
    BuiltinAction {
        dialog: String,
        phrase: String,
        action: String,
        ok: bool,
    },
    /// A condition failed while listing replies or checking the dialog.
    ConditionFailed {
        dialog: String,
        phrase: String,
        condition: String,
        failure: ConditionFailure,
    },
    /// A `to` reply jumped to another dialog.
    JumpToDialog { from: String, to: String },
    /// Session finished.
    DialogFinished {
        dialog: String,
        reason: FinishReason,
    },
    /// Non-fatal note (unknown action, broken reply link, step limit, ...).
    Diagnostic { dialog: String, message: String },
}

/// Event log of a dialog session (deterministic, no timestamps).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DialogLog {
    events: Vec<DialogEvent>,
}

impl DialogLog {
    /// All events in order.
    pub fn events(&self) -> &[DialogEvent] {
        &self.events
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// Ids of the phrases said so far, in order (including the start phrase).
    pub fn phrases(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|e| match e {
                DialogEvent::PhraseSaid { phrase, .. } => Some(phrase.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Names of the script actions invoked, in order (including failures).
    pub fn actions(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|e| match e {
                DialogEvent::ScriptAction { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Info transfers `(info, enabled)` in order.
    pub fn info_changes(&self) -> Vec<(&str, bool)> {
        self.events
            .iter()
            .filter_map(|e| match e {
                DialogEvent::InfoChanged { info, enabled, .. } => Some((info.as_str(), *enabled)),
                _ => None,
            })
            .collect()
    }

    /// The finish reason recorded in the log, if the session finished.
    pub fn finished(&self) -> Option<&FinishReason> {
        self.events.iter().rev().find_map(|e| match e {
            DialogEvent::DialogFinished { reason, .. } => Some(reason),
            _ => None,
        })
    }

    pub(crate) fn push(&mut self, event: DialogEvent) {
        self.events.push(event);
    }
}

/// A reply option offered in the current phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyOption {
    /// Index for [`DialogSession::select`].
    pub index: usize,
    /// Target phrase id inside the dialog (`""` for a `to` jump).
    pub phrase_id: String,
    /// Target dialog id for a `to` jump.
    pub to_dialog: Option<String>,
    /// Display text: `tdisp` override, else the target phrase `<text>` (a
    /// localization key or literal text; `""` for dummy phrases).
    pub text: String,
    /// Script text callback of the target phrase (`<script_text>`), if any.
    pub script_text: Option<String>,
    /// Target phrase `is_final` flag (dialog finalizer for the UI).
    pub is_final: bool,
    /// True when all conditions pass and the reply can be selected.
    pub available: bool,
    /// Failed conditions (empty when `available`).
    pub blocked_by: Vec<ConditionFailure>,
}

impl ReplyOption {
    /// True when the target phrase has no text and no script text: X-Ray UI
    /// auto-selects such dummy phrases instead of showing them.
    pub fn is_dummy(&self) -> bool {
        self.text.is_empty() && self.script_text.is_none()
    }
}

/// Result of [`DialogSession::select`] / [`DialogSession::select_phrase`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Selected reply index.
    pub index: usize,
    /// Phrase that was said (`""` for a `to` jump).
    pub phrase_id: String,
    /// Text of the said phrase (localization key or literal).
    pub text: String,
    /// Script text callback of the said phrase, if any.
    pub script_text: Option<String>,
    /// Set when the reply jumped to another dialog; the caller should start a
    /// new session for this dialog id.
    pub jump_to: Option<String>,
    /// True when the session finished with this step.
    pub finished: bool,
    /// Finish reason when `finished`.
    pub finish_reason: Option<FinishReason>,
}

/// State of one dialog play-through.
///
/// The session borrows the database; every operation that reads or mutates game
/// state takes the [`DialogHost`] explicitly, so the host is not borrowed for
/// the lifetime of the session.
pub struct DialogSession<'a> {
    db: &'a DialogDb,
    dialog: &'a Dialog,
    dialog_id: String,
    current: Option<String>,
    replies: Vec<ReplyOption>,
    finished: bool,
    finish_reason: Option<FinishReason>,
    steps: usize,
    log: DialogLog,
}

impl<'a> DialogSession<'a> {
    /// Start a dialog: checks that the dialog and its start phrase `"0"` exist,
    /// says phrase `"0"` (running its actions) and lists the reply options.
    ///
    /// Dialog-level preconditions are *not* checked here â€” call
    /// [`DialogDb::dialog_available`] first (the engine's dialog manager checks
    /// them when it collects available dialogs for the NPC).
    pub fn start(
        db: &'a DialogDb,
        host: &mut dyn DialogHost,
        dialog_id: &str,
    ) -> Result<Self, DialogError> {
        let dialog = db
            .dialog(dialog_id)
            .ok_or_else(|| DialogError::UnknownDialog(dialog_id.to_string()))?;
        let start = dialog
            .start_phrase()
            .ok_or_else(|| DialogError::MissingStartPhrase(dialog_id.to_string()))?;
        let mut session = DialogSession {
            db,
            dialog,
            dialog_id: dialog_id.to_string(),
            current: None,
            replies: Vec::new(),
            finished: false,
            finish_reason: None,
            steps: 0,
            log: DialogLog::default(),
        };
        session.log.push(DialogEvent::DialogStarted {
            dialog: session.dialog_id.clone(),
        });
        session.enter_phrase(host, start);
        Ok(session)
    }

    /// Restores a session that is already positioned at `phrase_id` without
    /// saying the phrase again: its actions are **not** re-executed and no
    /// `PhraseSaid` event is logged.
    ///
    /// Hosts that keep dialog state across calls (the Lua bridge, the
    /// application UI) store the plain state of a session (`dialog_id`,
    /// `phrase_id`, `steps`) and rebuild the [`DialogSession`] borrow on every
    /// call with this constructor; the new reply list is evaluated against the
    /// current [`DialogHost`] state. `steps` keeps the
    /// [`MAX_SESSION_STEPS`] cycle protection across resumes.
    pub fn resume(
        db: &'a DialogDb,
        host: &mut dyn DialogHost,
        dialog_id: &str,
        phrase_id: &str,
        steps: usize,
    ) -> Result<Self, DialogError> {
        let dialog = db
            .dialog(dialog_id)
            .ok_or_else(|| DialogError::UnknownDialog(dialog_id.to_string()))?;
        let phrase = dialog
            .phrase(phrase_id)
            .ok_or_else(|| DialogError::MissingPhrase {
                dialog: dialog_id.to_string(),
                phrase: phrase_id.to_string(),
            })?;
        let mut session = DialogSession {
            db,
            dialog,
            dialog_id: dialog_id.to_string(),
            current: Some(phrase.id.clone()),
            replies: Vec::new(),
            finished: false,
            finish_reason: None,
            steps,
            log: DialogLog::default(),
        };
        session.replies = session.compute_replies(phrase, host);
        if !session.replies.is_empty() && !session.replies.iter().any(|r| r.available) {
            session.finish(FinishReason::NoAvailableReplies);
        }
        Ok(session)
    }

    /// Database this session runs on.
    pub fn db(&self) -> &'a DialogDb {
        self.db
    }

    /// Dialog id.
    pub fn dialog_id(&self) -> &str {
        &self.dialog_id
    }

    /// Dialog definition.
    pub fn dialog(&self) -> &'a Dialog {
        self.dialog
    }

    /// Current (last said) phrase id.
    pub fn current_phrase_id(&self) -> Option<&str> {
        self.current.as_deref()
    }

    /// Current (last said) phrase.
    pub fn current_phrase(&self) -> Option<&'a Phrase> {
        let dialog = self.dialog;
        dialog.phrase(self.current.as_deref()?)
    }

    /// Reply options of the current phrase in XML order (unavailable replies
    /// included and marked).
    pub fn replies(&self) -> &[ReplyOption] {
        &self.replies
    }

    /// Reply options that can be selected right now.
    pub fn available_replies(&self) -> impl Iterator<Item = &ReplyOption> {
        self.replies.iter().filter(|r| r.available)
    }

    /// True when the session ended.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Why the session ended.
    pub fn finish_reason(&self) -> Option<&FinishReason> {
        self.finish_reason.as_ref()
    }

    /// Number of phrases said so far (the start phrase counts as 1).
    pub fn steps(&self) -> usize {
        self.steps
    }

    /// Event log of the session.
    pub fn log(&self) -> &DialogLog {
        &self.log
    }

    /// Take the event log out of the session (leaves an empty log).
    pub fn take_log(&mut self) -> DialogLog {
        std::mem::take(&mut self.log)
    }

    /// Re-evaluate the reply conditions of the current phrase against the
    /// current host state (without saying anything).
    pub fn refresh(&mut self, host: &mut dyn DialogHost) {
        if self.finished {
            return;
        }
        let Some(current) = self.current_phrase() else {
            return;
        };
        self.replies = self.compute_replies(current, host);
        if !self.replies.is_empty() && !self.replies.iter().any(|r| r.available) {
            self.finish(FinishReason::NoAvailableReplies);
        }
    }

    /// Select a reply by its index in [`DialogSession::replies`].
    pub fn select(&mut self, host: &mut dyn DialogHost, index: usize) -> Result<Step, DialogError> {
        if self.finished {
            return Err(DialogError::Finished);
        }
        let option = self
            .replies
            .get(index)
            .cloned()
            .ok_or(DialogError::InvalidReplyIndex {
                index,
                count: self.replies.len(),
            })?;
        if !option.available {
            return Err(DialogError::ReplyUnavailable {
                index,
                phrase_id: option.phrase_id.clone(),
                blocked_by: option.blocked_by.clone(),
            });
        }
        if let Some(to) = option.to_dialog.clone() {
            if self.db.dialog(&to).is_none() {
                return Err(DialogError::UnknownDialog(to));
            }
            // A reply-level action of a `to` link runs before the jump, like
            // the action of any other `<next>`.
            if let Some(action) = self.reply_action(index) {
                let actions = [action];
                self.apply_actions(&actions, &to, host);
            }
            self.log.push(DialogEvent::JumpToDialog {
                from: self.dialog_id.clone(),
                to: to.clone(),
            });
            let reason = FinishReason::JumpToDialog(to.clone());
            self.finish(reason.clone());
            return Ok(Step {
                index,
                phrase_id: String::new(),
                text: option.text,
                script_text: None,
                jump_to: Some(to),
                finished: true,
                finish_reason: Some(reason),
            });
        }

        let phrase =
            self.dialog
                .phrase(&option.phrase_id)
                .ok_or_else(|| DialogError::MissingPhrase {
                    dialog: self.dialog_id.clone(),
                    phrase: option.phrase_id.clone(),
                })?;

        // A reply-level action attached to `<next>` itself (not used by GW
        // files): the action of the selected reply (`index` in
        // `phrase.replies`, the same order `compute_replies` keeps), not of
        // the first reply that happens to point at the same phrase.
        if let Some(action) = self.reply_action(index) {
            let actions = [action];
            self.apply_actions(&actions, &option.phrase_id, host);
        }


        self.enter_phrase(host, phrase);
        Ok(Step {
            index,
            phrase_id: phrase.id.clone(),
            text: phrase.text.clone(),
            script_text: phrase.script_text.clone(),
            jump_to: None,
            finished: self.finished,
            finish_reason: self.finish_reason.clone(),
        })
    }

    /// Select an available reply by its target phrase id (or target dialog id
    /// for a `to` reply).
    pub fn select_phrase(
        &mut self,
        host: &mut dyn DialogHost,
        phrase_id: &str,
    ) -> Result<Step, DialogError> {
        if self.finished {
            return Err(DialogError::Finished);
        }
        let index = self
            .replies
            .iter()
            .position(|r| r.phrase_id == phrase_id || r.to_dialog.as_deref() == Some(phrase_id));
        match index {
            Some(i) => self.select(host, i),
            None => Err(DialogError::MissingPhrase {
                dialog: self.dialog_id.clone(),
                phrase: phrase_id.to_string(),
            }),
        }
    }

    /// Reply-level action (`<next><action>`, or an inline `{...}` expression)
    /// of the reply at `index` in the current phrase. `compute_replies` pushes
    /// one [`ReplyOption`] per `phrase.replies` entry in order, so the option
    /// index is also the index of the `<next>` link.
    fn reply_action(&self, index: usize) -> Option<DialogAction> {
        self.current_phrase()
            .and_then(|current| current.replies.get(index))
            .and_then(|reply| reply.action.clone())
    }

    // -----------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------

    fn finish(&mut self, reason: FinishReason) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.log.push(DialogEvent::DialogFinished {
            dialog: self.dialog_id.clone(),
            reason: reason.clone(),
        });
        self.finish_reason = Some(reason);
    }

    fn enter_phrase(&mut self, host: &mut dyn DialogHost, phrase: &'a Phrase) {
        if self.steps >= MAX_SESSION_STEPS {
            self.log.push(DialogEvent::Diagnostic {
                dialog: self.dialog_id.clone(),
                message: format!(
                    "step limit ({MAX_SESSION_STEPS}) reached at phrase '{}', finishing",
                    phrase.id
                ),
            });
            self.finish(FinishReason::StepLimit);
            return;
        }
        self.steps += 1;
        self.current = Some(phrase.id.clone());
        self.log.push(DialogEvent::PhraseSaid {
            dialog: self.dialog_id.clone(),
            phrase: phrase.id.clone(),
            text: phrase.text.clone(),
        });
        self.apply_actions(&phrase.actions, &phrase.id, host);
        self.replies = self.compute_replies(phrase, host);
        if self.replies.is_empty() {
            self.finish(FinishReason::NoReplies);
        } else if !self.replies.iter().any(|r| r.available) {
            self.finish(FinishReason::NoAvailableReplies);
        }
    }

    fn compute_replies(
        &mut self,
        phrase: &'a Phrase,
        host: &mut dyn DialogHost,
    ) -> Vec<ReplyOption> {
        let mut out = Vec::with_capacity(phrase.replies.len());
        for (index, reply) in phrase.replies.iter().enumerate() {
            let mut blocked: Vec<ConditionFailure> = Vec::new();
            if let Some(to) = &reply.to_dialog {
                if let Some(cond) = &reply.cond {
                    let label = format!("{to}");
                    if let Some(f) = self.check_condition(cond, &label, host, &mut blocked) {
                        let _ = f;
                    }
                }
                let text = reply
                    .text
                    .clone()
                    .or_else(|| {
                        self.db
                            .dialog(to)
                            .and_then(|d| d.caption_text())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                out.push(ReplyOption {
                    index,
                    phrase_id: String::new(),
                    to_dialog: Some(to.clone()),
                    text,
                    script_text: None,
                    is_final: false,
                    available: blocked.is_empty(),
                    blocked_by: blocked,
                });
                continue;
            }

            let target = self.dialog.phrase(&reply.next);
            let Some(target) = target else {
                blocked.push(ConditionFailure::MissingPhrase(reply.next.clone()));
                self.log.push(DialogEvent::Diagnostic {
                    dialog: self.dialog_id.clone(),
                    message: format!(
                        "phrase '{}': next '{}' does not exist",
                        phrase.id, reply.next
                    ),
                });
                out.push(ReplyOption {
                    index,
                    phrase_id: reply.next.clone(),
                    to_dialog: None,
                    text: reply.text.clone().unwrap_or_default(),
                    script_text: None,
                    is_final: false,
                    available: false,
                    blocked_by: blocked,
                });
                continue;
            };

            if let Some(cond) = &reply.cond {
                let label = format!("{} -> {}", phrase.id, target.id);
                self.check_condition(cond, &label, host, &mut blocked);
            }
            for cond in &target.conditions {
                self.check_condition(cond, &target.id, host, &mut blocked);
            }
            out.push(ReplyOption {
                index,
                phrase_id: target.id.clone(),
                to_dialog: None,
                text: reply.text.clone().unwrap_or_else(|| target.text.clone()),
                script_text: target.script_text.clone(),
                is_final: target.is_final,
                available: blocked.is_empty(),
                blocked_by: blocked,
            });
        }
        out
    }

    /// Evaluate one condition, logging [`DialogEvent::ConditionFailed`] and
    /// pushing the failure into `out` when it does not pass.
    fn check_condition(
        &mut self,
        cond: &DialogCondition,
        label: &str,
        host: &mut dyn DialogHost,
        out: &mut Vec<ConditionFailure>,
    ) -> Option<ConditionFailure> {
        let failure = evaluate_condition(cond, host);
        if let Some(f) = &failure {
            self.log.push(DialogEvent::ConditionFailed {
                dialog: self.dialog_id.clone(),
                phrase: label.to_string(),
                condition: cond.kind().to_string(),
                failure: f.clone(),
            });
            out.push(f.clone());
        }
        failure
    }

    /// Execute actions in engine order: `give_info`, then `disable_info`, then
    /// script and built-in actions (in XML order within each group).
    fn apply_actions(&mut self, actions: &[DialogAction], phrase: &str, host: &mut dyn DialogHost) {
        let mut give = Vec::new();
        let mut disable = Vec::new();
        let mut rest = Vec::new();
        for action in actions {
            match action {
                DialogAction::GiveInfo(_) => give.push(action),
                DialogAction::DisableInfo(_) => disable.push(action),
                DialogAction::Expr(e) => match &e.builtin {
                    Some(BuiltinAction::GiveInfo(_)) => give.push(action),
                    Some(BuiltinAction::DisableInfo(_)) => disable.push(action),
                    _ => rest.push(action),
                },
                DialogAction::Script(_) => rest.push(action),
            }
        }
        for action in give {
            if let Some(id) = info_id(action) {
                host.set_info(id, true);
                self.log.push(DialogEvent::InfoChanged {
                    dialog: self.dialog_id.clone(),
                    phrase: phrase.to_string(),
                    info: id.to_string(),
                    enabled: true,
                });
            }
        }
        for action in disable {
            if let Some(id) = info_id(action) {
                host.set_info(id, false);
                self.log.push(DialogEvent::InfoChanged {
                    dialog: self.dialog_id.clone(),
                    phrase: phrase.to_string(),
                    info: id.to_string(),
                    enabled: false,
                });
            }
        }
        for action in rest {
            match action {
                DialogAction::Script(call) => {
                    let ok = host.action(&call.name, &[]);
                    self.log.push(DialogEvent::ScriptAction {
                        dialog: self.dialog_id.clone(),
                        phrase: phrase.to_string(),
                        name: call.name.clone(),
                        ok,
                    });
                }
                DialogAction::Expr(expr) => {
                    if let Some(builtin) = expr.builtin.clone() {
                        let (ok, label) = apply_builtin_action(&builtin, host);
                        self.log.push(DialogEvent::BuiltinAction {
                            dialog: self.dialog_id.clone(),
                            phrase: phrase.to_string(),
                            action: label,
                            ok,
                        });
                    } else if matches!(expr.name.as_str(), "actor_take_money" | "actor_add_money" | "actor_take_item" | "actor_give_item") {
                        // A malformed price/quantity is a failed mandatory action.
                        self.log.push(DialogEvent::BuiltinAction {
                            dialog: self.dialog_id.clone(),
                            phrase: phrase.to_string(),
                            action: expr.raw.clone(),
                            ok: false,
                        });
                    } else if expr.is_script() {
                        let name = expr.name.trim_start_matches('=').to_string();
                        let args: Vec<&str> = expr.args.iter().map(String::as_str).collect();
                        let ok = host.action(&name, &args);
                        self.log.push(DialogEvent::ScriptAction {
                            dialog: self.dialog_id.clone(),
                            phrase: phrase.to_string(),
                            name,
                            ok,
                        });
                    } else {
                        self.log.push(DialogEvent::Diagnostic {
                            dialog: self.dialog_id.clone(),
                            message: format!(
                                "phrase '{phrase}': action expression '{}' is not recognized",
                                expr.raw
                            ),
                        });
                    }
                }
                DialogAction::GiveInfo(_) | DialogAction::DisableInfo(_) => {}
            }
        }
    }
}

fn info_id(action: &DialogAction) -> Option<&str> {
    match action {
        DialogAction::GiveInfo(id) | DialogAction::DisableInfo(id) => Some(id.as_str()),
        DialogAction::Expr(e) => match &e.builtin {
            Some(BuiltinAction::GiveInfo(id) | BuiltinAction::DisableInfo(id)) => Some(id.as_str()),
            _ => None,
        },
        DialogAction::Script(_) => None,
    }
}

fn apply_builtin_action(action: &BuiltinAction, host: &mut dyn DialogHost) -> (bool, String) {
    match action {
        BuiltinAction::GiveItem { section, count } => {
            let ok = host.give_item(section, *count);
            (ok, format!("actor_give_item({section},{count})"))
        }
        BuiltinAction::TakeItem { section, count } => {
            let ok = host.take_item(section, *count);
            (ok, format!("actor_take_item({section},{count})"))
        }
        BuiltinAction::AddMoney(delta) => {
            let ok = host.add_money(*delta);
            (ok, format!("actor_add_money({delta})"))
        }
        BuiltinAction::TakeMoney(delta) => {
            // `i64::MIN` has no negated value: refuse instead of panicking on
            // `-delta` in debug builds (and wrapping around in release).
            let ok = match delta.checked_neg() {
                Some(amount) if *delta >= 0 => host.add_money(amount),
                _ => false,
            };
            (ok, format!("actor_take_money({delta})"))
        }
        BuiltinAction::SetFact { name, value } => {
            host.set_fact(name, *value);
            (true, format!("actor_set_fact({name},{value})"))
        }
        BuiltinAction::ChangeRelation(delta) => {
            host.change_relation(*delta);
            (true, format!("actor_change_relation({delta})"))
        }
        BuiltinAction::GiveInfo(id) => {
            host.set_info(id, true);
            (true, format!("actor_give_info({id})"))
        }
        BuiltinAction::DisableInfo(id) => {
            host.set_info(id, false);
            (true, format!("actor_disable_info({id})"))
        }
    }
}

/// Evaluate one condition against the host.  Returns `None` when it passes.
pub fn evaluate_condition(
    cond: &DialogCondition,
    host: &mut dyn DialogHost,
) -> Option<ConditionFailure> {
    match cond {
        DialogCondition::HasInfo(id) => {
            if host.has_info(id) {
                None
            } else {
                Some(ConditionFailure::MissingInfo(id.clone()))
            }
        }
        DialogCondition::DontHasInfo(id) => {
            if host.has_info(id) {
                Some(ConditionFailure::PresentInfo(id.clone()))
            } else {
                None
            }
        }
        DialogCondition::Script(call) => eval_script(call, &[], host),
        DialogCondition::Expr(expr) => eval_expr(expr, host),
    }
}

fn eval_script(
    call: &ScriptCall,
    args: &[String],
    host: &mut dyn DialogHost,
) -> Option<ConditionFailure> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match host.predicate(&call.name, &arg_refs) {
        Some(true) => None,
        Some(false) => Some(ConditionFailure::PredicateFalse(call.name.clone())),
        None => Some(ConditionFailure::PredicateUnknown(call.name.clone())),
    }
}

fn eval_expr(expr: &ConditionExpr, host: &mut dyn DialogHost) -> Option<ConditionFailure> {
    if let Some(builtin) = &expr.builtin {
        let ok = match builtin {
            BuiltinCondition::HasInfo(id) => host.has_info(id),
            BuiltinCondition::HasItem { section, count } => host.item_count(section) >= *count,
            BuiltinCondition::MoneyAtLeast(amount) => host.money() >= *amount,
            BuiltinCondition::RelationAtLeast(value) => host.relation() >= *value,
            BuiltinCondition::FactionIs(faction) => host
                .faction()
                .map(|f| f.eq_ignore_ascii_case(faction))
                .unwrap_or(false),
            BuiltinCondition::HasFact(name) => host.fact(name),
        };
        return if ok {
            None
        } else {
            Some(ConditionFailure::ExprFalse(expr.raw.clone()))
        };
    }
    if expr.is_script() {
        let name = expr.name.trim_start_matches('=');
        let call = ScriptCall::parse(name);
        return eval_script(&call, &expr.args, host);
    }
    Some(ConditionFailure::ExprUnknown(expr.name.clone()))
}

impl DialogDb {
    /// Evaluate the dialog-level conditions (`precondition`, `has_info`,
    /// `dont_has_info`, `cond`) of a dialog.
    ///
    /// Returns `Ok(empty)` when the dialog is available; `Err(UnknownDialog)`
    /// when the dialog is not in the database.  Dynamic `init_func` dialogs have
    /// no static phrases but are still checked the same way.
    pub fn check_dialog(
        &self,
        dialog_id: &str,
        host: &mut dyn DialogHost,
    ) -> Result<Vec<ConditionFailure>, DialogError> {
        let dialog = self
            .dialog(dialog_id)
            .ok_or_else(|| DialogError::UnknownDialog(dialog_id.to_string()))?;
        let mut failures = Vec::new();
        for cond in &dialog.conditions {
            if let Some(f) = evaluate_condition(cond, host) {
                failures.push(f);
            }
        }
        Ok(failures)
    }

    /// True when the dialog exists and all of its dialog-level conditions pass.
    pub fn dialog_available(&self, dialog_id: &str, host: &mut dyn DialogHost) -> bool {
        matches!(self.check_dialog(dialog_id, host), Ok(v) if v.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condition_failures_display() {
        assert_eq!(
            ConditionFailure::MissingInfo("a".into()).to_string(),
            "actor has no info 'a'"
        );
        assert_eq!(
            ConditionFailure::MissingInfo("a".into()).label(),
            "has_info:a"
        );
    }
}
