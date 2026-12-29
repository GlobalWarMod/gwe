//! Campaign ownership of real smart terrains. Keys include the level so
//! duplicate local names cannot transfer control between maps.
use crate::diplomacy::Diplomacy;
use gwe_alife::{GameGraph, SpawnFile};
use gwe_save::{Reader, Writer};
use std::collections::BTreeMap;

const HOLD_MS: u64 = 120_000;
const LIMIT: usize = 65536;
type Key = (String, String);
#[derive(Default, Clone, Debug)]
pub(crate) struct Sites(BTreeMap<String, BTreeMap<String, [f32; 3]>>);
#[derive(Default, Clone, Debug)]
pub(crate) struct Presence(BTreeMap<Key, BTreeMap<String, usize>>);
#[derive(Default, Clone, Debug, PartialEq)]
struct Control {
    owner: String,
    claim: String,
    since: u64,
}
#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct Territory(BTreeMap<Key, Control>);

fn valid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
impl Sites {
    pub fn from_spawn(graph: &GameGraph, spawn: &SpawnFile) -> Self {
        let mut out = Self::default();
        for o in spawn.objects.iter().filter(|o| o.is_smart_terrain()) {
            let Some(l) = o
                .game_vertex
                .and_then(|id| graph.vertex(id.into()))
                .and_then(|v| graph.level(v.level_id))
            else {
                continue;
            };
            if valid(&o.name) && valid(&l.name) && o.position.iter().all(|v| v.is_finite()) {
                out.0
                    .entry(l.name.clone())
                    .or_default()
                    .insert(o.name.clone(), o.position);
            }
        }
        out
    }
}
impl Presence {
    pub fn add(
        &mut self,
        sites: &Sites,
        level: &str,
        position: [f32; 3],
        faction: &str,
        count: usize,
    ) {
        if count == 0 || !valid(faction) {
            return;
        }
        let Some(points) = sites.0.get(level) else {
            return;
        };
        let Some((name, _)) = points
            .iter()
            .filter_map(|(name, p)| {
                let d = glam::Vec3::from(*p).distance_squared(position.into());
                (d <= 40. * 40.).then_some((name, d))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
        else {
            return;
        };
        let n = self
            .0
            .entry((level.to_owned(), name.clone()))
            .or_default()
            .entry(faction.into())
            .or_default();
        *n = n.saturating_add(count);
    }
}
impl Territory {
    pub fn owners<'a>(&'a self, sites: &'a Sites, level: &str) -> impl Iterator<Item = &'a str> {
        let level = level.to_owned();
        sites
            .0
            .get(&level)
            .into_iter()
            .flat_map(|m| m.keys())
            .filter_map(move |name| {
                let c = self.0.get(&(level.clone(), name.clone()))?;
                (!c.owner.is_empty()).then_some(c.owner.as_str())
            })
    }
    pub fn target(
        &self,
        sites: &Sites,
        level: &str,
        faction: &str,
        d: &Diplomacy,
    ) -> Option<[f32; 3]> {
        sites
            .0
            .get(level)?
            .iter()
            .min_by_key(|(name, _)| {
                let Some(c) = self.0.get(&(level.into(), (*name).clone())) else {
                    return 1;
                };
                if c.owner.is_empty() {
                    1
                } else if c.owner == faction || d.relation(faction, &c.owner) > 0 {
                    2
                } else if d.relation(faction, &c.owner) < 0 {
                    0
                } else {
                    // Neutral property cannot be seized. Prefer a friendly garrison.
                    3
                }
            })
            .map(|(_, p)| *p)
    }
    pub fn update(&mut self, p: &Presence, d: &Diplomacy, now_ms: u64) -> bool {
        let mut dirty = false;
        self.0.retain(|key, c| {
            if !p.0.contains_key(key) && !c.claim.is_empty() {
                c.claim.clear();
                c.since = 0;
                dirty = true
            }
            !c.owner.is_empty() || !c.claim.is_empty()
        });
        for (k, groups) in &p.0 {
            if self.0.len() >= LIMIT && !self.0.contains_key(k) {
                continue;
            }
            let c = self.0.entry(k.clone()).or_default();
            // A tie or an allied garrison interrupts the siege. Neutral visitors
            // cannot displace an existing owner without a hostile relationship.
            let challenger = groups
                .iter()
                .find(|(f, n)| {
                    let eligible = c.owner.is_empty()
                        || (f.as_str() != c.owner && d.relation(f, &c.owner) < 0);
                    eligible
                        && **n
                            > groups
                                .iter()
                                .filter(|(other, _)| *other != *f && d.relation(f, other) <= 0)
                                .fold(0usize, |sum, (_, n)| sum.saturating_add(*n))
                })
                .map(|(f, _)| f.as_str())
                .unwrap_or("");
            if challenger != c.claim || now_ms < c.since {
                c.claim = challenger.into();
                c.since = if challenger.is_empty() { 0 } else { now_ms };
                dirty = true;
            } else if !c.claim.is_empty() && now_ms - c.since >= HOLD_MS {
                log::info!(
                    "smart captured level={} site={} old={} new={}",
                    k.0,
                    k.1,
                    c.owner,
                    c.claim
                );
                c.owner = std::mem::take(&mut c.claim);
                c.since = 0;
                dirty = true;
            }
        }
        self.0
            .retain(|_, c| !c.owner.is_empty() || !c.claim.is_empty());
        dirty
    }
    pub fn write(&self, w: &mut Writer) {
        w.u32(self.0.len() as u32);
        for ((l, s), c) in &self.0 {
            w.str(l);
            w.str(s);
            w.str(&c.owner);
            w.str(&c.claim);
            w.u64(c.since);
        }
    }
    pub fn read(r: &mut Reader) -> Result<Self, String> {
        let n = r.u32().map_err(|e| e.to_string())? as usize;
        if n > LIMIT {
            return Err("smart terrain count".into());
        }
        let mut out = Self::default();
        for _ in 0..n {
            let mut text = || {
                r.str_limited(512, "territory")
                    .map(str::to_owned)
                    .map_err(|e| e.to_string())
            };
            let k = (text()?, text()?);
            let c = Control {
                owner: text()?,
                claim: text()?,
                since: r.u64().map_err(|e| e.to_string())?,
            };
            if !valid(&k.0)
                || !valid(&k.1)
                || (!c.owner.is_empty() && !valid(&c.owner))
                || (!c.claim.is_empty() && !valid(&c.claim))
                || c.claim == c.owner
                || (c.claim.is_empty() && c.since != 0)
                || out.0.insert(k, c).is_some()
            {
                return Err("invalid smart terrain state".into());
            }
        }
        Ok(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn territory_hold_resume_and_interrupt() {
        let mut sites = Sites::default();
        sites
            .0
            .entry("l".into())
            .or_default()
            .insert("base".into(), [0.; 3]);
        let mut p = Presence::default();
        let d = Diplomacy::default();
        let mut state = Territory::default();
        p.add(&sites, "l", [41., 0., 0.], "a", 3);
        assert!(!state.update(&p, &d, 0));
        p.add(&sites, "l", [1.; 3], "a", 3);
        assert!(state.update(&p, &d, 10));
        assert!(state.update(&Presence::default(), &d, HOLD_MS));
        state.update(&p, &d, HOLD_MS + 1);
        let mut w = Writer::new();
        state.write(&mut w);
        let mut state = Territory::read(&mut Reader::new(&w.into_vec())).unwrap();
        assert!(!state.update(&p, &d, HOLD_MS * 2));
        assert!(state.update(&p, &d, HOLD_MS * 2 + 1));
        assert_eq!(state.owners(&sites, "l").collect::<Vec<_>>(), ["a"]);
        let mut w = Writer::new();
        state.write(&mut w);
        assert_eq!(
            Territory::read(&mut Reader::new(&w.into_vec())).unwrap(),
            state
        );
    }
    #[test]
    fn territory_real_sites() {
        let Ok(root) = std::env::var("GWE_TEST_ROOT") else {
            return;
        };
        let path = std::path::Path::new(&root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path).unwrap();
        let spawn = SpawnFile::load_all_spawn_file(&path).unwrap();
        let sites = Sites::from_spawn(&graph, &spawn);
        assert!(sites.0.contains_key("l01_escape"));
        assert!(sites.0.contains_key("l02_garbage"));
    }
}
