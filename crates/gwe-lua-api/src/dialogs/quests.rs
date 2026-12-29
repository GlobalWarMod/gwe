//! One-shot quests persisted alongside dialogue information flags.
use super::*;
use gwe_assets::{ltx::LtxDocument, AssetRoot};

pub(super) const PREFIX: &str = "@gwe/quest/1/";

fn key(args: &[ScriptValue], i: usize) -> ScriptResult<&str> {
    let v = str_arg(args, i, "quest key")?;
    if !valid_key(v) {
        return Err(ScriptError::native("invalid quest key"));
    }
    Ok(v)
}

fn lookup<'a>(facts: &'a BTreeSet<String>, id: &str) -> Option<&'a String> {
    let k = format!("{PREFIX}{id}|");
    facts
        .range(k.clone()..)
        .next()
        .filter(|v| v.starts_with(&k))
}

const ACTIVE: &str = "active";

#[derive(Default)]
pub(super) struct QuestTimers {
    now: Option<u128>,
    pending: BTreeSet<(u128, String)>,
}

impl QuestTimers {
    pub(super) fn restore(facts: &BTreeSet<String>) -> Self {
        Self {
            now: None,
            pending: records(facts)
                .filter_map(|record| {
                    let ([_, stage, ..], deadline) = fields(record)?;
                    (stage == ACTIVE).then_some((deadline?, record.clone()))
                })
                .collect(),
        }
    }
}

impl SharedDialogs {
    /// Apply the campaign time from the authoritative world publication.
    /// At the deadline the task expires before it can be turned in.
    pub fn advance_quest_clock(&self, now: Option<u128>) {
        let mut inner = self.lock();
        inner.quest_timers.now = now;
        let Some(now) = now else { return };
        while inner
            .quest_timers
            .pending
            .first()
            .is_some_and(|(due, _)| *due <= now)
        {
            let Some((_, record)) = inner.quest_timers.pending.pop_first() else {
                break;
            };
            if inner.facts.remove(&record) {
                inner.facts.insert(with_stage(&record, "expired"));
            }
        }
    }
}

fn records(facts: &BTreeSet<String>) -> impl Iterator<Item = &String> {
    facts
        .range(PREFIX.to_owned()..)
        .take_while(|v| v.starts_with(PREFIX))
}

fn with_stage(record: &str, stage: &str) -> String {
    let (id, rest) = record.split_once('|').expect("validated quest ID");
    let (_, remaining) = rest.split_once('|').expect("validated quest stage");
    format!("{id}|{stage}|{remaining}")
}

fn duration(args: &[ScriptValue], index: usize) -> ScriptResult<Option<u128>> {
    match args.get(index) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(_) => {
            let ms = index_arg(args, index)?;
            if ms == 0 {
                return Err(ScriptError::native("quest duration must be positive"));
            }
            Ok(Some(ms as u128))
        }
    }
}

fn accept(inner: &mut DialogInner, record: String, id: &str, duration: Option<u128>) -> bool {
    if lookup(&inner.facts, id).is_some() || inner.facts.len() >= MAX_SAVE_DIALOG_LIST {
        return false;
    }
    let record = if let Some(duration) = duration {
        let Some(deadline) = inner
            .quest_timers
            .now
            .and_then(|now| now.checked_add(duration))
        else {
            return false;
        };
        let record = format!("{record}|{deadline}");
        inner
            .quest_timers
            .pending
            .insert((deadline, record.clone()));
        record
    } else {
        record
    };
    inner.facts.insert(record)
}

pub(super) fn quest_accept(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let id = key(args, 0)?;
    let level = key(args, 1)?;
    let target = key(args, 2)?;
    let kind = key(args, 3)?;
    let condition = key(args, 4)?;
    let reward = index_arg(args, 5)?;
    if !matches!(kind, "info" | "item") || reward > i32::MAX as usize {
        return Err(ScriptError::native("invalid quest condition or reward"));
    }
    let duration = duration(args, 6)?;
    let record = format!("{PREFIX}{id}|active|{level}|{target}|{kind}|{condition}|{reward}");
    Ok(ScriptValue::Bool(accept(
        &mut shared.lock(),
        record,
        id,
        duration,
    )))
}

fn fields(record: &str) -> Option<([&str; 7], Option<u128>)> {
    let mut parts = record.strip_prefix(PREFIX)?.split('|');
    let values = [
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    ];
    let deadline = match parts.next() {
        Some(value) => Some(value.parse().ok()?),
        None => None,
    };
    parts.next().is_none().then_some((values, deadline))
}

pub(super) fn quest_finish(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let id = key(args, 0)?;
    let mut inner = shared.lock();
    let Some(record) = lookup(&inner.facts, id).cloned() else {
        return Ok(ScriptValue::Bool(false));
    };
    let Some(([_, ACTIVE, _, _, kind, condition, reward], deadline)) = fields(&record) else {
        return Ok(ScriptValue::Bool(false));
    };
    if deadline.is_some() && inner.quest_timers.now.is_none() {
        return Ok(ScriptValue::Bool(false));
    }
    let pay = matches!(args.get(1), Some(ScriptValue::Bool(true)));
    let stage = if pay { "completed" } else { "cancelled" };
    let result = inner.transact(None, &BTreeMap::new(), |host| {
        if pay {
            let ready = match kind {
                "info" => host.infos.contains(condition),
                "item" => host.take_item(condition, 1),
                _ => false,
            };
            let amount = reward.parse::<u32>().map_err(|_| "invalid quest reward")?;
            if !ready || amount > i32::MAX as u32 || !host.add_money(amount.into()) {
                return Err("quest condition or reward refused".into());
            }
        }
        host.facts.remove(&record);
        host.facts.insert(with_stage(&record, stage));
        Ok(())
    });
    if let Some(deadline) = deadline.filter(|_| result.is_ok()) {
        inner.quest_timers.pending.remove(&(deadline, record));
    }
    Ok(ScriptValue::Bool(result.is_ok()))
}

pub(super) fn quest_journal(
    shared: &SharedDialogs,
    _: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let mut inner = shared.lock();
    catalog(&mut inner);
    let entries = records(&inner.facts)
        .filter_map(|record| {
            let ([id, stage, level, target, kind, condition, reward], deadline) = fields(record)?;
            let active = stage == "active";
            let ready = active
                && (deadline.is_none() || inner.quest_timers.now.is_some())
                && match kind {
                    "info" => inner.infos.contains(condition),
                    "item" => inner.inventory.count(condition) > 0,
                    _ => false,
                };
            let definition = inner.quest_catalog.as_ref()?.section(id);
            let title = definition
                .and_then(|section| section.get("title"))
                .map(|title| ScriptValue::Str(title.into()))
                .unwrap_or(ScriptValue::Nil);
            Some(table(vec![
                ("title", title),
                ("id", ScriptValue::Str(id.into())),
                ("stage", ScriptValue::Str(stage.into())),
                ("ready", ScriptValue::Bool(ready)),
                (
                    "deadline_ms",
                    deadline
                        .map(|ms| ScriptValue::Str(ms.to_string()))
                        .unwrap_or(ScriptValue::Nil),
                ),
                ("reward", ScriptValue::Int(reward.parse().ok()?)),
                (
                    "level",
                    if active {
                        ScriptValue::Str(level.into())
                    } else {
                        ScriptValue::Nil
                    },
                ),
                (
                    "target",
                    if active {
                        ScriptValue::Str(target.into())
                    } else {
                        ScriptValue::Nil
                    },
                ),
            ]))
        })
        .collect();
    Ok(array(entries))
}

fn catalog(inner: &mut DialogInner) -> &LtxDocument {
    inner.quest_catalog.get_or_insert_with(|| {
        let Some(root) = inner
            .root
            .as_ref()
            .and_then(|path| AssetRoot::open(path).ok())
        else {
            return LtxDocument::default();
        };
        match LtxDocument::load(&root, "configs/misc/task_manager.ltx") {
            Ok(document) => {
                for warning in document.warnings() {
                    log::warn!("task_manager.ltx: {warning}");
                }
                for missing in document.missing_includes() {
                    log::warn!("task_manager.ltx: missing include {missing}");
                }
                document
            }
            Err(error) => {
                log::debug!("task_manager.ltx unavailable: {error}");
                LtxDocument::default()
            }
        }
    })
}

pub(super) fn quest_catalog(
    shared: &SharedDialogs,
    _: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let mut inner = shared.lock();
    let mut sections: Vec<_> = catalog(&mut inner).sections().iter().collect();
    sections.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(array(
        sections
            .into_iter()
            .map(|section| {
                let text = |key| {
                    section
                        .get(key)
                        .map(|s| ScriptValue::Str(s.into()))
                        .unwrap_or(ScriptValue::Nil)
                };
                table(vec![
                    ("id", ScriptValue::Str(section.name.clone())),
                    ("title", text("title")),
                    ("descr", text("descr")),
                    ("target", text("target")),
                    ("icon", text("icon")),
                    ("target_functor", text("target_functor")),
                    (
                        "supported",
                        ScriptValue::Bool(legacy_condition(section).is_some()),
                    ),
                ])
            })
            .collect(),
    ))
}

fn valid_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains('|')
        && !value.chars().any(char::is_control)
}

fn legacy_condition(section: &gwe_assets::ltx::LtxSection) -> Option<&str> {
    if !valid_key(&section.name)
        || section.items().iter().any(|(key, _)| {
            !matches!(
                key.to_ascii_lowercase().as_str(),
                "title"
                    | "descr"
                    | "target"
                    | "icon"
                    | "prior"
                    | "storyline"
                    | "dont_send_update_news"
                    | "condlist_0"
            )
        })
    {
        return None;
    }
    let (info, state) = section
        .get("condlist_0")?
        .strip_prefix("{+")?
        .split_once('}')?;
    (state.trim() == "complete"
        && valid_key(info)
        && info
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(info)
}

pub(super) fn quest_accept_catalog(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let id = key(args, 0)?.to_ascii_lowercase();
    let level = key(args, 1)?;
    let target = key(args, 2)?;
    let duration = duration(args, 3)?;
    let mut inner = shared.lock();
    let Some(condition) = catalog(&mut inner).section(&id).and_then(legacy_condition) else {
        return Ok(ScriptValue::Bool(false));
    };
    let record = format!("{PREFIX}{id}|active|{level}|{target}|info|{condition}|0");
    Ok(ScriptValue::Bool(accept(&mut inner, record, &id, duration)))
}
