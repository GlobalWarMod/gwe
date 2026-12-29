//! Primary sky only. Store premultiplied linear radiance and opacity before
//! compositing celestial objects, height fog or tone mapping.
use super::*;
use crate::clouds::{CloudQuality, CloudType};

struct Frame {
    camera: crate::Camera,
    time: f32,
    index: u64,
    kind: crate::clouds::CloudProfileKind,
    settings: CloudSettings,
    controls: [f32; 5],
    wind: [f32; 2],
}

impl Frame {
    fn follows(&self, old: &Self) -> bool {
        let forward = |c: crate::Camera| (c.target - c.position).normalize_or_zero();
        self.index == old.index + 1
            && self.kind == old.kind
            && self.settings == old.settings
            && self.controls == old.controls
            && self.wind == old.wind
            && (0.0..=0.25).contains(&(self.time - old.time))
            && self.camera.position.distance(old.camera.position) < 24.
            && (self.camera.fov_y_deg - old.camera.fov_y_deg).abs() < 5.
            && forward(self.camera).dot(forward(old.camera)) > 0.9
    }
}

pub(super) struct History {
    size: (u32, u32),
    targets: [TextureResource; 2],
    groups: [BindGroup; 2],
    reprojection: Buffer,
    march: Pipeline,
    composite: Pipeline,
    write: usize,
    last: Option<Frame>,
}

impl History {
    fn new(device: &dyn Device, sky: &PipelineDesc, size: (u32, u32)) -> Result<Self, RhiError> {
        let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "cloud-history".into(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        let mut desc = sky.clone();
        desc.layout.push(layout.clone());
        desc.label = "cloud-composite".into();
        desc.fragment.as_mut().unwrap().entry_point = "fs_sky_cached".into();
        let composite = device.create_pipeline(&desc)?;
        desc.label = "cloud-march".into();
        desc.depth = None;
        let fs = desc.fragment.as_mut().unwrap();
        fs.entry_point = "fs_cloud_history".into();
        fs.targets[0].format = Format::Rgba16Float;
        let march = device.create_pipeline(&desc)?;
        let target = || {
            device.create_texture(&TextureDesc::new(
                "cloud-history",
                size.0.div_ceil(2),
                size.1.div_ceil(2),
                Format::Rgba16Float,
                TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING,
            ))
        };
        let targets = [target()?, target()?];
        let reprojection = device.create_buffer(&BufferDesc::new(
            "cloud-reprojection",
            96,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let group = |texture: &TextureResource| {
            device.create_bind_group(&BindGroupDesc {
                label: "cloud-history".into(),
                layout: layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::Texture(texture.clone()),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::UniformBuffer {
                            buffer: reprojection.clone(),
                            offset: 0,
                            size: 96,
                        },
                    },
                ],
            })
        };
        let groups = [group(&targets[0])?, group(&targets[1])?];
        Ok(Self {
            size,
            targets,
            groups,
            reprojection,
            march,
            composite,
            write: 0,
            last: None,
        })
    }

    pub(super) fn record(&self, encoder: &mut dyn CommandEncoder, sky: &BindGroup) {
        let pass = RenderPassDesc {
            label: "cloud-history",
            colors: vec![ColorAttachment {
                view: self.targets[self.write].view(),
                load: LoadOpColor::Clear(rhi::Color {
                    r: 0.,
                    g: 0.,
                    b: 0.,
                    a: 0.,
                }),
                store: StoreOp::Store,
            }],
            depth: None,
        };
        encoder.begin_render_pass(&pass, &mut |pe| {
            pe.set_pipeline(&self.march);
            pe.set_bind_group(0, sky, &[]);
            pe.set_bind_group(1, &self.groups[1 - self.write], &[]);
            pe.draw(0..3, 0..1);
        });
    }
}

impl Renderer {
    pub(super) fn bind_sky_pipeline(&self, pe: &mut dyn RenderPassEncoder, index: usize) {
        if index == PRIMARY_VIEW_INDEX {
            if let Some(h) = &self.cloud_history {
                pe.set_pipeline(&h.composite);
                pe.set_bind_group(1, &h.groups[h.write], &[]);
                return;
            }
        }
        pe.set_pipeline(&self.sky_pipeline);
    }

    pub(super) fn prepare_cloud_history(&mut self, active: bool) -> Result<(), RhiError> {
        let controls = self.sky_clock.controls;
        let flags = VISUAL_CLOUD_VOLUME | VISUAL_CLOUD_RELIEF;
        let deck = self
            .cloud_profile
            .layers
            .iter()
            .rev()
            .find(|l| matches!(l.kind, CloudType::Cumulus | CloudType::Altocumulus));
        if !active
            || !self.sky.enabled
            || self.underground
            || !self.clouds.enabled
            || matches!(self.clouds.mode, CloudMode::Off | CloudMode::Legacy)
            || self.authored_sky && self.sky_cube_bound
            || self.clouds.quality != CloudQuality::High
            || self.visual_flags & flags != flags
            || controls.cloud_temporal <= 0.
            || deck.is_none()
        {
            self.cloud_history = None;
            return Ok(());
        }
        let deck = deck.unwrap();
        let target = &self.view_targets[PRIMARY_VIEW_INDEX];
        let size = (target.width, target.height);
        if self.cloud_history.as_ref().map(|h| h.size) != Some(size) {
            self.cloud_history = Some(History::new(&*self.device, &self.sky_desc, size)?);
        }
        let h = self.cloud_history.as_mut().unwrap();
        let now = Frame {
            camera: self.views[PRIMARY_VIEW_INDEX].camera,
            time: self.anim_time,
            index: self.frame_index,
            kind: self.cloud_profile.kind,
            settings: self.clouds,
            controls: [
                controls.cloud_structure,
                controls.cloud_scatter,
                controls.cell_scale,
                controls.front,
                self.cloud_brightness,
            ],
            wind: [self.rain.wind_velocity, self.rain.wind_direction],
        };
        let mut data = [0.0; 24];
        if let Some(prev) = h.last.as_ref().filter(|prev| now.follows(prev)) {
            let aspect = size.0 as f32 / size.1.max(1) as f32;
            data[..16].copy_from_slice(&prev.camera.view_proj(aspect).to_cols_array());
            data[16] = 0.84 * controls.cloud_temporal.clamp(0., 1.);
            data[17] = now.time - prev.time;
        }
        data[18] = deck.altitude;
        data[19] = deck.speed;
        data[20] = ((now.index * 5) % 8) as f32;
        self.device
            .write_buffer(&h.reprojection, 0, &f32_bytes(&data));
        h.last = Some(now);
        h.write ^= 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_rejects_cuts_skips_and_clock_resets() {
        let frame = |index| Frame {
            camera: crate::Camera::look_at(Vec3::ZERO, Vec3::Z, 65.),
            time: 1.,
            index,
            kind: crate::clouds::CloudProfileKind::Clear,
            settings: CloudSettings::default(),
            controls: [0.; 5],
            wind: [0.; 2],
        };
        let old = frame(3);
        assert!(frame(4).follows(&old));
        assert!(!frame(5).follows(&old));
        let mut next = frame(4);
        next.camera.target = Vec3::X;
        assert!(!next.follows(&old));
        next.camera = old.camera;
        next.time = 0.;
        assert!(!next.follows(&old));
        next.time = 1.;
        next.controls[0] = 1.;
        assert!(!next.follows(&old));
    }
}
