//! One-shot quests persisted alongside dialogue information flags.
pub(super) mod dynamic;
pub(super) mod live;
pub(super) mod stash;
pub(super) mod offer;
use super::legacy_quests::{Definition, Outcome};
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

fn matching_records<'a>(facts: &'a BTreeSet<String>, id: &str) -> impl Iterator<Item = &'a String> {
    let k = format!("{PREFIX}{id}|");
    facts
        .range(k.clone()..)
        .take_while(move |v| v.starts_with(&k))
}

const ACTIVE: &str = "active";

#[derive(Default)]
pub(super) struct QuestTimers {
    pub(super) now: Option<u128>,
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
            let Some(([id, ACTIVE, _, _, kind, _, _], _)) = fields(&record) else {
                continue;
            };
            if !inner.facts.contains(&record) || matching_records(&inner.facts, id).nth(1).is_some() {
                continue;
            }
            if kind == "catalog" {
                catalog(&mut inner);
                let effects = inner
                    .quest_definitions
                    .get(id)
                    .map(|def| def.fail.clone())
                    .unwrap_or_default();
                if let Err(error) = inner.transact(None, &BTreeMap::new(), |host| {
                    effects.apply(host)?;
                    host.facts.remove(&record);
                    host.facts.insert(with_stage(&record, "expired"));
                    Ok(())
                }) {
                    log::warn!("quest {id}: expiry effects refused: {error}");
                    inner.facts.remove(&record);
                    inner.facts.insert(with_stage(&record, "expired"));
                }
            } else {
                inner.facts.remove(&record);
                inner.facts.insert(with_stage(&record, "expired"));
            }
        }
    }
}

fn records(facts: &BTreeSet<String>) -> impl Iterator<Item = &String> {
    facts
        .range::<str,_>((std::ops::Bound::Included(PREFIX),std::ops::Bound::Unbounded))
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

fn accept(
    inner: &mut DialogInner,
    record: String,
    id: &str,
    duration: Option<u128>,
    definition: Option<&Definition>,
) -> bool {
    if matching_records(&inner.facts, id).next().is_some()
        || inner.facts.len() >= MAX_SAVE_DIALOG_LIST
    {
        return false;
    }
    let deadline = if let Some(duration) = duration {
        let Some(deadline) = inner
            .quest_timers
            .now
            .and_then(|now| now.checked_add(duration))
        else {
            return false;
        };
        Some(deadline)
    } else {
        None
    };
    let record = match deadline {
        Some(deadline) => format!("{record}|{deadline}"),
        None => record,
    };
    let result = inner.transact(None, &BTreeMap::new(), |host| {
        if let Some(definition) = definition {
            definition.init.apply(host)?;
        }
        host.facts.insert(record.clone());
        Ok(())
    });
    if result.is_err() {
        return false;
    }
    if let Some(deadline) = deadline {
        inner.quest_timers.pending.insert((deadline, record));
    }
    true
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
        None,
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

fn settle(host: &mut HostState<'_>, kind: &str, condition: &str, reward: &str) -> Result<(), String> {
    let ready = match kind {
        "info" => host.infos.contains(condition),
        "item" => host.take_item(condition, 1),
        _ => false,
    };
    let amount = reward.parse::<u32>().map_err(|_| "invalid quest reward")?;
    if !ready || amount > i32::MAX as u32 || !host.add_money(amount.into()) {
        return Err("quest condition or reward refused".into());
    }
    Ok(())
}

pub(super) fn quest_finish(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let id_arg = key(args, 0)?;
    let mut inner = shared.lock();
    let canonical = id_arg.to_ascii_lowercase();
    let mut matches = matching_records(&inner.facts, id_arg);
    let mut record = matches.next();
    if record.is_none() && canonical != id_arg {
        matches = matching_records(&inner.facts, &canonical);
        record = matches.next().filter(|record| {
            fields(record).is_some_and(|([_, _, _, _, kind, _, _], _)| kind == "catalog")
        });
    }
    // A save can contain both an active and a terminal record for the same ID.
    // Refuse to apply effects when we cannot identify a single current stage.
    let Some(record) = record.filter(|_| matches.next().is_none()).cloned() else {
        return Ok(ScriptValue::Bool(false));
    };
    drop(matches);
    let Some(([id, ACTIVE, _, _, kind, condition, reward], deadline)) = fields(&record) else {
        return Ok(ScriptValue::Bool(false));
    };
    if deadline.is_some_and(|due| inner.quest_timers.now.is_none_or(|now| now >= due)) {
        return Ok(ScriptValue::Bool(false));
    }
    let pay = matches!(args.get(1), Some(ScriptValue::Bool(true)));
    if matches!(kind, "gw_fetch" | "gw_bounty") {
        if pay {return Ok(ScriptValue::Bool(false));}
        let now = inner.quest_timers.now;
        let secs=catalog(&mut inner).get(id,"repeat_timeout").and_then(|v|v.parse::<u64>().ok()).unwrap_or(86400);
        live::finish(&mut inner.facts, &record, "cancelled", now.map(|v|v.saturating_add(u128::from(secs)*1000)));
        return Ok(ScriptValue::Bool(true));
    }
    let definition = if kind == "catalog" {
        catalog(&mut inner);
        let Some(definition) = inner.quest_definitions.get(id).cloned() else {
            return Ok(ScriptValue::Bool(false));
        };
        Some(definition)
    } else {
        None
    };
    let stage = if pay { "completed" } else { "cancelled" };
    let result = inner.transact(None, &BTreeMap::new(), |host| {
        let stage = if let Some(definition) = definition {
            let (stage, effects, rewards) = if pay {
                let (outcome, branch_effects) = definition
                    .matching(host.infos, host.inventory)
                    .ok_or("quest condition refused")?;
                let (stage, effects) = match outcome {
                    Outcome::Complete => ("completed", &definition.complete),
                    Outcome::Fail => ("failed", &definition.fail),
                    Outcome::Reverse => ("reversed", &definition.reverse),
                };
                for effect in branch_effects {
                    effect.apply(host)?;
                }
                (stage, effects, outcome == Outcome::Complete)
            } else {
                ("cancelled", &definition.cancel, false)
            };
            effects.apply(host)?;
            if rewards {
                for effect in &definition.rewards {
                    effect.apply(host)?;
                }
            }
            stage
        } else if pay {
            settle(host, kind, condition, reward)?;
            stage
        } else {
            stage
        };
        host.facts.remove(&record);
        host.facts.insert(with_stage(&record, stage));
        Ok(())
    });
    if let Some(deadline) = deadline.filter(|_| result.is_ok()) {
        inner.quest_timers.pending.remove(&(deadline, record));
    }
    Ok(ScriptValue::Bool(result.is_ok()))
}

/// Current journal entry projected from the saved quest and live player facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestJournalEntry {
    pub id: String,
    pub stage: String,
    pub ready: bool,
    pub deadline_ms: Option<u128>,
    pub reward: i64,
    pub level: Option<String>,
    pub target: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
}

impl SharedDialogs {
    /// Returns the same projection as the Lua journal. A level filter selects
    /// active markers on that level.
    pub fn quest_journal(&self, level_filter: Option<&str>) -> Vec<QuestJournalEntry> {
        self.project_journal(level_filter, |entry, _| entry)
    }

    fn project_journal<T>(
        &self,
        level_filter: Option<&str>,
        project_entry: impl Fn(QuestJournalEntry, Option<&str>) -> T,
    ) -> Vec<T> {
        let mut inner = self.lock();
        if records(&inner.facts).next().is_none() {
            return Vec::new();
        }
        catalog(&mut inner);
        records(&inner.facts)
            .filter_map(|record| {
                let ([id, stage, level, target, kind, condition, reward], deadline) = fields(record)?;
                let active = stage == ACTIVE;
                if level_filter.is_some_and(|filter| !active || filter != level) {
                    return None;
                }
                let ready = active
                    && matching_records(&inner.facts, id).nth(1).is_none()
                    && (deadline.is_none() || inner.quest_timers.now.is_some())
                    && match kind {
                        "info" => inner.infos.contains(condition),
                        "gw_bounty" => condition.ends_with(":done"),
                        "gw_fetch" => live::requirement(condition)
                            .is_some_and(|(section, count)| inner.inventory.count(section) >= count),
                        "item" => inner.inventory.count(condition) > 0,
                        "catalog" => inner
                            .quest_definitions
                            .get(id)
                            .and_then(|def| def.matching(&inner.infos, &inner.inventory))
                            .is_some_and(|(outcome, _)| outcome == Outcome::Complete),
                        _ => false,
                    };
                let section = inner.quest_catalog.as_ref()?.section(id);
                let definition = inner
                    .quest_definitions
                    .get(id)
                    .filter(|_| kind == "catalog");
                let project = |name| definition?.project(name, &inner.infos, &inner.inventory);
                let giver = matches!(kind, "gw_fetch" | "gw_bounty").then_some(target);
                let target = if kind=="gw_bounty" && !ready { Some(condition) } else if kind == "catalog"
                    && (condition == "auto_target"
                        || (condition == "-"
                            && section.and_then(|section| section.get("target")) == Some(target)))
                {
                    project("target")
                } else {
                    Some(target)
                };
                if level_filter.is_some() && target.is_none() {
                    return None;
                }
                let text = |name| {
                    let value = if definition.is_some() && matches!(name, "title" | "descr") {
                        project(name)
                    } else {
                        section.and_then(|section| section.get(name))
                    };
                    value.map(str::to_owned)
                };
                Some(project_entry(QuestJournalEntry {
                    id: id.into(),
                    stage: stage.into(),
                    ready,
                    deadline_ms: deadline.filter(|_|active),
                    reward: reward.parse().ok()?,
                    level: active.then(|| level.into()),
                    target: target.filter(|_| active).map(str::to_owned),
                    title: text("title"),
                    description: text("descr"),
                    icon: text("icon"),
                }, giver))
            })
            .collect()
    }
}

pub(super) fn quest_journal(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let level_filter = match args.first() {
        Some(ScriptValue::Nil) | None => None,
        Some(_) => Some(key(args, 0)?),
    };
    let string = |value: Option<String>| value.map_or(ScriptValue::Nil, ScriptValue::Str);
    // Release the VM lock before reading a separate UI journal.
    let owner = shared.lock().campaign_journal.upgrade().map(|inner| SharedDialogs { inner });
    let shared = owner.as_ref().unwrap_or(shared);
    Ok(array(
        shared.project_journal(level_filter, |entry, giver| {
            table(vec![
                ("giver", string(giver.map(str::to_owned))),
                ("title", string(entry.title)),
                ("descr", string(entry.description)),
                ("icon", string(entry.icon)),
                ("id", ScriptValue::Str(entry.id)),
                ("stage", ScriptValue::Str(entry.stage)),
                ("ready", ScriptValue::Bool(entry.ready)),
                ("deadline_ms", string(entry.deadline_ms.map(|ms| ms.to_string()))),
                ("reward", ScriptValue::Int(entry.reward)),
                ("level", string(entry.level)),
                ("target", string(entry.target)),
            ])
        }),
    ))
}

fn catalog(inner: &mut DialogInner) -> &LtxDocument {
    if inner.quest_catalog.is_none() {
        let load = || {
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
        };
        let document = load();
        inner.quest_definitions = document
            .sections()
            .iter()
            .filter_map(|section| Some((section.name.clone(), Definition::parse(section)?)))
            .collect();
        inner.quest_catalog = Some(Arc::new(document));
    }
    inner
        .quest_catalog
        .as_ref()
        .expect("quest catalog initialized")
}

pub(super) fn quest_catalog(
    shared: &SharedDialogs,
    _: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let mut inner = shared.lock();
    catalog(&mut inner);
    let mut sections: Vec<_> = inner
        .quest_catalog
        .as_ref()
        .unwrap()
        .sections()
        .iter()
        .collect();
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
                        ScriptValue::Bool(inner.quest_definitions.contains_key(&section.name)),
                    ),
                ])
            })
            .collect(),
    ))
}

pub(super) fn valid_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains('|')
        && !value.chars().any(char::is_control)
}

pub(super) fn quest_accept_catalog(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let id = key(args, 0)?.to_ascii_lowercase();
    let level = key(args, 1)?;
    let target = match args.get(2) {
        Some(ScriptValue::Nil) | None => None,
        Some(_) => Some(key(args, 2)?),
    };
    let duration = duration(args, 3)?;
    let mut inner = shared.lock();
    catalog(&mut inner);
    let Some(definition) = inner.quest_definitions.get(&id).cloned() else {
        return Ok(ScriptValue::Bool(false));
    };
    let (target, mode) = match target {
        Some(target) => (target, "custom_target"),
        None if definition.has_target() => ("-", "auto_target"),
        None => return Ok(ScriptValue::Bool(false)),
    };
    let record = format!("{PREFIX}{id}|active|{level}|{target}|catalog|{mode}|0");
    Ok(ScriptValue::Bool(accept(
        &mut inner,
        record,
        &id,
        duration,
        Some(&definition),
    )))
}

/// Runtime aliases live in the campaign's existing saved facts. An alias
/// cannot be rebound implicitly when a simulation slot is reused.
pub(super) const STORY_PREFIX: &str = "@gwe/story/1/";

pub(super) fn bind_story(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = key(args, 0)?.to_ascii_lowercase();
    let level = key(args, 1)?.to_ascii_lowercase();
    let slot = index_arg(args, 2)?;
    let generation = index_arg(args, 3)?;
    if name.starts_with("npc:") || matches!(name.as_str(), "-"|"never"|"nil")
        || !level.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_'|b'-'))
        || slot >= 1_000_000 || generation == 0 || generation > u32::MAX as usize {
        return Err(ScriptError::native("invalid campaign actor"));
    }
    let prefix = format!("{STORY_PREFIX}{name}|");
    let row = format!("{prefix}{level}|{slot}|{generation}");
    // A respawn is an explicit compare-and-swap. Never let a delayed
    // notification overwrite a newer assignment or resurrect a missing alias.
    if args.len() == 7 {
        let home = key(args, 4)?.to_ascii_lowercase();
        let id = index_arg(args, 5)?;
        let gen_id = index_arg(args, 6)?;
        let expected = format!("{prefix}{home}|{id}|{gen_id}");
        let mut inner = shared.lock();
        if row.len() > MAX_DIALOG_TEXT_BYTES || !inner.facts.remove(&expected) {
            return Ok(ScriptValue::Bool(false));
        }
        inner.facts.insert(row);
        return Ok(ScriptValue::Bool(true));
    }
    let mut inner = shared.lock();
    if let Some(old) = inner.facts.range(prefix.clone()..).next().filter(|s| s.starts_with(&prefix)) {
        return Ok(ScriptValue::Bool(old == &row));
    }
    if inner.facts.len() >= MAX_SAVE_DIALOG_LIST || row.len() > MAX_DIALOG_TEXT_BYTES {
        return Ok(ScriptValue::Bool(false));
    }
    inner.facts.insert(row);
    Ok(ScriptValue::Bool(true))
}

impl SharedDialogs {
    /// Resolve a campaign alias. The caller must still check live generation and life.
    pub fn story_actor(&self, name: &str) -> Option<(String, u32, u32)> {
        let prefix = format!("{STORY_PREFIX}{}|",name.to_ascii_lowercase());
        let inner = self.lock();
        let mut rows = inner.facts.range(prefix.clone()..);
        let mut fields = rows.next()?.strip_prefix(&prefix)?.split('|');
        let result = (fields.next()?.to_owned(), fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
        (fields.next().is_none() && !rows.next().is_some_and(|s| s.starts_with(&prefix))).then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_in(shared: &SharedDialogs, id: &str) -> bool {
        matches!(
            quest_finish(shared, &[ScriptValue::Str(id.into()), ScriptValue::Bool(true)])
                .unwrap(),
            ScriptValue::Bool(true)
        )
    }

    #[test]
    fn refused_quest_reward_preserves_item_and_allows_one_retry() {
        let shared = SharedDialogs::empty();
        let args = ["delivery", "factory", "trader", "item", "bread"];
        let args: Vec<_> = args
            .into_iter()
            .map(|arg| ScriptValue::Str(arg.into()))
            .chain([ScriptValue::Int(5)])
            .collect();
        assert!(matches!(
            quest_accept(&shared, &args).unwrap(),
            ScriptValue::Bool(true)
        ));
        let inventory = shared.lock().inventory.clone();
        inventory.add("bread", 2);
        inventory.set_money(i64::MAX);
        let revision = inventory.revision();

        assert!(!turn_in(&shared, "delivery"));
        assert_eq!(inventory.count("bread"), 2);
        assert_eq!(inventory.money(), i64::MAX);
        assert_eq!(inventory.revision(), revision);
        assert_eq!(shared.quest_journal(None)[0].stage, "active");

        inventory.set_money(10);
        assert!(turn_in(&shared, "delivery"));
        assert!(!turn_in(&shared, "delivery"));
        assert_eq!(inventory.count("bread"), 1);
        assert_eq!(inventory.money(), 15);
    }

    #[test]
    fn conflicting_saved_quest_stages_cannot_pay_or_expire() {
        let shared = SharedDialogs::empty();
        let document = LtxDocument::parse(
            "[delivery]\ntarget = trader\ncondlist_0 = complete\nreward_money = 5\non_fail = %+expired%\n",
        );
        let definition = Definition::parse(document.section("delivery").unwrap()).unwrap();
        {
            let mut inner = shared.lock();
            inner.quest_catalog = Some(Arc::new(document));
            inner.quest_definitions.insert("delivery".into(), definition);
        }
        let mut save = gwe_save::Writer::new();
        save.bool(false);
        save.u32(0); // Events
        save.u32(0); // Info flags
        save.u32(2); // Facts
        save.str("@gwe/quest/1/delivery|active|factory|trader|catalog|custom_target|0|100");
        save.str("@gwe/quest/1/delivery|completed|factory|trader|catalog|custom_target|0");
        save.i32(0); // Relation
        save.bool(false); // Faction
        shared
            .decode_state(&mut gwe_save::Reader::new(&save.into_vec()))
            .unwrap();

        shared.advance_quest_clock(Some(99));
        let journal = shared.quest_journal(None);
        assert_eq!(journal.len(), 2);
        assert!(journal.iter().all(|quest| !quest.ready));
        assert!(!turn_in(&shared, "delivery"));
        assert!(!turn_in(&shared, "DELIVERY"));
        shared.advance_quest_clock(Some(100));
        let inner = shared.lock();
        assert_eq!(inner.inventory.money(), 0);
        assert!(!inner.infos.contains("expired"));
    }
}
