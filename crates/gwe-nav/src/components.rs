//! Connected components of a [`crate::NavGraph`]:
//!
//! * weak components — undirected connectivity (union-find over the links),
//!   used by [`crate::NodeFilter::component`] to restrict a query to the
//!   physical island/level of a reference node;
//! * strong components — directed mutual reachability (iterative Tarjan) plus
//!   the reachability closure of the condensation DAG, used as an `O(1)`
//!   negative check of the A* (`from` cannot reach `to` ⇒ `Unreachable`
//!   without a single expansion).
//!
//! Both indices are one `u32` per node, built once (lazily through
//! `OnceLock`, eagerly by [`crate::NavGraph::parse_level_ai`]) in `O(V + E)`
//! time and without any allocation proportional to the query.
//!
//! # Restricted link profiles (plan 58, G2)
//!
//! Forbidding steep links (`PathOptions::allow_steep = false`) removes edges
//! from the graph, so the all-links strong components are only a *positive*
//! witness: a pair they separate may still be connected without the forbidden
//! links. [`strong_components_no_steep`] builds the same index over the allowed
//! edges of a [`SteepFilter`]; [`ProfileKey`] identifies the effective edge set
//! (it is the cache key of the restricted index, so a profile change
//! invalidates the cached reachability matrix) and [`MaskFailureCache`] is the
//! short failure cache for dynamic per-query access masks.

use crate::filter::{PreparedSteep, SteepThreshold};
use crate::graph::{Node, NodeId};
use crate::search::PathOptions;

/// Compact component ids, one per node id.
#[derive(Debug)]
pub(crate) struct ComponentIndex {
    pub(crate) ids: Vec<u32>,
    pub(crate) count: u32,
    /// Precomputed reachability on the condensation DAG of a strong-component
    /// index: `words` `u64` words per component, bit `b` of component `a` at
    /// `reach[a * words + b / 64] >> (b % 64)`. `None` for weak components or
    /// when the graph has more than [`MAX_REACH_COMPONENTS`] components.
    pub(crate) reach: Option<Vec<u64>>,
    pub(crate) words: usize,
}

/// Upper bound of strong components for which the quadratic reachability
/// bitsets are precomputed (`4096^2 / 8 = 2 MB`); larger graphs fall back to
/// the plain A* exhaustive search for the negative check.
const MAX_REACH_COMPONENTS: u32 = 4096;

/// Work bound (popped nodes) of the reachability search that proves a masked
/// pair unreachable; above it the query returns `None` and the A* runs.
pub(crate) const MASK_REACH_BUDGET: u32 = 4096;

/// Number of entries of the masked-failure ring cache.
pub(crate) const MASK_FAILURE_CACHE_LEN: usize = 64;

/// Number of restricted-profile indices kept in the [`crate::NavGraph`] cache.
pub(crate) const PROFILE_CACHE_SLOTS: usize = 2;

/// Effective allowed-edge set of a query: the key of the cached component
/// index and of the masked failure cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileKey {
    /// Every link is allowed (the reachability of the unrestricted graph).
    All,
    /// Links steep under the threshold are forbidden. The threshold is stored
    /// normalized and bit-exact (`max_dy <= 0`/non-finite → `INFINITY`, an
    /// inactive angle → `0.0`), so thresholds with the same effect share a key.
    NoSteep { max_dy: u32, angle_deg: u32 },
}

impl ProfileKey {
    /// Profile of a query's link policy: a penalty on steep links keeps them
    /// traversable, so only `allow_steep = false` restricts the edge set.
    pub(crate) fn from_options(opts: &PathOptions) -> ProfileKey {
        if opts.allow_steep {
            return ProfileKey::All;
        }
        let max_dy = if opts.steep.max_dy.is_finite() && opts.steep.max_dy > 0.0 {
            opts.steep.max_dy
        } else {
            f32::INFINITY
        };
        let angle = if opts.steep.max_angle_deg.is_finite()
            && opts.steep.max_angle_deg > 0.0
            && opts.steep.max_angle_deg < 90.0
        {
            opts.steep.max_angle_deg
        } else {
            0.0
        };
        ProfileKey::NoSteep {
            max_dy: max_dy.to_bits(),
            angle_deg: angle.to_bits(),
        }
    }

    /// Steep-link filter of this profile (`None` = every link allowed).
    pub(crate) fn steep_filter(self) -> Option<SteepFilter> {
        match self {
            ProfileKey::All => None,
            ProfileKey::NoSteep { max_dy, angle_deg } => {
                let max_dy = f32::from_bits(max_dy);
                let angle_deg = f32::from_bits(angle_deg);
                if max_dy.to_bits() == SteepThreshold::DEFAULT.max_dy.to_bits()
                    && angle_deg.to_bits() == SteepThreshold::DEFAULT.max_angle_deg.to_bits()
                {
                    // The default threshold is precomputed as a per-node bitmask.
                    Some(SteepFilter::DefaultMask)
                } else {
                    let threshold = SteepThreshold {
                        max_dy,
                        max_angle_deg: angle_deg,
                    };
                    Some(SteepFilter::Prepared(PreparedSteep::new(&threshold)))
                }
            }
        }
    }
}

/// Steep-link predicate used while building a restricted component index.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SteepFilter {
    /// [`SteepThreshold::DEFAULT`]: use the precomputed `Node::steep_mask`.
    DefaultMask,
    /// Any other threshold: evaluate the link geometry on the fly.
    Prepared(PreparedSteep),
}

impl SteepFilter {
    /// Whether the outgoing link in `slot` of node `from` to `to` is steep.
    #[inline]
    fn is_steep(self, nodes: &[Node], from: &Node, slot: usize, to: NodeId) -> bool {
        match self {
            SteepFilter::DefaultMask => (from.steep_mask >> slot) & 1 != 0,
            SteepFilter::Prepared(prepared) => {
                prepared.is_steep_pos(from.pos, nodes[to as usize].pos)
            }
        }
    }
}

/// One proven-negative masked reachability answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaskFailureEntry {
    pub(crate) from: NodeId,
    pub(crate) to: NodeId,
    /// Fingerprint of the access mask the answer was proven under.
    pub(crate) mask_hash: u64,
    pub(crate) key: ProfileKey,
}

/// Short ring cache of proven-negative masked reachability answers.
///
/// Entries are keyed by the mask fingerprint, so a changed mask (a door that
/// opened, a node unblocked) never reuses an old failure; the cache only
/// bounds the work of repeating the *same* masked query.
#[derive(Debug, Default)]
pub(crate) struct MaskFailureCache {
    entries: Vec<MaskFailureEntry>,
    next: usize,
}

impl MaskFailureCache {
    pub(crate) fn contains(
        &self,
        from: NodeId,
        to: NodeId,
        mask_hash: u64,
        key: ProfileKey,
    ) -> bool {
        self.entries.iter().any(|e| {
            e.from == from && e.to == to && e.mask_hash == mask_hash && e.key == key
        })
    }

    pub(crate) fn insert(&mut self, entry: MaskFailureEntry) {
        if let Some(slot) = self.entries.iter_mut().find(|e| {
            e.from == entry.from
                && e.to == entry.to
                && e.mask_hash == entry.mask_hash
                && e.key == entry.key
        }) {
            *slot = entry;
            return;
        }
        if self.entries.len() < MASK_FAILURE_CACHE_LEN {
            self.entries.push(entry);
            self.next = self.entries.len() % MASK_FAILURE_CACHE_LEN;
        } else {
            self.entries[self.next] = entry;
            self.next = (self.next + 1) % MASK_FAILURE_CACHE_LEN;
        }
    }
}

/// Small cache of restricted-profile component indices (LRU over
/// [`PROFILE_CACHE_SLOTS`] slots): a profile switch rebuilds the index once,
/// a repeated query with a cached profile reuses it without allocation.
#[derive(Debug, Default)]
pub(crate) struct ProfileCache {
    slots: Vec<ProfileSlot>,
}

#[derive(Debug)]
struct ProfileSlot {
    key: ProfileKey,
    index: std::sync::Arc<ComponentIndex>,
}

impl ProfileCache {
    pub(crate) fn get(&self, key: ProfileKey) -> Option<std::sync::Arc<ComponentIndex>> {
        self.slots
            .iter()
            .find(|s| s.key == key)
            .map(|s| std::sync::Arc::clone(&s.index))
    }

    pub(crate) fn insert(&mut self, key: ProfileKey, index: std::sync::Arc<ComponentIndex>) {
        if let Some(slot) = self.slots.iter_mut().find(|s| s.key == key) {
            slot.index = index;
            return;
        }
        if self.slots.len() >= PROFILE_CACHE_SLOTS {
            self.slots.remove(0);
        }
        self.slots.push(ProfileSlot { key, index });
    }
}

/// Deterministic fingerprint of an access mask (FNV-1a over the flags).
///
/// The masked queries are rare (doors, per-request masks), so the `O(mask)`
/// pass is acceptable; it is allocation-free and makes a changed mask miss the
/// failure cache instead of returning a stale negative answer.
pub(crate) fn mask_fingerprint(blocked: &[bool]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &flag in blocked {
        hash ^= flag as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash ^= blocked.len() as u64;
    hash.wrapping_mul(PRIME)
}

/// Weak (undirected) components via union-find with path halving.
pub(crate) fn weak_components(nodes: &[Node]) -> ComponentIndex {
    let n = nodes.len();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    let mut size = vec![1u32; n];

    fn find(parent: &mut [u32], mut x: u32) -> u32 {
        while parent[x as usize] != x {
            // Path halving keeps the trees flat without recursion.
            let grand = parent[parent[x as usize] as usize];
            parent[x as usize] = grand;
            x = grand;
        }
        x
    }

    for (id, node) in nodes.iter().enumerate() {
        // `a` must track the current root after every union: merging into a
        // larger tree can move the root away from `a` (plan 58, G3).
        let mut a = find(&mut parent, id as u32);
        for &to in &node.links[..node.degree as usize] {
            let b = find(&mut parent, to);
            if a != b {
                let (root_a, root_b) = if size[a as usize] >= size[b as usize] {
                    (a, b)
                } else {
                    (b, a)
                };
                parent[root_b as usize] = root_a;
                size[root_a as usize] += size[root_b as usize];
                a = root_a;
            }
        }
    }

    // Assign compact ids in ascending node order (deterministic, no hash map).
    let mut root_label = vec![u32::MAX; n];
    let mut ids = vec![0u32; n];
    let mut count = 0u32;
    for id in 0..n {
        let root = find(&mut parent, id as u32) as usize;
        if root_label[root] == u32::MAX {
            root_label[root] = count;
            count += 1;
        }
        ids[id] = root_label[root];
    }
    ComponentIndex {
        ids,
        count,
        reach: None,
        words: 0,
    }
}

/// Strong (directed) components via iterative Tarjan (no recursion, so a
/// 223k-node `factory` graph cannot overflow the stack) plus the reachability
/// closure of the condensation DAG. Every link is allowed.
pub(crate) fn strong_components(nodes: &[Node]) -> ComponentIndex {
    strong_components_filtered(nodes, None)
}

/// Strong components of the graph without the links rejected by `filter`
/// (plan 58, G2: the forbid-steep profile).
pub(crate) fn strong_components_no_steep(nodes: &[Node], filter: SteepFilter) -> ComponentIndex {
    strong_components_filtered(nodes, Some(filter))
}

fn strong_components_filtered(nodes: &[Node], filter: Option<SteepFilter>) -> ComponentIndex {
    let n = nodes.len();
    let mut index = vec![u32::MAX; n];
    let mut low = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut ids = vec![u32::MAX; n];
    let mut stack: Vec<u32> = Vec::with_capacity(n.min(4096));
    // Explicit DFS call stack: (node, next outgoing link slot).
    let mut call: Vec<(u32, u8)> = Vec::with_capacity(n.min(4096));
    let mut next_index = 0u32;
    let mut count = 0u32;

    for start in 0..n as u32 {
        if index[start as usize] != u32::MAX {
            continue;
        }
        index[start as usize] = next_index;
        low[start as usize] = next_index;
        next_index += 1;
        stack.push(start);
        on_stack[start as usize] = true;
        call.push((start, 0));

        while let Some(&(v, slot)) = call.last() {
            let node = &nodes[v as usize];
            let degree = node.degree;
            if slot < degree {
                call.last_mut().unwrap().1 += 1;
                let w = node.links[slot as usize];
                if let Some(f) = filter {
                    if f.is_steep(nodes, node, slot as usize, w) {
                        continue;
                    }
                }
                let wi = w as usize;
                if index[wi] == u32::MAX {
                    index[wi] = next_index;
                    low[wi] = next_index;
                    next_index += 1;
                    stack.push(w);
                    on_stack[wi] = true;
                    call.push((w, 0));
                } else if on_stack[wi] {
                    low[v as usize] = low[v as usize].min(index[wi]);
                }
            } else {
                call.pop();
                if low[v as usize] == index[v as usize] {
                    loop {
                        let w = stack.pop().expect("Tarjan stack underflow");
                        on_stack[w as usize] = false;
                        ids[w as usize] = count;
                        if w == v {
                            break;
                        }
                    }
                    count += 1;
                }
                if let Some(&(parent, _)) = call.last() {
                    low[parent as usize] = low[parent as usize].min(low[v as usize]);
                }
            }
        }
    }

    let (reach, words) = if count <= MAX_REACH_COMPONENTS {
        build_reach(nodes, &ids, count, filter)
    } else {
        (None, 0)
    };
    ComponentIndex {
        ids,
        count,
        reach,
        words,
    }
}

/// Bitset reachability of the condensation DAG: cross-component edges are
/// collected into a CSR, the DAG is finished in DFS post-order (children
/// before parents) and `reach[c] = {c} ∪ ⋃ reach[successor]`.
fn build_reach(
    nodes: &[Node],
    ids: &[u32],
    count: u32,
    filter: Option<SteepFilter>,
) -> (Option<Vec<u64>>, usize) {
    let c = count as usize;
    let words = (c + 63) / 64;
    // Count cross-component edges per source component.
    let mut offsets = vec![0u32; c + 1];
    for (u, node) in nodes.iter().enumerate() {
        let cu = ids[u];
        for (slot, &to) in node.links[..node.degree as usize].iter().enumerate() {
            if let Some(f) = filter {
                if f.is_steep(nodes, node, slot, to) {
                    continue;
                }
            }
            if ids[to as usize] != cu {
                offsets[cu as usize + 1] += 1;
            }
        }
    }
    for i in 0..c {
        offsets[i + 1] += offsets[i];
    }
    let total = offsets[c] as usize;
    let mut cursor = offsets[..c].to_vec();
    let mut edges = vec![0u32; total];
    for (u, node) in nodes.iter().enumerate() {
        let cu = ids[u];
        for (slot, &to) in node.links[..node.degree as usize].iter().enumerate() {
            if let Some(f) = filter {
                if f.is_steep(nodes, node, slot, to) {
                    continue;
                }
            }
            let cv = ids[to as usize];
            if cv != cu {
                let slot = cursor[cu as usize] as usize;
                edges[slot] = cv;
                cursor[cu as usize] += 1;
            }
        }
    }

    // Iterative DFS post-order of the condensation DAG.
    let mut state = vec![0u8; c];
    let mut order: Vec<u32> = Vec::with_capacity(c);
    let mut dfs: Vec<(u32, u32)> = Vec::new();
    for start in 0..count {
        if state[start as usize] != 0 {
            continue;
        }
        state[start as usize] = 1;
        dfs.push((start, offsets[start as usize]));
        while let Some(&(v, ei)) = dfs.last() {
            let end = offsets[v as usize + 1];
            if ei < end {
                let w = edges[ei as usize];
                dfs.last_mut().unwrap().1 = ei + 1;
                if state[w as usize] == 0 {
                    state[w as usize] = 1;
                    dfs.push((w, offsets[w as usize]));
                }
            } else {
                state[v as usize] = 2;
                order.push(v);
                dfs.pop();
            }
        }
    }

    let mut reach = vec![0u64; c * words];
    for &comp in &order {
        let base = comp as usize * words;
        reach[base + (comp as usize >> 6)] |= 1u64 << (comp & 63);
        let start = offsets[comp as usize] as usize;
        let end = offsets[comp as usize + 1] as usize;
        for &succ in &edges[start..end] {
            let succ_base = succ as usize * words;
            for w in 0..words {
                let bits = reach[succ_base + w];
                reach[base + w] |= bits;
            }
        }
    }
    (Some(reach), words)
}
