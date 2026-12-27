//! Attachment tree state and operations (plan 47 §2B, brief §3.4.3, A1–A2):
//! [`AttachmentTree`], socket resolution, `can_attach` with rejection codes,
//! `attach` / `detach` / `replace`, recursive detach, required sockets,
//! whitelists, conflict zones, orientation and default addon spawning.

use std::fmt;

use crate::attachment::defs::*;
use crate::attachment::types::*;

/// Nested sockets of a container addon: the explicit definitions of the
/// config plus a synthetic `slot_1` for structural addons (`attachment` /
/// other) when `provided_slot_type` is set but no explicit `slot_1` was
/// declared (the engine derives nested sockets from the model bones `slot_N`;
/// without bones the provided type is the best data). Scopes, laser modules
/// and silencers get nested sockets only when the config declares them.
pub fn nested_socket_defs(def: &AttachmentDef) -> Vec<SocketDef> {
    let mut out: Vec<SocketDef> = def.sockets.clone();
    let structural = matches!(def.kind, AddonKind::Attachment | AddonKind::Other(_));
    if structural {
        if let Some(provided) = def.provides.first() {
            if !out.iter().any(|s| s.id.eq_ignore_ascii_case("slot_1")) {
                out.insert(
                    0,
                    SocketDef {
                        id: "slot_1".to_owned(),
                        mount: provided.clone(),
                        ui_label: Some("slot_1".to_owned()),
                        ..SocketDef::default()
                    },
                );
            }
        }
    }
    out
}

/// Path of a socket: `parent == None` is a root socket of the weapon, a
/// `Some(node)` is a nested socket of the container addon at `node`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SocketPath {
    /// Container node (`None` for weapon root sockets).
    pub parent: Option<AttachId>,
    /// Socket name (`slot_1`, `slot_mag`, ...).
    pub socket: SocketId,
}

impl SocketPath {
    /// Root socket of the weapon.
    pub fn root(socket: &str) -> Self {
        Self {
            parent: None,
            socket: socket.to_ascii_lowercase(),
        }
    }

    /// Nested socket of the container node `parent`.
    pub fn nested(parent: AttachId, socket: &str) -> Self {
        Self {
            parent: Some(parent),
            socket: socket.to_ascii_lowercase(),
        }
    }

    /// True for a weapon root socket.
    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }
}

impl fmt::Display for SocketPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.parent {
            Some(parent) => write!(f, "#{parent}/{}", self.socket),
            None => f.write_str(&self.socket),
        }
    }
}

/// One installed addon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachNode {
    /// Deterministic node id (1-based, never reused inside one tree).
    pub id: AttachId,
    /// Addon section (lower-case).
    pub section: SectionId,
    /// Parent node (`None` = installed on the weapon root socket).
    pub parent: Option<AttachId>,
    /// Socket the addon sits in.
    pub socket: SocketId,
    /// Left / right orientation.
    pub ort: Ort,
    /// Child node ids in installation order.
    pub children: Vec<AttachId>,
    /// Installed by `spawn_defaults` (`was_inited_in_default_slots`).
    pub from_defaults: bool,
}

/// Tree of the addons installed on one weapon instance.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentTree {
    /// Nodes in creation (id) order.
    pub nodes: Vec<AttachNode>,
    /// `default_addons_was_loaded`: [`spawn_defaults`] runs once per instance.
    pub defaults_spawned: bool,
    next_id: AttachId,
    /// Mutation generation: bumped on every node insert or subtree removal.
    /// [`crate::attachment::AttachPlan::revision`] captures it when the plan is
    /// built, so [`crate::attachment::attach`] rejects a stale plan instead of
    /// installing a second node into an already occupied socket.
    revision: u64,
}

impl Default for AttachmentTree {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachmentTree {
    /// Empty tree.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            defaults_spawned: false,
            next_id: 1,
            revision: 0,
        }
    }

    /// Tree restored from saved nodes (e.g. a save file); `next_id` continues
    /// after the highest restored id so ids stay deterministic.
    pub fn from_nodes(nodes: Vec<AttachNode>, defaults_spawned: bool) -> Self {
        let next_id = nodes.iter().map(|n| n.id).max().unwrap_or(0) + 1;
        Self {
            nodes,
            defaults_spawned,
            next_id: next_id.max(1),
            revision: 0,
        }
    }

    /// Tree generation counter ([`AttachmentTree`] mutation revision).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Number of installed addons.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// True when no addon is installed.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Node by id.
    pub fn node(&self, id: AttachId) -> Option<&AttachNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Mutable node by id.
    pub fn node_mut(&mut self, id: AttachId) -> Option<&mut AttachNode> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    /// Root node ids in id order.
    pub fn roots(&self) -> Vec<AttachId> {
        self.nodes
            .iter()
            .filter(|n| n.parent.is_none())
            .map(|n| n.id)
            .collect()
    }

    /// Child ids of a node (empty slice when the node is unknown).
    pub fn children_of(&self, id: AttachId) -> &[AttachId] {
        static EMPTY: [AttachId; 0] = [];
        self.node(id).map(|n| n.children.as_slice()).unwrap_or(&EMPTY)
    }

    /// Child nodes of a node.
    pub fn child_nodes(&self, id: AttachId) -> Vec<&AttachNode> {
        self.children_of(id)
            .iter()
            .filter_map(|cid| self.node(*cid))
            .collect()
    }

    /// Ancestors of a node: parent, grandparent, ... (nearest first).
    pub fn ancestors(&self, id: AttachId) -> Vec<AttachId> {
        let mut out = Vec::new();
        let mut cursor = self.node(id).and_then(|n| n.parent);
        while let Some(parent) = cursor {
            if out.contains(&parent) {
                break;
            }
            out.push(parent);
            cursor = self.node(parent).and_then(|n| n.parent);
        }
        out
    }

    /// Descendants of a node in pre-order (children, then their children).
    /// An unknown node id (or an empty tree) yields an empty list; restored
    /// trees with a cycle cannot recurse forever.
    pub fn descendants(&self, id: AttachId) -> Vec<AttachId> {
        let mut out = Vec::new();
        self.collect_pre_order(id, &mut out);
        if !out.is_empty() {
            out.remove(0);
        }
        out
    }

    fn collect_pre_order(&self, id: AttachId, out: &mut Vec<AttachId>) {
        if out.contains(&id) {
            return;
        }
        let Some(node) = self.node(id) else { return };
        out.push(id);
        for child in &node.children {
            self.collect_pre_order(*child, out);
        }
    }

    fn collect_post_order(
        &self,
        id: AttachId,
        out: &mut Vec<AttachId>,
        seen: &mut Vec<AttachId>,
    ) {
        if seen.contains(&id) {
            return;
        }
        let Some(node) = self.node(id) else { return };
        seen.push(id);
        let children = node.children.clone();
        for child in children {
            self.collect_post_order(child, out, seen);
        }
        out.push(id);
    }

    /// True when `id` is `ancestor` or one of its descendants.
    pub fn is_descendant(&self, id: AttachId, ancestor: AttachId) -> bool {
        id == ancestor || self.ancestors(id).contains(&ancestor)
    }

    /// Path from the root to `id` (inclusive).
    pub fn path(&self, id: AttachId) -> Vec<AttachId> {
        let mut out = vec![id];
        let mut ancestors = self.ancestors(id);
        ancestors.reverse();
        out.splice(0..0, ancestors);
        out
    }

    /// First node with `section` (id order).
    pub fn find(&self, section: &str) -> Option<&AttachNode> {
        self.nodes
            .iter()
            .find(|n| n.section.eq_ignore_ascii_case(section))
    }

    /// All nodes with `section` (id order).
    pub fn find_all(&self, section: &str) -> Vec<&AttachNode> {
        self.nodes
            .iter()
            .filter(|n| n.section.eq_ignore_ascii_case(section))
            .collect()
    }

    /// Allocate the next deterministic node id.
    pub fn alloc_id(&mut self) -> AttachId {
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Low-level insert: push a node and link it into its parent's children.
    /// Used by `attach`, `replace` and [`spawn_defaults`].
    pub fn push_node(
        &mut self,
        section: &str,
        parent: Option<AttachId>,
        socket: &str,
        ort: Ort,
        from_defaults: bool,
    ) -> AttachId {
        self.touch();
        let id = self.alloc_id();
        let section = section.to_ascii_lowercase();
        let socket = socket.to_ascii_lowercase();
        self.nodes.push(AttachNode {
            id,
            section,
            parent,
            socket,
            ort,
            children: Vec::new(),
            from_defaults,
        });
        if let Some(parent) = parent {
            if let Some(node) = self.nodes.iter_mut().find(|n| n.id == parent) {
                node.children.push(id);
            }
        }
        id
    }

    /// Remove a node and its whole subtree; returns the detached items in
    /// post-order (children first, the node itself last).
    pub fn remove_subtree(&mut self, id: AttachId) -> Vec<AttachedItem> {
        let Some(node) = self.node(id) else {
            return Vec::new();
        };
        let parent = node.parent;
        self.touch();
        let mut order: Vec<AttachId> = Vec::new();
        let mut seen: Vec<AttachId> = Vec::new();
        self.collect_post_order(id, &mut order, &mut seen);
        if let Some(parent) = parent {
            if let Some(pnode) = self.nodes.iter_mut().find(|n| n.id == parent) {
                pnode.children.retain(|c| *c != id);
            }
        }
        let mut out = Vec::with_capacity(order.len());
        for nid in order {
            if let Some(pos) = self.nodes.iter().position(|n| n.id == nid) {
                let removed = self.nodes.remove(pos);
                out.push(AttachedItem {
                    id: removed.id,
                    section: removed.section,
                    parent: removed.parent,
                    socket: removed.socket,
                    ort: removed.ort,
                    from_defaults: removed.from_defaults,
                });
            }
        }
        out
    }
}

/// A detached node as an item (the caller spawns it into the inventory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedItem {
    /// Node id the addon had.
    pub id: AttachId,
    /// Addon section.
    pub section: SectionId,
    /// Parent node id (`None` = was on the weapon root socket).
    pub parent: Option<AttachId>,
    /// Socket the addon was in.
    pub socket: SocketId,
    /// Orientation it had.
    pub ort: Ort,
    /// It was spawned from the defaults.
    pub from_defaults: bool,
}

