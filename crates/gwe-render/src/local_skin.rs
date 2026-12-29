use super::{BindGroup, IndexFormat, RenderPassEncoder, Renderer, SkinnedGpu};
use crate::crowd::Actor;

fn poses<'a>(actors: &'a [Actor], skin: &SkinnedGpu) -> impl Iterator<Item = u32> + 'a {
    let mask = skin.geometry.mask;
    actors
        .iter()
        .enumerate()
        .filter_map(move |(i, actor)| (actor.mask & mask != 0).then_some(i as u32))
}

/// Reserve the prefix of the shared visibility stream for local lights.
/// Camera and cascade culling can both reject valid local shadow casters.
pub(super) fn append_indices(
    out: &mut Vec<u32>,
    main: &SkinnedGpu,
    parts: &[SkinnedGpu],
    actors: &[Actor],
) {
    for skin in std::iter::once(main).chain(parts) {
        out.extend(poses(actors, skin));
    }
}

impl Renderer {
    pub(super) fn record_local_skin(
        &self,
        pe: &mut dyn RenderPassEncoder,
        skin_bg: &BindGroup,
        batch_bg: &BindGroup,
    ) {
        let Some(main) = &self.skinned else { return };
        let mut first = 0;
        for skin in std::iter::once(main).chain(&self.skin_parts) {
            let bind = |pe: &mut dyn RenderPassEncoder, batched: bool| {
                let pipeline = match (batched, skin.material.alpha_test) {
                    (false, false) => &self.shadow_skin_pipeline,
                    (false, true) => &self.shadow_skin_alpha_pipeline,
                    (true, false) => &self.shadow_skin_batch_pipeline,
                    (true, true) => &self.shadow_skin_batch_alpha_pipeline,
                };
                pe.set_pipeline(pipeline);
                pe.set_vertex_buffer(0, &skin.vb, 0);
                pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                pe.set_bind_group(0, if batched { batch_bg } else { skin_bg }, &[]);
                if skin.material.alpha_test {
                    pe.set_bind_group(2, &skin.alpha_bind_group, &[]);
                }
            };
            if !skin.instance_bind_groups.is_empty() {
                bind(pe, false);
                for instance in &skin.instance_bind_groups {
                    pe.set_bind_group(1, instance, &[]);
                    pe.draw_indexed(0..skin.index_count, 0, 0..1);
                }
            }
            if main.batch_instances_count == 0 {
                continue;
            }
            if let Some(batch) = &main.batch_bind_group {
                let end = first + poses(&self.crowd_actors, skin).count() as u32;
                if first < end {
                    bind(pe, true);
                    pe.set_bind_group(1, batch, &[]);
                    pe.draw_indexed(0..skin.index_count, 0, first..end);
                    first = end;
                }
            }
        }
    }
}
