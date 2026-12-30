//! Primary sky only. Store premultiplied linear radiance and opacity before
//! compositing celestial objects, height fog or tone mapping.
use super::*;
use crate::clouds::{CloudQuality, CloudType};

const HISTORY_WEIGHT: f32 = 0.84;
// Cap the contribution of the first new jitter phase. The moving pass
// already rejected disocclusions. Giving the next phase a majority vote
// makes a stationary sky pulse, especially when motion ends on a thin rim.
const STOP_HISTORY_WEIGHT: f32 = 0.78;
const RECOVERY_FRAMES: u8 = 8;
// One reprojection cannot track the evolving detail octave exactly. Limit
// repeated resampling during a gust, while leaving steady advection alone.
const CHANGING_WIND_RETENTION: f32 = 0.75;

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
    fn forward(&self) -> Vec3 {
        (self.camera.target - self.camera.position).normalize_or_zero()
    }

    fn has_motion(&self, old: &Self) -> bool {
        self.camera.position != old.camera.position
            || self.camera.target != old.camera.target
            || self.camera.up != old.camera.up
            || self.camera.fov_y_deg != old.camera.fov_y_deg
            || (self.time != old.time && self.settings.speed_scale > 0.)
    }

    // Express elapsed visual time in nominal 60 Hz samples. A stopped clock
    // keeps the original eight-phase sequence for captures and pause screens.
    fn cadence(&self, old: &Self, response: f32) -> f32 {
        let dt = self.time - old.time;
        if dt <= 0. || response == 0. {
            return 1.;
        }
        let frames = (dt * 60.).clamp(0.25, 4.);
        1. + response * (frames - 1.)
    }

    // Cloud UVs are projected onto the current wind basis. Map that basis
    // into the previous one and account for BOTH velocities in speed*time.
    // The existing shader multiplies the effective seconds by the current
    // speed and each deck's parallax term. No new texture or uniform is needed.
    fn wind_step(&self, old: &Self, response: f32) -> Option<(f32, f32)> {
        let dt = self.time - old.time;
        if self.wind == old.wind {
            return Some((dt, 0.));
        }
        if response <= 0. || !self.wind.iter().chain(&old.wind).all(|x| x.is_finite()) {
            return None;
        }
        let wind = |f: &Frame| CloudWeather::from_weather(f.wind[0], f.wind[1]);
        let (a, b) = (wind(old), wind(self));
        let (u, v) = (glam::Vec2::from(a.wind_dir), glam::Vec2::from(b.wind_dir));
        let yaw = u.perp_dot(v).atan2(u.dot(v));
        // Use the time difference directly when speeds coincide. Subtracting
        // two large products loses subframe drift late in a session.
        let seconds = dt + old.time * ((b.wind_speed - a.wind_speed) / b.wind_speed);
        let metres = seconds * b.wind_speed * self.settings.speed_scale;
        (yaw.abs() <= 2.5_f32.to_radians() && metres.abs() <= 24.).then_some((seconds, yaw))
    }

    fn camera_is_moving(&self, old: &Self, step: f32) -> bool {
        // The chord for a 0.1-degree change avoids relying on dot products near 1.
        let angular_threshold = 2. * 0.05_f32.to_radians().sin() * step;
        self.camera.position.distance_squared(old.camera.position) >= (0.02 * step).powi(2)
            || self.forward().distance_squared(old.forward()) >= angular_threshold.powi(2)
            || self
                .camera
                .up
                .normalize_or_zero()
                .distance_squared(old.camera.up.normalize_or_zero())
                >= angular_threshold.powi(2)
            || (self.camera.fov_y_deg - old.camera.fov_y_deg).abs() >= 0.1 * step
    }

    fn follows(&self, old: &Self) -> bool {
        self.index == old.index + 1
            && self.kind == old.kind
            && self.settings == old.settings
            && self.controls == old.controls
            && (0.0..=0.25).contains(&(self.time - old.time))
            && self.camera.position.distance(old.camera.position) < 24.
            && (self.camera.fov_y_deg - old.camera.fov_y_deg).abs() < 5.
            && self.forward().dot(old.forward()) > 0.9
    }
}

#[derive(Default)]
struct CameraRecovery {
    remaining: f32,
    // Preserve pixel centres even after the ramp, until the next cut.
    moved: bool,
}

impl CameraRecovery {
    fn history_weight(&mut self, now: &Frame, prev: Option<&Frame>, rejection: f32, step: f32) -> f32 {
        let Some(prev) = prev else {
            *self = Self::default();
            return 0.;
        };
        if rejection <= 0. {
            *self = Self::default();
            return HISTORY_WEIGHT;
        }
        let weight = if now.camera_is_moving(prev, step) {
            self.moved = true;
            self.remaining = f32::from(RECOVERY_FRAMES);
            HISTORY_WEIGHT
        } else if self.remaining > 0. {
            self.remaining = (self.remaining - step).max(0.);
            let progress = 1. - self.confidence_floor();
            let residual = 1. - progress * progress * (3. - 2. * progress);
            HISTORY_WEIGHT - (HISTORY_WEIGHT - STOP_HISTORY_WEIGHT) * residual * rejection
        } else {
            HISTORY_WEIGHT
        };
        // At high refresh two short samples must not age history as much as
        // two full intervals. A stall must never amplify a single noisy phase.
        if step < 1. { weight.powf(step) } else { weight }
    }

    // A long first interval skips part of the recovery ramp. Restore the
    // confidence of that missing phase without extending the recovery clock.
    // Only the first stopped sample qualifies. Wind rejection and the shader's
    // disocclusion checks still apply to the reprojected coordinates.
    fn sample(&mut self, now: &Frame, prev: Option<&Frame>, rejection: f32, step: f32,
              stability: f32) -> (f32, f32) {
        let moving = self.remaining == f32::from(RECOVERY_FRAMES);
        let weight = self.history_weight(now, prev, rejection, step);
        let floor = self.confidence_floor();
        if moving && self.remaining > 0. && self.remaining < f32::from(RECOVERY_FRAMES) {
            // Leave ordinary 60 Hz clock jitter alone. At 30 Hz retain the
            // usual stable-frame weight, never more.
            let strength = ((step - 1.1) / 0.9).clamp(0., 1.) * stability.clamp(0., 1.);
            return (
                weight + (HISTORY_WEIGHT - weight) * strength,
                floor + (1. - floor) * strength,
            );
        }
        (weight, floor)
    }

    fn confidence_floor(&self) -> f32 {
        if self.remaining >= f32::from(RECOVERY_FRAMES) {
            return 0.; // moving
        }
        (self.remaining / f32::from(RECOVERY_FRAMES - 1)).min(1.)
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
    recovery: CameraRecovery,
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
        let usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING;
        #[cfg(test)]
        let usage = usage | TextureUsage::COPY_SRC;
        let target = || {
            device.create_texture(&TextureDesc::new(
                "cloud-history",
                size.0.div_ceil(2),
                size.1.div_ceil(2),
                Format::Rgba16Float,
                usage,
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
            recovery: CameraRecovery::default(),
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
        let rejection = controls.cloud_rejection.clamp(0., 1.);
        let response = rejection * controls.cloud_time_response.clamp(0., 1.);
        let previous = h.last.as_ref().filter(|prev| now.follows(prev))
            .and_then(|prev| now.wind_step(prev, response).map(|wind| (prev, wind)));
        let prev = previous.map(|(prev, _)| prev);
        let step = prev.map_or(1., |prev| now.cadence(prev, response));
        let (weight, floor) = h.recovery.sample(
            &now, prev, rejection, step, controls.cloud_stop_stability,
        );
        data[16] = weight * controls.cloud_temporal.clamp(0., 1.);
        if let Some((prev, (seconds, yaw))) = previous {
            let aspect = size.0 as f32 / size.1.max(1) as f32;
            let mut project = prev.camera.view_proj(aspect);
            if now.wind != prev.wind {
                project *= Mat4::from_rotation_y(yaw);
                data[16] *= response * CHANGING_WIND_RETENTION;
            }
            data[..16].copy_from_slice(&project.to_cols_array());
            data[17] = seconds;
            data[23] = rejection * floor;
            // A frozen view must keep accumulating across all eight march
            // phases, even if inverse projection has a small round-off error.
            if now.has_motion(prev) || now.wind != prev.wind {
                data[21] = rejection;
            } else if h.recovery.moved {
                data[22] = rejection;
            }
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

    fn frame(index: u64) -> Frame {
        Frame {
            camera: crate::Camera::look_at(Vec3::ZERO, Vec3::Z, 65.),
            time: 1.,
            index,
            kind: crate::clouds::CloudProfileKind::Clear,
            settings: CloudSettings::default(),
            controls: [0.; 5],
            wind: [0.; 2],
        }
    }

    #[test]
    fn long_first_stop_preserves_recovery_duration_and_respects_cuts() {
        let a = frame(0);
        let mut b = frame(1);
        b.camera.position.x = 1.;
        b.camera.target.x = 1.;
        let mut recovery = CameraRecovery::default();
        let prime = |r: &mut CameraRecovery| r.sample(&b, Some(&a), 1., 2., 1.);
        assert_eq!(prime(&mut recovery), (HISTORY_WEIGHT, 0.));
        let stopped = recovery.sample(&b, Some(&b), 1., 2., 1.);
        assert_eq!(stopped, (HISTORY_WEIGHT, 1.));
        assert_eq!(recovery.remaining, 6.);
        let second = recovery.sample(&b, Some(&b), 1., 2., 1.);
        assert!(second.1 < 1.);
        for _ in 0..2 {
            recovery.sample(&b, Some(&b), 1., 2., 1.);
        }
        assert_eq!(recovery.remaining, 0.);
        prime(&mut recovery);
        assert_eq!(recovery.sample(&b, None, 1., 2., 1.), (0., 0.));
        for step in [0.5, 1., 1.05, 2., 4.] {
            prime(&mut recovery);
            let off = recovery.sample(&b, Some(&b), 1., step, 0.);
            prime(&mut recovery);
            let on = recovery.sample(&b, Some(&b), 1., step, 1.);
            if step <= 1.1 {
                assert_eq!(off, on);
            } else {
                assert!(on.0 > off.0 && on.1 > off.1);
            }
        }
    }

    #[test]
    fn cloud_time_response_handles_variable_frame_rates_and_pause() {
        let start = frame(0);
        let mut next = frame(1);
        assert_eq!(next.cadence(&start, 1.), 1.);
        next.time += 1. / 120.;
        let half = next.cadence(&start, 1.);
        assert!((half - 0.5).abs() < 1e-5);
        assert_eq!(next.cadence(&start, 0.), 1.);
        let mut recovery = CameraRecovery::default();
        let short = recovery.history_weight(&next, Some(&start), 1., half);
        assert!((short * short - HISTORY_WEIGHT).abs() < 1e-5);
        next.camera.position.x = 0.014;
        next.camera.target.x = 0.014;
        assert!(next.camera_is_moving(&start, half));
        assert!(!next.camera_is_moving(&start, 1.));
        for steps in [vec![0.5; 16], vec![1.; 8], vec![2.; 4], vec![0.5, 2., 1., 0.5, 2., 2.]] {
            let mut r = CameraRecovery::default();
            r.history_weight(&next, Some(&start), 1., half);
            for step in steps {
                assert!(r.remaining > 0.);
                let weight = r.history_weight(&next, Some(&next), 1., step);
                assert!((0.779..=1.).contains(&weight));
            }
            assert_eq!(r.remaining, 0.);
            assert_eq!(r.confidence_floor(), 0.);
        }
    }

    #[test]
    fn cloud_wind_step_preserves_layer_coordinates_when_heading_wraps() {
        let mut old = frame(1);
        old.wind = [10., 359.];
        let mut now = frame(2);
        now.time += 1. / 30.;
        now.wind = [13., 1.];
        assert!(now.wind_step(&old, 0.).is_none());
        let (dt, yaw) = now.wind_step(&old, 1.).unwrap();
        assert!((yaw.to_degrees() - 2.).abs() < 0.001);
        let drift = |f: &Frame| {
            let w = CloudWeather::from_weather(f.wind[0], f.wind[1]);
            Vec3::new(w.wind_dir[0], 0., w.wind_dir[1]) * w.wind_speed
        };
        let rotate = Mat4::from_rotation_y(yaw);
        for layer in [0.25, 1., 1.8] {
            let point = Vec3::new(120., 940., 85.);
            let old_point = rotate.transform_point3(point - drift(&now) * (dt * layer));
            let expected = rotate.transform_point3(point - drift(&now) * (now.time * layer))
                + drift(&old) * (old.time * layer);
            assert!(old_point.distance(expected) < 0.0001);
        }
        now.wind[1] = 45.;
        assert!(now.wind_step(&old, 1.).is_none());
        now.wind[1] = 1.;
        now.time += 300.;
        old.time += 300.;
        assert!(now.wind_step(&old, 1.).is_none());
    }

    #[test]
    fn history_rejects_cuts_skips_and_clock_resets() {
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

        let mut next = frame(4);
        assert!(!next.has_motion(&old));
        next.time += 0.125;
        assert!(next.follows(&old) && next.has_motion(&old));
        next.wind = [10., 90.];
        assert!(next.wind_step(&old, 1.).is_none());
        let mut frozen = frame(3);
        frozen.settings.speed_scale = 0.;
        let mut next = frame(4);
        next.settings = frozen.settings;
        next.time += 0.125;
        assert!(next.follows(&frozen) && !next.has_motion(&frozen));
        next.camera.position.x = 2.;
        next.camera.target.x = 2.;
        assert!(next.follows(&frozen) && next.has_motion(&frozen));
        next.camera.position.x = 24.;
        next.camera.target.x = 24.;
        assert!(!next.follows(&frozen));
    }

    #[test]
    fn camera_stop_history_weight_recovers_over_eight_frames() {
        let before = frame(3);
        let mut moving = frame(4);
        moving.camera.target.x = 0.035;
        let mut recovery = CameraRecovery::default();
        assert_eq!(
            recovery.history_weight(&moving, Some(&before), 1., 1.),
            HISTORY_WEIGHT
        );

        let mut old = moving;
        let mut last_weight = 0.;
        for offset in 0..=u64::from(RECOVERY_FRAMES) {
            let mut stopped = frame(5 + offset);
            stopped.camera = old.camera;
            assert!(stopped.follows(&old) && !stopped.has_motion(&old));
            let weight = recovery.history_weight(&stopped, Some(&old), 1., 1.);
            assert!((last_weight..=HISTORY_WEIGHT).contains(&weight));
            if offset == 0 {
                assert!((weight - STOP_HISTORY_WEIGHT).abs() < 1e-6);
            } else {
                assert!(weight - last_weight <= 0.014);
            }
            // Catch a large first-frame step even if the configured weight changes.
            assert!(1. - weight <= 0.225);
            if offset >= u64::from(RECOVERY_FRAMES - 1) {
                assert_eq!(weight, HISTORY_WEIGHT);
            }
            last_weight = weight;
            old = stopped;
        }
    }

    #[test]
    fn camera_recovery_respects_rejection_strength_and_history_breaks() {
        let before = frame(0);
        let mut moving = frame(1);
        moving.camera.position.x = 1.;
        moving.camera.target.x = 1.;
        let mut stopped = frame(2);
        stopped.camera = moving.camera;
        for rejection in [0., 0.5, 1.] {
            let mut recovery = CameraRecovery::default();
            assert_eq!(
                recovery.history_weight(&moving, Some(&before), rejection, 1.),
                HISTORY_WEIGHT
            );
            let expected = HISTORY_WEIGHT * (1. - rejection) + STOP_HISTORY_WEIGHT * rejection;
            let actual = recovery.history_weight(&stopped, Some(&moving), rejection, 1.);
            assert!((actual - expected).abs() < 1e-6);
        }

        let mut recovery = CameraRecovery::default();
        recovery.history_weight(&moving, Some(&before), 1., 1.);
        let cut = frame(4);
        let previous = Some(&moving).filter(|prev| cut.follows(prev));
        assert!(recovery.moved);
        assert_eq!(recovery.history_weight(&cut, previous, 1., 1.), 0.);
        assert!(!recovery.moved);
        assert_eq!(
            recovery.history_weight(&frame(5), Some(&cut), 1., 1.),
            HISTORY_WEIGHT
        );
    }

    #[test]
    fn pause_wind_and_camera_jitter_do_not_arm_recovery() {
        let before = frame(0);
        let paused = frame(1);
        let mut wind = frame(2);
        wind.time += 0.125;
        let mut jitter = frame(3);
        jitter.time = wind.time;
        jitter.camera.position.x = 0.001;
        jitter.camera.target.x = 0.001 + 0.0001;
        let mut stopped = frame(4);
        stopped.time = jitter.time;
        stopped.camera = jitter.camera;
        let mut recovery = CameraRecovery::default();
        for (now, prev) in [
            (&paused, &before),
            (&wind, &paused),
            (&jitter, &wind),
            (&stopped, &jitter),
        ] {
            assert!(now.follows(prev));
            assert_eq!(recovery.history_weight(now, Some(prev), 1., 1.), HISTORY_WEIGHT);
        }
    }

    #[test]
    fn cloud_history_reduces_flicker_during_a_gust_at_mixed_frame_rates() {
        use crate::clouds::{CloudProfileKind, CloudProfiles};
        use crate::renderer::tests::{decode_f16_rgba_to_u8, gpu_test_lock, test_device};

        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(
            device.clone(),
            RendererConfig {
                width: 257,
                height: 145,
                surface_format: None,
                hdr: true,
            },
        )
        .unwrap();
        r.set_sky(SkySettings::default());
        r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_CLOUD_VOLUME, 60);
        r.set_clouds(
            CloudSettings { quality: CloudQuality::High, ..Default::default() },
            CloudProfiles::by_kind(CloudProfileKind::Mixed),
        );
        let mut sequence = |response| {
            let mut controls = r.sky_clock.controls;
            controls.cloud_structure = 1.;
            controls.cloud_scatter = 1.;
            controls.cloud_temporal = 1.;
            controls.cloud_rejection = 1.;
            controls.cloud_time_response = response;
            r.set_sky_controls(controls);
            if let Some(h) = &mut r.cloud_history {
                h.last = None;
            }
            let mut time = 0_f32;
            let mut previous = Vec::new();
            let mut total = 0_u64;
            // Two complete jitter cycles keep both trials on identical phases.
            for frame in 0..16 {
                let x = time.min(0.1) * 100.;
                let eye = Vec3::new(x, 100., 0.);
                r.views_mut()[0].camera = crate::Camera::look_at(
                    eye, eye + Vec3::new(x * 0.01, 0.6, 1.), 16.,
                );
                r.set_time(1. + time);
                r.set_rain(RainSettings {
                    wind_velocity: 8. + 12. * time,
                    wind_direction: (359.7 + 2. * time).rem_euclid(360.),
                    ..Default::default()
                });
                r.frame(None).unwrap();
                device.poll(frame >= 7);
                if frame >= 7 {
                    let h = r.cloud_history.as_ref().unwrap();
                    let data = device.read_texture(h.targets[h.write].texture()).unwrap();
                    let now = decode_f16_rgba_to_u8(
                        &data.data, h.size.0.div_ceil(2), h.size.1.div_ceil(2),
                    );
                    total += now.iter().zip(&previous)
                        .map(|(x, y)| u64::from(x.abs_diff(*y))).sum::<u64>();
                    previous = now;
                }
                time += 1. / [120., 30., 120., 60.][frame % 4];
            }
            total
        };
        let before = sequence(0.);
        let after = sequence(1.);
        eprintln!("cloud gust RGBA change over eight intervals {before} -> {after}");
        assert!(after > 0 && after < before, "gust change {before} -> {after}");
    }

    #[test]
    fn cloud_history_rejects_trails_in_camera_and_wind_motion() {
        use crate::clouds::{CloudProfileKind, CloudProfiles};
        use crate::renderer::tests::{decode_f16_rgba_to_u8, gpu_test_lock, test_device};

        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(
            device.clone(),
            RendererConfig {
                width: 257,
                height: 145,
                surface_format: None,
                hdr: true,
            },
        )
        .unwrap();
        r.set_sky(SkySettings::default());
        r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_CLOUD_VOLUME, 60);
        r.set_rain(RainSettings {
            wind_velocity: 20.,
            ..Default::default()
        });
        r.set_clouds(
            CloudSettings {
                speed_scale: 20.,
                quality: CloudQuality::High,
                ..Default::default()
            },
            CloudProfiles::by_kind(CloudProfileKind::Mixed),
        );
        let camera = |x, yaw| {
            let eye = Vec3::new(x, 100., 0.);
            crate::Camera::look_at(eye, eye + Vec3::new(yaw, 0.6, 1.), 16.)
        };
        let mut last_moving = Vec::new();
        let mut sample = |pose, time, rejection: Option<f32>, altitude, stop: bool| {
            let mut controls = r.sky_clock.controls;
            controls.cloud_structure = 1.;
            controls.cloud_scatter = 1.;
            controls.cloud_temporal = 1.;
            controls.cloud_rejection = if stop {
                1.
            } else {
                rejection.unwrap_or_default()
            };
            r.set_sky_controls(controls);
            r.cloud_profile.layers.last_mut().unwrap().altitude = 1500.;
            r.views_mut()[0].camera = camera(0., 0.);
            r.set_time(1.);
            if let Some(h) = &mut r.cloud_history {
                h.last = None;
            }
            // Repeat exactly eight frames per trial to match the jitter cycle.
            let warmup_frames = if stop { 6 } else { 7 };
            for _ in 0..warmup_frames {
                r.frame(None).unwrap();
                device.poll(false);
            }
            r.views_mut()[0].camera = pose;
            r.set_time(time);
            r.cloud_profile.layers.last_mut().unwrap().altitude = altitude;
            if stop {
                r.frame(None).unwrap();
                device.poll(false);
                if rejection == Some(1.) {
                    device.poll(true);
                    let h = r.cloud_history.as_ref().unwrap();
                    let data = device.read_texture(h.targets[h.write].texture()).unwrap();
                    last_moving = decode_f16_rgba_to_u8(
                        &data.data, h.size.0.div_ceil(2), h.size.1.div_ceil(2),
                    );
                }
                controls.cloud_rejection = rejection.unwrap_or_default();
                r.set_sky_controls(controls);
            }
            if rejection.is_none() {
                // Reference the same half-resolution march with no prior sample.
                r.cloud_history.as_mut().unwrap().last = None;
            }
            r.frame(None).unwrap();
            device.poll(true);
            let h = r.cloud_history.as_ref().unwrap();
            let data = device.read_texture(h.targets[h.write].texture()).unwrap();
            decode_f16_rgba_to_u8(&data.data, h.size.0.div_ceil(2), h.size.1.div_ceil(2))
        };
        let fixed = camera(0., 0.);
        assert!(
            sample(fixed, 1., Some(0.), 1500., false)
                == sample(fixed, 1., Some(1.), 1500., false)
        );
        let difference = |a: &[u8], b: &[u8]| -> u64 {
            a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum()
        };
        for (case, pose, time) in [
            ("pan", camera(0., 0.035), 1.),
            ("strafe", camera(16., 0.), 1.),
            ("wind", fixed, 1.2),
        ] {
            let fresh = sample(pose, time, None, 1500., false);
            let legacy = sample(pose, time, Some(0.), 1500., false);
            let corrected = sample(pose, time, Some(1.), 1500., false);
            let before = difference(&legacy, &fresh);
            let after = difference(&corrected, &fresh);
            eprintln!("cloud history {case} residual {before} -> {after}");
            assert!(after > 0 && after < before, "{case} residual {before} -> {after}");
            if case == "strafe" {
                // Convection replaces the authored altitude before marching.
                // Changing only that obsolete plane must no longer move samples.
                let old_delta = difference(&legacy, &sample(pose, time, Some(0.), 750., false));
                let new_delta = difference(&corrected, &sample(pose, time, Some(1.), 750., false));
                assert!(old_delta > 0 && new_delta * 100 < old_delta);
            }
        }

        // All trials use the same moving frame before sampling the first stop frame.
        let pose = camera(0., 0.035);
        let fresh = sample(pose, 1., None, 1500., true);
        let legacy = sample(pose, 1., Some(0.), 1500., true);
        let corrected = sample(pose, 1., Some(1.), 1500., true);
        let rgb_difference = |a: &[u8], b: &[u8]| -> u64 {
            a.chunks_exact(4)
                .zip(b.chunks_exact(4))
                .map(|(x, y)| difference(&x[..3], &y[..3]))
                .sum()
        };
        // Measure the discontinuity from the final moving frame. A single
        // unfiltered jitter phase is a bound on the jump, not the desired
        // output of temporal integration on a stationary camera.
        assert_eq!(last_moving.len(), corrected.len());
        let jump = rgb_difference(&last_moving, &corrected);
        let unfiltered = rgb_difference(&last_moving, &fresh);
        let previous = rgb_difference(&last_moving, &legacy);
        eprintln!("cloud history stop RGB jump {previous} -> {jump} of {unfiltered}");
        assert!(jump > 0 && jump < previous && 5 * jump < 2 * unfiltered);
    }
}
