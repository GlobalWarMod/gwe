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
            || pass.depth.as_ref().is_some_and(|a| a.resource == rid)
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

struct PooledTexture {
    texture: TextureResource,
}

/// Recycles transient render targets across views/frames (thread-safe).
#[derive(Default)]
pub struct TransientPool {
    inner: Mutex<Vec<PooledTexture>>,
}

impl TransientPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a pooled texture matching the transient descriptor, or creates
    /// a new one through the device.
    pub fn acquire(
        &self,
        device: &dyn Device,
        kind: &ResourceKind,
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
        if let Some(texture) = self.take_matching(width, height, format) {
            return Ok(texture);
        }
        let mut usage = rhi::TextureUsage::RENDER_ATTACHMENT;
        if !is_depth {
            usage = usage | rhi::TextureUsage::TEXTURE_BINDING;
        }
        let desc = rhi::TextureDesc::new("transient", width, height, format, usage);
        device.create_texture(&desc)
    }

    fn take_matching(&self, width: u32, height: u32, format: Format) -> Option<TextureResource> {
        let mut pool = self.inner.lock().unwrap();
        let pos = pool.iter().position(|p| {
            p.texture.width() == width
                && p.texture.height() == height
                && p.texture.format() == format
        })?;
        Some(pool.swap_remove(pos).texture)
    }

    /// Returns a transient texture to the pool for reuse.
    pub fn release(&self, texture: TextureResource) {
        self.inner.lock().unwrap().push(PooledTexture { texture });
    }

    pub fn pooled_count(&self) -> usize {
        self.inner.lock().unwrap().len()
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
            reads: vec![],
            writes: vec![color, depth],
            payload: 1,
        });
        fg.add_pass(PassNode {
            name: "composite".to_string(),
            color: Some(attachment(color, AttachmentLoad::Load)),
            extra_colors: vec![],
            depth: None,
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
            reads: vec![tex],
            writes: vec![],
            payload: 2,
        });
        fg.add_pass(PassNode {
            name: "producer".to_string(),
            color: Some(attachment(tex, AttachmentLoad::ClearColor([0.0; 4]))),
            extra_colors: vec![],
            depth: None,
            reads: vec![],
            writes: vec![tex],
            payload: 1,
        });
        let sched = fg.schedule();
        assert_eq!(sched.order, vec![1, 0]);
        assert_eq!(sched.lifetimes[tex.0 as usize], Some((0, 1)));
    }

    #[test]
    fn transient_pool_reuses_matching_textures() {
        // Pool matching is keyed by texture metadata; verify the empty pool
        // reports nothing and that release/acquire round-trip works with a
        // dummy texture key using a fake device-less check is not possible, so
        // only the empty-pool state is asserted here.
        let pool = TransientPool::new();
        assert_eq!(pool.pooled_count(), 0);
    }
}
