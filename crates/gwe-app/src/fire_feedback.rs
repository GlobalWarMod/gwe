use gwe_render::{Camera, RenderView, ViewId};

use crate::weapon_app::WeaponVisualFrame;

const MAX_PITCH: f32 = 0.85;
const ATTACK_MS: f32 = 16.0;
const CAPACITY: usize = 16;

pub(crate) fn strength(vars: &gwe_core::SharedCVars) -> f32 {
    let vars = crate::cvars_app::lock(vars);
    if vars.get_bool("accessibility_reduced_motion").unwrap_or(false) {
        0.0
    } else {
        vars.get_i32("camera_shot_shake").unwrap_or(70) as f32 * 0.01
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ShotClass {
    #[default]
    Unknown,
    Pistol,
    LargePistol,
    LightRifle,
    IntermediateRifle,
    HeavyIntermediate,
    FullPowerRifle,
    Shotgun,
    HeavyRifle,
    Bmg,
}

impl ShotClass {
    pub(crate) fn from_ammo(ammo: &[String]) -> Self {
        fn classify(section: &str) -> Option<ShotClass> {
            let code = section.strip_prefix("ammo_")?.split('_').next()?;
            Some(match code {
                "9x18" | "9x19" | "5.7x28" | "9x21" => ShotClass::Pistol,
                "11.43x23" => ShotClass::LargePistol,
                "5.45x39" | "5.56x45" => ShotClass::LightRifle,
                "7.62x39" | "9x39" | "6.8x43" | "7.92x33" => ShotClass::IntermediateRifle,
                "12.7x55" => ShotClass::HeavyIntermediate,
                "7.62x54" | "7.62x51" | "pkm" => ShotClass::FullPowerRifle,
                "12x70" | "12x76" => ShotClass::Shotgun,
                "12.7x108" => ShotClass::HeavyRifle,
                "12.7x99" | "50bmg" => ShotClass::Bmg,
                _ => return None,
            })
        }
        let Some(class) = ammo.first().and_then(|section| classify(section)) else {
            return Self::Unknown;
        };
        if ammo.iter().all(|section| classify(section) == Some(class)) {
            class
        } else {
            Self::Unknown
        }
    }

    pub(crate) const fn camera_profile(self) -> Profile {
        match self {
            Self::Unknown => Profile::new(0.0, 0.0),
            Self::Pistol => Profile::new(0.04, 65.0),
            Self::LargePistol => Profile::new(0.08, 75.0),
            Self::LightRifle => Profile::new(0.19, 90.0),
            Self::IntermediateRifle => Profile::new(0.25, 100.0),
            Self::HeavyIntermediate => Profile::new(0.45, 135.0),
            Self::FullPowerRifle => Profile::new(0.34, 120.0),
            Self::Shotgun => Profile::new(0.43, 135.0),
            Self::HeavyRifle => Profile::new(0.60, 150.0),
            Self::Bmg => Profile::new(0.75, 170.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Profile {
    peak_deg: f32,
    duration_ms: f32,
}

impl Profile {
    const fn new(peak_deg: f32, duration_ms: f32) -> Self {
        Self { peak_deg, duration_ms }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (peak, duration) = text.split_once(',')?;
        let peak = peak.trim().parse::<f32>().ok()?;
        let duration = duration.trim().parse::<f32>().ok()?;
        ((0.0..=MAX_PITCH).contains(&peak) && (20.0..=200.0).contains(&duration))
            .then_some(Self::new(peak, duration))
    }

    fn sample(self, age_ms: f32) -> f32 {
        if age_ms >= self.duration_ms {
            return 0.0;
        }
        if age_ms < ATTACK_MS {
            return self.peak_deg * age_ms / ATTACK_MS;
        }
        let remaining = (self.duration_ms - age_ms) / (self.duration_ms - ATTACK_MS);
        self.peak_deg * remaining * remaining
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Shot {
    bullet: u64,
    tick: u64,
    serial: u64,
    profile: Profile,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ShotWindow {
    shots: [Shot; CAPACITY],
    next: usize,
    latest: u64,
    pub overwritten: u64,
}

impl ShotWindow {
    pub(crate) fn clear(&mut self) {
        self.shots.fill(Shot::default());
        self.next = 0;
    }

    pub(crate) fn push(&mut self, bullet: u64, tick: u64, profile: Profile, tick_seconds: f32) {
        if self.shots.iter().any(|shot| shot.serial != 0 && shot.bullet == bullet) {
            return;
        }
        let previous = self.shots[self.next];
        if previous.serial != 0
            && tick.saturating_sub(previous.tick) as f32 * tick_seconds * 1000.0 < previous.profile.duration_ms
        {
            self.overwritten += 1;
        }
        self.latest += 1;
        self.shots[self.next] = Shot { bullet, tick, serial: self.latest, profile };
        self.next = (self.next + 1) % CAPACITY;
    }
}

#[derive(Default)]
pub(crate) struct Feedback {
    identity: Option<(u64, u64, Option<u64>)>,
    last_clock: (u64, f32),
    cut: u64,
}

impl Feedback {
    fn sample(&mut self, frame: Option<WeaponVisualFrame>, world: u64, strength: f32) -> f32 {
        let Some(frame) = frame else {
            // A transient gap in visual snapshots must not replay a shot
            // already consumed while controls were blocked.
            return 0.0;
        };
        let identity = (world, frame.epoch, frame.instance);
        let clock = (frame.tick, frame.fraction);
        if self.identity != Some(identity) {
            self.identity = Some(identity);
            self.last_clock = clock;
            self.cut = 0;
        } else if clock < self.last_clock {
            return 0.0;
        }
        self.last_clock = clock;
        let window = frame.shots;
        if !strength.is_finite() || strength <= 0.0 {
            self.cut = window.latest;
            return 0.0;
        }
        window.shots[window.next..]
            .iter()
            .chain(&window.shots[..window.next])
            .filter(|s| s.serial > self.cut)
            .filter_map(|s| frame.seconds_since(s.tick).map(|age| s.profile.sample(age * 1000.0)))
            .sum::<f32>()
            .min(MAX_PITCH) * strength
    }

    /// Apply to Primary before view culling. Returns the untouched camera and
    /// normalized screen displacement of the original look direction.
    pub(crate) fn apply(
        &mut self,
        views: &mut [RenderView],
        viewport: (u32, u32),
        frame: Option<WeaponVisualFrame>,
        world: u64,
        strength: f32,
    ) -> (Option<Camera>, [f32; 2]) {
        let pitch = self.sample(frame, world, strength);
        if pitch <= 0.0 {
            return (None, [0.0; 2]);
        }
        let Some(primary) = primary_mut(views) else {
            return (None, [0.0; 2]);
        };
        let base = *primary;
        let forward = base.target - base.position;
        let right = forward.cross(base.up).normalize_or_zero();
        if right == glam::Vec3::ZERO {
            return (None, [0.0; 2]);
        }
        let kick = glam::Quat::from_axis_angle(right, pitch.to_radians());
        primary.target = base.position + kick * forward;
        primary.up = kick * base.up;
        let aspect = viewport.0.max(1) as f32 / viewport.1.max(1) as f32;
        let projected = primary.view_proj(aspect) * base.target.extend(1.0);
        let offset = [projected.x / projected.w * 0.5, -projected.y / projected.w * 0.5];
        (Some(base), offset)
    }
}

pub(crate) fn primary_mut(views: &mut [RenderView]) -> Option<&mut Camera> {
    views.iter_mut().find(|view| view.id == ViewId::PRIMARY).map(|view| &mut view.camera)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> WeaponVisualFrame {
        WeaponVisualFrame { tick_seconds: 1.0 / 60.0, ..Default::default() }
    }

    #[test]
    fn ammo_must_resolve_to_one_known_family() {
        let ammo = |sections: &[&str]| ShotClass::from_ammo(&sections.iter().map(|s| s.to_string()).collect::<Vec<_>>()).camera_profile();
        assert_eq!(ammo(&["ammo_5.56x45_ss190", "ammo_5.56x45_ap"]), Profile::new(0.19, 90.0));
        assert_eq!(ammo(&["ammo_12x70_buck", "ammo_12x76_zhekan"]), Profile::new(0.43, 135.0));
        assert_eq!(ammo(&["ammo_12.7x99_fmj"]), Profile::new(0.75, 170.0));
        assert_eq!(ammo(&["ammo_12.7x108", "ammo_12.7x99"]), Profile::default());
        assert_eq!(ammo(&["ammo_9x18", "unmapped"]), Profile::default());
        assert_eq!(Profile::parse("NaN, 100"), None);
        assert_eq!(Profile::parse("0.8, 201"), None);
        assert_eq!(Profile::parse("0.8, 115"), Some(Profile::new(0.8, 115.0)));
    }

    #[test]
    fn snapshots_are_sampled_at_the_same_age_and_blocking_consumes_old_shots() {
        let mut frame = frame();
        let mut feedback = Feedback::default();
        frame.shots.push(1, 1, Profile::new(0.6, 150.0), frame.tick_seconds);
        for fps in [30, 60, 120, 240] {
            let mut cursor = Feedback::default();
            for index in 0..=fps / 30 {
                let t = index as f32 * 60.0 / fps as f32;
                frame.tick = 1 + t as u64;
                frame.fraction = t.fract();
                let pitch = cursor.sample(Some(frame), 1, 1.0);
                if index == fps / 30 {
                    let expected = Profile::new(0.6, 150.0).sample(2000.0 / 60.0);
                    assert!((pitch - expected).abs() < 1e-6);
                    assert_eq!(pitch, cursor.sample(Some(frame), 1, 1.0));
                }
            }
        }
        assert!(feedback.sample(Some(frame), 1, 1.0) > 0.0);
        let mut stale = frame;
        stale.tick -= 1;
        assert_eq!(feedback.sample(Some(stale), 1, 1.0), 0.0);
        assert_eq!(feedback.sample(Some(frame), 1, 0.0), 0.0);
        assert_eq!(feedback.sample(None, 1, 1.0), 0.0);
        assert_eq!(feedback.sample(Some(frame), 1, 1.0), 0.0);
        frame.shots.push(2, 3, Profile::new(0.6, 150.0), frame.tick_seconds);
        frame.tick = 4;
        assert!(feedback.sample(Some(frame), 1, 1.0) > 0.0);
        frame.tick = 100;
        assert_eq!(feedback.sample(Some(frame), 1, 1.0), 0.0);
    }

    #[test]
    fn kick_preserves_aim_projection_and_secondary_views() {
        for size in [(1280, 720), (3440, 1440), (3840, 2160)] {
            let mut views = gwe_render::default_views(size);
            let original = *primary_mut(&mut views).unwrap();
            let secondary: Vec<_> = views.iter().filter(|v| v.id != ViewId::PRIMARY)
                .map(|v| v.camera.target).collect();
            let mut frame = frame();
            frame.tick = 2;
            frame.shots.push(1, 1, Profile::new(0.75, 170.), frame.tick_seconds);
            let (restore, offset) = Feedback::default().apply(&mut views, size, Some(frame), 1, 1.);
            assert_eq!(restore.unwrap().target, original.target);
            assert!(offset[1] > 0.);
            let camera = primary_mut(&mut views).unwrap();
            let ray = (original.target - original.position).normalize();
            for distance in [1., 10., 100.] {
                let p = camera.view_proj(size.0 as f32 / size.1 as f32)
                    * (original.position + distance * ray).extend(1.);
                let error_x = (p.x / p.w * 0.5 - offset[0]).abs() * size.0 as f32;
                let error_y = (-p.y / p.w * 0.5 - offset[1]).abs() * size.1 as f32;
                assert!(error_x < 0.1 && error_y < 0.1, "{size:?} {error_x} {error_y}");
            }
            assert!(views.iter().filter(|v| v.id != ViewId::PRIMARY)
                .map(|v| v.camera.target).eq(secondary));
        }
    }

    #[test]
    fn burst_is_bounded_even_when_the_window_overflows() {
        let mut frame = frame();
        frame.tick = 2;
        for bullet in 0..21 {
            frame.shots.push(bullet, 1, Profile::new(0.75, 170.0), frame.tick_seconds);
        }
        assert_eq!(frame.shots.overwritten, 5);
        assert_eq!(Feedback::default().sample(Some(frame), 1, 1.0), MAX_PITCH);
    }
}
