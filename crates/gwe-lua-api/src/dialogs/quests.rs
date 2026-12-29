//! One-shot script quests. A versioned record lives in the same Dialogs
//! snapshot as the information flags. No UI state or runtime object handles
//! survive a reload. Only explicit commands and journal requests do work.
use super::*;

pub(super) const PREFIX: &str = "@gwe/quest/1/";

fn key(args: &[ScriptValue], i: usize) -> ScriptResult<&str> {
    let v = str_arg(args, i, "quest key")?;
    if v.is_empty() || v.len() > 128 || v.contains('|') || v.chars().any(char::is_control) {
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
    let mut inner = shared.lock();
    if lookup(&inner.facts, id).is_some() || inner.facts.len() >= MAX_SAVE_DIALOG_LIST {
        return Ok(ScriptValue::Bool(false));
    }
    inner.facts.insert(format!(
        "{PREFIX}{id}|active|{level}|{target}|{kind}|{condition}|{reward}"
    ));
    Ok(ScriptValue::Bool(true))
}

fn fields(record: &str) -> Option<[&str; 7]> {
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
    parts.next().is_none().then_some(values)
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
    let Some([_, "active", level, target, kind, condition, reward]) = fields(&record) else {
        return Ok(ScriptValue::Bool(false));
    };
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
        host.facts.insert(format!(
            "{PREFIX}{id}|{stage}|{level}|{target}|{kind}|{condition}|{reward}"
        ));
        Ok(())
    });
    Ok(ScriptValue::Bool(result.is_ok()))
}

pub(super) fn quest_journal(
    shared: &SharedDialogs,
    _: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let inner = shared.lock();
    let entries = inner
        .facts
        .range(PREFIX.to_owned()..)
        .take_while(|v| v.starts_with(PREFIX))
        .filter_map(|record| {
            let [id, stage, level, target, kind, condition, reward] = fields(record)?;
            let active = stage == "active";
            let ready = active
                && match kind {
                    "info" => inner.infos.contains(condition),
                    "item" => inner.inventory.count(condition) > 0,
                    _ => false,
                };
            Some(table(vec![
                ("id", ScriptValue::Str(id.into())),
                ("stage", ScriptValue::Str(stage.into())),
                ("ready", ScriptValue::Bool(ready)),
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
