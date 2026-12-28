//! HUD-skinned layers of the renderer: a weapon viewmodel
//! ([`HudLayer::Weapon`]), the player body ([`HudLayer::Body`]) and the
//! left / second-hand / offhand item ([`HudLayer::Offhand`], plan 48, wave
//! 2C-2).
//!
//! All layers are ordinary skinned meshes drawn through the **existing**
//! skinned pipeline (`skin_pipeline` / `skinned.wgsl` in the forward Scene
//! pass, `skin_pipeline` / `skinned_gbuffer.wgsl` in the deferred-lite
//! G-buffer pass): the same material texture + sampler bindings (group 0),
//! the same per-instance transform + bone palette (group 1), the same CSM
//! sample bind group (group 2) and the shared environment / weather uniform.
//! No new shader, shadow map, shadow pass or lighting model is introduced.
//!
//! Each layer owns its GPU resources (mesh vertex / index buffers, albedo
//! texture, one instance transform + bone palette) and is drawn **only in the
//! Primary view** (`view_index == 0`), after the regular skinned objects and
//! before the transparent world materials, with the regular depth test and
//! depth write. Layers are **receiver-only** by default; an opt-in per-layer
//! flag routes the layer through the existing per-instance skinned shadow
//! pipeline (no extra pass, Primary cascades only).
//!
//! Empty / unset layers cost nothing: no draw call, no uniform write, and the
//! frame stays bit-identical to a frame without the feature.

use glam::Mat4;
use gwe_rhi::{
    BindGroup, BindGroupDesc, BindGroupEntry, BindGroupLayout, BindingResource, Buffer, BufferDesc,
    BufferUsage, Device, IndexFormat, RenderPassEncoder, RenderPipeline as Pipeline, RhiError,
    Sampler,
};

use crate::renderer::upload_world_texture;
use crate::skinned::{
    check_skin_palette, SkinnedInstance, SkinnedMesh, SKIN_MATRIX_BYTES, SKIN_VERTEX_STRIDE,
};
use crate::weather_visual::ENV_UNIFORM_BYTES;
use crate::world::WorldTexture;

/// Number of independent HUD skinned layers.
pub const HUD_LAYER_COUNT: usize = 4;

/// Size in bytes of the per-view HUD scene uniform (`view_proj: mat4x4`,
/// `model: mat4x4`, `cam_pos: vec4`) — the `SceneUniform` of `skinned.wgsl`.
pub const HUD_SCENE_UNIFORM_BYTES: u64 = 144;

/// Size in bytes of the per-instance HUD uniform (`model: mat4x4`,
/// `tint: vec4`) — the `InstanceUniform` of `skinned.wgsl`.
pub const HUD_INSTANCE_UNIFORM_BYTES: u64 = 80;

/// Independent HUD slots of [`crate::Renderer`] (plan 48, waves 2A / 2C-2).
///
/// * [`HudLayer::Weapon`] — weapon / hands viewmodel (slot `0`).
/// * [`HudLayer::Body`] — the player's body / legs of the worn suit (slot
///   `1`).
/// * [`HudLayer::Offhand`] — left / second hand item (offhand weapon, a
///   detector, a separate left-hand model; slot `2`, additive since wave
///   2C-2).
///
/// The hands layer uses slot 3 and shares the weapon's pose.
///
/// The slots are fully independent: each one has its own mesh, albedo
/// texture, vertex / index buffers, bind groups and single instance, so a
/// weapon can be replaced without re-uploading the body and vice versa.
/// Slots `0` and `1` keep their indices, names and behaviour unchanged; a
/// frame that never uses [`HudLayer::Offhand`] stays bit-identical to a
/// two-layer frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HudLayer {
    /// Weapon / hands viewmodel slot.
    Weapon,
    /// Player body / legs slot.
    Body,
    /// Left hand / offhand item slot (additive, plan 48 wave 2C-2).
    Offhand,
    /// The weapon's shared hands skeleton (slot 3).
    Hands,
}

impl HudLayer {
    /// All layers in slot order.
    pub const ALL: [HudLayer; HUD_LAYER_COUNT] =
        [HudLayer::Weapon, HudLayer::Body, HudLayer::Offhand, HudLayer::Hands];

    /// Slot index (`0` = Weapon, `1` = Body, `2` = Offhand).
    pub const fn index(self) -> usize {
        match self {
            HudLayer::Weapon => 0,
            HudLayer::Body => 1,
            HudLayer::Offhand => 2,
            HudLayer::Hands => 3,
        }
    }

    /// Short stable name used in labels, logs and errors.
    pub const fn name(self) -> &'static str {
        match self {
            HudLayer::Weapon => "weapon",
            HudLayer::Body => "body",
            HudLayer::Offhand => "offhand",
            HudLayer::Hands => "hands",
        }
    }

    /// Layer of a slot index (`0` = Weapon, `1` = Body, `2` = Offhand,
    /// 3 = Hands, anything else `None`).
    pub const fn from_index(index: usize) -> Option<HudLayer> {
        match index {
            0 => Some(HudLayer::Weapon),
            1 => Some(HudLayer::Body),
            2 => Some(HudLayer::Offhand),
            3 => Some(HudLayer::Hands),
            _ => None,
        }
    }
}

/// Summary of what the renderer currently holds for one HUD layer
/// (`Renderer::hud_skinned_stats`). `None` when the slot is empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudSkinnedStats {
    /// Mesh vertices uploaded to the layer's vertex buffer.
    pub vertices: u32,
    /// Mesh indices uploaded to the layer's index buffer.
    pub indices: u32,
    /// `indices / 3`.
    pub triangles: u32,
    /// Palette size (`SkinnedMesh::bone_count`).
    pub bones: u32,
    /// `1` when an instance (transform + palette) is uploaded and the layer
    /// is drawn, `0` right after the mesh upload / after
    /// `Renderer::clear_hud_skinned_instance`.
    pub instances: u32,
    /// Width of the layer's albedo texture.
    pub texture_width: u32,
    /// Height of the layer's albedo texture.
    pub texture_height: u32,
    /// Whether the layer is an opt-in shadow caster (default `false`:
    /// receiver only).
    pub casts_shadow: bool,
}

/// Renderer resources a HUD layer borrows while it builds its GPU objects.
///
/// Everything here is shared with the regular skinned path: `scene_layout`
/// (group 0: scene uniform + albedo texture + sampler + environment uniform),
/// `skin_layout` (group 1: instance uniform + bone palette storage buffer),
/// `skin_alpha_layout` (group 2 of the cutout shadow pipelines), the world
/// albedo sampler and the shared environment uniform buffer.
pub(crate) struct HudUploadContext<'a> {
    pub writes: &'a crate::renderer::StartupWrites,
    pub device: &'a dyn Device,
    pub scene_layout: &'a BindGroupLayout,
    pub skin_layout: &'a BindGroupLayout,
    pub skin_alpha_layout: &'a BindGroupLayout,
    pub sampler: &'a Sampler,
    pub env_buffer: &'a Buffer,
}

/// GPU side of one uploaded HUD layer.
struct HudLayerSlot {
    vb: Buffer,
    ib: Buffer,
    vertex_count: u32,
    index_count: u32,
    bones: u32,
    texture_width: u32,
    texture_height: u32,
    texture_bytes: u64,
    /// Primary-view scene uniform (`view_proj` + identity `model` + `cam_pos`).
    scene_uniform: Buffer,
    /// Group 0 bind group (scene uniform + albedo + sampler + environment).
    scene_bind_group: BindGroup,
    albedo_sections: Vec<(u32, BindGroup)>,
    section_bytes: u64,
    /// Per-instance uniform (`model` + `tint`, 80 bytes).
    instance_uniform: Buffer,
    /// Skinning palette storage buffer (`bones * 64` bytes).
    palette: Buffer,
    /// Group 1 bind group (instance uniform + palette).
    instance_bind_group: BindGroup,
    /// Group 2 bind group of the cutout shadow pipelines (albedo + sampler).
    /// Kept so a future alpha-tested HUD material needs no extra upload.
    #[allow(dead_code)]
    alpha_bind_group: BindGroup,
    /// Reused staging bytes of the palette upload (no per-frame allocation).
    palette_scratch: Vec<u8>,
    /// Retained for the hands layer, whose pose can stay fixed between aim transitions.
    hands_palette: Vec<Mat4>,
    /// `true` once [`HudSkinnedGpu::set_instance`] uploaded an instance.
    has_instance: bool,
    /// Opt-in shadow caster flag (default `false` = receiver only).
    cast_shadow: bool,
}

/// All HUD layers of the renderer. Empty slots (`None`) cost nothing: no
/// draw call, no uniform write, frame unchanged.
pub(crate) struct HudSkinnedGpu {
    slots: [Option<HudLayerSlot>; HUD_LAYER_COUNT],
    weapon_optic: Option<Box<(HudLayerSlot, Mat4)>>,
}

impl HudSkinnedGpu {
    fn scene_slots(&self) -> impl Iterator<Item = &HudLayerSlot> {
        self.slots.iter().flatten().chain(self.weapon_optic.iter().map(|optic| &optic.0))
    }

    pub(crate) fn resident(&self) -> crate::renderer::ResidentGeometry {
        let mut item = crate::renderer::ResidentGeometry::default();
        for slot in self.scene_slots() {
            item.vertices += slot.vertex_count as u64;
            item.indices += slot.index_count as u64;
            item.texture_bytes += slot.texture_bytes + slot.section_bytes;
        }
        item.geometry_bytes = self.geometry_bytes();
        item
    }

    pub(crate) fn owns_indices(&self, buffer: &Buffer) -> bool {
        self.scene_slots().any(|slot| std::ptr::eq(&slot.ib, buffer))
    }

    pub(crate) fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            weapon_optic: None,
        }
    }

    /// Uploads a HUD layer mesh + albedo texture and resets its instance
    /// (nothing is drawn until [`Self::set_instance`]).
    ///
    /// Validation mirrors `Renderer::set_skinned_mesh`: an invalid mesh
    /// ([`SkinnedMesh::validate`]) or an invalid texture
    /// ([`WorldTexture::is_valid`]) is reported as [`RhiError::Backend`] and
    /// leaves the previous slot state untouched.
    pub(crate) fn set_mesh(
        &mut self,
        layer: HudLayer,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        ctx: &HudUploadContext<'_>,
    ) -> Result<HudSkinnedStats, RhiError> {
        let (slot, stats) = Self::upload(layer, mesh, texture, ctx)?;
        self.clear(layer);
        self.slots[layer.index()] = Some(slot);
        Ok(stats)
    }

    pub(crate) fn set_weapon_optic(
        &mut self,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        local: Mat4,
        ctx: &HudUploadContext<'_>,
    ) -> Result<(), RhiError> {
        if self.slots[HudLayer::Weapon.index()].is_none() || !local.is_finite() {
            return Err(RhiError::Backend("HUD optic requires a weapon and finite transform".into()));
        }
        let (mut slot, _) = Self::upload(HudLayer::Weapon, mesh, texture, ctx)?;
        // Rigid attachment. Only its instance uniform changes after upload.
        for _ in 0..slot.bones {
            for c in Mat4::IDENTITY.to_cols_array() {
                slot.palette_scratch.extend_from_slice(&c.to_le_bytes());
            }
        }
        ctx.device.write_buffer(&slot.palette, 0, &slot.palette_scratch);
        self.weapon_optic = Some(Box::new((slot, local)));
        Ok(())
    }

    fn albedo_group(
        ctx: &HudUploadContext<'_>,
        scene_uniform: &Buffer,
        tex: &gwe_rhi::TextureResource,
        name: &str,
    ) -> Result<BindGroup, RhiError> {
        ctx.device.create_bind_group(&BindGroupDesc {
            label: format!("hud-{name}-bg0"),
            layout: ctx.scene_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: scene_uniform.clone(),
                        offset: 0,
                        size: HUD_SCENE_UNIFORM_BYTES,
                    },
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Texture(tex.clone()),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::Sampler(ctx.sampler.clone()),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::UniformBuffer {
                        buffer: ctx.env_buffer.clone(),
                        offset: 0,
                        size: ENV_UNIFORM_BYTES,
                    },
                },
            ],
        })
    }

    /// The OGF children share vertices, pose and lighting. Only the albedo
    /// binding changes at a material boundary. Keep the old groups on error.
    pub(crate) fn set_optic_albedos(
        &mut self,
        mounted: bool,
        sections: &[(u32, Option<WorldTexture>)],
        ctx: &HudUploadContext<'_>,
    ) -> Result<(), RhiError> {
        let slot = if mounted {
            self.weapon_optic.as_mut().map(|optic| &mut optic.0)
        } else {
            self.slots[HudLayer::Weapon.index()].as_mut()
        }.ok_or_else(|| RhiError::Backend("missing HUD sight mesh".into()))?;
        let mut start = 0;
        let mut bytes = 0;
        let mut groups = Vec::new();
        for (end, albedo) in sections {
            if *end <= start || *end > slot.index_count || *end % 3 != 0 {
                return Err(RhiError::Backend("invalid HUD material section".into()));
            }
            let group = if let Some(texture) = albedo {
                ctx.writes.texture(ctx.device, texture)?;
                let tex = upload_world_texture(ctx.device, "scope-housing", texture)?;
                bytes += texture.data.len() as u64;
                Self::albedo_group(ctx, &slot.scene_uniform, &tex, "scope-housing")?
            } else {
                slot.scene_bind_group.clone()
            };
            groups.push((*end, group));
            start = *end;
        }
        if start != slot.index_count {
            return Err(RhiError::Backend("incomplete HUD material sections".into()));
        }
        slot.albedo_sections = groups;
        slot.section_bytes = bytes;
        Ok(())
    }

    fn upload(
        layer: HudLayer,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        ctx: &HudUploadContext<'_>,
    ) -> Result<(HudLayerSlot, HudSkinnedStats), RhiError> {
        mesh.validate().map_err(RhiError::Backend)?;
        if !texture.is_valid() {
            return Err(RhiError::Backend(format!(
                "hud {} texture is invalid: {}x{} {} with {} mips and {} bytes",
                layer.name(),
                texture.width,
                texture.height,
                texture.format.name(),
                texture.mips,
                texture.data.len()
            )));
        }
        let vertex_count = mesh.vertices.len() as u32;
        let index_count = mesh.indices.len() as u32;
        let bones = mesh.bone_count;
        let name = layer.name();

        // --- vertex / index buffers -----------------------------------------
        let vb_bytes = mesh.pack_vertices();
        let vb = ctx.device.create_buffer(&BufferDesc::new(
            &format!("hud-{name}-vb"),
            vb_bytes.len() as u64,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        ctx.writes.buffer(ctx.device, &vb, &vb_bytes)?;
        let mut ib_bytes: Vec<u8> = Vec::with_capacity(mesh.indices.len() * 4);
        for idx in &mesh.indices {
            ib_bytes.extend_from_slice(&idx.to_le_bytes());
        }
        let ib = ctx.device.create_buffer(&BufferDesc::new(
            &format!("hud-{name}-ib"),
            ib_bytes.len() as u64,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        ctx.writes.buffer(ctx.device, &ib, &ib_bytes)?;

        // --- albedo texture (same upload path as the skinned mesh) ----------
        ctx.writes.texture(ctx.device, texture)?;
        let tex = upload_world_texture(ctx.device, &format!("hud-{name}-texture"), texture)?;

        // --- group 0: Primary-view scene uniform + albedo + env ------------
        // The layer is drawn in the Primary view only, so a single group 0 is
        // enough: the shared `scene_layout` bind group of the skin pipeline.
        let scene_uniform = ctx.device.create_buffer(&BufferDesc::new(
            &format!("hud-{name}-scene-uniform"),
            HUD_SCENE_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let scene_bind_group = Self::albedo_group(ctx, &scene_uniform, &tex, name)?;

        // --- group 1: the single instance (transform + palette) ------------
        let palette_bytes = (bones as usize * SKIN_MATRIX_BYTES) as u64;
        let instance_uniform = ctx.device.create_buffer(&BufferDesc::new(
            &format!("hud-{name}-instance-uniform"),
            HUD_INSTANCE_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let palette = ctx.device.create_buffer(&BufferDesc::new(
            &format!("hud-{name}-palette"),
            palette_bytes,
            BufferUsage::STORAGE | BufferUsage::COPY_DST,
        ))?;
        let instance_bind_group = ctx.device.create_bind_group(&BindGroupDesc {
            label: format!("hud-{name}-bg1"),
            layout: ctx.skin_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: instance_uniform.clone(),
                        offset: 0,
                        size: HUD_INSTANCE_UNIFORM_BYTES,
                    },
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::StorageBuffer {
                        buffer: palette.clone(),
                        offset: 0,
                        size: palette_bytes,
                    },
                },
            ],
        })?;

        // --- group 2 of the cutout shadow pipelines (albedo + sampler) ------
        let alpha_bind_group = ctx.device.create_bind_group(&BindGroupDesc {
            label: format!("hud-{name}-alpha-bg2"),
            layout: ctx.skin_alpha_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Texture(tex.clone()),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(ctx.sampler.clone()),
                },
            ],
        })?;

        let stats = HudSkinnedStats {
            vertices: vertex_count,
            indices: index_count,
            triangles: index_count / 3,
            bones,
            instances: 0,
            texture_width: texture.width,
            texture_height: texture.height,
            casts_shadow: false,
        };
        log::info!(
            "renderer: hud {} skinned mesh uploaded: {} vertices (stride {}B), {} indices ({} triangles), {} bones, texture {}x{}",
            name,
            stats.vertices,
            SKIN_VERTEX_STRIDE,
            stats.indices,
            stats.triangles,
            stats.bones,
            stats.texture_width,
            stats.texture_height
        );
        let slot = HudLayerSlot {
            vb,
            ib,
            vertex_count,
            index_count,
            bones,
            texture_width: texture.width,
            texture_height: texture.height,
            texture_bytes: texture.data.len() as u64,
            scene_uniform,
            scene_bind_group,
            albedo_sections: Vec::new(),
            section_bytes: 0,
            instance_uniform,
            palette,
            instance_bind_group,
            alpha_bind_group,
            palette_scratch: Vec::with_capacity(palette_bytes as usize),
            hands_palette: Vec::new(),
            has_instance: false,
            cast_shadow: false,
        };
        Ok((slot, stats))
    }

    /// Uploads the single instance of `layer` (transform, tint and bone
    /// palette, padded with identity up to the mesh's `bone_count` like the
    /// regular skinned path).
    ///
    /// Errors when the layer has no mesh ([`RhiError::Backend`]), when the
    /// palette is longer than [`SKIN_MAX_BONES`], or when the transform /
    /// tint / palette contain non-finite values. A rejected update leaves the
    /// previous instance untouched.
    pub(crate) fn set_instance(
        &mut self,
        layer: HudLayer,
        instance: &SkinnedInstance<'_>,
        device: &dyn Device,
    ) -> Result<(), RhiError> {
        let name = layer.name();
        let Some(slot) = self.slots[layer.index()].as_mut() else {
            return Err(RhiError::Backend(format!(
                "set_hud_skinned_instance: no hud {} mesh uploaded",
                name
            )));
        };
        // R6: the layer palette is the mesh's `bone_count`; an empty palette
        // or one past `SKIN_MAX_BONES` is a plain error before any GPU write.
        if let Err(e) = check_skin_palette(instance.skin, slot.bones) {
            return Err(RhiError::Backend(e.message(&format!("hud {name} instance"))));
        }
        let model = instance.model.to_cols_array();
        if model.iter().any(|c| !c.is_finite()) {
            return Err(RhiError::Backend(format!(
                "hud {name} instance transform has non-finite data"
            )));
        }
        if instance.tint.iter().any(|c| !c.is_finite()) {
            return Err(RhiError::Backend(format!(
                "hud {name} instance tint has non-finite data"
            )));
        }
        let same_palette = layer == HudLayer::Hands && slot.hands_palette == instance.skin;
        if !same_palette {
            if let Some(bad) = instance
                .skin
                .iter()
                .position(|m| m.to_cols_array().iter().any(|c| !c.is_finite()))
            {
                return Err(RhiError::Backend(format!(
                    "hud {name} instance palette bone {bad} has non-finite data"
                )));
            }
        }

        if layer == HudLayer::Weapon {
            if let Some((optic, local)) = self.weapon_optic.as_deref_mut() {
                let pose = instance.model * *local;
                if !pose.is_finite() {
                    return Err(RhiError::Backend("non-finite HUD optic pose".into()));
                }
                Self::write_pose(device, optic, pose.to_cols_array(), instance.tint);
            }
        }
        Self::write_pose(device, slot, model, instance.tint);

        if !same_palette {
            slot.palette_scratch.clear();
            for i in 0..slot.bones as usize {
                let bone = instance.skin.get(i).copied().unwrap_or(Mat4::IDENTITY);
                for c in bone.to_cols_array() {
                    slot.palette_scratch.extend_from_slice(&c.to_le_bytes());
                }
            }
            device.write_buffer(&slot.palette, 0, &slot.palette_scratch);
            if layer == HudLayer::Hands {
                slot.hands_palette.clear();
                slot.hands_palette.extend_from_slice(instance.skin);
            }
        }
        Ok(())
    }

    fn write_pose(device: &dyn Device, slot: &mut HudLayerSlot, model: [f32; 16], tint: [f32; 4]) {
        let mut uniform = [0u8; HUD_INSTANCE_UNIFORM_BYTES as usize];
        for c in 0..16 {
            uniform[c * 4..c * 4 + 4].copy_from_slice(&model[c].to_le_bytes());
        }
        for c in 0..4 {
            uniform[64 + c * 4..64 + c * 4 + 4].copy_from_slice(&tint[c].to_le_bytes());
        }
        device.write_buffer(&slot.instance_uniform, 0, &uniform);
        slot.has_instance = true;
    }

    /// Stops drawing `layer` while keeping its mesh uploaded (the next
    /// [`Self::set_instance`] resumes without a new mesh upload).
    pub(crate) fn clear_instance(&mut self, layer: HudLayer) {
        if let Some(slot) = self.slots[layer.index()].as_mut() {
            slot.has_instance = false;
        }
        if layer == HudLayer::Weapon {
            if let Some((optic, _)) = self.weapon_optic.as_deref_mut() {
                optic.has_instance = false;
            }
        }
    }

    /// Drops the mesh, texture, buffers and bind groups of `layer`.
    pub(crate) fn clear(&mut self, layer: HudLayer) {
        self.slots[layer.index()] = None;
        if layer == HudLayer::Weapon {
            self.weapon_optic = None;
        }
    }

    /// Summary of `layer` (`None` when the slot is empty).
    pub(crate) fn stats(&self, layer: HudLayer) -> Option<HudSkinnedStats> {
        self.slots[layer.index()].as_ref().map(|s| HudSkinnedStats {
            vertices: s.vertex_count,
            indices: s.index_count,
            triangles: s.index_count / 3,
            bones: s.bones,
            instances: u32::from(s.has_instance),
            texture_width: s.texture_width,
            texture_height: s.texture_height,
            casts_shadow: s.cast_shadow,
        })
    }

    /// Enables / disables shadow casting of `layer` through the existing
    /// per-instance skinned shadow pipeline. Errors when the slot is empty.
    pub(crate) fn set_cast_shadow(&mut self, layer: HudLayer, cast: bool) -> Result<(), RhiError> {
        let name = layer.name();
        let Some(slot) = self.slots[layer.index()].as_mut() else {
            return Err(RhiError::Backend(format!(
                "set_hud_skinned_cast_shadow: no hud {} mesh uploaded",
                name
            )));
        };
        if slot.cast_shadow != cast {
            log::info!("renderer: hud {} casts_shadow = {}", name, cast);
        }
        slot.cast_shadow = cast;
        Ok(())
    }

    /// Shadow-caster flag of `layer` (`false` for an empty slot).
    pub(crate) fn casts_shadow(&self, layer: HudLayer) -> bool {
        self.slots[layer.index()]
            .as_ref()
            .is_some_and(|s| s.cast_shadow)
    }

    /// Draw calls for the visible HUD layers, including material boundaries.
    pub(crate) fn scene_draw_calls(&self) -> u32 {
        self.scene_slots()
            .filter(|s| s.has_instance)
            .map(|s| s.albedo_sections.len().max(1) as u32)
            .sum()
    }

    /// Shadow draw calls of the HUD layers for one cascade of the Primary
    /// view (only opt-in casters with an uploaded instance).
    pub(crate) fn shadow_draw_calls(&self) -> u32 {
        self.slots
            .iter()
            .flatten()
            .filter(|s| s.has_instance && s.cast_shadow)
            .count() as u32
    }

    /// Triangles the HUD shadow casters add to one cascade of the Primary
    /// view.
    pub(crate) fn shadow_triangles(&self) -> u64 {
        self.slots
            .iter()
            .flatten()
            .filter(|s| s.has_instance && s.cast_shadow)
            .map(|s| s.index_count as u64 / 3)
            .sum()
    }

    /// Tracked GPU bytes of the uploaded HUD geometry (vertex + index +
    /// palette buffers), for `Renderer::tracked_memory_mb`.
    pub(crate) fn geometry_bytes(&self) -> u64 {
        self.scene_slots()
            .map(|s| {
                s.vertex_count as u64 * SKIN_VERTEX_STRIDE as u64
                    + s.index_count as u64 * std::mem::size_of::<u32>() as u64
                    + s.bones as u64 * SKIN_MATRIX_BYTES as u64
            })
            .sum()
    }

    /// Refreshes the Primary scene uniform of every active layer
    /// (`view_proj` + identity `model` + `cam_pos`, the `skinned.wgsl`
    /// `SceneUniform`). Slots without an instance are skipped: an empty
    /// layer writes nothing.
    pub(crate) fn write_primary_scene_uniform(
        &self,
        device: &dyn Device,
        view_proj: &Mat4,
        cam_pos: [f32; 3],
    ) {
        let vp = view_proj.to_cols_array();
        let id = Mat4::IDENTITY.to_cols_array();
        for slot in self.scene_slots() {
            if !slot.has_instance {
                continue;
            }
            let mut data = [0u8; HUD_SCENE_UNIFORM_BYTES as usize];
            for i in 0..16 {
                data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&id[i].to_le_bytes());
            }
            for k in 0..3 {
                data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam_pos[k].to_le_bytes());
            }
            device.write_buffer(&slot.scene_uniform, 0, &data);
        }
    }

    /// Records the HUD layers of the Primary scene / G-buffer pass with
    /// `pipeline` (`skin_pipeline` forward, `skin_pipeline` of the deferred
    /// G-buffer): group 0 = layer scene uniform + albedo + environment,
    /// group 1 = the layer instance, group 2 = the view's CSM sample bind
    /// group (forward only; `None` in the G-buffer pass).
    ///
    /// Nothing is recorded when no layer has an instance, so an empty layer
    /// keeps the frame bit-identical.
    pub(crate) fn record_scene(
        &self,
        pe: &mut dyn RenderPassEncoder,
        pipeline: &Pipeline,
        shadow_bg: Option<&BindGroup>,
    ) {
        if self.scene_draw_calls() == 0 {
            return;
        }
        pe.set_pipeline(pipeline);
        for slot in self.scene_slots() {
            if !slot.has_instance {
                continue;
            }
            pe.set_vertex_buffer(0, &slot.vb, 0);
            pe.set_index_buffer(&slot.ib, IndexFormat::Uint32, 0);
            pe.set_bind_group(1, &slot.instance_bind_group, &[]);
            if let Some(sbg) = shadow_bg {
                pe.set_bind_group(2, sbg, &[]);
            }
            if slot.albedo_sections.is_empty() {
                pe.set_bind_group(0, &slot.scene_bind_group, &[]);
                pe.draw_indexed(0..slot.index_count, 0, 0..1);
            } else {
                let mut start = 0;
                for (end, group) in &slot.albedo_sections {
                    pe.set_bind_group(0, group, &[]);
                    pe.draw_indexed(start..*end, 0, 0..1);
                    start = *end;
                }
            }
        }
    }

    /// Records the opt-in HUD shadow casters of one Primary cascade through
    /// the existing per-instance skinned shadow pipeline: group 0 =
    /// `shadow_pass_bg` (light `view_proj` + identity `model`), group 1 = the
    /// layer instance (world transform + palette).
    pub(crate) fn record_shadow(
        &self,
        pe: &mut dyn RenderPassEncoder,
        shadow_pipeline: &Pipeline,
        shadow_pass_bg: &BindGroup,
    ) {
        if self.shadow_draw_calls() == 0 {
            return;
        }
        pe.set_pipeline(shadow_pipeline);
        pe.set_bind_group(0, shadow_pass_bg, &[]);
        for slot in self.slots.iter().flatten() {
            if !slot.has_instance || !slot.cast_shadow {
                continue;
            }
            pe.set_vertex_buffer(0, &slot.vb, 0);
            pe.set_index_buffer(&slot.ib, IndexFormat::Uint32, 0);
            pe.set_bind_group(1, &slot.instance_bind_group, &[]);
            pe.draw_indexed(0..slot.index_count, 0, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_slots_are_stable_and_round_trip() {
        assert_eq!(HUD_LAYER_COUNT, 4);
        assert_eq!(
            HudLayer::ALL,
            [HudLayer::Weapon, HudLayer::Body, HudLayer::Offhand, HudLayer::Hands]
        );
        for layer in HudLayer::ALL {
            assert_eq!(HudLayer::from_index(layer.index()), Some(layer));
        }
        assert_eq!(HudLayer::Weapon.index(), 0);
        assert_eq!(HudLayer::Body.index(), 1);
        assert_eq!(HudLayer::Offhand.index(), 2);
        assert_eq!(HudLayer::Weapon.name(), "weapon");
        assert_eq!(HudLayer::Body.name(), "body");
        assert_eq!(HudLayer::Offhand.name(), "offhand");
        // The offhand slot is additive: the two original indices are stable.
        assert_eq!(HudLayer::from_index(0), Some(HudLayer::Weapon));
        assert_eq!(HudLayer::from_index(1), Some(HudLayer::Body));
        assert_eq!(HudLayer::from_index(3), Some(HudLayer::Hands));
        assert_eq!(HudLayer::from_index(4), None);
    }

    #[test]
    fn empty_layers_cost_nothing() {
        let mut hud = HudSkinnedGpu::new();
        for layer in HudLayer::ALL {
            assert!(hud.stats(layer).is_none());
            assert!(!hud.casts_shadow(layer));
            hud.clear(layer);
            hud.clear_instance(layer);
            assert!(hud.stats(layer).is_none());
        }
        assert_eq!(hud.scene_draw_calls(), 0);
        assert_eq!(hud.shadow_draw_calls(), 0);
        assert_eq!(hud.shadow_triangles(), 0);
        assert_eq!(hud.geometry_bytes(), 0);
    }

    #[test]
    fn stats_default_is_empty() {
        let s = HudSkinnedStats::default();
        assert_eq!(
            (s.vertices, s.indices, s.triangles, s.bones, s.instances),
            (0, 0, 0, 0, 0)
        );
        assert_eq!((s.texture_width, s.texture_height), (0, 0));
        assert!(!s.casts_shadow);
    }

    #[test]
    fn uniform_sizes_match_the_skinned_shader_structs() {
        // `SceneUniform` = mat4x4 + mat4x4 + vec4 (std140-ish uniform layout).
        assert_eq!(HUD_SCENE_UNIFORM_BYTES, 64 + 64 + 16);
        // `InstanceUniform` = mat4x4 + vec4.
        assert_eq!(HUD_INSTANCE_UNIFORM_BYTES, 64 + 16);
    }
}
