//! Player step lists from the material pairs in gamemtl.xr.
use std::collections::{BTreeMap, HashSet};

use crate::chunk::{chunk_data, chunk_payload, read_chunks, Cursor};
use crate::{GameMaterials, XrayError, XrayResult, CFORM_MATERIAL_ID_MAX};

const FILE: &str = "gamemtl.xr";
const PAIRS: u32 = 0x1003;
const HEADER: u32 = 0x1000;
const STEPS: u32 = 0x1003;
const OWN_STEPS: u32 = 1 << 2;

struct Pair<'a> {
    materials: [u32; 2],
    parent: Option<u32>,
    steps: Option<&'a [u8]>,
}

/// CFORM material and its ordered actor step samples, relative to sounds/.
#[derive(Debug)]
pub struct ActorSteps {
    pub material: u16,
    pub name: String,
    pub samples: Vec<String>,
}

/// Resolve unordered pairs with creatures/actor, following inherited step lists.
/// A dangling parent, cycle or unusable list disables just the affected pair.
pub fn actor_steps(data: &[u8]) -> XrayResult<Vec<ActorSteps>> {
    let table = GameMaterials::parse(data)?;
    let Some(actor) = table.materials.iter().find(|m| {
        m.name.eq_ignore_ascii_case(r"creatures\actor")
            || m.name.eq_ignore_ascii_case("creatures/actor")
    }) else {
        return Ok(Vec::new());
    };
    let Some(entries) = chunk_data(data, PAIRS, FILE)? else {
        return Ok(Vec::new());
    };
    let mut pairs = BTreeMap::new();
    for entry in read_chunks(entries)? {
        let bytes = chunk_payload(entries, entry, FILE)?;
        let Some(main) = chunk_data(bytes, HEADER, FILE)? else {
            continue;
        };
        let mut header = Cursor::new(main);
        let materials = [header.u32()?, header.u32()?];
        let id = header.u32()?;
        let parent = header.u32()?;
        let mask = header.u32()?;
        let pair = Pair {
            materials,
            parent: (parent != u32::MAX && mask & OWN_STEPS == 0).then_some(parent),
            steps: chunk_data(bytes, STEPS, FILE)?,
        };
        if pairs.insert(id, pair).is_some() {
            return Err(XrayError::invalid(FILE, "duplicate material pair id"));
        }
    }

    let mut lists = Vec::new();
    let mut visited = HashSet::new();
    'pair: for mut pair in pairs.values() {
        let [a, b] = pair.materials;
        let material = if a == actor.id {
            b
        } else if b == actor.id {
            a
        } else {
            continue;
        };
        if material > u32::from(CFORM_MATERIAL_ID_MAX) {
            continue;
        }
        let Some(name) = table.name_of(material) else {
            continue;
        };
        visited.clear();
        while let Some(parent) = pair.parent {
            if !visited.insert(parent) {
                continue 'pair;
            }
            let Some(next) = pairs.get(&parent) else {
                continue 'pair;
            };
            pair = next;
        }
        let Some(bytes) = pair.steps else { continue };
        let Ok(line) = Cursor::new(bytes).string_z() else {
            continue;
        };
        let mut samples = Vec::new();
        for entry in line.split(',') {
            let path = entry.trim().replace('\\', "/").to_ascii_lowercase();
            // The bank only accepts relative files inside sounds/.
            if path.contains(':') || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
                continue;
            }
            let sample = format!("{}.ogg", path.strip_suffix(".ogg").unwrap_or(&path));
            if !samples.contains(&sample) {
                samples.push(sample);
            }
        }
        if !samples.is_empty() {
            lists.push(ActorSteps {
                material: material as u16,
                name: name.to_owned(),
                samples,
            });
        }
    }
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chunk(id: u32, bytes: &[u8]) -> Vec<u8> {
        [
            id.to_le_bytes().as_slice(),
            &(bytes.len() as u32).to_le_bytes(),
            bytes,
        ]
        .concat()
    }

    #[test]
    fn footsteps_resolve_actor_pairs_and_skip_invalid_lists() {
        let mut materials = Vec::new();
        for (i, name) in [r"Creatures\Actor", "wood", "sand", "tin", "mud", "glass"]
            .iter()
            .enumerate()
        {
            let mut main = (i as u32).to_le_bytes().to_vec();
            main.extend_from_slice(name.as_bytes());
            main.push(0);
            materials.extend(chunk(i as u32, &chunk(HEADER, &main)));
        }
        let mut entries = Vec::new();
        for (id, a, b, parent, mask, steps) in [
            (1, 1, 2, u32::MAX, 0, "a\\x, b/y.ogg, A/x, ../out, C:/bad"),
            (2, 1, 0, 1, 0, "ignored"),
            (3, 0, 2, 1, OWN_STEPS, "sand"),
            (4, 0, 3, 5, 0, "loop"),
            (5, 0, 4, 4, 0, "loop"),
            (6, 0, 5, 9, 0, "orphan"),
        ] {
            let header: Vec<_> = [a, b, id, parent, mask]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            let mut bytes = chunk(HEADER, &header);
            bytes.extend(chunk(STEPS, format!("{steps}\0").as_bytes()));
            entries.extend(chunk(id, &bytes));
        }
        let data = [chunk(0x1002, &materials), chunk(PAIRS, &entries)].concat();
        let lists = actor_steps(&data).unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].material, 1);
        assert_eq!(lists[0].samples, ["a/x.ogg", "b/y.ogg"]);
        assert_eq!(lists[1].samples, ["sand.ogg"]);
        assert!(actor_steps(b"invalid").is_err());
    }
}
