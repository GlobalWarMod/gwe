//! Optional, versioned Lua transition tail. A section only exists between
//! acceptance and delivery. The receiver binds it to its own world epoch.
use super::*;

pub(super) const SECTION_FACTS: u32 = 13;
const VERSION: u32 = 1;

pub(super) fn encode(world: &WorldSim) -> Result<Option<Vec<u8>>, String> {
    if world.facts.is_empty() {
        return Ok(None);
    }
    let mut w = Writer::with_capacity(16 + 24 * world.facts.len());
    w.u32(VERSION);
    w.u64(world.tick);
    w.u32(world.facts.len() as u32);
    for fact in &world.facts {
        w.u32(fact.slot);
        w.u32(fact.generation);
        match fact.kind {
            FactKind::Death { killer } => {
                w.u32(0);
                w.bool(killer.is_some());
                if let Some((id, generation)) = killer {
                    w.u32(id);
                    w.u32(generation);
                }
            }
            FactKind::Scheme { section } => {
                let def = world.logic.section(section).ok_or("missing fact section")?;
                w.u32(1);
                w.str(&def.name);
                w.str(def.scheme.name());
            }
        }
    }
    Ok(Some(w.finish()))
}

pub(super) fn decode(
    data: &[u8],
    sim: &SimSection,
    logic: &LogicDb,
) -> Result<Vec<WorldFact>, SnapshotError> {
    let bad = || SnapshotError::InvalidData("invalid pending world fact".into());
    let mut r = Reader::new(data);
    if r.u32()? != VERSION || r.u64()? != sim.tick {
        return Err(bad());
    }
    let count = r.u32()? as usize;
    if count == 0 || count > MAX_EXTERNAL_FACTS || count > r.remaining() / 13 {
        return Err(bad());
    }
    let check = |slot: u32, generation: u32| {
        let rec = sim.agents.get(slot as usize).ok_or_else(bad)?;
        if generation == 0 || generation > rec.generation {
            return Err(bad());
        }
        Ok(rec)
    };
    let mut facts = Vec::with_capacity(count);
    let mut deaths = std::collections::HashSet::new();
    for _ in 0..count {
        let slot = r.u32()?;
        let generation = r.u32()?;
        let rec = check(slot, generation)?;
        let kind = match r.u32()? {
            0 => {
                if !deaths.insert((slot, generation))
                    || (rec.generation == generation && !rec.removed && rec.hp > 0.0)
                {
                    return Err(bad());
                }
                let killer = if r.bool()? {
                    let id = r.u32()?;
                    let life = r.u32()?;
                    check(id, life)?;
                    Some((id, life))
                } else {
                    None
                };
                FactKind::Death { killer }
            }
            1 => {
                let name = r.str("fact section")?;
                let family = r.str("fact scheme")?;
                let section = logic.section_id(name).ok_or_else(bad)?;
                let def = logic.section(section).ok_or_else(bad)?;
                if def.name != name || def.scheme.name() != family {
                    return Err(bad());
                }
                FactKind::Scheme { section }
            }
            _ => return Err(bad()),
        };
        facts.push(WorldFact {
            slot,
            generation,
            kind,
        });
    }
    if !r.is_empty() {
        return Err(bad());
    }
    Ok(facts)
}
