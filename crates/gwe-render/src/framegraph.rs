//! FrameGraph v0: pass graph with declared resource reads/writes, automatic
//! topological ordering, transient resource lifetimes and a texture pool.
//!
//! The graph is built per render view (on the encoding thread) and executed
//! through `gwe-rhi`; pass payloads are opaque to the graph.

use std::sync::Mutex;

use gwe_rhi as rhi;
use gwe_rhi::{Device, Format, RhiError, TextureResource, TextureView};

/// Handle of a graph resource (transient target or imported texture).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceId(pub u32);

/// Kind of graph resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    TransientColor { width: u32, height: u32, format: Format },
    TransientDepth { width: u32, height: u32, format: Format },
    Imported,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttachmentLoad {
    Load,
    ClearColor([f64; 4]),
    ClearDepth(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassStore {
    Store,
    Discard,
}

/// Color/depth attachment binding of a pass.
#[derive(Clone, Debug)]
pub struct PassAttachment {
    pub resource: ResourceId,
    pub load: AttachmentLoad,
    pub store: PassStore,
}

/// A pass node; `payload` is interpreted by the executor.
#[derive(Clone, Debug)]
pub struct PassNode<P> {
    pub name: String,
    pub color: Option<PassAttachment>,
    /// Additional color attachments of a multiple-render-target pass (MRT):
    /// they follow `color` in the order listed (the GBuffer pass writes `G0`
    /// as `color` plus `G1`/`G2` here). Empty for single-target passes.
    pub extra_colors: Vec<PassAttachment>,
    pub depth: Option<PassAttachment>,
    /// `true` when the pass writes into its depth attachment (depth-test +
    /// depth-write pipelines: shadow cascades, GBuffer, forward scene).
    /// `false` marks a read-only depth attachment (depth test only: sky,
    /// transparent world, water surface) — such a pass reads depth but does
    /// not write it, so it creates no WAR edge against the pass that wrote
    /// the depth. Ignored when `depth` is `None`.
    pub depth_write: bool,
    /// Extra resources read (create RAW/WAR dependencies).
    pub reads: Vec<ResourceId>,
    /// Extra resources written (create RAW/WAW/WAR dependencies).
    pub writes: Vec<ResourceId>,
    pub payload: P,
}

struct ResourceEntry {
    kind: ResourceKind,
    imported_view: Option<TextureView>,
}

/// Schedule produced by topological sorting: execution order + per-resource
/// lifetime expressed in execution-order indices (first..=last use).
#[derive(Clone, Debug, Default)]
pub struct Schedule {
    pub order: Vec<usize>,
    pub lifetimes: Vec<Option<(usize, usize)>>,
}

/// Pass graph for one view/frame.
pub struct FrameGraph<P> {
    pub name: String,
    resources: Vec<ResourceEntry>,
    passes: Vec<PassNode<P>>,
}

impl<P> FrameGraph<P> {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            resources: Vec::new(),
            passes: Vec::new(),
        }
    }

    fn push_resource(&mut self, kind: ResourceKind, imported_view: Option<TextureView>) -> ResourceId {
        let id = ResourceId(self.resources.len() as u32);
        self.resources.push(ResourceEntry { kind, imported_view });
        id
    }

    pub fn create_color_target(&mut self, width: u32, height: u32, format: Format) -> ResourceId {
        self.push_resource(ResourceKind::TransientColor { width, height, format }, None)
    }

    pub fn create_depth_target(&mut self, width: u32, height: u32, format: Format) -> ResourceId {
        self.push_resource(ResourceKind::TransientDepth { width, height, format }, None)
    }

    /// Registers an externally owned texture (targets created by the renderer).
    pub fn import_texture(&mut self, view: TextureView) -> ResourceId {
        self.push_resource(ResourceKind::Imported, Some(view))
    }

    pub fn add_pass(&mut self, pass: PassNode<P>) -> usize {
        self.passes.push(pass);
        self.passes.len() - 1
    }


    pub fn resource_kind(&self, id: ResourceId) -> &ResourceKind {
        &self.resources[id.0 as usize].kind
    }

    pub fn imported_view(&self, id: ResourceId) -> Option<&TextureView> {
        self.resources[id.0 as usize].imported_view.as_ref()
    }

    /// Replaces the texture behind an imported resource in place (same
    /// `ResourceId`): used to point a cached single-import graph at the
    /// swapchain image of the current frame without rebuilding the graph.
    pub fn set_imported_view(&mut self, id: ResourceId, view: TextureView) -> bool {
        let Some(entry) = self.resources.get_mut(id.0 as usize) else {
            return false;
        };
        if entry.kind != ResourceKind::Imported {
            return false;
        }
        entry.imported_view = Some(view);
        true
    }

    /// Cached presentation graphs keep the slot, never the acquired image.
    pub(crate) fn detach_import(&mut self, id: ResourceId) {
        self.resources[id.0 as usize].imported_view = None;
    }

    pub fn resource_count(&self) -> usize {
        self.resources.len()
    }

    pub fn passes(&self) -> &[PassNode<P>] {
        &self.passes
    }

    fn pass_reads(&self, pass: &PassNode<P>, rid: ResourceId) -> bool {
        pass.reads.iter().any(|r| *r == rid)
            || pass.color.as_ref().is_some_and(|a| a.load == AttachmentLoad::Load && a.resource == rid)
            || pass
                .extra_colors
                .iter()
                .any(|a| a.load == AttachmentLoad::Load && a.resource == rid)
            || pass.depth.as_ref().is_some_and(|a| a.load == AttachmentLoad::Load && a.resource == rid)
    }

    fn pass_writes(&self, pass: &PassNode<P>, rid: ResourceId) -> bool {
        pass.writes.iter().any(|r| *r == rid)
            || pass.color.as_ref().is_some_and(|a| a.resource == rid)
            || pass.extra_colors.iter().any(|a| a.resource == rid)
            // A read-only depth attachment (depth test only) is a read, not a
            // write: counting it as a write would add a WAR edge back to the
            // pass that produced the depth (Lighting -> Sky / Transparent).
            || (pass.depth_write && pass.depth.as_ref().is_some_and(|a| a.resource == rid))
    }

    fn pass_resources(&self, pass: &PassNode<P>) -> Vec<ResourceId> {
        let mut out = Vec::new();
        if let Some(a) = &pass.color {
            out.push(a.resource);
        }
        for a in &pass.extra_colors {
            out.push(a.resource);
        }
        if let Some(a) = &pass.depth {
            out.push(a.resource);
        }
        out.extend_from_slice(&pass.reads);
        out.extend_from_slice(&pass.writes);
        out.sort_by_key(|r| r.0);
        out.dedup();
        out
    }

    /// Builds the dependency graph, topologically sorts the passes and
    /// computes resource lifetimes.
    pub fn schedule(&self) -> Schedule {
        let n = self.passes.len();
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut indegree = vec![0usize; n];
        let add_edge = |from: usize, to: usize, edges: &mut Vec<Vec<usize>>, indegree: &mut Vec<usize>| {
            if !edges[from].contains(&to) {
                edges[from].push(to);
                indegree[to] += 1;
            }
        };

        // Pairwise dependencies (i < j):
        //  - RAW: writer produces a resource the other pass reads -> writer first;
        //  - WAR: reader before a later writer (when not already RAW) -> reader first;
        //  - WAW: two writers keep declaration order.
        for i in 0..n {
            for j in (i + 1)..n {
                let pi = &self.passes[i];
                let pj = &self.passes[j];
                for rid in self.pass_resources(pi) {
                    let wi = self.pass_writes(pi, rid);
                    let ri = self.pass_reads(pi, rid);
                    let wj = self.pass_writes(pj, rid);
                    let rj = self.pass_reads(pj, rid);
                    if wi && rj {
                        add_edge(i, j, &mut edges, &mut indegree);
                    } else if ri && wj {
                        add_edge(j, i, &mut edges, &mut indegree);
                    } else if wi && wj {
                        add_edge(i, j, &mut edges, &mut indegree);
                    }
                }
            }
        }
        // Kahn's algorithm, smallest declaration index first for determinism.
        let mut ready: Vec<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
        let mut order = Vec::with_capacity(n);
        while let Some(pos) = ready.iter().enumerate().min_by_key(|(_, &i)| i).map(|(p, _)| p) {
            let i = ready.swap_remove(pos);
            order.push(i);
            let mut next = Vec::new();
            for &to in &edges[i] {
                indegree[to] -= 1;
                if indegree[to] == 0 {
                    next.push(to);
                }
            }
            ready.extend(next);
        }
        if order.len() != n {
            log::warn!(
                "framegraph '{}': dependency cycle detected, falling back to declaration order",
                self.name
            );
            order = (0..n).collect();
        }

        // Lifetimes in execution order indices.
        let mut lifetimes: Vec<Option<(usize, usize)>> = vec![None; self.resources.len()];
        for (ord, &pass_idx) in order.iter().enumerate() {
            for rid in self.pass_resources(&self.passes[pass_idx]) {
                let slot = &mut lifetimes[rid.0 as usize];
                match slot {
                    None => *slot = Some((ord, ord)),
                    Some((first, last)) => {
                        *first = (*first).min(ord);
                        *last = (*last).max(ord);
                    }
                }
            }
        }
        Schedule { order, lifetimes }
    }
}

// ---------------------------------------------------------------------------
// Transient texture pool
// ---------------------------------------------------------------------------

/// Default cap on the number of recycled textures kept by a [`TransientPool`].
pub const POOL_MAX_TEXTURES: usize = 16;
/// Default cap on the GPU bytes of the recycled textures kept by a
/// [`TransientPool`] (256 MiB out of the typical `Rgba16Float` targets).
pub const POOL_MAX_BYTES: u64 = 256 * 1024 * 1024;

struct PooledTexture {
    texture: TextureResource,
    /// Monotonic release stamp: the least recently released entry is evicted
    /// first once the limits are exceeded.
    stamp: u64,
    /// GPU bytes of the texture (`width * height * bytes_per_pixel`).
    bytes: u64,
}

fn texture_bytes(texture: &TextureResource) -> u64 {
    texture.allocation_bytes()
}

struct PoolState {
    entries: Vec<PooledTexture>,
    clock: u64,
    total_bytes: u64,
    evicted: u64,
    max_textures: usize,
    max_bytes: u64,
}

impl PoolState {
    fn new(max_textures: usize, max_bytes: u64) -> Self {
        Self {
            entries: Vec::new(),
            clock: 0,
            total_bytes: 0,
            evicted: 0,
            max_textures,
            max_bytes,
        }
    }

    /// Drops the least recently released textures until both the count and
    /// the byte budget fit the limits again. An entry larger than the whole
    /// byte budget evicts itself.
    fn evict(&mut self) {
        while self.entries.len() > self.max_textures || self.total_bytes > self.max_bytes {
            let Some((idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.stamp)
            else {
                break;
            };
            let removed = self.entries.swap_remove(idx);
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            self.evicted += 1;
        }
    }
}

/// Recycles transient render targets across views/frames (thread-safe).
///
/// The pool is bounded: releasing a texture records it as the most recent
/// entry and evicts the least recently released textures until both the count
/// and the byte limits fit ([`POOL_MAX_TEXTURES`] / [`POOL_MAX_BYTES`]). This
/// keeps the VRAM high-water mark flat when the transient sizes change
/// (resolution / view target / shadow toggles).
pub struct TransientPool {
    inner: Mutex<PoolState>,
}

impl Default for TransientPool {
    fn default() -> Self {
        Self::new()
    }
}

impl TransientPool {
    pub fn new() -> Self {
        Self::with_limits(POOL_MAX_TEXTURES, POOL_MAX_BYTES)
    }

    /// Pool with explicit limits (evicted lazily on release).
    pub fn with_limits(max_textures: usize, max_bytes: u64) -> Self {
        Self {
            inner: Mutex::new(PoolState::new(max_textures, max_bytes)),
        }
    }

    /// Changes the limits and evicts immediately when the pool is over them.
    pub fn set_limits(&self, max_textures: usize, max_bytes: u64) {
        let mut st = self.inner.lock().unwrap();
        st.max_textures = max_textures;
        st.max_bytes = max_bytes;
        st.evict();
    }

    /// `(max_textures, max_bytes)` of this pool.
    pub fn limits(&self) -> (usize, u64) {
        let st = self.inner.lock().unwrap();
        (st.max_textures, st.max_bytes)
    }

    /// Returns a pooled texture matching the transient descriptor, or creates
    /// a new one through the device.
    pub fn acquire(
        &self,
        device: &dyn Device,
        kind: &ResourceKind,
    ) -> Result<TextureResource, RhiError> {
        self.acquire_for_pass(device, kind, false)
    }

    pub(crate) fn acquire_for_pass(
        &self,
        device: &dyn Device,
        kind: &ResourceKind,
        sample_depth: bool,
    ) -> Result<TextureResource, RhiError> {
        let (width, height, format, is_depth) = match kind {
            ResourceKind::TransientColor {
                width,
                height,
                format,
            } => (*width, *height, *format, false),
            ResourceKind::TransientDepth {
                width,
                height,
                format,
            } => (*width, *height, *format, true),
            ResourceKind::Imported => {
                return Err(RhiError::Backend(
                    "cannot acquire imported resource".into(),
                ))
            }
        };
        let mut usage = rhi::TextureUsage::RENDER_ATTACHMENT;
        if !is_depth || sample_depth {
            usage = usage | rhi::TextureUsage::TEXTURE_BINDING;
        }
        let desc = rhi::TextureDesc::new("transient", width, height, format, usage);
        self.take_desc(&desc).map_or_else(|| device.create_texture(&desc), Ok)
    }

    /// Takes the most recently released pooled texture of that descriptor.
    pub fn take_matching(
        &self,
        width: u32,
        height: u32,
        format: Format,
    ) -> Option<TextureResource> {
        let mut usage = rhi::TextureUsage::RENDER_ATTACHMENT;
        if format != Format::Depth32Float {
            usage |= rhi::TextureUsage::TEXTURE_BINDING;
        }
        self.take_desc(&rhi::TextureDesc::new("transient", width, height, format, usage))
    }

    fn take_desc(&self, desc: &rhi::TextureDesc) -> Option<TextureResource> {
        let mut st = self.inner.lock().unwrap();
        let idx = st
            .entries
            .iter()
            .enumerate()
            .filter(|(_, p)| p.texture.matches_desc(desc))
            .max_by_key(|(_, p)| p.stamp)
            .map(|(i, _)| i)?;
        let entry = st.entries.swap_remove(idx);
        st.total_bytes = st.total_bytes.saturating_sub(entry.bytes);
        Some(entry.texture)
    }

    /// Returns a transient texture to the pool for reuse (the least recently
    /// released textures are evicted when the limits are exceeded).
    pub fn release(&self, texture: TextureResource) {
        let bytes = texture_bytes(&texture);
        let mut st = self.inner.lock().unwrap();
        st.clock = st.clock.wrapping_add(1);
        let stamp = st.clock;
        st.total_bytes = st.total_bytes.saturating_add(bytes);
        st.entries.push(PooledTexture {
            texture,
            stamp,
            bytes,
        });
        st.evict();
    }

    pub fn pooled_count(&self) -> usize {
        self.inner.lock().unwrap().entries.len()
    }

    /// GPU bytes of the textures currently held by the pool.
    pub fn pooled_bytes(&self) -> u64 {
        self.inner.lock().unwrap().total_bytes
    }

    /// Total number of textures evicted so far (diagnostics / tests).
    pub fn evicted_count(&self) -> u64 {
        self.inner.lock().unwrap().evicted
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(resource: ResourceId, load: AttachmentLoad) -> PassAttachment {
        PassAttachment {
            resource,
            load,
            store: PassStore::Store,
        }
    }

    #[test]
    fn schedules_scene_before_composite_and_tracks_lifetimes() {
        let mut fg: FrameGraph<u32> = FrameGraph::new("test");
        let depth = fg.create_depth_target(64, 64, Format::Depth32Float);
        let color = fg.import_texture(TextureView::new(0u32));
        fg.add_pass(PassNode {
            name: "scene".to_string(),
            color: Some(attachment(color, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: Some(attachment(depth, AttachmentLoad::ClearDepth(1.0))),
            depth_write: true,
            reads: vec![],
            writes: vec![color, depth],
            payload: 1,
        });
        fg.add_pass(PassNode {
            name: "composite".to_string(),
            color: Some(attachment(color, AttachmentLoad::Load)),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![],
            writes: vec![color],
            payload: 2,
        });
        let sched = fg.schedule();
        assert_eq!(sched.order, vec![0, 1]);
        // depth is a transient used only by pass 0 (order index 0).
        assert_eq!(sched.lifetimes[depth.0 as usize], Some((0, 0)));
        // imported color spans both passes (order 0..=1).
        assert_eq!(sched.lifetimes[color.0 as usize], Some((0, 1)));
    }

    #[test]
    fn orders_producer_before_consumer_regardless_of_declaration() {
        let mut fg: FrameGraph<u32> = FrameGraph::new("raw");
        let tex = fg.create_color_target(16, 16, Format::Rgba8Unorm);
        // Consumer declared first, producer second: RAW edge must flip them.
        fg.add_pass(PassNode {
            name: "consumer".to_string(),
            color: None,
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![tex],
            writes: vec![],
            payload: 2,
        });
        fg.add_pass(PassNode {
            name: "producer".to_string(),
            color: Some(attachment(tex, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![],
            writes: vec![tex],
            payload: 1,
        });
        let sched = fg.schedule();
        assert_eq!(sched.order, vec![1, 0]);
        assert_eq!(sched.lifetimes[tex.0 as usize], Some((0, 1)));
    }

    struct DeferredIds {
        depth: ResourceId,
        color: ResourceId,
        g0: ResourceId,
        g1: ResourceId,
        g2: ResourceId,
        copy: ResourceId,
        ldr: ResourceId,
    }

    fn deferred_ids(fg: &mut FrameGraph<&'static str>) -> DeferredIds {
        DeferredIds {
            depth: fg.create_depth_target(64, 64, Format::Depth32Float),
            color: fg.import_texture(TextureView::new(0u32)),
            g0: fg.import_texture(TextureView::new(1u32)),
            g1: fg.import_texture(TextureView::new(2u32)),
            g2: fg.import_texture(TextureView::new(3u32)),
            copy: fg.import_texture(TextureView::new(4u32)),
            ldr: fg.import_texture(TextureView::new(5u32)),
        }
    }

    fn push_gbuffer(fg: &mut FrameGraph<&'static str>, ids: &DeferredIds) {
        let att = |resource, load| PassAttachment {
            resource,
            load,
            store: PassStore::Store,
        };
        fg.add_pass(PassNode {
            name: "gbuffer".to_string(),
            color: Some(att(ids.g0, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![
                att(ids.g1, AttachmentLoad::ClearColor([0.0; 4])),
                att(ids.g2, AttachmentLoad::ClearColor([0.0; 4])),
            ],
            depth: Some(att(ids.depth, AttachmentLoad::ClearDepth(1.0))),
            depth_write: true,
            reads: vec![],
            writes: vec![ids.g0, ids.g1, ids.g2, ids.depth],
            payload: "gbuffer",
        });
    }

    fn push_lighting(fg: &mut FrameGraph<&'static str>, ids: &DeferredIds) {
        fg.add_pass(PassNode {
            name: "lighting".to_string(),
            color: Some(attachment(ids.color, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![ids.g0, ids.g1, ids.g2, ids.depth],
            writes: vec![ids.color],
            payload: "lighting",
        });
    }

    /// Deferred-lite view graph of `encode_view`: GBuffer (MRT + depth
    /// write) -> Lighting (reads the G-buffer and the depth) -> Sky (colour
    /// load + read-only depth test) -> WaterDepth -> Transparent (colour load
    /// + read-only depth test) -> Composite. `lighting_first` declares the
    /// lighting pass before the G-buffer pass to prove the order comes from
    /// the graph and not from the declaration-order fallback.
    fn deferred_view_graph(lighting_first: bool) -> FrameGraph<&'static str> {
        let mut fg: FrameGraph<&'static str> = FrameGraph::new("deferred-view");
        let ids = deferred_ids(&mut fg);
        let after_details = fg.import_texture(TextureView::new(6u32));
        if lighting_first {
            push_lighting(&mut fg, &ids);
            push_gbuffer(&mut fg, &ids);
        } else {
            push_gbuffer(&mut fg, &ids);
            push_lighting(&mut fg, &ids);
        }
        // A new depth version after the forward-shaded details.
        fg.add_pass(PassNode {
            name: "sky".to_string(),
            color: Some(attachment(ids.color, AttachmentLoad::Load)),
            extra_colors: vec![],
            depth: Some(attachment(after_details, AttachmentLoad::Load)),
            depth_write: true,
            reads: vec![ids.depth],
            writes: vec![ids.color],
            payload: "sky",
        });
        fg.add_pass(PassNode {
            name: "water-depth".to_string(),
            color: Some(attachment(ids.copy, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![after_details],
            writes: vec![ids.copy],
            payload: "water-depth",
        });
        fg.add_pass(PassNode {
            name: "transparent".to_string(),
            color: Some(attachment(ids.color, AttachmentLoad::Load)),
            extra_colors: vec![],
            depth: Some(PassAttachment {
                resource: after_details,
                load: AttachmentLoad::Load,
                store: PassStore::Discard,
            }),
            depth_write: false,
            reads: vec![ids.copy],
            writes: vec![ids.color],
            payload: "transparent",
        });
        fg.add_pass(PassNode {
            name: "composite".to_string(),
            color: Some(attachment(ids.ldr, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![ids.color],
            writes: vec![ids.ldr],
            payload: "composite",
        });
        fg
    }

    fn pass_names(fg: &FrameGraph<&'static str>, order: &[usize]) -> Vec<&'static str> {
        order.iter().map(|&i| fg.passes()[i].payload).collect()
    }

    #[test]
    fn deferred_graph_schedules_without_cycle() {
        const ORDER: [&str; 6] = [
            "gbuffer",
            "lighting",
            "sky",
            "water-depth",
            "transparent",
            "composite",
        ];
        let fg = deferred_view_graph(false);
        let sched = fg.schedule();
        assert_eq!(sched.order.len(), ORDER.len(), "no fallback to declaration order");
        assert_eq!(pass_names(&fg, &sched.order), ORDER);
        // Swapped declaration: Lighting and GBuffer are declared the other way
        // round, the RAW G-buffer / depth edges must flip them back.
        let mut fg = deferred_view_graph(true);
        fg.passes.swap(3, 4); // copy declared after its consumer
        let sched = fg.schedule();
        assert_eq!(sched.order.len(), ORDER.len(), "deferred-lite cycle");
        assert_eq!(pass_names(&fg, &sched.order), ORDER);
    }

    #[test]
    fn forward_water_graph_schedules_without_cycle() {
        let mut fg: FrameGraph<&'static str> = FrameGraph::new("forward");
        let depth = fg.create_depth_target(64, 64, Format::Depth32Float);
        let color = fg.import_texture(TextureView::new(0u32));
        let copy = fg.import_texture(TextureView::new(1u32));
        let ldr = fg.import_texture(TextureView::new(2u32));
        // Scene: colour clear + depth write (`high` water keeps the depth).
        fg.add_pass(PassNode {
            name: "scene".to_string(),
            color: Some(attachment(color, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: Some(attachment(depth, AttachmentLoad::ClearDepth(1.0))),
            depth_write: true,
            reads: vec![],
            writes: vec![color, depth],
            payload: "scene",
        });
        fg.add_pass(PassNode {
            name: "water-depth".to_string(),
            color: Some(attachment(copy, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![depth],
            writes: vec![copy],
            payload: "water-depth",
        });
        // Water surface: loads colour, depth test only (`depth_write: false`).
        fg.add_pass(PassNode {
            name: "water".to_string(),
            color: Some(attachment(color, AttachmentLoad::Load)),
            extra_colors: vec![],
            depth: Some(PassAttachment {
                resource: depth,
                load: AttachmentLoad::Load,
                store: PassStore::Discard,
            }),
            depth_write: false,
            reads: vec![copy],
            writes: vec![color],
            payload: "water",
        });
        fg.add_pass(PassNode {
            name: "composite".to_string(),
            color: Some(attachment(ldr, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![color],
            writes: vec![ldr],
            payload: "composite",
        });
        fg.passes.swap(1, 2);
        let sched = fg.schedule();
        assert_eq!(sched.order.len(), 4, "forward water cycle");
        assert_eq!(
            pass_names(&fg, &sched.order),
            ["scene", "water-depth", "water", "composite"]
        );
    }

    #[test]
    fn cached_graph_drops_its_last_reference_to_the_acquired_view() {
        let marker = std::sync::Arc::new(());
        let mut fg = FrameGraph::<()>::new("present");
        let id = fg.import_texture(TextureView::new(marker.clone()));
        assert_eq!(std::sync::Arc::strong_count(&marker), 2);
        fg.detach_import(id);
        assert!(fg.imported_view(id).is_none());
        assert_eq!(std::sync::Arc::strong_count(&marker), 1);
        assert!(fg.set_imported_view(id, TextureView::new(9u32)));
    }

    #[test]
    fn pool_key_distinguishes_usage_mips_and_samples() {
        let pool = TransientPool::new();
        let mut desc = rhi::TextureDesc::new("mips", 8, 8, Format::R32Float,
            rhi::TextureUsage::TEXTURE_BINDING | rhi::TextureUsage::STORAGE_BINDING);
        desc.mip_levels = 2;
        pool.release(TextureResource::from_desc(rhi::Texture::new(1u32), TextureView::new(1u32), &desc));
        assert_eq!(pool.pooled_bytes(), (64 + 16) * 4);
        for other in [
            rhi::TextureDesc { sample_count: 4, ..desc.clone() },
            rhi::TextureDesc { mip_levels: 1, ..desc.clone() },
            rhi::TextureDesc { usage: rhi::TextureUsage::TEXTURE_BINDING, ..desc.clone() },
        ] {
            assert!(pool.take_desc(&other).is_none());
        }
        assert!(pool.take_desc(&desc).is_some());
        assert_eq!(pool.pooled_bytes(), 0);
    }

    fn dummy_texture(w: u32, h: u32, format: Format) -> TextureResource {
        TextureResource::new(
            rhi::Texture::new(0u32),
            TextureView::new(0u32),
            w,
            h,
            format,
        )
    }

    #[test]
    fn transient_pool_reuses_matching_textures() {
        let pool = TransientPool::new();
        assert_eq!(pool.pooled_count(), 0);
        assert_eq!(pool.pooled_bytes(), 0);
        assert_eq!(
            pool.limits(),
            (POOL_MAX_TEXTURES, POOL_MAX_BYTES)
        );
        // Release two distinct descriptors; acquire returns the matching one
        // and leaves the other pooled.
        pool.release(dummy_texture(64, 64, Format::Rgba8Unorm));
        pool.release(dummy_texture(32, 16, Format::Rgba16Float));
        assert_eq!(pool.pooled_count(), 2);
        // 64*64*4 + 32*16*8 = 16384 + 4096 = 20480 bytes.
        assert_eq!(pool.pooled_bytes(), 20480);
        assert_eq!(pool.evicted_count(), 0);
        let taken = pool
            .take_matching(32, 16, Format::Rgba16Float)
            .expect("matching texture pooled");
        assert_eq!(taken.width(), 32);
        assert_eq!(taken.height(), 16);
        assert_eq!(taken.format(), Format::Rgba16Float);
        assert_eq!(pool.pooled_count(), 1);
        assert_eq!(pool.pooled_bytes(), 16384);
        assert!(pool.take_matching(32, 16, Format::Rgba16Float).is_none());
        assert!(pool.take_matching(64, 64, Format::Depth32Float).is_none());
        assert!(pool.take_matching(64, 64, Format::Rgba8Unorm).is_some());
        assert_eq!(pool.pooled_count(), 0);
        assert_eq!(pool.pooled_bytes(), 0);
    }

    #[test]
    fn transient_pool_evicts_least_recently_released_by_count() {
        let pool = TransientPool::with_limits(2, u64::MAX);
        pool.release(dummy_texture(8, 8, Format::Rgba8Unorm));
        pool.release(dummy_texture(16, 8, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 2);
        assert_eq!(pool.evicted_count(), 0);
        // Third release: the oldest (8x8) is evicted, the newest two stay.
        pool.release(dummy_texture(32, 8, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 2);
        assert_eq!(pool.evicted_count(), 1);
        assert!(pool.take_matching(8, 8, Format::Rgba8Unorm).is_none());
        assert!(pool.take_matching(16, 8, Format::Rgba8Unorm).is_some());
        assert!(pool.take_matching(32, 8, Format::Rgba8Unorm).is_some());

        // A texture released again becomes the most recent: releasing a third
        // one evicts the middle entry, not the re-released one.
        let pool = TransientPool::with_limits(2, u64::MAX);
        pool.release(dummy_texture(8, 8, Format::Rgba8Unorm));
        pool.release(dummy_texture(16, 8, Format::Rgba8Unorm));
        let again = pool.take_matching(8, 8, Format::Rgba8Unorm).unwrap();
        pool.release(again); // 8x8 is now the newest entry
        pool.release(dummy_texture(32, 8, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 2);
        assert!(pool.take_matching(16, 8, Format::Rgba8Unorm).is_none());
        assert!(pool.take_matching(32, 8, Format::Rgba8Unorm).is_some());
        assert!(pool.take_matching(8, 8, Format::Rgba8Unorm).is_some());
    }

    #[test]
    fn transient_pool_evicts_by_byte_budget() {
        // Each descriptor below is 256 bytes (Rgba8Unorm): 8x8, 16x4, 32x2.
        // A 600-byte budget keeps two of them.
        let pool = TransientPool::with_limits(usize::MAX, 600);
        pool.release(dummy_texture(8, 8, Format::Rgba8Unorm));
        pool.release(dummy_texture(16, 4, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 2);
        assert_eq!(pool.pooled_bytes(), 512);
        assert_eq!(pool.evicted_count(), 0);
        // Third release: 768 > 600 -> the oldest (8x8) is evicted, 512 stays.
        pool.release(dummy_texture(32, 2, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 2);
        assert_eq!(pool.pooled_bytes(), 512);
        assert!(pool.pooled_bytes() <= 600);
        assert_eq!(pool.evicted_count(), 1);
        assert!(pool.take_matching(8, 8, Format::Rgba8Unorm).is_none());
        assert!(pool.take_matching(16, 4, Format::Rgba8Unorm).is_some());
        assert!(pool.take_matching(32, 2, Format::Rgba8Unorm).is_some());

        // A single texture larger than the whole budget evicts itself.
        let tight = TransientPool::with_limits(usize::MAX, 200);
        tight.release(dummy_texture(8, 8, Format::Rgba8Unorm)); // 256 bytes
        assert_eq!(tight.pooled_count(), 0);
        assert_eq!(tight.pooled_bytes(), 0);
        assert_eq!(tight.evicted_count(), 1);
        // Zero limits keep nothing pooled at all.
        let zero = TransientPool::with_limits(0, 0);
        zero.release(dummy_texture(8, 8, Format::Rgba8Unorm));
        assert_eq!(zero.pooled_count(), 0);
        assert_eq!(zero.evicted_count(), 1);
    }

    #[test]
    fn transient_pool_set_limits_evicts_immediately() {
        // Four distinct descriptors of 256 bytes each (8x8, 16x4, 32x2, 64x1).
        let pool = TransientPool::with_limits(8, u64::MAX);
        for (w, h) in [(8u32, 8u32), (16, 4), (32, 2), (64, 1)] {
            pool.release(dummy_texture(w, h, Format::Rgba8Unorm));
        }
        assert_eq!(pool.pooled_count(), 4);
        assert_eq!(pool.pooled_bytes(), 4 * 256);
        pool.set_limits(2, 300);
        assert_eq!(pool.limits(), (2, 300));
        // 256 bytes each: one fits the 300-byte budget; the newest stays.
        assert_eq!(pool.pooled_count(), 1);
        assert!(pool.pooled_bytes() <= 300);
        assert_eq!(pool.evicted_count(), 3);
        assert!(pool.take_matching(64, 1, Format::Rgba8Unorm).is_some());
        pool.set_limits(8, u64::MAX);
        pool.release(dummy_texture(8, 8, Format::Rgba8Unorm));
        assert_eq!(pool.pooled_count(), 1);
    }

    #[test]
    fn set_imported_view_swaps_the_cached_present_texture() {
        let mut fg: FrameGraph<u32> = FrameGraph::new("present");
        let dst = fg.import_texture(TextureView::new(1u32));
        fg.add_pass(PassNode {
            name: "present_blit".to_string(),
            color: Some(attachment(dst, AttachmentLoad::ClearColor([0.0, 0.0, 0.0, 1.0]))),
            extra_colors: vec![],
            depth: None,
            depth_write: false,
            reads: vec![],
            writes: vec![dst],
            payload: 7,
        });
        let resources_before = fg.resource_count();
        let passes_before = fg.passes().len();
        assert!(fg.set_imported_view(dst, TextureView::new(2u32)));
        assert_eq!(fg.resource_count(), resources_before);
        assert_eq!(fg.passes().len(), passes_before);
        assert_eq!(fg.resource_kind(dst), &ResourceKind::Imported);
        assert!(fg.imported_view(dst).is_some());
        // A transient resource cannot be re-imported, unknown ids are rejected.
        let transient = fg.create_color_target(16, 16, Format::Rgba8Unorm);
        assert!(!fg.set_imported_view(transient, TextureView::new(3u32)));
        assert!(!fg.set_imported_view(ResourceId(99), TextureView::new(4u32)));
    }
}
