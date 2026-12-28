//! Instanced detail objects (X-Ray `level.details`: grass / clutter).
//!
//! One draw call per detail model: the model's static local geometry lives in
//! one combined vertex/index buffer ([`DetailMesh`], 20 B/vertex: `pos(3f)
//! uv(2f)`), the per-view instance stream in a grow-as-needed buffer of
//! 40-byte instances ([`DetailInstanceGpu`]: world base position, scale, yaw,
//! slot hemi / sun light, wind wave flags, CPU trample bend `(x, z)`). The shader is
//! `gwe/shaders/gwe/details.wgsl` (see [`crate::shaders::details_wgsl_for`]).
//!
//! Bind groups: 0 = per-view `WorldUniform` (`view_proj`, identity `model`,
//! `cam_pos.xyz` + `cam_pos.w` = animation time seconds; the shared
//! environment uniform), 1 = the `build_details` atlas (BC2 + generated mips)
//! and the world repeat sampler, 2 = the shared per-view shadow sampling
//! group. Details are recorded as opaque alpha-tested geometry with depth
//! test + depth write in the forward Scene pass right after the opaque world
//! batches; in `--deferred` mode they are drawn at the start of the forward
//! `Transparent` pass (after lighting, before the transparent world
//! materials) with the same pipeline, so they stay lit by their own forward
//! shading instead of writing the G-buffer.

use glam::{Mat4, Vec3};
use gwe_rhi::{
    BindGroup, BindGroupDesc, BindGroupEntry, BindGroupLayout, BindGroupLayoutDesc,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendMode, Buffer, BufferDesc, BufferUsage,
    ColorTargetState, CompareFunction, CullMode, Device, Format, FragmentState, IndexFormat,
    PipelineDesc, PrimitiveDesc, RenderPassEncoder, RenderPipeline as Pipeline, RhiError, Sampler,
    ShaderDesc, ShaderStages, TextureDesc, TextureMipData, TextureResource, TextureUsage,
    VertexAttribute, VertexBufferLayout, VertexFormat, VertexState, VertexStepMode,
};
use crate::shader_files::{shader_source, VARS_SHADOW_2};
use crate::world::WorldTexture;

/// Stride of one detail model vertex (`pos(3f) uv(2f)`), bytes.
pub const DETAIL_VERTEX_STRIDE: u32 = 20;
/// Floats per detail model vertex.
pub const DETAIL_VERTEX_FLOATS: usize = 5;
/// Stride of one detail instance (`pos(3f) scale yaw hemi sun wave bend(2f)`),
/// bytes.
pub const DETAIL_INSTANCE_STRIDE: u32 = 40;
/// Floats per detail instance.
pub const DETAIL_INSTANCE_FLOATS: usize = 10;
/// Maximum number of detail models in one uploaded [`DetailMesh`] (X-Ray
/// stores 6-bit model ids, 0x3F = empty).
pub const DETAIL_MAX_MODELS: usize = 63;
/// Size of one per-view detail uniform (`WorldUniform`: two `mat4x4` +
/// `vec4`, i.e. the world layout group 0).
const DETAIL_VIEW_UNIFORM_BYTES: u64 = 144;
/// Shared environment uniform (`EnvironmentUniform`, 9 `vec4` = 144 bytes:
/// the historical 64 bytes + weather visual v2 tail).
use crate::weather_visual::ENV_UNIFORM_BYTES;

/// Per-model range inside the combined [`DetailMesh`] vertex / index buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetailModelRange {
    /// First index (element of [`DetailMesh::indices`]) of this model.
    pub index_start: u32,
    /// Number of indices of this model (a multiple of 3).
    pub index_count: u32,
    /// First vertex of this model inside [`DetailMesh::vertices`] (ties the
    /// model-local indices to the combined vertex buffer).
    pub base_vertex: i32,
}

impl DetailModelRange {
    /// Checks the range against the combined buffers (index range inside the
    /// index buffer, triangle aligned, non-negative base vertex).
    pub fn is_valid_for(&self, index_len: usize, vertex_len: usize) -> bool {
        self.index_count > 0
            && self.index_count % 3 == 0
            && (self.index_start as usize).saturating_add(self.index_count as usize) <= index_len
            && self.base_vertex >= 0
            && (self.base_vertex as usize) < vertex_len.max(1)
    }
}

/// CPU payload of all detail models (`DetailsFile::models` flattened): one
/// vertex buffer (`pos(3f) uv(2f)`), one index buffer and per-model ranges.
#[derive(Clone, Debug, Default)]
pub struct DetailMesh {
    /// Interleaved vertices, [`DETAIL_VERTEX_FLOATS`] floats each.
    pub vertices: Vec<f32>,
    /// Triangle-list indices, local to the model's `base_vertex` range.
    pub indices: Vec<u32>,
    /// Per-model draw ranges.
    pub models: Vec<DetailModelRange>,
}

impl DetailMesh {
    /// Number of complete vertices in [`DetailMesh::vertices`].
    pub fn vertex_count(&self) -> usize {
        self.vertices.len() / DETAIL_VERTEX_FLOATS
    }

    /// `true` when nothing can be drawn (no vertices, indices or models).
    pub fn is_empty(&self) -> bool {
        self.vertex_count() == 0 || self.indices.len() < 3 || self.models.is_empty()
    }

    /// Validates the payload before any GPU buffer is created.
    pub fn validate(&self) -> Result<(), String> {
        if self.vertices.len() % DETAIL_VERTEX_FLOATS != 0 {
            return Err(format!(
                "detail mesh vertex data is not a multiple of {DETAIL_VERTEX_FLOATS} floats"
            ));
        }
        let vertex_count = self.vertex_count();
        if vertex_count == 0 || self.indices.len() < 3 {
            return Err("detail mesh is empty".to_string());
        }
        if self.indices.len() % 3 != 0 {
            return Err(format!(
                "detail mesh has {} indices (not a multiple of 3)",
                self.indices.len()
            ));
        }
        if self.models.is_empty() || self.models.len() > DETAIL_MAX_MODELS {
            return Err(format!(
                "detail mesh has {} models (expected 1..={DETAIL_MAX_MODELS})",
                self.models.len()
            ));
        }
        for (vi, v) in self
            .vertices
            .chunks_exact(DETAIL_VERTEX_FLOATS)
            .enumerate()
        {
            if !v.iter().all(|c| c.is_finite()) {
                return Err(format!("detail vertex {vi} has a non-finite component"));
            }
        }
        for (mi, m) in self.models.iter().enumerate() {
            if !m.is_valid_for(self.indices.len(), vertex_count) {
                return Err(format!(
                    "detail model {mi} range is invalid: indices {} + {} of {}, base vertex {} of {vertex_count}",
                    m.index_start,
                    m.index_count,
                    self.indices.len(),
                    m.base_vertex
                ));
            }
            let base = m.base_vertex as usize;
            let start = m.index_start as usize;
            for &idx in &self.indices[start..start + m.index_count as usize] {
                if base + idx as usize >= vertex_count {
                    return Err(format!(
                        "detail model {mi} index {idx} (base vertex {base}) is past {vertex_count} vertices"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// One detail instance as uploaded to the vertex shader (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DetailInstanceGpu {
    /// World base position of the instance (the slot `y_base`).
    pub pos: [f32; 3],
    /// Uniform scale after the distance fade.
    pub scale: f32,
    /// Yaw around +Y in radians.
    pub yaw: f32,
    /// Slot hemisphere light `c_hemi / 15` in `[0, 1]`.
    pub hemi: f32,
    /// Slot sun light `c_dir / 15` in `[0, 1]`.
    pub sun: f32,
    /// Wind flags: `0` = still (`DO_NO_WAVING`), `1` = wave 1, `2` = wave 2.
    pub wave: f32,
    /// CPU trample bend (XZ direction × press amount, `[0, 0]` = upright):
    /// the detail vertex shader bends the stalk away from the footprint by
    /// `length(bend) * 1.15` rad (see `crates/gwe-app/src/trample.rs`).
    pub bend: [f32; 2],
}

/// One indexed instanced draw of a view: `instance_count` instances starting
/// at `first_instance` of the view's instance buffer, drawn with `model`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetailDraw {
    /// Index into [`DetailMesh::models`].
    pub model: u16,
    /// First instance (element of the view's instance slice).
    pub first_instance: u32,
    /// Number of instances of this draw.
    pub instance_count: u32,
}

/// Summary of what [`Renderer::set_details`](crate::Renderer::set_details)
/// uploaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetailsStats {
    pub models: u32,
    pub vertices: u32,
    pub indices: u32,
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub atlas_mips: u32,
    pub atlas_bytes: u64,
}

struct DetailModelGpu {
    index_start: u32,
    index_count: u32,
    base_vertex: i32,
}

struct DetailViewGpu {
    /// Per-view `WorldUniform` (`view_proj`, identity model, camera + time).
    uniform: Buffer,
    /// Group 0 bind group (view uniform + environment).
    bind_group: BindGroup,
    /// Instance stream (grows as needed, reused across frames).
    instances: Option<Buffer>,
    instances_cap: u64,
    /// Reused byte staging of the instance upload (no per-frame alloc).
    staging: Vec<u8>,
    /// Draw list of the last [`Renderer::set_details_view`](crate::Renderer::set_details_view).
    draws: Vec<DetailDraw>,
}

struct DetailsGpu {
    stats: DetailsStats,
    vb: Buffer,
    ib: Buffer,
    #[allow(dead_code)]
    atlas_tex: TextureResource,
    atlas_bind_group: BindGroup,
    models: Vec<DetailModelGpu>,
}

/// GPU state of the detail system: pipeline, atlas layout, per-view buffers
/// and the optional uploaded model set.
pub(crate) struct DetailsRender {
    /// Group 1 layout: atlas texture + sampler.
    atlas_layout: BindGroupLayout,
    pipeline: Pipeline,
    views: Vec<DetailViewGpu>,
    gpu: Option<DetailsGpu>,
}

/// Uploads one [`WorldTexture`] (mip chain included) in its native format.
fn upload_texture(
    device: &dyn Device,
    label: &str,
    t: &WorldTexture,
) -> Result<TextureResource, RhiError> {
    let mips_count = t.mips.max(1);
    let desc = TextureDesc {
        label: label.to_string(),
        width: t.width,
        height: t.height,
        format: t.format.rhi_format(),
        usage: TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
        sample_count: 1,
        mip_levels: mips_count,
    };
    let mut mips: Vec<TextureMipData<'_>> = Vec::with_capacity(mips_count as usize);
    for level in 0..mips_count {
        let (w, h, range) = t.mip(level).ok_or_else(|| {
            RhiError::Backend(format!(
                "details texture '{label}' has no mip {level} ({} stored)",
                t.mips
            ))
        })?;
        mips.push(TextureMipData {
            level,
            width: w,
            height: h,
            data: &t.data[range],
        });
    }
    device.create_texture_with_mips(&desc, &mips)
}

/// Grows a persistent buffer capacity (doubling, never below `needed`,
/// rounded up to 16 bytes).
fn grow_capacity(needed: u64, current: u64) -> u64 {
    let next = current.saturating_mul(2).max(needed).max(16);
    next.next_multiple_of(16)
}

impl DetailsRender {
    pub(crate) fn resident(&self) -> crate::renderer::ResidentGeometry {
        let mut item = crate::renderer::ResidentGeometry::default();
        if let Some(gpu) = &self.gpu {
            item.vertices = gpu.stats.vertices as u64;
            item.indices = gpu.stats.indices as u64;
            item.geometry_bytes = item.vertices * DETAIL_VERTEX_STRIDE as u64 + item.indices * 4;
            item.texture_bytes = gpu.stats.atlas_bytes;
        }
        // Per-view streams stay allocated even when the mesh is cleared.
        item.geometry_bytes += self.views.iter().map(|v| v.instances_cap).sum::<u64>();
        item
    }

    pub(crate) fn owns_indices(&self, buffer: &Buffer) -> bool {
        self.gpu.as_ref().is_some_and(|gpu| std::ptr::eq(&gpu.ib, buffer))
    }

    /// Creates the detail pipeline (HDR / legacy variant of `details.wgsl`)
    /// and the per-view group 0 uniforms / bind groups.
    pub(crate) fn new(
        device: &dyn Device,
        hdr: bool,
        world_layout: &BindGroupLayout,
        shadow_sample_layout: &BindGroupLayout,
        env_buffer: &Buffer,
        view_count: usize,
    ) -> Result<Self, RhiError> {
        let atlas_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "details-atlas-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
            ],
        })?;
        let shader = device.create_shader(&ShaderDesc {
            label: "details.wgsl".to_string(),
            source: shader_source(device, "details.wgsl", hdr, VARS_SHADOW_2)?,
        })?;
        let color_format = if hdr {
            Format::Rgba16Float
        } else {
            crate::scene::OFFSCREEN_COLOR_FORMAT
        };
        let pipeline = device.create_pipeline(&PipelineDesc {
            label: "details-pipeline".to_string(),
            layout: vec![
                world_layout.clone(),
                atlas_layout.clone(),
                shadow_sample_layout.clone(),
            ],
            vertex: VertexState {
                shader: shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![
                    VertexBufferLayout {
                        stride: DETAIL_VERTEX_STRIDE,
                        step_mode: VertexStepMode::Vertex,
                        attributes: vec![
                            VertexAttribute {
                                location: 0,
                                offset: 0,
                                format: VertexFormat::Float32x3,
                            },
                            VertexAttribute {
                                location: 1,
                                offset: 12,
                                format: VertexFormat::Float32x2,
                            },
                        ],
                    },
                    VertexBufferLayout {
                        stride: DETAIL_INSTANCE_STRIDE,
                        step_mode: VertexStepMode::Instance,
                        attributes: vec![
                            VertexAttribute {
                                location: 2,
                                offset: 0,
                                format: VertexFormat::Float32x3,
                            },
                            VertexAttribute {
                                location: 3,
                                offset: 12,
                                format: VertexFormat::Float32,
                            },
                            VertexAttribute {
                                location: 4,
                                offset: 16,
                                format: VertexFormat::Float32,
                            },
                            VertexAttribute {
                                location: 5,
                                offset: 20,
                                format: VertexFormat::Float32,
                            },
                            VertexAttribute {
                                location: 6,
                                offset: 24,
                                format: VertexFormat::Float32,
                            },
                            VertexAttribute {
                                location: 7,
                                offset: 28,
                                format: VertexFormat::Float32,
                            },
                            VertexAttribute {
                                location: 8,
                                offset: 32,
                                format: VertexFormat::Float32x2,
                            },
                        ],
                    },
                ],
            },
            fragment: Some(FragmentState {
                shader: shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: color_format,
                    blend: BlendMode::Replace,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: gwe_rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: gwe_rhi::FrontFace::Ccw,
            },
            depth: Some(gwe_rhi::DepthStencilDesc {
                format: crate::scene::DEPTH_FORMAT,
                depth_write: true,
                depth_compare: CompareFunction::Less,
            }),
        })?;
        // Per-view group 0: `WorldUniform` (144 B) + the shared environment.
        let mut views = Vec::with_capacity(view_count);
        for vi in 0..view_count {
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("details-view-uniform-{vi}"),
                DETAIL_VIEW_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; DETAIL_VIEW_UNIFORM_BYTES as usize]);
            let bind_group = device.create_bind_group(&BindGroupDesc {
                label: format!("details-view-bg-{vi}"),
                layout: world_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: DETAIL_VIEW_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::UniformBuffer {
                            buffer: env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                ],
            })?;
            views.push(DetailViewGpu {
                uniform,
                bind_group,
                instances: None,
                instances_cap: 0,
                staging: Vec::new(),
                draws: Vec::new(),
            });
        }
        Ok(Self {
            atlas_layout,
            pipeline,
            views,
            gpu: None,
        })
    }

    /// Uploads the detail models + atlas; clears every view's draw list.
    pub(crate) fn set(
        &mut self,
        device: &dyn Device,
        world_sampler: &Sampler,
        mesh: &DetailMesh,
        atlas: &WorldTexture,
        writes: &crate::renderer::StartupWrites,
    ) -> Result<DetailsStats, RhiError> {
        mesh.validate().map_err(RhiError::Backend)?;
        if !atlas.is_valid() {
            return Err(RhiError::Backend(format!(
                "details atlas is invalid: {}x{} {} with {} mips and {} bytes",
                atlas.width,
                atlas.height,
                atlas.format.name(),
                atlas.mips,
                atlas.data.len()
            )));
        }
        let vb = device.create_buffer(&BufferDesc::new(
            "details-vb",
            (mesh.vertices.len() * 4) as u64,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        writes.buffer(device, &vb, bytemuck::cast_slice(&mesh.vertices))?;
        let ib = device.create_buffer(&BufferDesc::new(
            "details-ib",
            (mesh.indices.len() * 4) as u64,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        writes.buffer(device, &ib, bytemuck::cast_slice(&mesh.indices))?;
        writes.texture(device, atlas)?;
        let atlas_tex = upload_texture(device, "details-atlas", atlas)?;
        let atlas_bind_group = device.create_bind_group(&BindGroupDesc {
            label: "details-atlas-bg".to_string(),
            layout: self.atlas_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Texture(atlas_tex.clone()),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(world_sampler.clone()),
                },
            ],
        })?;
        let models: Vec<DetailModelGpu> = mesh
            .models
            .iter()
            .map(|m| DetailModelGpu {
                index_start: m.index_start,
                index_count: m.index_count,
                base_vertex: m.base_vertex,
            })
            .collect();
        let stats = DetailsStats {
            models: models.len() as u32,
            vertices: mesh.vertex_count() as u32,
            indices: mesh.indices.len() as u32,
            atlas_width: atlas.width,
            atlas_height: atlas.height,
            atlas_mips: atlas.mips.max(1),
            atlas_bytes: atlas.data.len() as u64,
        };
        for v in &mut self.views {
            v.draws.clear();
        }
        self.gpu = Some(DetailsGpu {
            stats: stats.clone(),
            vb,
            ib,
            atlas_tex,
            atlas_bind_group,
            models,
        });
        Ok(stats)
    }

    /// Uploads one view's draw list and instance stream (reuses the view's
    /// instance buffer, growing it only when needed; one `write_buffer`).
    pub(crate) fn set_view(
        &mut self,
        device: &dyn Device,
        view_index: usize,
        draws: &[DetailDraw],
        instances: &[DetailInstanceGpu],
    ) -> Result<(), RhiError> {
        let Some(gpu) = self.gpu.as_ref() else {
            return Err(RhiError::Backend(
                "set_details_view: no details mesh is uploaded".to_string(),
            ));
        };
        let Some(view) = self.views.get_mut(view_index) else {
            return Err(RhiError::Backend(format!(
                "set_details_view: view {view_index} is out of range ({} views)",
                self.views.len()
            )));
        };
        if draws.is_empty() || instances.is_empty() {
            view.draws.clear();
            return Ok(());
        }
        for (di, d) in draws.iter().enumerate() {
            if d.model as usize >= gpu.models.len() {
                return Err(RhiError::Backend(format!(
                    "set_details_view: draw {di} references model {} of {}",
                    d.model,
                    gpu.models.len()
                )));
            }
            if d.instance_count == 0
                || d.first_instance as u64 + d.instance_count as u64 > instances.len() as u64
            {
                return Err(RhiError::Backend(format!(
                    "set_details_view: draw {di} instances {} + {} of {}",
                    d.first_instance,
                    d.instance_count,
                    instances.len()
                )));
            }
        }
        let needed = instances.len() as u64 * DETAIL_INSTANCE_STRIDE as u64;
        let need_new = view.instances.is_none() || view.instances_cap < needed;
        if need_new {
            let cap = grow_capacity(needed, view.instances_cap);
            view.instances = Some(device.create_buffer(&BufferDesc::new(
                "details-instances",
                cap,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?);
            view.instances_cap = cap;
        }
        view.staging.clear();
        view.staging.reserve(needed as usize);
        for inst in instances {
            view.staging.extend_from_slice(bytemuck::bytes_of(inst));
        }
        if let Some(buf) = view.instances.as_ref() {
            device.write_buffer(buf, 0, &view.staging);
        }
        view.draws.clear();
        view.draws.extend_from_slice(draws);
        Ok(())
    }

    /// Drops the uploaded model set / atlas and the per-view draw lists. The
    /// pipeline, per-view uniforms and instance buffers stay allocated.
    pub(crate) fn clear(&mut self) {
        self.gpu = None;
        for v in &mut self.views {
            v.draws.clear();
        }
    }

    /// Writes the per-view `WorldUniform`: `view_proj`, identity `model`,
    /// camera position and the animation time (`cam_pos.w`, wind phase).
    pub(crate) fn write_view_uniform(
        &self,
        device: &dyn Device,
        view_index: usize,
        view_proj: &Mat4,
        cam_pos: Vec3,
        time: f32,
    ) {
        if self.gpu.is_none() {
            return;
        }
        let Some(view) = self.views.get(view_index) else {
            return;
        };
        let vp = view_proj.to_cols_array();
        let mut data = [0u8; DETAIL_VIEW_UNIFORM_BYTES as usize];
        for i in 0..16 {
            data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
        }
        let id = Mat4::IDENTITY.to_cols_array();
        for i in 0..16 {
            data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&id[i].to_le_bytes());
        }
        let t = if time.is_finite() { time } else { 0.0 };
        let cam = [cam_pos.x, cam_pos.y, cam_pos.z, t];
        for k in 0..4 {
            data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam[k].to_le_bytes());
        }
        device.write_buffer(&view.uniform, 0, &data);
    }

    /// Draw calls one view records for details (one per drawn model).
    pub(crate) fn draw_calls(&self, view_index: usize) -> u32 {
        if self.gpu.is_none() {
            return 0;
        }
        self.views
            .get(view_index)
            .map_or(0, |v| v.draws.len() as u32)
    }

    /// Records the detail draws of `view_index` into the current pass
    /// (forward Scene pass, or the deferred Transparent pass). `shadow_bg`
    /// is the view's shadow sampling group (group 2).
    pub(crate) fn record(
        &self,
        pe: &mut dyn RenderPassEncoder,
        view_index: usize,
        shadow_bg: Option<&BindGroup>,
    ) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let Some(view) = self.views.get(view_index) else {
            return;
        };
        if view.draws.is_empty() {
            return;
        }
        let Some(instances) = view.instances.as_ref() else {
            return;
        };
        let Some(sbg) = shadow_bg else {
            return;
        };
        pe.set_pipeline(&self.pipeline);
        pe.set_vertex_buffer(0, &gpu.vb, 0);
        pe.set_index_buffer(&gpu.ib, IndexFormat::Uint32, 0);
        pe.set_bind_group(0, &view.bind_group, &[]);
        pe.set_bind_group(1, &gpu.atlas_bind_group, &[]);
        pe.set_bind_group(2, sbg, &[]);
        for d in &view.draws {
            let Some(model) = gpu.models.get(d.model as usize) else {
                continue;
            };
            pe.set_vertex_buffer(1, instances, d.first_instance as u64 * DETAIL_INSTANCE_STRIDE as u64);
            pe.draw_indexed(
                model.index_start..model.index_start + model.index_count,
                model.base_vertex,
                0..d.instance_count,
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_mesh() -> DetailMesh {
        DetailMesh {
            // Two triangles (a quad) in local space, uv 0..1.
            vertices: vec![
                0.0, 0.0, 0.0, 0.0, 1.0, //
                1.0, 0.0, 0.0, 1.0, 1.0, //
                1.0, 1.0, 0.0, 1.0, 0.0, //
                0.0, 1.0, 0.0, 0.0, 0.0,
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            models: vec![DetailModelRange {
                index_start: 0,
                index_count: 6,
                base_vertex: 0,
            }],
        }
    }

    #[test]
    fn instance_layout_is_40_bytes() {
        assert_eq!(std::mem::size_of::<DetailInstanceGpu>(), 40);
        assert_eq!(std::mem::size_of::<DetailInstanceGpu>(), DETAIL_INSTANCE_STRIDE as usize);
        assert_eq!(DETAIL_INSTANCE_FLOATS * 4, DETAIL_INSTANCE_STRIDE as usize);
        assert_eq!(DETAIL_VERTEX_FLOATS * 4, DETAIL_VERTEX_STRIDE as usize);
        let inst = DetailInstanceGpu {
            pos: [1.0, 2.0, 3.0],
            scale: 0.5,
            yaw: 0.25,
            hemi: 0.5,
            sun: 1.0,
            wave: 2.0,
            bend: [0.25, -0.5],
        };
        let bytes = bytemuck::bytes_of(&inst);
        assert_eq!(bytes.len(), 40);
        // The 32-byte prefix is unchanged; `bend` sits at offset 32.
        assert_eq!(&bytes[0..4], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[12..16], &0.5f32.to_le_bytes());
        assert_eq!(&bytes[16..20], &0.25f32.to_le_bytes());
        assert_eq!(&bytes[28..32], &2.0f32.to_le_bytes());
        assert_eq!(&bytes[32..36], &0.25f32.to_le_bytes());
        assert_eq!(&bytes[36..40], &(-0.5f32).to_le_bytes());
        // Default bend is zero (no trample).
        assert_eq!(DetailInstanceGpu::default().bend, [0.0, 0.0]);
    }

    #[test]
    fn mesh_validation_rejects_broken_ranges() {
        let ok = tiny_mesh();
        assert!(ok.validate().is_ok());
        assert_eq!(ok.vertex_count(), 4);
        assert!(!ok.is_empty());

        let mut bad = ok.clone();
        bad.models[0].base_vertex = 1;
        assert!(bad.validate().is_err(), "index past the vertex range");
        let mut bad = ok.clone();
        bad.models[0].base_vertex = -1;
        assert!(bad.validate().is_err(), "negative base vertex");
        let mut bad = ok.clone();
        bad.models[0].index_count = 4;
        assert!(bad.validate().is_err(), "not triangle aligned");
        let mut bad = ok.clone();
        bad.models[0].index_start = 3;
        assert!(bad.validate().is_err(), "index range past the buffer");
        let mut bad = ok.clone();
        bad.vertices[0] = f32::NAN;
        assert!(bad.validate().is_err(), "non-finite vertex");
        let mut bad = ok.clone();
        bad.models.clear();
        assert!(bad.validate().is_err(), "no models");
        assert!(DetailMesh::default().validate().is_err());
    }

    #[test]
    fn grow_capacity_doubles_and_is_16_aligned() {
        assert_eq!(grow_capacity(32, 0), 32);
        assert_eq!(grow_capacity(10_000, 0), 10_000);
        assert_eq!(grow_capacity(4096, 2048), 4096);
        assert_eq!(grow_capacity(100, 2048), 4096);
        assert_eq!(grow_capacity(3, 0), 16);
        for needed in [1u64, 17, 1000, 1 << 20] {
            let cap = grow_capacity(needed, 0);
            assert!(cap >= needed);
            assert_eq!(cap % 16, 0);
        }
    }
}
