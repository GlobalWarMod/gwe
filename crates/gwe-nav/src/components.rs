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

use crate::graph::Node;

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
/// closure of the condensation DAG.
pub(crate) fn strong_components(nodes: &[Node]) -> ComponentIndex {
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
        build_reach(nodes, &ids, count)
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
fn build_reach(nodes: &[Node], ids: &[u32], count: u32) -> (Option<Vec<u64>>, usize) {
    let c = count as usize;
    let words = (c + 63) / 64;
    // Count cross-component edges per source component.
    let mut offsets = vec![0u32; c + 1];
    for (u, node) in nodes.iter().enumerate() {
        let cu = ids[u];
        for &to in &node.links[..node.degree as usize] {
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
        for &to in &node.links[..node.degree as usize] {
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
