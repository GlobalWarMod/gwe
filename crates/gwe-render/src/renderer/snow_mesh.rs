//! Camera-local displaced surface. The static level, physics and RT scene
//! never need rebuilding for a footstep. Contact pressure travels in the
//! existing 3 KiB uniform, shared with the flat snow outside this patch.
use super::*;
use crate::{
    snow_field::SnowField,
    snow_grid::SnowGrid,
    snow_tracks::{SnowTracks, GPU_BYTES},
};

#[derive(Default)]
pub(super) struct Layer {
    quality: u8,
    gain: f32,
    prints: f32,
    depth: f32,
    canopy: f32,
    failed: bool,
    gpu: Option<Gpu>,
    shifts: u64,
    samples: u64,
    uploads: u64,
    frames: u64,
}

impl Layer {
    pub(super) fn invalidate(&mut self) {
        self.gpu = None;
        self.failed = false;
    }

    pub(super) fn set_depth(&mut self, cm: f32, quality: u8, canopy: f32) {
        self.depth = if quality > 0 && cm.is_finite() {
            cm.clamp(0., 60.) * 0.01
        } else {
            0.
        };
        self.canopy = canopy.clamp(0., 1.);
    }

    pub(super) fn draws(&self, view: usize) -> bool {
        view == PRIMARY_VIEW_INDEX && self.gpu.as_ref().is_some_and(|g| g.count != 0)
    }

    pub(super) fn owns(&self, ib: &Buffer) -> bool {
        self.gpu.as_ref().is_some_and(|g| std::ptr::eq(&g.ib, ib))
    }

    pub(super) fn account(&self, info: &mut ResidentGeometry) {
        if let Some(g) = &self.gpu {
            info.vertices += g.vertices as u64;
            info.indices += g.indices as u64;
            info.geometry_bytes += g.bytes;
        }
    }

    pub(super) fn record(&self, pe: &mut dyn RenderPassEncoder, view: usize, bg0: &BindGroup) {
        if !self.draws(view) {
            return;
        }
        let gpu = self.gpu.as_ref().unwrap();
        pe.set_pipeline(&gpu.pipeline);
        pe.set_bind_group(0, bg0, &[]);
        pe.set_bind_group(1, &gpu.group, &[]);
        pe.set_vertex_buffer(0, &gpu.vb, 0);
        pe.set_index_buffer(&gpu.ib, IndexFormat::Uint16, 0);
        pe.draw_indexed(0..gpu.count, 0, 0..1);
    }
}

// Both levels have at most 129 points per axis. The ring caches exact XZ
// coordinates so a teleport cannot reuse old heights. Fine samples coinciding
// with coarse points are evaluated on the same lattice.
#[derive(Clone, Copy)]
struct Sample {
    key: [i32; 2],
    y: f32,
    cover: f32,
}

struct Window {
    grid: SnowGrid,
    center: Option<[f32; 2]>,
    cache: Vec<Sample>,
    vertices: Vec<[u32; 2]>,
    indices: Vec<u16>,
}

impl Window {
    fn new(quality: u8) -> Self {
        let grid = SnowGrid::new(quality);
        let rings = if quality > 1 { 2 } else { 1 };
        assert!(grid.offsets.len() <= u16::MAX as usize);
        Self {
            vertices: Vec::with_capacity(grid.offsets.len()),
            indices: Vec::with_capacity(grid.indices.len() + 1),
            grid,
            center: None,
            cache: vec![
                Sample {
                    key: [i32::MIN; 2],
                    y: f32::NAN,
                    cover: 0.
                };
                rings * 129 * 129
            ],
        }
    }
    fn buffer_size(&self) -> u64 {
        (self.grid.offsets.len() * 8 + self.grid.indices.len() * 2) as u64
    }

    fn shift(&self, eye: Vec3) -> Option<[f32; 2]> {
        // Hysteresis prevents a full update when breathing over a cell edge.
        let axis = |x: f32| (x * 2.).round() * 0.5;
        let old = self.center;
        let mut next = [axis(eye.x), axis(eye.z)];
        if let Some(prev) = old {
            for (i, p) in [eye.x, eye.z].into_iter().enumerate() {
                if (p - prev[i]).abs() < 0.375 {
                    next[i] = prev[i];
                }
            }
        }
        (old != Some(next)).then_some(next)
    }

    fn update(
        &mut self,
        center: [f32; 2],
        height: impl Fn(f32, f32) -> Option<f32>,
        exposure: &dyn Fn([f32; 3]) -> f32,
    ) -> u64 {
        self.center = Some(center);
        self.vertices.clear();
        let mut misses = 0;
        for &[dx, dz] in &self.grid.offsets {
            let x = center[0] + dx;
            let z = center[1] + dz;
            let fine = self.cache.len() > 129 * 129 && dx.abs().max(dz.abs()) <= 2.;
            let scale = if fine { 32. } else { 8. };
            let key = [(x * scale) as i32, (z * scale) as i32];
            let slot = (fine as usize) * 129 * 129
                + key[1].rem_euclid(129) as usize * 129
                + key[0].rem_euclid(129) as usize;
            let s = &mut self.cache[slot];
            if s.key != key {
                let y = height(x, z).unwrap_or(f32::NAN);
                let cover = if y.is_finite() {
                    exposure([x, y, z])
                } else {
                    0.
                };
                *s = Sample { key, y, cover };
                misses += 1;
            }
            // One vertex = 8 bytes. 10 bits per axis at 1/32 m, then
            // 2 bits for exposed / canopy / grounded edge and one LOD bit.
            let xy = (dx * 32. + 256.) as u32 | (((dz * 32. + 256.) as u32) << 10);
            let mode = if s.cover >= 1. {
                2
            } else if s.cover > 0. {
                1
            } else {
                0
            };
            self.vertices
                .push([xy | (mode << 20) | ((fine as u32) << 22), s.y.to_bits()]);
        }

        self.indices.clear();
        // Keep only supported triangles. Pull the last row of a boundary
        // down to the actual substrate, never bridge a wall or a water cell.
        // Bit 23 is separate from exposure: removing one face must not
        // propagate to all its neighbours.
        for t in self.grid.indices.chunks_exact(3) {
            let ids = [t[0] as usize, t[1] as usize, t[2] as usize];
            let [a, b, c] = ids.map(|i| self.vertices[i]);
            let [h, j, k] = [a, b, c].map(|v| f32::from_bits(v[1]));
            let hi = h.max(j).max(k);
            let lo = h.min(j).min(k);
            let fine = (a[0] & b[0] & c[0]) & (1 << 22) != 0;
            if [a, b, c].iter().all(|v| v[0] & (3 << 20) != 0)
                && hi - lo <= if fine { 0.05 } else { 0.18 }
            {
                self.indices.extend_from_slice(&ids.map(|i| i as u16));
            } else {
                for id in ids {
                    self.vertices[id][0] |= 1 << 23;
                }
            }
        }
        misses
    }
}

struct Gpu {
    // Exactly one reusable scratch window, either here or in the worker.
    // Dropping Gpu on travel or a quality change also drops the result slot.
    window: Option<Window>,
    ready: Arc<std::sync::OnceLock<(Window, u64)>>,
    origin: [f32; 2],
    vertices: usize,
    indices: usize,
    bytes: u64,
    vb: Buffer,
    ib: Buffer,
    uniform: Buffer,
    pipeline: Pipeline,
    group: BindGroup,
    deferred: bool,
    last: [f32; 8],
    count: u32,
}

impl Gpu {
    fn new(r: &Renderer) -> Result<Self, RhiError> {
        let device = &*r.device;
        let window = Window::new(r.snow_mesh.quality);
        let deferred = r.deferred;
        let (file, vars) = if deferred {
            ("snow_mesh_gbuffer.wgsl", VARS_NONE)
        } else {
            ("snow_mesh.wgsl", VARS_SHADOW_2)
        };
        let shader = device.create_shader(&ShaderDesc {
            label: file.into(),
            source: shader_source(device, file, r.hdr, vars)?,
        })?;
        let buffer = |label: &str, size, usage| {
            device.create_buffer(&BufferDesc::new(label, size, usage | BufferUsage::COPY_DST))
        };
        let vb = buffer(
            "snow-support",
            (window.grid.offsets.len() * 8) as u64,
            BufferUsage::VERTEX,
        )?;
        let ib = buffer(
            "snow-ground-indices",
            (window.grid.indices.len() * 2) as u64,
            BufferUsage::INDEX,
        )?;
        let uniform = buffer("snow-layer", 32, BufferUsage::UNIFORM)?;
        let slots = [
            (0, &uniform, 32),
            (8, &r.cutaway_uniform, CUTAWAY_UNIFORM_BYTES),
            (11, &r.snow_track_buffer, GPU_BYTES as u64),
        ];
        let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "snow-mesh".into(),
            entries: slots
                .iter()
                .map(|&(binding, _, _)| BindGroupLayoutEntry {
                    binding,
                    visibility: if binding == 8 {
                        ShaderStages::FRAGMENT
                    } else {
                        ShaderStages::VERTEX_FRAGMENT
                    },
                    ty: BindingType::UniformBuffer,
                })
                .collect(),
        })?;
        let group = device.create_bind_group(&BindGroupDesc {
            label: "snow-mesh".into(),
            layout: layout.clone(),
            entries: slots
                .iter()
                .map(|&(binding, b, size)| BindGroupEntry {
                    binding,
                    resource: BindingResource::UniformBuffer {
                        buffer: b.clone(),
                        offset: 0,
                        size,
                    },
                })
                .collect(),
        })?;
        let mut layouts = vec![r.world_layout.clone(), layout];
        let targets = if deferred {
            Renderer::gb_targets()
        } else {
            layouts.push(r.shadow_sample_layout.clone());
            vec![ColorTargetState {
                format: if r.hdr {
                    Format::Rgba16Float
                } else {
                    OFFSCREEN_COLOR_FORMAT
                },
                blend: BlendMode::Replace,
            }]
        };
        let pipeline = device.create_pipeline(&PipelineDesc {
            label: "snow-mesh".into(),
            layout: layouts,
            vertex: VertexState {
                shader: shader.clone(),
                entry_point: "vs_main".into(),
                buffers: vec![VertexBufferLayout {
                    stride: 8,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![VertexAttribute {
                        location: 0,
                        offset: 0,
                        format: VertexFormat::Uint32x2,
                    }],
                }],
            },
            fragment: Some(FragmentState {
                shader,
                entry_point: "fs_main".into(),
                targets,
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: Some(DepthStencilDesc {
                format: DEPTH_FORMAT,
                depth_write: true,
                depth_compare: CompareFunction::Less,
            }),
        })?;
        Ok(Self {
            vertices: window.grid.offsets.len(),
            indices: window.grid.indices.len(),
            bytes: window.buffer_size(),
            window: Some(window),
            ready: Arc::default(),
            origin: [0.; 2],
            vb,
            ib,
            uniform,
            pipeline,
            group,
            deferred,
            last: [0.; 8],
            count: 0,
        })
    }

    fn update(
        &mut self,
        device: &dyn Device,
        field: &Arc<SnowField>,
        tracks: &SnowTracks,
        eye: Vec3,
    ) -> Option<(u64, u64)> {
        let samples = if let Some(window) = self.window.as_mut() {
            let center = window.shift(eye)?;
            if window.center.is_some() {
                let mut next = self.window.take().unwrap();
                let ready = self.ready.clone();
                let field = field.clone();
                let tracks = tracks.clone();
                rayon::spawn(move || {
                    let _z = gwe_profiler::zone!("render/snow_shift_worker");
                    let n = next.update(center, |x, z| field.height(x, z), &|p| {
                        tracks.mesh_exposure(p)
                    });
                    let _ = ready.set((next, n));
                });
                return None;
            }
            // The very first frame and a one-frame capture need the surface
            // immediately. Subsequent shifts retain the old patch until ready.
            let _z = gwe_profiler::zone!("render/snow_shift_first");
            window.update(center, |x, z| field.height(x, z), &|p| {
                tracks.mesh_exposure(p)
            })
        } else {
            // While the worker owns its Arc the current GPU buffers are valid.
            let (window, samples) = Arc::get_mut(&mut self.ready)?.take()?;
            self.window = Some(window);
            samples
        };
        let window = self.window.as_mut().unwrap();
        self.origin = window.center.unwrap();
        let _z = gwe_profiler::zone!("render/snow_upload");
        let previous = self.count;
        self.count = window.indices.len() as u32;
        let mut bytes = 0;
        if self.count > 0 {
            let vb = bytemuck::cast_slice(&window.vertices);
            device.write_buffer(&self.vb, 0, vb);
            bytes += vb.len() as u64;
            // Flat ground has the same topology across shifts. A filtered
            // window may change even if the surviving count is unchanged.
            if self.count != previous || self.count as usize != window.grid.indices.len() {
                if self.count % 2 != 0 {
                    window.indices.push(0);
                }
                let ib = bytemuck::cast_slice(&window.indices);
                device.write_buffer(&self.ib, 0, ib);
                bytes += ib.len() as u64;
            }
        }
        Some((samples, bytes))
    }
}

impl Renderer {
    /// 0 = material only, 1 = 12.5 cm, 2 = 3.125 cm around the player.
    pub fn set_snow_mesh(&mut self, quality: u8, height: f32, tracks: f32) {
        let s = &mut self.snow_mesh;
        if s.quality != quality.min(2) {
            s.invalidate();
        }
        s.quality = quality.min(2);
        s.gain = if height.is_finite() {
            height.clamp(0., 1.5)
        } else {
            0.
        };
        s.prints = if tracks.is_finite() {
            tracks.clamp(0., 1.)
        } else {
            0.
        };
    }

    pub(super) fn prepare_snow_mesh(&mut self) {
        let s = &self.snow_mesh;
        if s.quality == 0 || s.gain * s.depth < 0.003 || self.underground || s.failed {
            self.snow_mesh.gpu = None;
            return;
        }
        let Some(field) = self.world.as_ref().and_then(|w| w.snow_field.as_ref()) else {
            return;
        };
        let eye = self.views[PRIMARY_VIEW_INDEX].camera.position;
        let _z = gwe_profiler::zone!("render/snow_mesh");
        if s.gpu.as_ref().is_none_or(|g| g.deferred != self.deferred) {
            match Gpu::new(self) {
                Ok(g) => self.snow_mesh.gpu = Some(g),
                Err(e) => {
                    self.snow_mesh.gpu = None;
                    self.snow_mesh.failed = true;
                    log::warn!("snow mesh unavailable, using surface snow: {e}");
                    return;
                }
            }
        }
        let s = &mut self.snow_mesh;
        let g = s.gpu.as_mut().unwrap();
        if let Some((samples, bytes)) = g.update(&*self.device, field, &self.snow_tracks, eye) {
            s.shifts += 1;
            s.samples += samples;
            s.uploads += bytes;
        }
        if g.count == 0 {
            return;
        }
        let [x, z] = g.origin;
        let values = [
            x,
            z,
            s.depth,
            s.gain,
            if self.snow_visible { s.prints } else { 0. },
            s.canopy,
            s.quality as f32,
            self.snow_visible as u8 as f32,
        ];
        if g.last != values {
            self.device
                .write_buffer(&g.uniform, 0, bytemuck::cast_slice(&values));
            g.last = values;
            s.uploads += 32;
        }
        s.frames += 1;
    }

    pub fn snow_mesh_summary(&self) -> String {
        let s = &self.snow_mesh;
        let field = self
            .world
            .as_ref()
            .and_then(|w| w.snow_field.as_ref())
            .map_or(0, |f| f.bytes());
        let (vertices, tris, bytes) = s
            .gpu
            .as_ref()
            .map_or((0, 0, 0), |g| (g.vertices, g.count / 3, g.bytes));
        format!("snow mesh: quality {} frames {} vertices {} triangles {} shifts {} samples {} upload_bytes {} gpu_bytes {} field_bytes {} failed {}",s.quality,s.frames,vertices,tris,s.shifts,s.samples,s.uploads,bytes,field,s.failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::tests::{gpu_test_lock, render_bytes, test_device, test_world};

    #[test]
    fn stable_window_only_samples_the_new_strips() {
        for q in [1, 2] {
            let mut w = Window::new(q);
            let eye = Vec3::new(-4., 2., -3.);
            let center = w.shift(eye).unwrap();
            let first = w.update(center, |x, z| Some(0.01 * x - 0.01 * z), &|_| 1.);
            assert_eq!(first, w.grid.offsets.len() as u64);
            assert_eq!(w.indices.len(), w.grid.indices.len());
            assert!(w.shift(eye + Vec3::X * 0.36).is_none());
            let next = w.shift(eye + Vec3::X * 0.41).unwrap();
            let strip = w.update(next, |x, z| Some(0.01 * x - 0.01 * z), &|_| 1.);
            assert!(
                strip > 0 && strip < first / 10,
                "resampled {strip} of {first}"
            );
            assert!(w.shift(eye + Vec3::X * 0.20).is_none());
            assert_eq!(w.update([20., -100.], |_, _| None, &|_| 1.), first);
            assert!(w.indices.is_empty());
        }
    }

    #[test]
    fn no_span_over_water_roofs_and_steep_edges() {
        let mut w = Window::new(2);
        w.update([0.; 2], |x, _| Some(if x >= 0. { 1. } else { 0. }), &|p| {
            if p[2] < 0. {
                0.
            } else {
                1.
            }
        });
        assert!(!w.indices.is_empty());
        assert!(w
            .vertices
            .iter()
            .any(|v| v[0] & (1 << 23) != 0 && v[0] & (3 << 20) != 0));
        for t in w.indices.chunks_exact(3) {
            for &id in t {
                assert!(w.grid.offsets[id as usize][1] >= 0.);
                assert_eq!(w.vertices[id as usize][1], w.vertices[t[0] as usize][1]);
            }
        }
    }

    #[test]
    fn snow_geometry_changes_depth_and_disables_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(
            device.clone(),
            RendererConfig {
                width: 192,
                height: 108,
                surface_format: None,
                hdr: true,
            },
        )
        .unwrap();
        let (mut mesh, textures, mut batches) = test_world();
        let [a, b, c, d] = [
            [-10., 0., -10.],
            [-10., 0., 10.],
            [10., 0., 10.],
            [10., 0., -10.],
        ];
        mesh.vertices.clear();
        for [x, y, z] in [a, b, c, d] {
            mesh.vertices
                .extend_from_slice(&[x, y, z, 0., 0., 0., 1., 0., 0., 0.]);
        }
        mesh.indices.truncate(6);
        batches.truncate(1);
        let roof = crate::rain_cover::RainCover::from_triangles(
            [-10., 0., -10., 10., 1., 10.],
            [[a, b, c], [a, c, d]],
        )
        .unwrap();
        r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&roof))
            .unwrap();
        r.views_mut()[0].camera =
            crate::Camera::look_at(Vec3::new(0., 0.65, 0.65), Vec3::ZERO, 55.);
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.snow_tracks.update(22., 0.4, 0.1, 1., true);
            r.set_snow_cover(22., 2, 0.68, 0.);
            r.set_snow_mesh(0, 1., 1.);
            let flat = render_bytes(&mut r, &device, 2);
            r.set_snow_mesh(2, 1., 1.);
            let raised = render_bytes(&mut r, &device, 2);
            assert!(r.snow_mesh.draws(0), "{}", r.snow_mesh_summary());
            assert!(flat != raised);
            let shifts = r.snow_mesh.shifts;
            r.snow_tracks.footstep([0., 0., 0.], 0., false);
            let with_print = render_bytes(&mut r, &device, 2);
            r.set_snow_mesh(2, 1., 0.);
            let material_only = render_bytes(&mut r, &device, 2);
            assert!(
                with_print != material_only,
                "the same visible tread must also deform the surface"
            );
            assert_eq!(r.snow_mesh.shifts, shifts);
            // While the worker computes the next patch the last complete
            // window must remain drawable. Reanchoring must not resample
            // the entire surface.
            let before = r.snow_mesh.samples;
            let pos = r.views[0].camera.position;
            r.views_mut()[0].camera.position.x += 0.5;
            r.prepare_snow_mesh();
            assert!(r.snow_mesh.draws(0));
            assert_eq!(r.snow_mesh.shifts, shifts);
            let limit = Instant::now() + std::time::Duration::from_secs(5);
            while r.snow_mesh.shifts == shifts && Instant::now() < limit {
                std::thread::sleep(std::time::Duration::from_millis(1));
                r.prepare_snow_mesh();
            }
            assert_eq!(r.snow_mesh.shifts, shifts + 1);
            assert!((1..3219).contains(&(r.snow_mesh.samples - before)));
            r.views_mut()[0].camera.position = pos;
            r.prepare_snow_mesh();
            r.set_snow_mesh(1, 1., 1.);
            r.prepare_snow_mesh();
            assert_eq!(r.snow_mesh.gpu.as_ref().unwrap().vertices, 16641);
            r.set_snow_mesh(1, 0., 1.);
            r.prepare_snow_mesh();
            assert!(!r.snow_mesh.draws(0));
            r.set_snow_mesh(1, 1., 1.);
            r.set_underground(true);
            r.prepare_snow_mesh();
            assert!(!r.snow_mesh.draws(0));
            r.set_underground(false);
            r.set_snow_cover(0., 2, 0.68, 0.);
            r.prepare_snow_mesh();
            assert!(!r.snow_mesh.draws(0));
        }
    }
}
