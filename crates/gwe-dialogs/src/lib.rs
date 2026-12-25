//! Wave 19 (D24): X-Ray dialogue graphs (`dialogs*.xml`,
//! `character_dialogs*.xml`).
//!
//! `gwe-dialogs` is the data + engine layer for the X-Ray dialogue system:
//!
//! * **Parser** ([`DialogDb`]) — reads the GW dialogue XML files listed in
//!   `[dialogs] files` of `configs/system.ltx` (or a directory), the
//!   `character_dialogs*.xml` fragments and the `character_desc*.xml` NPC
//!   profiles, building [`Dialog`] / [`Phrase`] / [`Reply`] graphs with typed
//!   [`DialogCondition`] and [`DialogAction`] entries, character links
//!   ([`CharacterDialogs`], [`ProfileDialogs`]), validation diagnostics
//!   ([`Diagnostic`]) and coverage counters ([`DialogStats`],
//!   [`DialogDb::report`]).  Loading never panics: unreadable files and
//!   malformed XML are reported as diagnostics.
//! * **Engine** ([`DialogSession`]) — plays one dialogue graph: current phrase,
//!   reply options with availability and failed conditions, selection,
//!   `to`-jumps, finishing, action execution and a deterministic event log
//!   ([`DialogLog`]).  Game state is abstracted by the [`DialogHost`] trait, so
//!   the crate has no dependency on `gwe-app`, `gwe-items` or `gwe-lua-api`;
//!   [`ScriptedHost`] is the in-memory host used by tests and a reference for
//!   the application/Lua bridge.
//!
//! # XML format (real GW data)
//!
//! The real files use a small subset of the X-Ray XML dialect (see the crate
//! tests for the exact tag/attribute frequencies):
//!
//! * `<game_dialogs>` → `<dialog id="..." [priority="..."]>` with
//!   `<precondition>`, `<has_info>`, `<dont_has_info>`, `<action>`,
//!   `<init_func>`, `<caption>`, `<phrase_list>`;
//! * `<phrase id="...">` with `<text>` (localization key or empty for dummy
//!   lines), `<script_text>`, `<next>`, `<is_final>`, `<goodwill>`, `<snd>`,
//!   and the same condition/action tags;
//! * `<next>` holds the target phrase id.  `cond`, `condlist`, `tdisp`, `to`,
//!   `{=func}` / `{actor_...}` expressions and cross-dialog jumps are accepted
//!   for the wider X-Ray mod dialect, but do not occur in the GW files.
//!
//! # Example
//!
//! ```
//! use gwe_dialogs::{DialogDb, DialogSession, ScriptedHost};
//!
//! let db = DialogDb::parse_str(
//!     r#"<game_dialogs>
//!         <dialog id="trader_hello">
//!             <precondition>xr_conditions.same_faction</precondition>
//!             <phrase_list>
//!                 <phrase id="0"><text>trader_hello_0</text><next>1</next><next>2</next></phrase>
//!                 <phrase id="1">
//!                     <has_info>met_trader</has_info>
//!                     <text>trader_hello_1</text>
//!                     <give_info>asked_trade</give_info>
//!                     <action>dialogs.open_trade</action>
//!                 </phrase>
//!                 <phrase id="2"><text>trader_hello_2</text></phrase>
//!             </phrase_list>
//!         </dialog>
//!     </game_dialogs>"#,
//!     "synthetic.xml",
//! );
//! assert!(db.stats().errors == 0);
//!
//! let mut host = ScriptedHost::new()
//!     .with_predicate("xr_conditions.same_faction", true)
//!     .with_info("met_trader")
//!     .with_action("dialogs.open_trade");
//! assert!(db.dialog_available("trader_hello", &mut host));
//!
//! let mut session = DialogSession::start(&db, &mut host, "trader_hello").unwrap();
//! assert_eq!(session.replies().len(), 2);
//! assert!(session.replies().iter().all(|r| r.available));
//! session.select(&mut host, 0).unwrap();
//! assert!(session.is_finished());
//! assert!(host.has_info_now("asked_trade"));
//! assert_eq!(host.executed_actions(), ["dialogs.open_trade".to_string()]);
//! ```

#![forbid(unsafe_code)]

pub mod encoding;
pub mod engine;
pub mod host;
pub mod model;
pub mod parse;
pub mod registry;
pub mod xml;

pub use registry::{dialog_value, info_value, DialogRegistries, InfoPortionDef};
pub use encoding::{decode_bytes, decode_cp1251, Encoding};
pub use engine::{
    evaluate_condition, ConditionFailure, DialogError, DialogEvent, DialogHost, DialogLog,
    DialogSession, FinishReason, ReplyOption, Step, MAX_SESSION_STEPS,
};
pub use host::ScriptedHost;
pub use model::{
    ActionExpr, BuiltinAction, BuiltinCondition, CharacterDialogs, ConditionExpr, Diagnostic,
    DiagnosticKind, Dialog, DialogAction, DialogCondition, DialogDb, DialogStats, Phrase,
    ProfileDialogs, Reply, ScriptCall,
};
pub use xml::{XmlDocument, XmlNode};
