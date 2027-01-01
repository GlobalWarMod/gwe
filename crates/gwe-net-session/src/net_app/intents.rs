//! Wave 22C server-authoritative intent validation and item ownership (`net_app::intents`).
//!
//! # Server authority
//!
//! [`ServerAuthority`] is the host-side validator of client gameplay intents
//! ([`gwe_net::Intent`], tag 13). It keeps per-peer action state (rate token bucket, sequence
//! dedupe, fire cooldown/reload timer, ammo, alive/armed flags) and the authoritative
//! [`ServerItems`] list (world item spawns + per-peer picked items). [`ServerAuthority::handle_intent`]
//! validates an intent against that state, the replicated object map
//! ([`HostReplication`]), the authoritative player positions ([`ServerPlayers`]) and the
//! simulation world ([`WorldSim`]) and returns the authoritative [`gwe_net::GameEvent`]s to
//! broadcast (or a typed rejection code + reason):
//!
//! | intent | checks | effect (accepted) |
//! |---|---|---|
//! | `Reload` | peer joined/known, alive, armed, not reloading, ammo < 30 | starts the 2 s reload (ammo = 30 when it elapses) |
//! | `Fire` | rate, seq, alive, armed, reloading, ammo > 0, 250 ms fire cooldown; `target != 0`: object is a replicated NPC, target alive, distance ≤ 120 m, line of sight, world has the agent | ammo −1; 20 damage applied to the agent (`WorldSim::apply_net_damage`, lethal hit kills); `Damage`, `Death` on kill, `Sound` (gunshot) |
//! | `Interact` | rate, seq; `context` dialog/trade only for the host owner (`PeerId::SERVER`); target exists; distance ≤ 4 m | `AnimEvent` |
//! | `Use` | rate, seq; target exists; distance ≤ 3 m | `AnimEvent` |
//! | `Pickup` | rate, seq; target is an existing, untaken item; horizontal distance ≤ 2 m and vertical offset ≤ 2 m from the picking player's eye, line of sight to the item's centre through the level statics (plan 55 B5) | item marked taken and added to the peer inventory; `ItemPicked` broadcast; next snapshot despawns the item; picked static visuals returned for host culling |
//!
//! Rejections are typed ([`IntentRejectCode`]) and never mutate the world (no ammo spent, no item
//! taken, no damage dealt). Per-peer limits: 10 intent tokens (burst 10, refill 10/s), strict
//! increasing sequence numbers (`seq <= last` → `Duplicate`), 250 ms between shots, 2 s reload.

use std::collections::BTreeMap;
use std::time::Instant;

use gwe_sim::sim::WorldSim;
use gwe_items::WorldItem;
use gwe_physics::{BodyId, PhysicsWorld, Vec3 as PhysVec3};
use gwe_net::{
    GameEvent, Intent, IntentKind, IntentRejectCode, InteractContext, PeerId, Tick,
};

use super::players::{seq_after, ServerPlayers};
use super::replication::{HostReplication, KIND_ITEM, KIND_NPC};

/// Replication key base of world items (first NPC lives below this value, item keys
/// `ITEM_KEY_BASE + spawn_id` so both fit one host registry).
pub const ITEM_KEY_BASE: u64 = 1_000_000;
/// Minimum interval between accepted shots of one peer (milliseconds).
pub const FIRE_COOLDOWN_MS: u64 = 250;

pub(super) fn action_time(elapsed_ms: u64) -> u64 {
    elapsed_ms.saturating_add(FIRE_COOLDOWN_MS)
}

fn refill(tokens: f32, elapsed_ms: u64) -> f32 {
    (tokens + elapsed_ms as f32 * INTENT_RATE_PER_SEC / 1000.0).min(INTENT_RATE_BURST)
}
/// Reload duration (milliseconds); when it elapses the magazine is refilled to [`MAX_AMMO`].
pub const RELOAD_TIME_MS: u64 = 2000;
/// Intent token bucket burst capacity per peer.
pub const INTENT_RATE_BURST: f32 = 10.0;
/// Intent tokens refilled per second per peer.
pub const INTENT_RATE_PER_SEC: f32 = 10.0;
/// Damage of one accepted player shot.
pub const NET_SHOT_DAMAGE: f32 = 20.0;
/// Maximum fire distance (metres, 3D from the shooter chest to the target chest).
pub const MAX_FIRE_RANGE: f32 = 120.0;
/// Maximum interaction distance (metres).
pub const MAX_INTERACT_RANGE: f32 = 4.0;
/// Maximum `Use` distance (metres).
pub const MAX_USE_RANGE: f32 = 3.0;
/// Maximum pickup distance (metres): horizontal distance from the picking player's eye.
/// Same rule as the local pick (`items_app::PICKUP_RADIUS`, plan 55 B5).
pub const MAX_PICKUP_RANGE: f32 = 2.0;
/// Pickup vertical tolerance (metres): |item.y − eye.y|. Mirrors the local pick
/// (`items_app::PICKUP_VERTICAL_TOLERANCE`).
pub const PICKUP_VERTICAL_TOLERANCE: f32 = 2.0;
/// Eye height above the authoritative feet position used for the pickup reach ray
/// (metres; the local player's `eye_height` default).
const PICKUP_EYE_HEIGHT: f32 = crate::player::EYE_HEIGHT;
/// Endpoint tolerance of the pickup reach ray (metres): a hit closer than this to the
/// item's centre (the floor under it) does not block. Mirrors the local pick
/// (`items_app::PICKUP_LOS_ENDPOINT_TOLERANCE`) and the combat LOS rule.
pub const PICKUP_LOS_ENDPOINT_TOLERANCE: f32 = 0.05;
/// Magazine size restored by a completed reload.
pub const MAX_AMMO: u32 = 30;
/// Cap of intents buffered between `poll` and `service_world` per poll.
pub const MAX_PENDING_INTENTS: usize = 64;
/// Shooter chest height above the authoritative player feet position (metres).
const CHEST_HEIGHT: f32 = 0.9;
/// Target chest height above the ECS capsule centre (metres).
const TARGET_CHEST_HEIGHT: f32 = 0.6;

/// One authoritative world item of the network session.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerItem {
    /// Replication key (`ITEM_KEY_BASE + spawn_id`).
    pub key: u64,
    /// Level spawn id.
    pub spawn_id: u32,
    /// Item section (`medkit`, `ammo_9x18`, ...).
    pub section: String,
    /// Stack count.
    pub count: u32,
    /// World position.
    pub position: [f32; 3],
    /// Static visual ids hidden on the host when the item is picked up.
    pub visual_ids: Vec<u32>,
    /// Plan 69 C1: the item has been picked up and is no longer in the world, whether or
    /// not its owner is still present. World availability depends on this flag only.
    pub taken: bool,
    /// Live owner of the taken item (`Some(peer)` while that peer remains in the session;
    /// `None` for an item in the world and for an item whose owner left for good). This
    /// binding names a current session only, never a freed transport peer id.
    pub taken_by: Option<PeerId>,
}

impl ServerItem {
    /// Plan 69 C1: `true` when the item has been picked up (in the world iff `!is_taken`).
    pub fn is_taken(&self) -> bool {
        self.taken
    }
}

/// Why a world item record was rejected instead of entering the item store
/// (review 95 N1: duplicate spawn ids must not create a second key).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemIssueKind {
    /// Two world item records share one `spawn_id` (same replication key).
    DuplicateSpawnId,
    /// A record has a zero stack count.
    ZeroCount,
}

/// One rejected world item record with its replication key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemIssue {
    /// Level spawn id of the rejected record.
    pub spawn_id: u32,
    /// Replication key (`ITEM_KEY_BASE + spawn_id`).
    pub key: u64,
    /// Rejection reason.
    pub kind: ItemIssueKind,
}

/// Generation of one item key in the store: a replacement must name the
/// generation it observed so a stale replacement cannot overwrite a newer
/// item (review 95 N1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemGeneration(pub u64);

/// Failure of [`ServerItems::replace_item`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemReplaceError {
    /// There is no item with this key to replace.
    MissingKey,
    /// The item generation changed since the caller observed it.
    StaleGeneration {
        /// Generation the caller observed.
        expected: ItemGeneration,
        /// Current generation of the key.
        actual: ItemGeneration,
    },
}

/// Authoritative world items + per-peer inventories of the host.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerItems {
    items: Vec<ServerItem>,
    inventories: BTreeMap<PeerId, Vec<(String, u32)>>,
    /// Diagnostics of rejected world item records.
    diagnostics: Vec<ItemIssue>,
    /// Current generation of every item key.
    generations: BTreeMap<u64, u64>,
    /// Next generation counter of the store.
    next_generation: u64,
}

impl ServerItems {
    /// Builds the authoritative item list from `WorldItem`s; `visuals` maps a `spawn_id` to
    /// the static visual ids to hide when the item is picked up.
    ///
    /// Records with a duplicate key or a zero count are rejected into
    /// [`Self::diagnostics`] instead of creating a second ambiguous item.
    pub fn from_world(world: &[WorldItem], visuals: impl Fn(u32) -> Vec<u32>) -> Self {
        let mut out = Self::default();
        let mut seen: std::collections::HashSet<u64> =
            std::collections::HashSet::with_capacity(world.len());
        for item in world {
            if item.taken {
                continue;
            }
            let key = ITEM_KEY_BASE + u64::from(item.spawn_id);
            if item.count == 0 {
                out.diagnostics.push(ItemIssue {
                    spawn_id: item.spawn_id,
                    key,
                    kind: ItemIssueKind::ZeroCount,
                });
                continue;
            }
            if !seen.insert(key) {
                out.diagnostics.push(ItemIssue {
                    spawn_id: item.spawn_id,
                    key,
                    kind: ItemIssueKind::DuplicateSpawnId,
                });
                continue;
            }
            out.next_generation += 1;
            out.generations.insert(key, out.next_generation);
            out.items.push(ServerItem {
                key,
                spawn_id: item.spawn_id,
                section: item.section.clone(),
                count: item.count,
                position: item.position,
                visual_ids: visuals(item.spawn_id),
                taken: false,
                taken_by: None,
            });
        }
        out
    }

    /// Adds a synthetic item (demo / tests); returns its replication key.
    ///
    /// A double spawn (`spawn_id` whose key is already present) is rejected
    /// before mutating the store: the existing item is left untouched, the
    /// rejection is recorded in [`Self::diagnostics`] and its key is returned.
    /// Replacing an existing item is an explicit [`Self::replace_item`].
    pub fn add_item(&mut self, spawn_id: u32, section: &str, count: u32, position: [f32; 3]) -> u64 {
        let key = ITEM_KEY_BASE + u64::from(spawn_id);
        if self.items.iter().any(|item| item.key == key) {
            self.diagnostics.push(ItemIssue {
                spawn_id,
                key,
                kind: ItemIssueKind::DuplicateSpawnId,
            });
            return key;
        }
        self.next_generation += 1;
        self.generations.insert(key, self.next_generation);
        self.items.push(ServerItem {
            key,
            spawn_id,
            section: section.to_owned(),
            count,
            position: [sanitize(position[0]), sanitize(position[1]), sanitize(position[2])],
            visual_ids: Vec::new(),
            taken: false,
            taken_by: None,
        });
        key
    }

    /// Explicit replacement of an item key with generation check.
    ///
    /// `expected` must match the key's current generation (or be `None` for
    /// an insertion of a missing key). A stale replacement is refused before
    /// any mutation. On success the generation is bumped and the item is
    /// fresh in the world (`taken = false`, owner cleared).
    pub fn replace_item(
        &mut self,
        spawn_id: u32,
        section: &str,
        count: u32,
        position: [f32; 3],
        expected: Option<ItemGeneration>,
    ) -> Result<u64, ItemReplaceError> {
        let key = ITEM_KEY_BASE + u64::from(spawn_id);
        let current = self.generations.get(&key).copied().map(ItemGeneration);
        match (current, expected) {
            (Some(actual), Some(expected)) if actual != expected => {
                return Err(ItemReplaceError::StaleGeneration { expected, actual });
            }
            (Some(_), None) => return Err(ItemReplaceError::MissingKey),
            (None, Some(_)) => return Err(ItemReplaceError::MissingKey),
            _ => {}
        }
        self.next_generation += 1;
        let generation = self.next_generation;
        self.generations.insert(key, generation);
        let replacement = ServerItem {
            key,
            spawn_id,
            section: section.to_owned(),
            count,
            position: [sanitize(position[0]), sanitize(position[1]), sanitize(position[2])],
            visual_ids: Vec::new(),
            taken: false,
            taken_by: None,
        };
        if let Some(slot) = self.items.iter_mut().find(|item| item.key == key) {
            *slot = replacement;
        } else {
            self.items.push(replacement);
        }
        Ok(key)
    }

    /// Current generation of an item key, if the key exists.
    pub fn generation(&self, key: u64) -> Option<ItemGeneration> {
        self.generations.get(&key).copied().map(ItemGeneration)
    }

    /// Rejected world item records (duplicates / zero counts).
    pub fn diagnostics(&self) -> &[ItemIssue] {
        &self.diagnostics
    }

    /// Every world item (taken or not), in insertion order.
    pub fn items(&self) -> &[ServerItem] {
        &self.items
    }

    /// Wave 44E: full serializable state (items including picked-up ones + inventories).
    pub fn save_state(&self) -> (Vec<ServerItem>, Vec<(PeerId, Vec<(String, u32)>)>) {
        (
            self.items.clone(),
            self.inventories
                .iter()
                .map(|(peer, entries)| (*peer, entries.clone()))
                .collect(),
        )
    }

    /// Item with replication key `key`.
    pub fn item(&self, key: u64) -> Option<&ServerItem> {
        self.items.iter().find(|item| item.key == key)
    }

    pub(super) fn install_inventory(&mut self,peer:PeerId,entries:Vec<(String,u32)>){
        if entries.is_empty(){self.inventories.remove(&peer);}else{self.inventories.insert(peer,entries);}
    }
    /// Items picked up by `peer`.
    pub fn peer_inventory(&self, peer: PeerId) -> &[(String, u32)] {
        self.inventories
            .get(&peer)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(super) fn claim_local_grenade(&mut self, spawn: u32) -> bool {
        let key = ITEM_KEY_BASE + u64::from(spawn);
        let Some(item) = self.items.iter_mut().find(|item| {
            item.key == key && !item.taken
                && is_grenade(&item.section)
        }) else {
            return false;
        };
        item.taken = true;
        true
    }

    fn consume_peer_item(&mut self, peer: PeerId, section: &str) -> bool {
        let Some(inventory) = self.inventories.get_mut(&peer) else {
            return false;
        };
        let Some(index) = inventory.iter().position(|(name, count)| name == section && *count > 0)
        else {
            return false;
        };
        inventory[index].1 -= 1;
        if inventory[index].1 == 0 {
            inventory.remove(index);
        }
        if inventory.is_empty() {
            self.inventories.remove(&peer);
        }
        true
    }

    /// Removes a peer's inventory when it leaves the session.
    ///
    /// Plan 69 C1: items the departed peer picked up stay taken (out of the world) but
    /// lose their binding to the freed transport peer id, so a returning or fresh client
    /// that later reuses the id is not mistaken for their owner.
    pub fn remove_peer(&mut self, peer: PeerId) {
        self.inventories.remove(&peer);
        for item in &mut self.items {
            if item.taken_by == Some(peer) {
                item.taken_by = None;
                item.taken = true;
            }
        }
    }

    /// Wave 23C: re-keys a peer's inventory and picked-up item ownership (`old` -> `new`).
    pub fn rename_peer(&mut self, old: PeerId, new: PeerId) {
        if old == new {
            return;
        }
        if let Some(inventory) = self.inventories.remove(&old) {
            let entry = self.inventories.entry(new).or_default();
            for (section, count) in inventory {
                if let Some(existing) = entry.iter_mut().find(|(s, _)| *s == section) {
                    existing.1 = existing.1.saturating_add(count);
                } else {
                    entry.push((section, count));
                }
            }
        }
        for item in &mut self.items {
            if item.taken_by == Some(old) {
                item.taken_by = Some(new);
            }
        }
    }

    /// Plan 66 C1: `true` when the item store can re-key `old` to `new` without mixing
    /// two owners (no inventory or taken item already belongs to `new`).
    pub fn can_rename_peer(&self, old: PeerId, new: PeerId) -> bool {
        if old == new {
            return true;
        }
        if self
            .inventories
            .get(&new)
            .map_or(false, |entries| !entries.is_empty())
        {
            return false;
        }
        !self.items.iter().any(|item| item.taken_by == Some(new))
    }

    /// Marks the item with `key` as taken by `peer` and records it in the peer inventory.
    pub fn pickup(&mut self, key: u64, peer: PeerId) -> Option<ServerItem> {
        let item = self.items.iter_mut().find(|item| item.key == key)?;
        if item.taken {
            return None;
        }
        item.taken = true;
        item.taken_by = Some(peer);
        let taken = item.clone();
        let inventory = self.inventories.entry(peer).or_default();
        if let Some(entry) = inventory.iter_mut().find(|(section, _)| *section == taken.section) {
            entry.1 = entry.1.saturating_add(taken.count);
        } else {
            inventory.push((taken.section.clone(), taken.count));
        }
        Some(taken)
    }

    /// Builds the replicated item objects (only items still in the world).
    pub fn replicated_objects(&self) -> Vec<super::replication::ReplicatedObject> {
        self.items
            .iter()
            .filter(|item| !item.taken)
            .map(|item| super::replication::ReplicatedObject {
                key: item.key,
                kind: KIND_ITEM,
                state: gwe_net::ObjectState {
                    position: item.position,
                    yaw: 0.0,
                    pitch: 0.0,
                    velocity: [0.0; 3],
                    anim_clip: 0,
                    anim_phase: 0.0,
                    hp: 0.0,
                    flags: 0,
                    npc: None,
                },
                sector: None,
            })
            .collect()
    }
}

/// Per-peer action state of the authority.
#[derive(Clone, Debug)]
struct PeerActions {
    joined: bool,
    alive: bool,
    hp: f32,
    armed: bool,
    ammo: u32,
    reload_until_ms: u64,
    last_fire_ms: Option<u64>,
    last_seq: Option<u32>,
    tokens: f32,
    last_token_ms: u64,
}

impl PeerActions {
    fn new() -> Self {
        Self {
            joined: true,
            alive: true,
            hp: 100.,
            armed: true,
            ammo: MAX_AMMO,
            reload_until_ms: 0,
            last_fire_ms: None,
            last_seq: None,
            tokens: INTENT_RATE_BURST,
            last_token_ms: 0,
        }
    }

    fn reloading(&self, now_ms: u64) -> bool {
        self.reload_until_ms > now_ms
    }

    /// Completes an elapsed reload (ammo = `MAX_AMMO`).
    fn finish_reload(&mut self, now_ms: u64) {
        if self.reload_until_ms != 0 && now_ms >= self.reload_until_ms {
            self.reload_until_ms = 0;
            self.ammo = MAX_AMMO;
        }
    }
}

/// Server-side intent counters (logged in `net: intents ...` / status lines).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IntentStats {
    /// Intents received from clients (accepted + rejected).
    pub received: u64,
    /// Intents accepted and applied.
    pub accepted: u64,
    /// Intents rejected (any reason).
    pub rejected: u64,
    /// Accepted `Fire` intents.
    pub fire: u64,
    /// Accepted `Reload` intents.
    pub reload: u64,
    /// Accepted `Interact` intents.
    pub interact: u64,
    /// Accepted `Use` intents.
    pub use_item: u64,
    /// Accepted `Pickup` intents.
    pub pickup: u64,
    /// Total damage applied by accepted shots.
    pub damage: f32,
    /// Agents killed by accepted shots.
    pub kills: u64,
    /// Rejections per [`IntentRejectCode::name`].
    pub rejected_by: BTreeMap<&'static str, u64>,
}

impl IntentStats {
    fn note_reject(&mut self, code: IntentRejectCode) {
        self.rejected += 1;
        *self.rejected_by.entry(code.name()).or_insert(0) += 1;
    }
}

/// Type of an object referenced by an intent target id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetObject {
    /// Agent index in the simulation world.
    Npc(usize),
    /// Replication key of a world item.
    Item(u64),
}

/// Resolves a replicated object id against the host registry: `None` for an unknown id.
pub fn resolve_target(replication: &HostReplication, object_id: u32) -> Option<TargetObject> {
    let key = replication.key_of_object_id(object_id)?;
    let kind = replication.kind_of_object_id(object_id)?;
    match kind {
        KIND_NPC => super::replication::npc_slot(key).map(TargetObject::Npc),
        KIND_ITEM if key >= ITEM_KEY_BASE => Some(TargetObject::Item(key)),
        _ => None,
    }
}

// A replacement can happen between publications, while the old ObjectId
// is still mapped by the host. Validate the life before using its slot.
fn resolve_live_target(
    replication: &HostReplication,
    object_id: u32,
    sim: Option<&WorldSim>,
) -> Option<TargetObject> {
    let target = resolve_target(replication, object_id)?;
    if let (TargetObject::Npc(slot), Some(sim)) = (target, sim) {
        let expected = super::replication::npc_key(sim.agent_identity(slot)?);
        if sim.agent_removed(slot) || replication.key_of_object_id(object_id)? != expected {
            return None;
        }
    }
    Some(target)
}

/// Outcome of one accepted intent.
#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedIntent {
    /// Intent kind.
    pub kind: IntentKind,
    /// Authoritative events to broadcast (and deliver to host Lua).
    pub events: Vec<GameEvent>,
    /// Static visual ids of a picked-up item to hide in the host culler.
    pub picked_visual_ids: Vec<u32>,
    pub(super) shot: Option<super::shot_audio::ConfirmedShot>,
    pub(super) killed_peer: Option<PeerId>,
}

/// Typed rejection of one intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntentRejection {
    /// Machine-readable code.
    pub code: IntentRejectCode,
    /// Human-readable reason (logged / sent in [`gwe_net::IntentReject`]).
    pub reason: String,
}

impl IntentRejection {
    fn new(code: IntentRejectCode, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

/// Host-side authority of gameplay intents, ammo/reload state and item ownership.
#[derive(Clone, Debug, Default)]
pub struct ServerAuthority {
    peers: BTreeMap<PeerId, PeerActions>,
    items: ServerItems,
    stats: IntentStats,
}

impl ServerAuthority {
    /// Empty authority (no peers, no items).
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a joined client peer with fresh action state.
    pub fn peer_joined(&mut self, peer: PeerId) {
        self.peers.insert(peer, PeerActions::new());
    }

    /// Drops a departed client peer (its picked items stay taken; its inventory is dropped).
    pub fn peer_left(&mut self, peer: PeerId) {
        self.peers.remove(&peer);
        self.items.remove_peer(peer);
    }

    /// Wave 23C: moves a peer's action state and inventory from `old` to `new` on session
    /// resume, keeping ammo/reload timer/rate tokens and the last accepted intent `seq`
    /// (so replayed or late packets of the old session are still rejected as duplicates).
    /// Items picked up by `old` are re-assigned to `new`.
    ///
    /// Plan 66 C1: every mapping is validated before any state changes; a refusal leaves
    /// both peers exactly as they were (atomic re-key).
    pub fn resume_peer(&mut self, old: PeerId, new: PeerId) -> bool {
        if self.can_resume_peer(old, new).is_err() {
            return false;
        }
        if old == new {
            return true;
        }
        let Some(actions) = self.peers.remove(&old) else {
            return false;
        };
        self.peers.insert(new, actions);
        self.items.rename_peer(old, new);
        true
    }

    /// Plan 66 C1: `true`/`Err(reason)` when [`Self::resume_peer`] can re-key `old` to
    /// `new` without colliding with an existing peer or mixing two item owners.
    pub fn can_resume_peer(&self, old: PeerId, new: PeerId) -> Result<(), String> {
        if new == PeerId::NONE || new == PeerId::SERVER {
            return Err(format!("peer {} cannot hold client action state", new.raw()));
        }
        if !self.peers.contains_key(&old) {
            return Err(format!(
                "no held intent authority state for peer {}",
                old.raw()
            ));
        }
        if old != new && self.peers.contains_key(&new) {
            return Err(format!(
                "intent authority state for peer {} already exists",
                new.raw()
            ));
        }
        if !self.items.can_rename_peer(old, new) {
            return Err(format!(
                "peer {} already owns items (cannot take over peer {})",
                new.raw(),
                old.raw()
            ));
        }
        Ok(())
    }

    /// Plan 66 C2: last gameplay intent sequence number accepted for `peer` (`None` before
    /// the first intent). Kept across a session resume, so a returning client continues
    /// its intent stream above this boundary instead of replaying old numbers.
    pub fn peer_intent_boundary(&self, peer: PeerId) -> Option<u32> {
        self.peers.get(&peer).and_then(|actions| actions.last_seq)
    }

    /// `true` when `peer` is a joined peer of the authority.
    pub fn has_peer(&self, peer: PeerId) -> bool {
        self.peers.contains_key(&peer)
    }

    pub(super) fn peer_can_act(&self, peer: PeerId) -> bool {
        self.peers.get(&peer).is_some_and(|actions| actions.joined && actions.alive)
    }

    pub(super) fn consume_peer_item(&mut self, peer: PeerId, section: &str) -> bool {
        self.peer_can_act(peer) && self.items.consume_peer_item(peer, section)
    }

    pub(super) fn peer_hp(&self, peer: PeerId) -> Option<f32> {
        self.peers.get(&peer).map(|actions| actions.hp)
    }

    pub(super) fn damage_peer(&mut self, peer: PeerId, amount: f32) -> Option<f32> {
        let actions = self.peers.get_mut(&peer)?;
        if !actions.joined || !actions.alive || !amount.is_finite() || amount <= 0. {
            return None;
        }
        actions.hp = (actions.hp - amount).max(0.);
        actions.alive = actions.hp > 0.;
        Some(actions.hp)
    }

    /// Marks the peer dead or respawns a dead peer at full health.
    pub fn set_peer_alive(&mut self, peer: PeerId, alive: bool) {
        if let Some(actions) = self.peers.get_mut(&peer) {
            if actions.alive != alive {
                actions.hp = if alive { 100. } else { 0. };
                actions.alive = alive;
            }
        }
    }

    /// Test hook: marks the peer as carrying a weapon (`false` refuses `Fire` / `Reload`).
    pub fn set_peer_armed(&mut self, peer: PeerId, armed: bool) {
        if let Some(actions) = self.peers.get_mut(&peer) {
            actions.armed = armed;
        }
    }

    /// Current ammo of `peer` (`None` for an unknown peer).
    pub fn peer_ammo(&self, peer: PeerId) -> Option<u32> {
        self.peers.get(&peer).map(|actions| actions.ammo)
    }

    /// `true` while `peer` is reloading at `now_ms`.
    pub fn peer_reloading(&self, peer: PeerId, now_ms: u64) -> bool {
        self.peers
            .get(&peer)
            .map_or(false, |actions| actions.reloading(now_ms))
    }

    /// Authoritative item store.
    pub fn items(&self) -> &ServerItems {
        &self.items
    }

    /// Mutable authoritative item store (tests / demo items).
    pub fn items_mut(&mut self) -> &mut ServerItems {
        &mut self.items
    }

    /// Installs the authoritative world items from the application item state.
    pub fn configure_items(&mut self, world: &[WorldItem], visuals: impl Fn(u32) -> Vec<u32>) {
        self.items = ServerItems::from_world(world, visuals);
    }

    /// Replicated item objects of the current authoritative item store.
    pub fn replicated_objects(&self) -> Vec<super::replication::ReplicatedObject> {
        self.items.replicated_objects()
    }

    /// Counters.
    pub fn stats(&self) -> &IntentStats {
        &self.stats
    }

    /// Wave 44E: serializable per-peer authority state (ammo, cooldowns, rate tokens, seq).
    pub fn save_peer_actions(&self) -> Vec<super::server_save::SavedPeerActions> {
        self.peers
            .iter()
            .map(|(&peer, actions)| super::server_save::SavedPeerActions {
                peer,
                joined: actions.joined,
                alive: actions.alive,
                hp: actions.hp,
                armed: actions.armed,
                ammo: actions.ammo,
                reload_until_ms: actions.reload_until_ms,
                last_fire_ms: actions.last_fire_ms,
                last_seq: actions.last_seq,
                tokens: actions.tokens,
                last_token_ms: actions.last_token_ms,
            })
            .collect()
    }

    /// Wave 44E: restores the intent authority from a server save: per-peer action state
    /// with the timers rebased from the saved session clock (`saved.now_ms`) onto the current
    /// one (`now_ms`), plus the authoritative item store (items, `taken_by` owners,
    /// inventories). Everything is validated before any live state changes.
    pub fn restore_state(
        &mut self,
        saved: super::server_save::SavedAuthority,
        items: super::server_save::SavedItems,
        now_ms: u64,
    ) -> Result<(), String> {
        super::server_save::validate_peer_actions(&saved.peers)?;
        super::server_save::validate_items(&items)?;
        let base = saved.now_ms;
        let mut peers = BTreeMap::new();
        for entry in saved.peers {
            let reload_until_ms = if entry.reload_until_ms > base {
                now_ms.saturating_add(entry.reload_until_ms - base)
            } else {
                0
            };
            let last_fire_ms = entry.last_fire_ms.and_then(|fire| {
                let elapsed = base.saturating_sub(fire);
                if elapsed < FIRE_COOLDOWN_MS {
                    Some(now_ms.saturating_sub(elapsed))
                } else {
                    None
                }
            });
            peers.insert(
                entry.peer,
                PeerActions {
                    joined: entry.joined,
                    alive: entry.alive,
                    hp: entry.hp,
                    armed: entry.armed,
                    ammo: entry.ammo,
                    reload_until_ms,
                    last_fire_ms,
                    last_seq: entry.last_seq,
                    // Credit idle time before the save, never offline time.
                    tokens: refill(entry.tokens, base.saturating_sub(entry.last_token_ms)),
                    last_token_ms: now_ms,
                },
            );
        }
        self.peers = peers;
        self.items = ServerItems {
            items: items.items,
            inventories: items.inventories.into_iter().collect(),
            diagnostics: Vec::new(),
            generations: BTreeMap::new(),
            next_generation: 0,
        };
        // Plan 69 C1: records written before the taken-flag split (or left by an owner
        // that is no longer in the restored session) name a peer id that is not a restored
        // live/held peer. Such ownership is migrated to "taken, no owner" and the stale
        // inventory is dropped, so a reused transport id never inherits it.
        self.items
            .inventories
            .retain(|peer, _| self.peers.contains_key(peer));
        for item in &mut self.items.items {
            if let Some(owner) = item.taken_by {
                if !self.peers.contains_key(&owner) {
                    item.taken_by = None;
                }
                item.taken = true;
            }
            if !item.taken {
                item.taken_by = None;
            }
        }
        Ok(())
    }

    /// Builds the Lua named event (`net_damage`, `net_death`, `net_item_picked`, `net_sound`,
    /// `net_anim_event`) of an authoritative event for the host and client bridges.
    pub fn publish_named_event(shared: &gwe_lua_api::SharedNet, event: &GameEvent) {
        use gwe_lua_api::EventValue;
        match event {
            GameEvent::Damage {
                target,
                amount,
                source,
            } => shared.push_named_event(
                "net_damage",
                vec![
                    ("target", EventValue::Num(f64::from(*target))),
                    ("amount", EventValue::Num(f64::from(*amount))),
                    ("source", EventValue::Num(f64::from(source.raw()))),
                ],
            ),
            GameEvent::Death {
                target,
                killer,
                killer_object,
            } => shared.push_named_event(
                "net_death",
                vec![
                    ("target", EventValue::Num(f64::from(*target))),
                    ("killer", EventValue::Num(f64::from(killer.raw()))),
                    ("killer_object", EventValue::Num(f64::from(*killer_object))),
                ],
            ),
            GameEvent::ItemPicked {
                item,
                peer,
                section,
            } => shared.push_named_event(
                "net_item_picked",
                vec![
                    ("item", EventValue::Num(f64::from(*item))),
                    ("peer", EventValue::Num(f64::from(peer.raw()))),
                    ("section", EventValue::Str(section.clone())),
                ],
            ),
            GameEvent::Sound {
                source,
                kind,
                position,
                radius,
            } => shared.push_named_event(
                "net_sound",
                vec![
                    ("source", EventValue::Num(f64::from(*source))),
                    ("kind", EventValue::Num(f64::from(*kind))),
                    ("x", EventValue::Num(f64::from(position[0]))),
                    ("y", EventValue::Num(f64::from(position[1]))),
                    ("z", EventValue::Num(f64::from(position[2]))),
                    ("radius", EventValue::Num(f64::from(*radius))),
                ],
            ),
            GameEvent::AnimEvent {
                object,
                clip,
                phase,
            } => shared.push_named_event(
                "net_anim_event",
                vec![
                    ("object", EventValue::Num(f64::from(*object))),
                    ("clip", EventValue::Num(f64::from(*clip))),
                    ("phase", EventValue::Num(f64::from(*phase))),
                ],
            ),
        }
    }

    /// Validates and applies one intent of `peer` at `now_ms` (session monotonic ms).
    ///
    /// Rejections leave the world, items and ammo untouched; only the peer's sequence and
    /// rate-bucket state advance (a rejected intent is never replayed).
    pub fn handle_intent(
        &mut self,
        peer: PeerId,
        intent: Intent,
        now_ms: u64,
        replication: &HostReplication,
        players: Option<&ServerPlayers>,
        mut sim: Option<&mut WorldSim>,
    ) -> Result<AcceptedIntent, IntentRejection> {
        self.stats.received += 1;
        // 1) peer identity: only joined client peers may act (fake/spoofed ids rejected).
        if !peer.is_client() || !self.peers.contains_key(&peer) {
            self.stats.note_reject(IntentRejectCode::UnknownPeer);
            return Err(IntentRejection::new(
                IntentRejectCode::UnknownPeer,
                format!("peer {} is not a joined client", peer.raw()),
            ));
        }
        // 2) sequence / rate per peer.
        {
            let actions = self
                .peers
                .get_mut(&peer)
                .expect("peer checked above");
            actions.finish_reload(now_ms);
            if let Some(last) = actions.last_seq {
                if !seq_after(intent.seq, last) {
                    self.stats.note_reject(IntentRejectCode::Duplicate);
                    return Err(IntentRejection::new(
                        IntentRejectCode::Duplicate,
                        format!(
                            "duplicate or stale intent seq {} (last {})",
                            intent.seq, last
                        ),
                    ));
                }
            }
            actions.last_seq = Some(intent.seq);
            let elapsed_ms = now_ms.saturating_sub(actions.last_token_ms);
            actions.last_token_ms = now_ms;
            actions.tokens = refill(actions.tokens, elapsed_ms);
            if actions.tokens < 1.0 {
                self.stats.note_reject(IntentRejectCode::RateLimited);
                return Err(IntentRejection::new(
                    IntentRejectCode::RateLimited,
                    format!(
                        "intent rate limit exceeded ({} burst, {}/s)",
                        INTENT_RATE_BURST, INTENT_RATE_PER_SEC
                    ),
                ));
            }
            actions.tokens -= 1.0;
        }
        // 3) structural validation (a defense-in-depth check for locally injected intents).
        if let Err(error) = intent.validate() {
            self.stats.note_reject(IntentRejectCode::Invalid);
            return Err(IntentRejection::new(
                IntentRejectCode::Invalid,
                format!("invalid intent: {error}"),
            ));
        }
        let result = match intent.kind {
            IntentKind::Reload => self.handle_reload(peer, now_ms),
            IntentKind::Fire => self.handle_fire(peer, &intent, now_ms, replication, players, &mut sim),
            IntentKind::Interact => {
                self.handle_interact(peer, &intent, now_ms, replication, players, sim)
            }
            IntentKind::Use => self.handle_use(peer, &intent, now_ms, replication, players, sim),
            IntentKind::Pickup => {
                self.handle_pickup(peer, &intent, now_ms, replication, players, sim)
            }
        };
        match &result {
            Ok(accepted) => {
                self.stats.accepted += 1;
                match accepted.kind {
                    IntentKind::Fire => self.stats.fire += 1,
                    IntentKind::Reload => self.stats.reload += 1,
                    IntentKind::Interact => self.stats.interact += 1,
                    IntentKind::Use => self.stats.use_item += 1,
                    IntentKind::Pickup => self.stats.pickup += 1,
                }
            }
            Err(rejection) => self.stats.note_reject(rejection.code),
        }
        result
    }

    fn handle_reload(&mut self, peer: PeerId, now_ms: u64) -> Result<AcceptedIntent, IntentRejection> {
        let actions = self.peers.get_mut(&peer).expect("peer checked");
        if !actions.alive {
            return Err(IntentRejection::new(
                IntentRejectCode::Unavailable,
                "peer is dead",
            ));
        }
        if !actions.armed {
            return Err(IntentRejection::new(
                IntentRejectCode::Unavailable,
                "no weapon",
            ));
        }
        if actions.reloading(now_ms) {
            return Err(IntentRejection::new(
                IntentRejectCode::Cooldown,
                "reload already in progress",
            ));
        }
        if actions.ammo >= MAX_AMMO {
            return Err(IntentRejection::new(
                IntentRejectCode::Unavailable,
                format!("magazine is full ({MAX_AMMO})"),
            ));
        }
        actions.reload_until_ms = now_ms.saturating_add(RELOAD_TIME_MS);
        Ok(AcceptedIntent {
            kind: IntentKind::Reload,
            events: Vec::new(),
            picked_visual_ids: Vec::new(),
            shot: None,
            killed_peer: None,
        })
    }

    fn handle_fire(
        &mut self,
        peer: PeerId,
        intent: &Intent,
        now_ms: u64,
        replication: &HostReplication,
        players: Option<&ServerPlayers>,
        sim: &mut Option<&mut WorldSim>,
    ) -> Result<AcceptedIntent, IntentRejection> {
        // Peer state checks (alive / armed / reload / cooldown / ammo).
        {
            let actions = self.peers.get_mut(&peer).expect("peer checked");
            if !actions.alive {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "peer is dead",
                ));
            }
            if !actions.armed {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no weapon",
                ));
            }
            if actions.reloading(now_ms) {
                return Err(IntentRejection::new(
                    IntentRejectCode::Cooldown,
                    "reload in progress",
                ));
            }
            if actions.ammo == 0 {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "out of ammo (reload first)",
                ));
            }
            if let Some(last) = actions.last_fire_ms {
                if now_ms.saturating_sub(last) < FIRE_COOLDOWN_MS {
                    return Err(IntentRejection::new(
                        IntentRejectCode::Cooldown,
                        format!(
                            "fire cooldown ({} ms since last shot, min {FIRE_COOLDOWN_MS} ms)",
                            now_ms.saturating_sub(last)
                        ),
                    ));
                }
            }
        }
        let shooter = players
            .and_then(|players| players.state_of(peer))
            .ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no authoritative player state for peer",
                )
            })?;
        let shooter_pos = shooter.position;
        let from = [
            shooter_pos[0],
            shooter_pos[1] + CHEST_HEIGHT,
            shooter_pos[2],
        ];
        let mut events = Vec::new();
        let mut damage_done = 0.0f32;
        let mut killed = false;
        let mut shot = None;
        let mut killed_peer = None;
        if intent.target != 0 {
            let target = resolve_live_target(replication, intent.target, sim.as_deref()).ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::UnknownTarget,
                    format!("unknown object {}", intent.target),
                )
            })?;
            let TargetObject::Npc(agent) = target else {
                return Err(IntentRejection::new(
                    IntentRejectCode::Invalid,
                    format!("object {} is not an NPC", intent.target),
                ));
            };
            let sim = sim.as_deref_mut().ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no simulation world on the host",
                )
            })?;
            if !sim.net_agent_alive(agent) {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    format!("agent {agent} is not alive"),
                ));
            }
            let live = sim.agent_position(agent).ok_or_else(|| {
                IntentRejection::new(IntentRejectCode::UnknownTarget, "missing target pose")
            })?;
            let live = [live.x, live.y, live.z];
            let (origin, target) = replication.observed_shot(peer, intent.tick, intent.target)
                .filter(|(old, pos)| shot_pose_near(*old, shooter_pos) && shot_pose_near(*pos, live))
                .map(|(old, pos)| ([old[0], old[1] + CHEST_HEIGHT, old[2]], pos))
                .unwrap_or((from, live));
            let goal = [target[0], target[1] + TARGET_CHEST_HEIGHT, target[2]];
            let distance = ((goal[0] - origin[0]).powi(2) + (goal[1] - origin[1]).powi(2)
                + (goal[2] - origin[2]).powi(2)).sqrt();
            if distance > MAX_FIRE_RANGE {
                return Err(IntentRejection::new(
                    IntentRejectCode::OutOfRange,
                    format!("target is {distance:.1} m away (max {MAX_FIRE_RANGE:.0} m)"),
                ));
            }
            // The NPC sim and server player physics own separate obstacles.
            // Test the same historical segment in both current collision worlds.
            let visible = sim.net_observed_los(origin, target)
                && players.is_some_and(|p| pickup_line_clear(p.world(), origin, goal, None));
            if !visible {
                return Err(IntentRejection::new(
                    IntentRejectCode::Blocked,
                    format!("no line of sight to object {} ({distance:.1} m)", intent.target),
                ));
            }
            let Some(outcome) = sim.apply_net_damage(agent, NET_SHOT_DAMAGE) else {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    format!("agent {agent} took no damage"),
                ));
            };
            shot = Some(super::shot_audio::ConfirmedShot { flight: None, source: peer, contact: None, from: origin, to: goal });
            damage_done = (outcome.hp_before - outcome.hp_after).max(0.0);
            killed = outcome.killed;
            events.push(GameEvent::Damage {
                target: intent.target,
                amount: damage_done,
                source: peer,
            });
            if killed {
                events.push(GameEvent::Death {
                    target: intent.target,
                    killer: peer,
                    killer_object: 0,
                });
            }
        } else if let Some((confirmed, victim)) =
            players.zip(sim.as_deref()).and_then(|(players, sim)| {
                players.trace_aimed_shot(shooter, intent.yaw, intent.pitch, &sim.physics, MAX_FIRE_RANGE)
            })
        {
            shot = Some(confirmed);
            if let Some(victim) = victim {
                let hp_before = self.peer_hp(victim).unwrap_or(0.);
                if let Some(hp_after) = self.damage_peer(victim, NET_SHOT_DAMAGE) {
                    damage_done = hp_before - hp_after;
                    if hp_before > 0. && hp_after == 0. {
                        killed_peer = Some(victim);
                        killed = true;
                    }
                }
            }
        }
        // Sound event of the shot (emitted for aim-only shots too).
        events.push(GameEvent::Sound {
            source: 0,
            kind: 0,
            position: [shooter_pos[0], shooter_pos[1] + CHEST_HEIGHT, shooter_pos[2]],
            radius: 60.0,
        });
        let actions = self.peers.get_mut(&peer).expect("peer checked");
        actions.ammo = actions.ammo.saturating_sub(1);
        actions.last_fire_ms = Some(now_ms);
        self.stats.damage += damage_done;
        if killed {
            self.stats.kills += 1;
        }
        Ok(AcceptedIntent {
            kind: IntentKind::Fire,
            events,
            picked_visual_ids: Vec::new(),
            shot,
            killed_peer,
        })
    }

    fn handle_interact(
        &mut self,
        peer: PeerId,
        intent: &Intent,
        _now_ms: u64,
        replication: &HostReplication,
        players: Option<&ServerPlayers>,
        sim: Option<&mut WorldSim>,
    ) -> Result<AcceptedIntent, IntentRejection> {
        // Dialog / trade belong to the host owner only: any client intent is rejected.
        if matches!(intent.context, InteractContext::Dialog | InteractContext::Trade)
            && peer != PeerId::SERVER
        {
            return Err(IntentRejection::new(
                IntentRejectCode::NotOwner,
                format!(
                    "{} is only allowed for the host owner (peer {} is a client)",
                    intent.context.name(),
                    peer.raw()
                ),
            ));
        }
        let target = resolve_live_target(replication, intent.target, sim.as_deref()).ok_or_else(|| {
            IntentRejection::new(
                IntentRejectCode::UnknownTarget,
                format!("unknown object {}", intent.target),
            )
        })?;
        let peer_pos = players
            .and_then(|players| players.state_of(peer))
            .map(|state| state.position)
            .ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no authoritative player state for peer",
                )
            })?;
        let distance = target_distance(target, &self.items, sim, peer_pos)?;
        if distance > MAX_INTERACT_RANGE {
            return Err(IntentRejection::new(
                IntentRejectCode::OutOfRange,
                format!(
                    "object {} is {distance:.1} m away (max {MAX_INTERACT_RANGE:.1} m)",
                    intent.target
                ),
            ));
        }
        Ok(AcceptedIntent {
            kind: IntentKind::Interact,
            events: vec![GameEvent::AnimEvent {
                object: intent.target,
                clip: 1,
                phase: 0.0,
            }],
            picked_visual_ids: Vec::new(),
            shot: None,
            killed_peer: None,
        })
    }

    fn handle_use(
        &mut self,
        peer: PeerId,
        intent: &Intent,
        _now_ms: u64,
        replication: &HostReplication,
        players: Option<&ServerPlayers>,
        sim: Option<&mut WorldSim>,
    ) -> Result<AcceptedIntent, IntentRejection> {
        let target = resolve_live_target(replication, intent.target, sim.as_deref()).ok_or_else(|| {
            IntentRejection::new(
                IntentRejectCode::UnknownTarget,
                format!("unknown object {}", intent.target),
            )
        })?;
        let peer_pos = players
            .and_then(|players| players.state_of(peer))
            .map(|state| state.position)
            .ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no authoritative player state for peer",
                )
            })?;
        let distance = target_distance(target, &self.items, sim, peer_pos)?;
        if distance > MAX_USE_RANGE {
            return Err(IntentRejection::new(
                IntentRejectCode::OutOfRange,
                format!(
                    "object {} is {distance:.1} m away (max {MAX_USE_RANGE:.1} m)",
                    intent.target
                ),
            ));
        }
        Ok(AcceptedIntent {
            kind: IntentKind::Use,
            events: vec![GameEvent::AnimEvent {
                object: intent.target,
                clip: 2,
                phase: 0.0,
            }],
            picked_visual_ids: Vec::new(),
            shot: None,
            killed_peer: None,
        })
    }

    fn handle_pickup(
        &mut self,
        peer: PeerId,
        intent: &Intent,
        _now_ms: u64,
        replication: &HostReplication,
        players: Option<&ServerPlayers>,
        _sim: Option<&mut WorldSim>,
    ) -> Result<AcceptedIntent, IntentRejection> {
        let target = resolve_target(replication, intent.target).ok_or_else(|| {
            IntentRejection::new(
                IntentRejectCode::UnknownTarget,
                format!("unknown object {}", intent.target),
            )
        })?;
        let TargetObject::Item(key) = target else {
            return Err(IntentRejection::new(
                IntentRejectCode::Invalid,
                format!("object {} is not an item", intent.target),
            ));
        };
        let taken = self.pickup_item(peer, key, players)?;
        Ok(AcceptedIntent {
            kind: IntentKind::Pickup,
            events: vec![GameEvent::ItemPicked {
                item: intent.target,
                peer,
                section: taken.section.clone(),
            }],
            picked_visual_ids: taken.visual_ids,
            shot: None,
            killed_peer: None,
        })
    }

    pub(super) fn pickup_item(
        &mut self,
        peer: PeerId,
        key: u64,
        players: Option<&ServerPlayers>,
    ) -> Result<ServerItem, IntentRejection> {
        let item = self.items.item(key).cloned().ok_or_else(|| {
            IntentRejection::new(
                IntentRejectCode::UnknownTarget,
                format!("unknown item object {key}"),
            )
        })?;
        if item.taken {
            let reason = match item.taken_by {
                Some(owner) if owner != peer => format!(
                    "item '{}' was already picked up by peer {}",
                    item.section,
                    owner.raw()
                ),
                _ => format!("item '{}' was already picked up", item.section),
            };
            return Err(IntentRejection::new(IntentRejectCode::Unavailable, reason));
        }
        let peer_pos = players
            .and_then(|players| players.state_of(peer))
            .map(|state| state.position)
            .ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no authoritative player state for peer",
                )
            })?;
        let dx = item.position[0] - peer_pos[0];
        let dy = item.position[1] - (peer_pos[1] + PICKUP_EYE_HEIGHT);
        let dz = item.position[2] - peer_pos[2];
        let horizontal = (dx * dx + dz * dz).sqrt();
        if !(horizontal.is_finite() && dy.is_finite())
            || horizontal > MAX_PICKUP_RANGE
            || dy.abs() > PICKUP_VERTICAL_TOLERANCE
        {
            return Err(IntentRejection::new(
                IntentRejectCode::OutOfRange,
                format!(
                    "item '{}' is {horizontal:.1} m away from the eye (max {MAX_PICKUP_RANGE:.1} m, vertical +/-{PICKUP_VERTICAL_TOLERANCE:.1} m, vertical offset {dy:.1} m)",
                    item.section
                ),
            ));
        }
        // Plan 55 B5: the item's accessible point (its centre; items have no
        // container representation and no physics collider in the server world
        // today) must be visible from the eye. `cast_ray_world` ignores every
        // character capsule — including the picking peer's own — while static
        // level geometry and movable bodies (a closed door) block the reach.
        let eye = [peer_pos[0], peer_pos[1] + PICKUP_EYE_HEIGHT, peer_pos[2]];
        if let Some(physics) = players.map(|players| players.world() as &dyn PhysicsWorld) {
            if !pickup_line_clear(physics, eye, item.position, None) {
                return Err(IntentRejection::new(
                    IntentRejectCode::Blocked,
                    format!(
                        "no line of sight to item '{}' ({horizontal:.1} m away)",
                        item.section
                    ),
                ));
            }
        }
        self.items.pickup(key, peer).ok_or_else(|| {
            IntentRejection::new(
                IntentRejectCode::Unavailable,
                format!("item '{}' is no longer available", item.section),
            )
        })
    }
}

pub(super) fn is_grenade(section: &str) -> bool {
    matches!(section, "grenade_rgd5" | "grenade_f1")
}

/// `true` when the straight segment from `from` (the picking player's eye) to `to`
/// (the item's accessible point, its centre) hits no obstacle in `physics` (plan 55
/// B5). The ray uses [`PhysicsWorld::cast_ray_world`], which skips every character
/// capsule (the picking peer and all NPCs) while static level geometry and movable
/// bodies (a closed door) stay solid. `own_body` is the item's own collider when the
/// item has one: a hit on it is the item itself, not an obstacle. A hit within
/// [`PICKUP_LOS_ENDPOINT_TOLERANCE`] of `to` (the floor under the item) does not
/// block. Mirrors the local pick (`gwe-app/src/items_app.rs::pickup_line_clear`).
fn pickup_line_clear(
    physics: &dyn PhysicsWorld,
    from: [f32; 3],
    to: [f32; 3],
    own_body: Option<BodyId>,
) -> bool {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    let dz = to[2] - from[2];
    let dist_sq = dx * dx + dy * dy + dz * dz;
    if !dist_sq.is_finite() {
        return false;
    }
    let dist = dist_sq.sqrt();
    if dist <= 1.0e-3 {
        return true;
    }
    let hit = physics.cast_ray_world(
        PhysVec3::new(from[0], from[1], from[2]),
        PhysVec3::new(dx, dy, dz),
        dist,
    );
    if !hit.hit {
        return true;
    }
    if own_body.is_some() && hit.body == own_body {
        return true;
    }
    hit.distance >= dist - PICKUP_LOS_ENDPOINT_TOLERANCE
}

// Do not combine a pre-teleport origin with a post-teleport target.
fn shot_pose_near(old: [f32; 3], live: [f32; 3]) -> bool {
    (old[0] - live[0]).powi(2) + (old[1] - live[1]).powi(2)
        + (old[2] - live[2]).powi(2) <= 16.0
}

/// Distance from the peer feet position to the target object (NPC chest or item position).
fn target_distance(
    target: TargetObject,
    items: &ServerItems,
    sim: Option<&mut WorldSim>,
    peer_pos: [f32; 3],
) -> Result<f32, IntentRejection> {
    match target {
        TargetObject::Npc(agent) => {
            let sim = sim.ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    "no simulation world on the host",
                )
            })?;
            if !sim.net_agent_alive(agent) {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    format!("agent {agent} is not alive"),
                ));
            }
            let from = [peer_pos[0], peer_pos[1] + CHEST_HEIGHT, peer_pos[2]];
            sim.net_agent_distance(from, agent).ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::UnknownTarget,
                    format!("invalid agent index {agent}"),
                )
            })
        }
        TargetObject::Item(key) => {
            let item = items.item(key).ok_or_else(|| {
                IntentRejection::new(
                    IntentRejectCode::UnknownTarget,
                    format!("unknown item key {key}"),
                )
            })?;
            if item.taken {
                return Err(IntentRejection::new(
                    IntentRejectCode::Unavailable,
                    format!("item '{}' was already picked up", item.section),
                ));
            }
            let dx = item.position[0] - peer_pos[0];
            let dy = item.position[1] - peer_pos[1];
            let dz = item.position[2] - peer_pos[2];
            let d = (dx * dx + dy * dy + dz * dz).sqrt();
            if d.is_finite() {
                Ok(d)
            } else {
                Err(IntentRejection::new(
                    IntentRejectCode::Invalid,
                    "target distance is not finite",
                ))
            }
        }
    }
}

fn sanitize(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// Client-side network event/replication counters + timing (for the HUD and status lines).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientEventStats {
    /// `GameEvents` packets received.
    pub packets: u64,
    /// Events whose effects were applied (first delivery only, plan 66 G1).
    pub events: u64,
    /// Damage events applied (effects only; HP comes from the snapshot replica).
    pub damage: u64,
    /// Death events applied (effects only; HP/flags come from the replica).
    pub deaths: u64,
    /// Item-picked events applied (effects only; despawn comes from the replica).
    pub picked: u64,
    /// Sound events applied.
    pub sounds: u64,
    /// Animation events applied.
    pub anims: u64,
    /// Events targeting an unknown replicated object (dropped).
    pub unknown_target: u64,
    /// Duplicate event deliveries suppressed by the client event ledger (plan 66 G1).
    pub duplicates: u64,
    /// `GameEvents` packets dropped as older than the applied event-stream tick
    /// (stale epoch/tick, plan 66 G1).
    pub stale_packets: u64,
    /// `IntentReject` messages received.
    pub rejects: u64,
    /// Server-side last rejection reason (client log/diagnostics).
    pub last_reject_reason: Option<String>,
}

/// Compact network indicator handed to the HUD (formatted in `hud_app`).
#[derive(Clone, Debug, PartialEq)]
pub struct NetIndicator {
    /// `true` for the host/listen server, `false` for a client.
    pub is_host: bool,
    /// `true` when the link is usable (host always true, client connected).
    pub connected: bool,
    /// Joined client slots (host) or `1` when connected (client).
    pub peers: usize,
    /// Maximum client slots (host) or `1` (client).
    pub max_clients: usize,
    /// Smoothed RTT in milliseconds (`0.0` before the first sample).
    pub rtt_ms: f32,
    /// Transport-dropped datagrams/packets counter.
    pub drops: u64,
}

/// Client-side scripted intent specification (`--net-script`), executed once connected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptStep {
    /// Real-time delay before the action (milliseconds).
    pub delay_ms: u64,
    /// Action to send (target `None` = nearest replicated object of the right kind).
    pub action: ScriptAction,
}

/// One scripted action (`--net-script`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptAction {
    /// `Fire` at the given object id or the nearest replicated NPC.
    Fire(Option<u32>),
    /// `Reload`.
    Reload,
    /// `Interact` with the target and context (`none`/`dialog`/`trade`/`use`).
    Interact(Option<u32>, InteractContext),
    /// `Use` the target.
    Use(Option<u32>),
    /// `Pickup` the given item or the nearest replicated item.
    Pickup(Option<u32>),
}

/// Parses a `--net-script` spec: comma-separated steps `wait:<ms>`, `fire[:<id>|nearest]`,
/// `reload`, `interact[:<id>|nearest][:<none|dialog|trade|use>]`, `use[:<id>|nearest]`,
/// `pickup[:<id>|nearest]`. Returns an error naming the offending token.
pub fn parse_script(spec: &str) -> Result<Vec<ScriptStep>, String> {
    let mut steps = Vec::new();
    let mut delay_ms = 0u64;
    for raw in spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let mut parts = token.split(':');
        let verb = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let first = parts.next().map(str::trim);
        let second = parts.next().map(str::trim);
        if parts.next().is_some() {
            return Err(format!("bad --net-script step '{token}': too many ':' parts"));
        }
        let parse_target = |value: Option<&str>| -> Result<Option<u32>, String> {
            match value {
                None | Some("") | Some("nearest") => Ok(None),
                Some(text) => text
                    .parse::<u32>()
                    .map(Some)
                    .map_err(|_| format!("bad --net-script target '{text}' in '{token}'")),
            }
        };
        match verb.as_str() {
            "wait" => {
                let ms = first
                    .unwrap_or("")
                    .parse::<u64>()
                    .map_err(|_| format!("bad --net-script wait '{token}' (expected wait:<ms>)"))?;
                delay_ms = delay_ms.saturating_add(ms);
            }
            "fire" => {
                steps.push(ScriptStep {
                    delay_ms,
                    action: ScriptAction::Fire(parse_target(first)?),
                });
                delay_ms = 0;
            }
            "reload" => {
                steps.push(ScriptStep {
                    delay_ms,
                    action: ScriptAction::Reload,
                });
                delay_ms = 0;
            }
            "interact" => {
                let context = match second {
                    None | Some("") | Some("none") => InteractContext::None,
                    Some("dialog") => InteractContext::Dialog,
                    Some("trade") => InteractContext::Trade,
                    Some("use") => InteractContext::Use,
                    Some(other) => {
                        return Err(format!(
                            "bad --net-script interact context '{other}' (none|dialog|trade|use)"
                        ))
                    }
                };
                steps.push(ScriptStep {
                    delay_ms,
                    action: ScriptAction::Interact(parse_target(first)?, context),
                });
                delay_ms = 0;
            }
            "use" => {
                steps.push(ScriptStep {
                    delay_ms,
                    action: ScriptAction::Use(parse_target(first)?),
                });
                delay_ms = 0;
            }
            "pickup" => {
                steps.push(ScriptStep {
                    delay_ms,
                    action: ScriptAction::Pickup(parse_target(first)?),
                });
                delay_ms = 0;
            }
            other => return Err(format!("unknown --net-script action '{other}'")),
        }
    }
    Ok(steps)
}

/// Parses the first `--net-script` step's trailing wait for tests.
#[allow(dead_code)]
pub fn script_total_wait_ms(steps: &[ScriptStep]) -> u64 {
    steps.iter().map(|step| step.delay_ms).sum()
}

/// Test helper: replacement `Instant`-based timer used by scripted clients.
#[derive(Clone, Copy, Debug)]
pub struct ScriptClock {
    last: Instant,
}

impl ScriptClock {
    /// Starts the clock.
    pub fn new() -> Self {
        Self {
            last: Instant::now(),
        }
    }

    /// Milliseconds elapsed since the last call (advances the clock).
    pub fn tick_ms(&mut self) -> u64 {
        let now = Instant::now();
        let ms = now.duration_since(self.last).as_millis() as u64;
        self.last = now;
        ms
    }
}

impl Default for ScriptClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds a `GameEvents` packet tick from the simulation tick (tests).
pub fn tick_of(raw: u64) -> Tick {
    Tick::new(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_net::{GameEventPacket, MAX_EVENTS_PER_PACKET};

    #[test]
    fn script_parser_accepts_all_actions_and_rejects_garbage() {
        let steps = parse_script(
            "wait:500,fire:nearest,reload,wait:250,pickup:65536,interact:65537:trade,use:65538",
        )
        .unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0].delay_ms, 500);
        assert_eq!(steps[0].action, ScriptAction::Fire(None));
        assert_eq!(steps[1].delay_ms, 0);
        assert_eq!(steps[1].action, ScriptAction::Reload);
        assert_eq!(steps[2].delay_ms, 250);
        assert_eq!(steps[2].action, ScriptAction::Pickup(Some(65536)));
        assert_eq!(
            steps[3].action,
            ScriptAction::Interact(Some(65537), InteractContext::Trade)
        );
        assert_eq!(steps[4].action, ScriptAction::Use(Some(65538)));
        assert_eq!(script_total_wait_ms(&steps), 750);

        assert!(parse_script("wait:abc").is_err());
        assert!(parse_script("dance").is_err());
        assert!(parse_script("fire:notanumber").is_err());
        assert!(parse_script("interact:1:party").is_err());
        assert!(parse_script("fire:1:2:3").is_err());
        assert!(parse_script("").unwrap().is_empty());
    }

    #[test]
    fn client_event_stats_defaults_are_zero() {
        let stats = ClientEventStats::default();
        assert_eq!(stats.packets, 0);
        assert_eq!(stats.events, 0);
        assert_eq!(stats.rejects, 0);
        assert!(stats.last_reject_reason.is_none());
    }

    #[test]
    fn target_resolution_uses_host_registry_ids() {
        // Build a HostReplication and publish one NPC + one item at fixed keys.
        use super::super::replication::ReplicatedObject;
        let mut rep = HostReplication::new(super::super::replication::ReplicationConfig::default());
        let object = |key: u64, kind: u16| ReplicatedObject {
            key,
            kind,
            state: gwe_net::ObjectState::default(),
            sector: None,
        };
        let _ = rep.replicate(Tick::new(1), &[object(0, KIND_NPC), object(ITEM_KEY_BASE + 5, KIND_ITEM)]);
        let npc_id = rep.object_id_of_key(0).unwrap();
        let item_id = rep.object_id_of_key(ITEM_KEY_BASE + 5).unwrap();
        assert_eq!(resolve_target(&rep, npc_id), Some(TargetObject::Npc(0)));
        assert_eq!(
            resolve_target(&rep, item_id),
            Some(TargetObject::Item(ITEM_KEY_BASE + 5))
        );
        assert_eq!(resolve_target(&rep, 0x1234_5678), None);
        assert_eq!(resolve_target(&rep, 0), None);
        assert!(rep.key_of_object_id(npc_id).is_some());
        assert_eq!(rep.kind_of_object_id(item_id), Some(KIND_ITEM));
    }

    #[test]
    fn event_packet_helpers_and_limits() {
        let events = vec![
            GameEvent::Damage {
                target: 0x1_0000,
                amount: 20.0,
                source: PeerId::new(1),
            },
            GameEvent::Sound {
                source: 0,
                kind: 0,
                position: [1.0, 2.0, 3.0],
                radius: 60.0,
            },
        ];
        let packet = GameEventPacket::new(tick_of(9), events);
        assert!(packet.validate().is_ok());
        assert!(MAX_EVENTS_PER_PACKET >= 2);
    }

    // ---- wave 22C: server authority validation / concurrency / ownership tests ----------

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    fn real_assets() -> bool {
        std::path::Path::new(REAL_ROOT)
            .join("gamedata")
            .join("levels")
            .is_dir()
    }

    fn flat_players() -> ServerPlayers {
        use crate::player::PlayerConfig;
        use crate::water_field::WaterField;
        use gwe_assets_xray::FoliageField;
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
        use gwe_physics_rapier::RapierPhysicsWorld;
        use gwe_render::ViewFocus;
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                    .at(PVec3::new(0.0, -0.5, 0.0))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        let focus = ViewFocus {
            center: glam::Vec3::new(0.0, 1.2, 0.0),
            radius: 3.0,
        };
        ServerPlayers::from_world(world, cfg, focus, FoliageField::empty(), WaterField::default())
    }

    /// Plan 55 B5: flat floor world plus static boxes `(centre, half_extents)` behind
    /// a `ServerPlayers` (no peers spawned yet). Mirrors [`flat_players`].
    fn players_with_boxes(boxes: &[([f32; 3], [f32; 3])]) -> ServerPlayers {
        use crate::player::PlayerConfig;
        use crate::water_field::WaterField;
        use gwe_assets_xray::FoliageField;
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
        use gwe_physics_rapier::RapierPhysicsWorld;
        use gwe_render::ViewFocus;
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                    .at(PVec3::new(0.0, -0.5, 0.0))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        for &(center, half) in boxes {
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(half[0], half[1], half[2]))
                        .at(PVec3::new(center[0], center[1], center[2])),
                )
                .unwrap();
        }
        world.step(1.0 / 60.0);
        let focus = ViewFocus {
            center: glam::Vec3::new(0.0, 1.2, 0.0),
            radius: 3.0,
        };
        ServerPlayers::from_world(world, cfg, focus, FoliageField::empty(), WaterField::default())
    }

    fn peer_state(peer: PeerId, position: [f32; 3]) -> gwe_net::PlayerState {
        gwe_net::PlayerState {
            gait_phase: None,
            peer,
            acked_seq: 0,
            position,
            velocity: [0.0; 3],
            yaw: 0.0,
            pitch: 0.0,
            grounded: true,
            flags: 0,
        }
    }

    fn replication_with(entries: &[(u64, u16)]) -> HostReplication {
        use super::super::replication::ReplicatedObject;
        let mut rep = HostReplication::new(super::super::replication::ReplicationConfig::default());
        let objects: Vec<ReplicatedObject> = entries
            .iter()
            .map(|&(key, kind)| ReplicatedObject {
                key,
                kind,
                state: gwe_net::ObjectState::default(),
                sector: None,
            })
            .collect();
        rep.replicate(Tick::new(1), &objects);
        rep
    }

    fn test_sim(agents: usize) -> Option<WorldSim> {
        if !real_assets() {
            return None;
        }
        let cfg = gwe_sim::sim::SimConfig {
            root: REAL_ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            no_nav: true,
            combat: true,
            ..Default::default()
        };
        WorldSim::new(&cfg).ok()
    }

    #[test]
    fn same_tick_respawn_retires_old_network_target_before_and_after_publish() {
        use super::super::replication::{npc_key, npc_slot, objects_from_sim};
        let key = npc_key((999_999, u32::MAX));
        assert_eq!(npc_slot(key), Some(999_999));
        assert!(key > ITEM_KEY_BASE + u64::from(u32::MAX));
        assert_eq!(npc_slot(ITEM_KEY_BASE), None);
        let Some(mut sim) = test_sim(3) else { return };
        let mut rep = HostReplication::new(super::super::replication::ReplicationConfig::default());
        let _ = rep.replicate(Tick::new(1), &objects_from_sim(&sim));
        let old = rep.object_id_of_key(1).unwrap();
        let other = rep.object_id_of_key(2).unwrap();
        assert!(sim.remove_agent(1));
        assert!(sim.respawn_agent(1, None));
        assert_eq!(resolve_live_target(&rep, old, Some(&sim)), None);
        let _ = rep.replicate(Tick::new(2), &objects_from_sim(&sim));
        assert_eq!(resolve_target(&rep, old), None);
        assert_eq!(rep.object_id_of_key(2), Some(other));
        let new = rep.object_id_of_key(npc_key((1, 2))).unwrap();
        assert_ne!(old, new);
        assert_eq!(resolve_live_target(&rep, new, Some(&sim)), Some(TargetObject::Npc(1)));
    }

    #[test]
    fn authority_rejects_unknown_peer_and_bad_sequences() {
        let mut auth = ServerAuthority::new();
        let rep = replication_with(&[]);
        let peer = PeerId::new(1);
        let intent = Intent::reload(1, Tick::new(1));
        // Not joined / server / NONE peers are rejected.
        for bad in [PeerId::new(9), PeerId::SERVER, PeerId::NONE] {
            let err = auth
                .handle_intent(bad, intent, 0, &rep, None, None)
                .unwrap_err();
            assert_eq!(err.code, IntentRejectCode::UnknownPeer, "{bad:?}");
            assert!(err.reason.contains("not a joined client"), "{}", err.reason);
        }
        // Joined peer: first intent consumes seq 5 (rejected because the magazine is full but
        // sequence is recorded); repeated / stale sequence numbers are Duplicate.
        auth.peer_joined(peer);
        let first = auth
            .handle_intent(peer, Intent::reload(5, Tick::new(1)), 0, &rep, None, None)
            .unwrap_err();
        assert_eq!(first.code, IntentRejectCode::Unavailable);
        for seq in [5u32, 4, 1] {
            let err = auth
                .handle_intent(peer, Intent::reload(seq, Tick::new(2)), 0, &rep, None, None)
                .unwrap_err();
            assert_eq!(err.code, IntentRejectCode::Duplicate, "seq {seq}");
            assert!(err.reason.contains("duplicate or stale"), "{}", err.reason);
        }
        assert_eq!(
            *auth.stats().rejected_by.get("duplicate").unwrap_or(&0),
            3
        );
        assert_eq!(
            *auth.stats().rejected_by.get("unknown-peer").unwrap_or(&0),
            3
        );
        // Sequence 6 is processed normally again.
        let err = auth
            .handle_intent(peer, Intent::reload(6, Tick::new(3)), 0, &rep, None, None)
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        // Peer left: further intents are UnknownPeer again.
        auth.peer_left(peer);
        let err = auth
            .handle_intent(peer, Intent::reload(7, Tick::new(4)), 0, &rep, None, None)
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::UnknownPeer);
    }

    #[test]
    fn authority_rate_limits_tokens_and_refills_over_time() {
        let mut auth = ServerAuthority::new();
        let rep = replication_with(&[]);
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let mut rate_limited = 0;
        for seq in 1..=11u32 {
            let err = auth
                .handle_intent(
                    peer,
                    Intent::reload(seq, Tick::new(u64::from(seq))),
                    1000,
                    &rep,
                    None,
                    None,
                )
                .unwrap_err();
            if err.code == IntentRejectCode::RateLimited {
                rate_limited += 1;
                assert!(err.reason.contains("rate limit"), "{}", err.reason);
            }
        }
        assert_eq!(rate_limited, 1, "burst of 10, 11th is rate limited");
        assert_eq!(*auth.stats().rejected_by.get("rate-limited").unwrap_or(&0), 1);
        // 100 ms later one token has been refilled (10/s) and the next intent is processed.
        let err = auth
            .handle_intent(peer, Intent::reload(12, Tick::new(12)), 1100, &rep, None, None)
            .unwrap_err();
        assert_ne!(err.code, IntentRejectCode::RateLimited);
        // Burst capacity is bounded: long idle does not accumulate more than 10 tokens.
        let mut accepted_like = 0;
        for seq in 20..30u32 {
            let result = auth.handle_intent(
                peer,
                Intent::reload(seq, Tick::new(u64::from(seq))),
                60_000,
                &rep,
                None,
                None,
            );
            if result
                .err()
                .map_or(false, |e| e.code != IntentRejectCode::RateLimited)
            {
                accepted_like += 1;
            }
        }
        assert_eq!(accepted_like, 10, "burst capped at 10");
        let err = auth
            .handle_intent(peer, Intent::reload(31, Tick::new(31)), 60_000, &rep, None, None)
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::RateLimited);
    }

    #[test]
    fn restart_preserves_remaining_fire_delay_idle_credit_and_sequence() {
        use super::super::server_save::{SavedAuthority, SavedItems};
        let mut auth = ServerAuthority::new();
        let rep = replication_with(&[]);
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        let fire = |auth: &mut ServerAuthority, seq: u32, elapsed| {
            auth.handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), 0, 0.0, 0.0),
                action_time(elapsed),
                &rep,
                Some(&players),
                None,
            )
        };
        fire(&mut auth, 1, 1000).unwrap();
        let ammo = auth.peers[&peer].ammo;
        let mut saved = SavedAuthority {
            now_ms: action_time(1200),
            peers: auth.save_peer_actions(),
        };
        saved.peers[0].tokens = 0.0;
        let mut restored = ServerAuthority::new();
        restored.restore_state(
            saved,
            SavedItems { items: Vec::new(), inventories: Vec::new() },
            action_time(0),
        ).unwrap();
        assert_eq!(restored.peers[&peer].tokens, 2.0);
        assert!(fire(&mut restored, 1, 0).is_err());
        assert_eq!(fire(&mut restored, 2, 49).unwrap_err().code, IntentRejectCode::Cooldown);
        assert_eq!(restored.peers[&peer].ammo, ammo);
        fire(&mut restored, 3, 50).unwrap();
        assert_eq!(restored.peers[&peer].ammo, ammo - 1);
    }

    #[test]
    fn authority_fire_checks_death_weapon_cooldown_ammo_and_reload_state() {
        let mut auth = ServerAuthority::new();
        let rep = replication_with(&[]);
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        let mut now = 10_000u64;
        let mut seq = 0u32;
        let mut fire = |auth: &mut ServerAuthority, now: u64, seq: &mut u32| {
            *seq += 1;
            auth.handle_intent(
                peer,
                Intent::fire(*seq, Tick::new(u64::from(*seq)), 0, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                None,
            )
        };
        // Dead peer.
        auth.set_peer_alive(peer, false);
        let err = fire(&mut auth, now, &mut seq).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("dead"), "{}", err.reason);
        auth.set_peer_alive(peer, true);
        // No weapon.
        auth.set_peer_armed(peer, false);
        let err = fire(&mut auth, now, &mut seq).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("no weapon"), "{}", err.reason);
        auth.set_peer_armed(peer, true);
        // Accepted aim-only shot.
        let ok = fire(&mut auth, now, &mut seq).unwrap();
        assert_eq!(ok.events.len(), 1);
        assert!(matches!(ok.events[0], GameEvent::Sound { radius, .. } if radius > 0.0));
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 1));
        // Cooldown: 100 ms later is too soon, state untouched.
        now += 100;
        let err = fire(&mut auth, now, &mut seq).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Cooldown);
        assert!(err.reason.contains("fire cooldown"), "{}", err.reason);
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 1));
        // 250 ms after the last accepted shot: accepted.
        now += 150;
        fire(&mut auth, now, &mut seq).unwrap();
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 2));
        // Drain the rest of the magazine.
        for _ in 0..(MAX_AMMO - 2) {
            now += FIRE_COOLDOWN_MS;
            fire(&mut auth, now, &mut seq).unwrap();
        }
        assert_eq!(auth.peer_ammo(peer), Some(0));
        now += FIRE_COOLDOWN_MS;
        let err = fire(&mut auth, now, &mut seq).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("out of ammo"), "{}", err.reason);
        // Reload starts a timer; a second reload and a shot during the reload are Cooldown.
        seq += 1;
        auth.handle_intent(
            peer,
            Intent::reload(seq, Tick::new(u64::from(seq))),
            now,
            &rep,
            Some(&players),
            None,
        )
        .unwrap();
        assert!(auth.peer_reloading(peer, now));
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::reload(seq, Tick::new(u64::from(seq))),
                now + 10,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Cooldown);
        assert!(err.reason.contains("reload already in progress"), "{}", err.reason);
        let err = fire(&mut auth, now + 20, &mut seq).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Cooldown);
        assert!(err.reason.contains("reload in progress"), "{}", err.reason);
        // After RELOAD_TIME_MS the magazine is full and another reload is refused.
        let after = now + RELOAD_TIME_MS + 1;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::reload(seq, Tick::new(u64::from(seq))),
                after,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("magazine is full"), "{}", err.reason);
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO));
        assert!(!auth.peer_reloading(peer, after));
        // A peer without an authoritative player state is refused cleanly.
        let peer2 = PeerId::new(2);
        auth.peer_joined(peer2);
        let err = auth
            .handle_intent(
                peer2,
                Intent::fire(1, Tick::new(1), 0, 0.0, 0.0),
                after,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("no authoritative player state"), "{}", err.reason);
    }

    #[test]
    fn authority_fire_validates_targets_range_ammo_and_applies_damage_when_sim_available() {
        let mut auth = ServerAuthority::new();
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let item_key = ITEM_KEY_BASE + 7;
        let rep = replication_with(&[(0, KIND_NPC), (1, KIND_NPC), (item_key, KIND_ITEM)]);
        let npc0 = rep.object_id_of_key(0).unwrap();
        let item_id = rep.object_id_of_key(item_key).unwrap();
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        let mut now = 20_000u64;
        let mut seq = 0u32;
        // Unknown target id.
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), 0x00AB_CDEF, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::UnknownTarget);
        // Item is not an NPC.
        now += FIRE_COOLDOWN_MS;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), item_id, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Invalid);
        assert!(err.reason.contains("not an NPC"), "{}", err.reason);
        // NPC target without a simulation world.
        now += FIRE_COOLDOWN_MS;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), npc0, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("no simulation world"), "{}", err.reason);
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO), "rejections spend no ammo");

        // Full authoritative shot flow with a real WorldSim (skipped without assets).
        let Some(mut sim) = test_sim(2) else {
            eprintln!("skipping sim shot flow: no game assets at {REAL_ROOT}");
            return;
        };
        assert_eq!(sim.agent_count(), 2);
        // Find an agent with a clear line of sight from a nearby chest-height point.
        let mut chosen: Option<(usize, [f32; 3])> = None;
        for agent in 0..sim.agent_count() {
            let pos = sim.agent_position(agent).unwrap();
            for offset in [
                [0.8f32, 0.6, 0.0],
                [0.0, 0.6, 0.8],
                [-0.8, 0.6, 0.0],
                [0.0, 1.0, 0.0],
            ] {
                let from = [pos.x + offset[0], pos.y + offset[1], pos.z + offset[2]];
                if sim.net_line_of_sight(from, agent) {
                    chosen = Some((agent, from));
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let Some((agent, from)) = chosen else {
            eprintln!("skipping sim shot flow: no clear LOS candidate");
            return;
        };
        let target_id = rep.object_id_of_key(agent as u64).unwrap();
        // Out of range: put the shooter far away.
        players.set_peer_state(
            peer,
            peer_state(peer, [from[0] + MAX_FIRE_RANGE + 50.0, from[1] - CHEST_HEIGHT, from[2]]),
        );
        now += FIRE_COOLDOWN_MS;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), target_id, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                Some(&mut sim),
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange);
        assert!(err.reason.contains("max"), "{}", err.reason);
        assert_eq!(sim.agent_hp(agent), 100.0);
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO));
        // In range: five 20-damage shots kill the 100 HP agent.
        players.set_peer_state(
            peer,
            peer_state(peer, [from[0], from[1] - CHEST_HEIGHT, from[2]]),
        );
        let mut damage_events = 0;
        let mut death_events = 0;
        for shot in 0..5 {
            if shot > 0 {
                now += FIRE_COOLDOWN_MS;
            }
            seq += 1;
            let accepted = auth
                .handle_intent(
                    peer,
                    Intent::fire(seq, Tick::new(u64::from(seq)), target_id, 0.0, 0.0),
                    now,
                    &rep,
                    Some(&players),
                    Some(&mut sim),
                )
                .unwrap();
            assert_eq!(accepted.kind, IntentKind::Fire);
            for event in &accepted.events {
                match event {
                    GameEvent::Damage { target, amount, source } => {
                        assert_eq!(*target, target_id);
                        assert_eq!(*source, peer);
                        assert!((*amount - NET_SHOT_DAMAGE).abs() < 1e-3);
                        damage_events += 1;
                    }
                    GameEvent::Death { target, killer, .. } => {
                        assert_eq!(*target, target_id);
                        assert_eq!(*killer, peer);
                        death_events += 1;
                    }
                    GameEvent::Sound { .. } => {}
                    other => panic!("unexpected event {other:?}"),
                }
            }
            assert_eq!(sim.agent_hp(agent), 100.0 - (shot + 1) as f32 * NET_SHOT_DAMAGE);
        }
        assert_eq!(damage_events, 5);
        assert_eq!(death_events, 1);
        assert!(!sim.net_agent_alive(agent));
        assert_eq!(auth.stats().kills, 1);
        assert!((auth.stats().damage - 100.0).abs() < 1e-3);
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 5));
        // Shooting a dead agent is refused.
        now += FIRE_COOLDOWN_MS;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), target_id, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                Some(&mut sim),
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("not alive"), "{}", err.reason);
    }

    #[test]
    fn authority_interact_and_use_enforce_owner_range_and_target_kind() {
        let mut auth = ServerAuthority::new();
        let mut items = ServerItems::default();
        let key7 = items.add_item(7, "medkit", 1, [2.0, 0.0, 0.0]);
        let key8 = items.add_item(8, "bandage", 1, [10.0, 0.0, 0.0]);
        auth.items = items;
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let rep = replication_with(&[(key7, KIND_ITEM), (key8, KIND_ITEM), (0, KIND_NPC)]);
        let item_near = rep.object_id_of_key(key7).unwrap();
        let item_far = rep.object_id_of_key(key8).unwrap();
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        let mut now = 30_000u64;
        let mut seq = 0u32;
        // Dialog / trade are rejected for clients even when the target is in reach.
        for context in [InteractContext::Dialog, InteractContext::Trade] {
            now += 1000;
            seq += 1;
            let err = auth
                .handle_intent(
                    peer,
                    Intent::interact(seq, Tick::new(u64::from(seq)), item_near, context),
                    now,
                    &rep,
                    Some(&players),
                    None,
                )
                .unwrap_err();
            assert_eq!(err.code, IntentRejectCode::NotOwner, "{context:?}");
            assert!(err.reason.contains("host owner"), "{}", err.reason);
        }
        // Plain interact in range is accepted with an AnimEvent.
        now += 1000;
        seq += 1;
        let accepted = auth
            .handle_intent(
                peer,
                Intent::interact(seq, Tick::new(u64::from(seq)), item_near, InteractContext::None),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap();
        assert_eq!(accepted.kind, IntentKind::Interact);
        assert!(matches!(
            accepted.events.as_slice(),
            [GameEvent::AnimEvent { object, clip: 1, .. }] if *object == item_near
        ));
        // Out of range interact and unknown object.
        now += 1000;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::interact(seq, Tick::new(u64::from(seq)), item_far, InteractContext::None),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange);
        now += 1000;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::interact(seq, Tick::new(u64::from(seq)), 0x00AB_CDEF, InteractContext::None),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::UnknownTarget);
        // Use: within 3 m accepted, beyond 3 m refused.
        now += 1000;
        seq += 1;
        let accepted = auth
            .handle_intent(
                peer,
                Intent::use_item(seq, Tick::new(u64::from(seq)), item_near),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap();
        assert_eq!(accepted.kind, IntentKind::Use);
        assert!(matches!(
            accepted.events.as_slice(),
            [GameEvent::AnimEvent { object, clip: 2, .. }] if *object == item_near
        ));
        now += 1000;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::use_item(seq, Tick::new(u64::from(seq)), item_far),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange);
        // Use on an NPC target requires a sim world / alive check (no sim here).
        let npc = rep.object_id_of_key(0).unwrap();
        now += 1000;
        seq += 1;
        let err = auth
            .handle_intent(
                peer,
                Intent::use_item(seq, Tick::new(u64::from(seq)), npc),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("no simulation world"), "{}", err.reason);
    }

    #[test]
    fn authority_pickup_is_single_winner_range_checked_and_assigns_peer_inventory() {
        let mut auth = ServerAuthority::new();
        let mut items = ServerItems::default();
        let key7 = items.add_item(7, "medkit", 2, [1.0, 0.0, 0.0]);
        let key8 = items.add_item(8, "bandage", 1, [10.0, 0.0, 0.0]);
        auth.items = items;
        let peer1 = PeerId::new(1);
        let peer2 = PeerId::new(2);
        auth.peer_joined(peer1);
        auth.peer_joined(peer2);
        let rep = replication_with(&[(key7, KIND_ITEM), (key8, KIND_ITEM), (0, KIND_NPC)]);
        let item_id = rep.object_id_of_key(key7).unwrap();
        let far_id = rep.object_id_of_key(key8).unwrap();
        let npc_id = rep.object_id_of_key(0).unwrap();
        let mut players = flat_players();
        players.add_peer(peer1).unwrap();
        players.add_peer(peer2).unwrap();
        players.set_peer_state(peer1, peer_state(peer1, [0.0, 0.0, 0.0]));
        players.set_peer_state(peer2, peer_state(peer2, [0.0, 0.0, 0.0]));
        let mut now = 40_000u64;
        // Out of range pickup.
        let err = auth
            .handle_intent(
                peer1,
                Intent::pickup(1, Tick::new(1), far_id),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange);
        assert!(err.reason.contains("max"), "{}", err.reason);
        // NPC / unknown targets are rejected.
        now += 1000;
        let err = auth
            .handle_intent(
                peer1,
                Intent::pickup(2, Tick::new(2), npc_id),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Invalid);
        now += 1000;
        let err = auth
            .handle_intent(
                peer1,
                Intent::pickup(3, Tick::new(3), 0x00AB_CDEF),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::UnknownTarget);
        // First peer wins the item.
        now += 1000;
        let accepted = auth
            .handle_intent(
                peer1,
                Intent::pickup(4, Tick::new(4), item_id),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap();
        assert_eq!(accepted.kind, IntentKind::Pickup);
        assert!(matches!(
            accepted.events.as_slice(),
            [GameEvent::ItemPicked { item, peer, section }]
                if *item == item_id && *peer == peer1 && section == "medkit"
        ));
        assert_eq!(auth.items().peer_inventory(peer1), &[("medkit".to_owned(), 2)]);
        assert_eq!(auth.items().item(key7).unwrap().taken_by, Some(peer1));
        assert_eq!(auth.items().peer_inventory(peer2), &[]);
        // Second peer (same moment) is rejected and the world is unchanged.
        let err = auth
            .handle_intent(
                peer2,
                Intent::pickup(1, Tick::new(1), item_id),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        assert!(err.reason.contains("already picked up by peer 1"), "{}", err.reason);
        assert_eq!(auth.items().item(key7).unwrap().taken_by, Some(peer1));
        assert_eq!(auth.items().peer_inventory(peer2), &[]);
        // Repeated pickup by the same peer is rejected too.
        now += 1000;
        let err = auth
            .handle_intent(
                peer1,
                Intent::pickup(5, Tick::new(5), item_id),
                now,
                &rep,
                Some(&players),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable);
        // Picked-up item disappears from the replicated item objects (next snapshot despawns).
        let live_keys: Vec<u64> = auth
            .replicated_objects()
            .into_iter()
            .map(|object| object.key)
            .collect();
        assert!(!live_keys.contains(&key7));
        assert!(live_keys.contains(&key8));
        assert_eq!(auth.stats().pickup, 1);
        // Peer inventory is dropped when the peer leaves; the item stays taken
        // without a binding to the freed transport id (plan 69 C1).
        auth.peer_left(peer1);
        assert_eq!(auth.items().peer_inventory(peer1), &[]);
        let item = auth.items().item(key7).unwrap();
        assert!(item.taken, "item stays out of the world");
        assert_eq!(item.taken_by, None, "no owner left in the session");
    }

    #[test]
    fn authority_pickup_checks_line_of_sight_and_aligned_range() {
        let mut auth = ServerAuthority::new();
        let mut items = ServerItems::default();
        // Peer feet at [0, 0, 0] -> eye at [0, 1.7, 0]; a narrow wall stands at
        // z = -0.5 covering x in [-0.15, 0.15] (plan 55 B5).
        let key_hidden = items.add_item(7, "medkit", 2, [0.0, 1.4, -1.0]);
        let key_visible = items.add_item(8, "bandage", 1, [0.9, 1.4, -1.0]);
        let key_floor = items.add_item(9, "bread", 1, [0.9, 4.0, -1.0]);
        let key_edge_in = items.add_item(10, "ammo_9x18_fmj", 1, [1.99, 1.4, 0.0]);
        let key_edge_out = items.add_item(11, "ammo_9x18_fmj", 1, [2.01, 1.4, 0.0]);
        auth.items = items;
        let rep = replication_with(&[
            (key_hidden, KIND_ITEM),
            (key_visible, KIND_ITEM),
            (key_floor, KIND_ITEM),
            (key_edge_in, KIND_ITEM),
            (key_edge_out, KIND_ITEM),
        ]);
        let id_of = |key: u64| rep.object_id_of_key(key).unwrap();
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let mut players =
            players_with_boxes(&[([0.0, 1.6, -0.5], [0.15, 1.0, 0.05])]);
        players.add_peer(peer).unwrap();
        // The spawned peer capsule stays where `add_peer` put it (the eye is inside
        // it); the reach ray skips every character capsule, so it cannot block.
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        let mut seq = 0u32;
        let mut now = 70_000u64;
        let mut pickup = |auth: &mut ServerAuthority, target: u32| {
            seq += 1;
            now += 1000;
            auth.handle_intent(
                peer,
                Intent::pickup(seq, Tick::new(u64::from(seq)), target),
                now,
                &rep,
                Some(&players),
                None,
            )
        };

        // 1) Item behind the thin wall: rejected, nothing mutated.
        let err = pickup(&mut auth, id_of(key_hidden)).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Blocked, "{}", err.reason);
        assert!(err.reason.contains("line of sight"), "{}", err.reason);
        assert_eq!(auth.items().item(key_hidden).unwrap().taken_by, None);
        assert_eq!(auth.items().peer_inventory(peer), &[] as &[(String, u32)]);
        assert_eq!(auth.stats().pickup, 0);

        // 2) Item on another floor (> 2 m vertically from the eye): out of range.
        let err = pickup(&mut auth, id_of(key_floor)).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange, "{}", err.reason);
        assert!(err.reason.contains("max"), "{}", err.reason);

        // 3) Range boundary: 1.99 m is accepted, 2.01 m is out of range.
        let err = pickup(&mut auth, id_of(key_edge_out)).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::OutOfRange, "{}", err.reason);
        let accepted = pickup(&mut auth, id_of(key_edge_in)).unwrap();
        assert_eq!(accepted.kind, IntentKind::Pickup);
        assert_eq!(
            auth.items().item(key_edge_in).unwrap().taken_by,
            Some(peer)
        );
        // Repeat pickup of the same item is rejected without a second inventory entry.
        let err = pickup(&mut auth, id_of(key_edge_in)).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Unavailable, "{}", err.reason);
        assert!(err.reason.contains("already picked up"), "{}", err.reason);

        // 4) The item beside the wall is visible and picked.
        let accepted = pickup(&mut auth, id_of(key_visible)).unwrap();
        assert_eq!(accepted.kind, IntentKind::Pickup);
        assert_eq!(auth.items().item(key_visible).unwrap().taken_by, Some(peer));
        assert_eq!(auth.items().peer_inventory(peer).len(), 2);
        assert_eq!(auth.stats().pickup, 2);
    }

    #[test]
    fn authority_pickup_door_closed_blocks_open_allows() {
        let run = |boxes: &[([f32; 3], [f32; 3])]| -> Result<AcceptedIntent, IntentRejection> {
            let mut auth = ServerAuthority::new();
            let mut items = ServerItems::default();
            let key = items.add_item(7, "medkit", 1, [0.0, 1.4, -1.0]);
            auth.items = items;
            let rep = replication_with(&[(key, KIND_ITEM)]);
            let item_id = rep.object_id_of_key(key).unwrap();
            let peer = PeerId::new(1);
            auth.peer_joined(peer);
            let mut players = players_with_boxes(boxes);
            players.add_peer(peer).unwrap();
            players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
            let result = auth.handle_intent(
                peer,
                Intent::pickup(1, Tick::new(1), item_id),
                80_000,
                &rep,
                Some(&players),
                None,
            );
            // Rejected: the item is still in the world, nobody owns it.
            if result.is_err() {
                assert_eq!(auth.items().item(key).unwrap().taken_by, None);
                assert_eq!(auth.stats().pickup, 0);
            }
            result
        };
        // Closed door (a static body between the eye and the item) blocks the pick.
        let err = run(&[([0.0, 1.5, -0.5], [1.0, 1.5, 0.05])]).unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Blocked, "{}", err.reason);
        // Open door (removed body, same world layout without it) allows the pick.
        let accepted = run(&[]).unwrap();
        assert_eq!(accepted.kind, IntentKind::Pickup);
    }

    #[test]
    fn shot_pose_rejects_teleport_and_nonfinite_positions() {
        assert!(shot_pose_near([4., 0., 0.], [0.; 3]));
        assert!(!shot_pose_near([3., 3., 0.], [0.; 3]));
        assert!(!shot_pose_near([f32::NAN, 0., 0.], [0.; 3]));
    }

    #[test]
    fn pickup_line_clear_ignores_own_collider_and_open_door() {
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let eye = [0.0, 1.6, 0.0];
        let item = [0.0, 1.4, -1.2];
        let mut world = RapierPhysicsWorld::new();
        // Closed door between the eye and the item.
        let door = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.5, 0.05)).at(PVec3::new(
                    0.0, 1.5, -0.5,
                )),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        assert!(!pickup_line_clear(&world, eye, item, None));
        // Open door: the body is removed from the world.
        world.remove_body(door).unwrap();
        world.step(1.0 / 60.0);
        assert!(pickup_line_clear(&world, eye, item, None));
        // The item's own collider blocks only when it is not declared as `own_body`.
        let own = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.25, 0.25, 0.25)).at(
                    PVec3::new(item[0], item[1], item[2]),
                ),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        assert!(!pickup_line_clear(&world, eye, item, None));
        assert!(pickup_line_clear(&world, eye, item, Some(own)));
    }

    #[test]
    fn authority_publishes_named_lua_events_with_documented_fields() {
        let shared = gwe_lua_api::SharedNet::new();
        let events = vec![
            GameEvent::Damage {
                target: 0x1_0000,
                amount: 20.0,
                source: PeerId::new(1),
            },
            GameEvent::Death {
                target: 0x1_0000,
                killer: PeerId::new(1),
                killer_object: 0,
            },
            GameEvent::ItemPicked {
                item: 0x1_0001,
                peer: PeerId::new(2),
                section: "medkit".into(),
            },
            GameEvent::Sound {
                source: 0,
                kind: 0,
                position: [1.0, 2.0, 3.0],
                radius: 60.0,
            },
            GameEvent::AnimEvent {
                object: 0x1_0002,
                clip: 1,
                phase: 0.5,
            },
        ];
        for event in &events {
            ServerAuthority::publish_named_event(&shared, event);
        }
        let queued = shared.take_incoming_events();
        let names: Vec<&str> = queued.iter().map(|event| event.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "net_damage",
                "net_death",
                "net_item_picked",
                "net_sound",
                "net_anim_event"
            ]
        );
        let fields: Vec<Vec<&str>> = queued
            .iter()
            .map(|event| event.fields.iter().map(|(key, _)| key.as_str()).collect())
            .collect();
        assert_eq!(fields[0], vec!["target", "amount", "source"]);
        assert_eq!(fields[1], vec!["target", "killer", "killer_object"]);
        assert_eq!(fields[2], vec!["item", "peer", "section"]);
        assert_eq!(fields[3], vec!["source", "kind", "x", "y", "z", "radius"]);
        assert_eq!(fields[4], vec!["object", "clip", "phase"]);
        assert_eq!(queued[0].fields[0].1, gwe_lua_api::EventValue::Num(65536.0));
        assert_eq!(queued[2].fields[2].1, gwe_lua_api::EventValue::Str("medkit".into()));
    }
    #[test]
    fn authority_duplicate_replay_never_repeats_damage_or_pickup() {
        let mut auth = ServerAuthority::new();
        let mut items = ServerItems::default();
        let key = items.add_item(7, "medkit", 2, [0.0, 0.0, 0.0]);
        auth.items = items;
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let rep = replication_with(&[(0, KIND_NPC), (key, KIND_ITEM)]);
        let item_id = rep.object_id_of_key(key).unwrap();
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));

        // Aim-only shot accepted once; replaying the exact same sequence spends nothing.
        let fire = Intent::fire(1, Tick::new(1), 0, 0.0, 0.0);
        auth.handle_intent(peer, fire, 50_000, &rep, Some(&players), None)
            .unwrap();
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 1));
        for replay_at in [50_000u64, 50_500, 60_000] {
            let err = auth
                .handle_intent(peer, fire, replay_at, &rep, Some(&players), None)
                .unwrap_err();
            assert_eq!(err.code, IntentRejectCode::Duplicate, "at {replay_at}");
            assert!(err.reason.contains("duplicate or stale"), "{}", err.reason);
        }
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO - 1));
        assert_eq!(auth.stats().fire, 1);
        assert_eq!(*auth.stats().rejected_by.get("duplicate").unwrap_or(&0), 3);

        // Pickup accepted once; replaying it does not duplicate the inventory entry.
        let pickup = Intent::pickup(2, Tick::new(2), item_id);
        let accepted = auth
            .handle_intent(peer, pickup, 51_000, &rep, Some(&players), None)
            .unwrap();
        assert!(matches!(
            accepted.events.as_slice(),
            [GameEvent::ItemPicked { item, peer: p, .. }] if *item == item_id && *p == peer
        ));
        let err = auth
            .handle_intent(peer, pickup, 52_000, &rep, Some(&players), None)
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Duplicate);
        assert_eq!(
            auth.items().peer_inventory(peer),
            &[("medkit".to_owned(), 2)],
            "replayed pickup must not double the stack"
        );
        assert_eq!(auth.stats().pickup, 1);
        assert_eq!(auth.stats().accepted, 2);
    }

    #[test]
    fn authority_rejects_invalid_intents_and_non_finite_aim_without_mutation() {
        let mut auth = ServerAuthority::new();
        let mut items = ServerItems::default();
        let key = items.add_item(7, "medkit", 1, [0.0, 0.0, 0.0]);
        auth.items = items;
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let rep = replication_with(&[(key, KIND_ITEM)]);
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));

        let bad = [
            Intent::fire(1, Tick::new(1), 0, f32::NAN, 0.0),
            Intent::fire(2, Tick::new(2), 0, 0.0, f32::INFINITY),
            Intent::fire(3, Tick::new(3), 0xFFFF_FFFF, 0.0, 0.0),
            Intent::pickup(4, Tick::new(4), 0),
            Intent::use_item(5, Tick::new(5), 0),
            Intent::interact(6, Tick::new(6), 0, InteractContext::None),
        ];
        for intent in bad {
            let err = auth
                .handle_intent(peer, intent, 60_000, &rep, Some(&players), None)
                .unwrap_err();
            assert_eq!(err.code, IntentRejectCode::Invalid, "{intent:?}");
            assert!(err.reason.contains("invalid intent"), "{}", err.reason);
        }
        assert_eq!(auth.peer_ammo(peer), Some(MAX_AMMO), "no ammo spent");
        assert_eq!(auth.items().items()[0].taken_by, None, "item untouched");
        assert_eq!(auth.stats().accepted, 0);
        assert_eq!(auth.stats().rejected, 6);
    }

    #[test]
    fn authority_fire_race_between_two_peers_kills_npc_once() {
        let Some(mut sim) = test_sim(1) else {
            eprintln!("skipping fire race sim flow: no game assets at {REAL_ROOT}");
            return;
        };
        let Some(agent) = (0..sim.agent_count()).next() else {
            return;
        };
        let pos = sim.agent_position(agent).unwrap();
        let mut chosen = None;
        for offset in [
            [0.8f32, 0.6, 0.0],
            [0.0, 0.6, 0.8],
            [-0.8, 0.6, 0.0],
            [0.0, 1.0, 0.0],
        ] {
            let from = [pos.x + offset[0], pos.y + offset[1], pos.z + offset[2]];
            if sim.net_line_of_sight(from, agent) {
                chosen = Some(from);
                break;
            }
        }
        let Some(from) = chosen else {
            eprintln!("skipping fire race: no clear LOS candidate");
            return;
        };
        // Left at 20 HP: the next accepted shot is lethal.
        assert_eq!(sim.apply_net_damage(agent, 80.0).unwrap().hp_after, 20.0);

        let peer1 = PeerId::new(1);
        let peer2 = PeerId::new(2);
        let mut auth = ServerAuthority::new();
        auth.peer_joined(peer1);
        auth.peer_joined(peer2);
        let rep = replication_with(&[(agent as u64, KIND_NPC)]);
        let target_id = rep.object_id_of_key(agent as u64).unwrap();
        let mut players = flat_players();
        players.add_peer(peer1).unwrap();
        players.add_peer(peer2).unwrap();
        let feet = [from[0], from[1] - CHEST_HEIGHT, from[2]];
        players.set_peer_state(peer1, peer_state(peer1, feet));
        players.set_peer_state(peer2, peer_state(peer2, feet));

        // Both clients fire at the same instant (same timestamp, same target, same tick).
        let now = 70_000u64;
        let first = auth.handle_intent(
            peer1,
            Intent::fire(1, Tick::new(1), target_id, 0.0, 0.0),
            now,
            &rep,
            Some(&players),
            Some(&mut sim),
        );
        let second = auth.handle_intent(
            peer2,
            Intent::fire(1, Tick::new(1), target_id, 0.0, 0.0),
            now,
            &rep,
            Some(&players),
            Some(&mut sim),
        );
        let winner = match (first, second) {
            (Ok(accepted), Err(rejected)) => {
                assert_eq!(rejected.code, IntentRejectCode::Unavailable);
                assert!(rejected.reason.contains("not alive"), "{}", rejected.reason);
                let damage = accepted
                    .events
                    .iter()
                    .filter(|event| matches!(event, GameEvent::Damage { .. }))
                    .count();
                let deaths = accepted
                    .events
                    .iter()
                    .filter(|event| matches!(event, GameEvent::Death { .. }))
                    .count();
                assert_eq!(damage, 1, "one damage event for the lethal shot");
                assert_eq!(deaths, 1, "one death event for the lethal shot");
                peer1
            }
            (Err(rejected), Ok(accepted)) => {
                assert_eq!(rejected.code, IntentRejectCode::Unavailable);
                assert!(rejected.reason.contains("not alive"), "{}", rejected.reason);
                let damage = accepted
                    .events
                    .iter()
                    .filter(|event| matches!(event, GameEvent::Damage { .. }))
                    .count();
                let deaths = accepted
                    .events
                    .iter()
                    .filter(|event| matches!(event, GameEvent::Death { .. }))
                    .count();
                assert_eq!(damage, 1);
                assert_eq!(deaths, 1);
                peer2
            }
            other => panic!("exactly one simultaneous shot must win: {other:?}"),
        };
        assert_eq!(sim.agent_hp(agent), 0.0, "NPC died once");
        assert!(!sim.net_agent_alive(agent));
        assert_eq!(auth.stats().kills, 1, "death applied once");
        assert_eq!(auth.stats().fire, 1, "one shot accepted");
        assert_eq!(auth.stats().accepted, 1);
        assert!((auth.stats().damage - 20.0).abs() < 1e-3);
        let winner_ammo = if winner == peer1 {
            auth.peer_ammo(peer1)
        } else {
            auth.peer_ammo(peer2)
        };
        let loser_ammo = if winner == peer1 {
            auth.peer_ammo(peer2)
        } else {
            auth.peer_ammo(peer1)
        };
        assert_eq!(winner_ammo, Some(MAX_AMMO - 1));
        assert_eq!(loser_ammo, Some(MAX_AMMO), "loser spends no ammo");
        // Replaying the winner's lethal intent later never damages the corpse again.
        let err = auth
            .handle_intent(
                winner,
                Intent::fire(1, Tick::new(1), target_id, 0.0, 0.0),
                now + 10_000,
                &rep,
                Some(&players),
                Some(&mut sim),
            )
            .unwrap_err();
        assert_eq!(err.code, IntentRejectCode::Duplicate);
        assert_eq!(sim.agent_hp(agent), 0.0);
        assert_eq!(auth.stats().kills, 1);
    }

    #[test]
    fn authority_intent_and_event_cost_microbench() {
        use gwe_net::{GameEventPacket, NetMessage, MAX_EVENTS_PER_PACKET};
        let mut auth = ServerAuthority::new();
        let peer = PeerId::new(1);
        auth.peer_joined(peer);
        let rep = replication_with(&[]);
        let mut players = flat_players();
        players.add_peer(peer).unwrap();
        players.set_peer_state(peer, peer_state(peer, [0.0, 0.0, 0.0]));
        // Warm up.
        let mut now = 100_000u64;
        let mut seq = 0u32;
        for _ in 0..16 {
            seq += 1;
            now += FIRE_COOLDOWN_MS;
            let _ = auth.handle_intent(
                peer,
                Intent::fire(seq, Tick::new(u64::from(seq)), 0, 0.0, 0.0),
                now,
                &rep,
                Some(&players),
                None,
            );
        }
        let iterations = 2000u32;
        let started = Instant::now();
        for _ in 0..iterations {
            if auth.peer_ammo(peer) == Some(0) {
                seq += 1;
                auth.handle_intent(
                    peer,
                    Intent::reload(seq, Tick::new(u64::from(seq))),
                    now,
                    &rep,
                    Some(&players),
                    None,
                )
                .expect("reload accepted");
                now += RELOAD_TIME_MS;
            }
            seq += 1;
            now += FIRE_COOLDOWN_MS;
            let accepted = auth
                .handle_intent(
                    peer,
                    Intent::fire(seq, Tick::new(u64::from(seq)), 0, 0.0, 0.0),
                    now,
                    &rep,
                    Some(&players),
                    None,
                )
                .expect("aim-only shot accepted");
            std::hint::black_box(&accepted);
        }
        let per_intent_us = started.elapsed().as_secs_f64() * 1e6 / f64::from(iterations);

        // Wire cost of a full 32-event packet (encode + decode + validate).
        let events: Vec<GameEvent> = (0..MAX_EVENTS_PER_PACKET)
            .map(|i| GameEvent::Damage {
                target: 0x1_0000 + i as u32,
                amount: 20.0,
                source: peer,
            })
            .collect();
        let packet = GameEventPacket::new(Tick::new(1), events);
        let message = NetMessage::GameEvents(packet);
        let rounds = 2000u32;
        let started = Instant::now();
        for _ in 0..rounds {
            let wire = message.encode_envelope();
            let decoded = NetMessage::decode_envelope(&wire).expect("decode");
            std::hint::black_box(&decoded);
        }
        let elapsed = started.elapsed().as_secs_f64() * 1e6;
        let per_event_us = elapsed / (f64::from(rounds) * MAX_EVENTS_PER_PACKET as f64);
        println!(
            "22C cost: authority intent {per_intent_us:.3} us/intent (accepted fire, players+cooldown+token); events wire {per_event_us:.3} us/event (32-event packet encode+decode, {:.2} us/packet)",
            elapsed / f64::from(rounds)
        );
        assert!(per_intent_us < 25.0, "authority intent too slow: {per_intent_us:.2} us");
        assert!(per_event_us < 5.0, "event codec too slow: {per_event_us:.2} us/event");
    }
}

    #[test]
    fn duplicate_world_items_are_rejected_and_replacement_checks_generation() {
        let world = |spawn_id: u32, section: &str, count: u32| WorldItem {
            spawn_id,
            section: section.to_owned(),
            count,
            position: [0.0, 0.0, 0.0],
            visual_index: None,
            taken: false,
        };
        let items = ServerItems::from_world(
            &[
                world(7, "medkit", 1),
                world(7, "bandage", 1),
                world(8, "bread", 0),
                world(9, "ammo_9x18_fmj", 2),
            ],
            |_| Vec::new(),
        );
        let keys: Vec<u64> = items.items().iter().map(|i| i.key).collect();
        assert_eq!(keys, vec![ITEM_KEY_BASE + 7, ITEM_KEY_BASE + 9]);
        assert_eq!(items.diagnostics().len(), 2);
        assert!(items
            .diagnostics()
            .iter()
            .any(|d| d.spawn_id == 7 && d.kind == ItemIssueKind::DuplicateSpawnId));
        assert!(items
            .diagnostics()
            .iter()
            .any(|d| d.spawn_id == 8 && d.kind == ItemIssueKind::ZeroCount));

        let mut store = ServerItems::default();
        let key = store.add_item(7, "medkit", 1, [1.0, 0.0, 0.0]);
        // A double spawn is rejected before mutation: the first item stays
        // untouched and the rejection is recorded.
        let dup = store.add_item(7, "bandage", 5, [9.0, 9.0, 9.0]);
        assert_eq!(dup, key);
        assert_eq!(store.items().len(), 1);
        assert_eq!(store.item(key).unwrap().section, "medkit");
        assert_eq!(store.item(key).unwrap().count, 1);
        assert_eq!(store.diagnostics().len(), 1);
        // Explicit replacement requires the current generation.
        let gen1 = store.generation(key).unwrap();
        assert!(matches!(
            store.replace_item(7, "ammo_9x18_fmj", 2, [2.0, 0.0, 0.0], None),
            Err(ItemReplaceError::MissingKey)
        ));
        store
            .replace_item(7, "ammo_9x18_fmj", 2, [2.0, 0.0, 0.0], Some(gen1))
            .unwrap();
        let gen2 = store.generation(key).unwrap();
        assert_ne!(gen1, gen2);
        assert_eq!(store.item(key).unwrap().section, "ammo_9x18_fmj");
        assert_eq!(store.items().len(), 1);
        // A stale replacement is refused before any mutation.
        assert!(matches!(
            store.replace_item(7, "medkit", 1, [0.0; 3], Some(gen1)),
            Err(ItemReplaceError::StaleGeneration { expected, actual })
                if expected == gen1 && actual == gen2
        ));
        assert_eq!(store.item(key).unwrap().section, "ammo_9x18_fmj");
        // Replacing a missing key needs `expected = None`.
        assert!(matches!(
            store.replace_item(8, "bread", 1, [0.0; 3], Some(gen1)),
            Err(ItemReplaceError::MissingKey)
        ));
        store.replace_item(8, "bread", 1, [0.0; 3], None).unwrap();
        assert!(store.item(ITEM_KEY_BASE + 8).is_some());
    }


/// Inventory follows the current session, not a frozen level.
pub struct TravelItems(super::server_save::SavedItems);

impl super::NetSession {
    /// Capture only world loot, without retaining reusable peer ids.
    pub fn freeze_travel_items(&self) -> Result<Vec<u8>, String> {
        let mut items = self.wave22c.authority.items().items.clone();
        for item in &mut items {
            item.taken |= item.taken_by.take().is_some();
        }
        super::server_save::encode_items_section(&super::server_save::SavedItems {
            items,
            inventories: Vec::new(),
        })
    }

    /// Validate the destination before beginning the reliable transfer.
    pub fn stage_travel_items(&self, frozen: Option<&[u8]>) -> Result<TravelItems, String> {
        let mut saved = match frozen {
            Some(data) => super::server_save::decode_items_section(data)?,
            None => super::server_save::SavedItems { items: Vec::new(), inventories: Vec::new() },
        };
        if !saved.inventories.is_empty() || saved.items.iter().any(|i| i.taken_by.is_some()) {
            return Err("frozen loot contains stale peer bindings".into());
        }
        saved.inventories = self.wave22c.authority.items().inventories.iter().map(|(p, v)| (*p, v.clone())).collect();
        super::server_save::validate_items(&saved)?;
        Ok(TravelItems(saved))
    }

    /// Call immediately after travel_finish and configuring the map defaults.
    pub fn install_travel_items(&mut self, staged: TravelItems, restored: bool) {
        let dest = self.wave22c.authority.items_mut();
        if restored {
            dest.items = staged.0.items;
            dest.generations.clear();
            dest.next_generation = 0;
        }
        dest.inventories = staged.0.inventories.into_iter().collect();
    }
}
