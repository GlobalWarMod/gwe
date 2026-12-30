//! Timed weather effects. The normal weather machine is suspended while a
//! clip owns the sky. Keep only the two surrounding DDS keys on the GPU.
use super::{math, WeatherRuntime, WeatherRuntimeCvars};
use gwe_render::{Renderer, Weather};
use std::path::Path;

pub(crate) fn authored_sky(w: &Weather) -> bool {
    w.name.eq_ignore_ascii_case("weather_surge")
        || w.name.eq_ignore_ascii_case("weather_surge.ltx")
        || w.sky_texture.contains("_vibros_")
        || w.sky_texture.contains("af3_blowout")
}

#[derive(Default)]
pub(super) struct Playback {
    requested: String,
    keys: Vec<(u32, Weather)>,
    start: f32,
    active: bool,
    generation: u64,
}

fn seconds(label: &str) -> Option<u32> {
    let mut parts = label.split(':');
    let h = parts.next()?.parse::<u32>().ok()?;
    let m = parts.next()?.parse::<u32>().ok()?;
    let s = parts.next()?.parse::<u32>().ok()?;
    (h <= 24 && m < 60 && s < 60 && parts.next().is_none()).then(|| h * 3600 + m * 60 + s)
}

fn parse(name: &str, text: &str, track: Option<&str>) -> Option<Vec<(u32, Weather)>> {
    let mut sections: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.split(';').next()?.trim();
        if let Some(header) = line.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            sections.push((header.trim(), Vec::new()));
        } else if let (Some((_, fields)), Some((key, val))) =
            (sections.last_mut(), line.split_once('='))
        {
            fields.push((key.trim(), val.trim()));
        }
    }
    // SoC maps times to named sections. Later games put times on the
    // weather sections themselves. Never treat the hour as a phase index.
    let mut refs: Vec<_> = if let Some((_, fields)) = sections.iter().find(|(section, fields)| {
        track.map_or(true, |v| v.eq_ignore_ascii_case(section))
            && fields.iter().any(|(key, _)| seconds(key).is_some())
    }) {
        fields
            .iter()
            .filter_map(|(k, v)| Some((seconds(k)?, *v)))
            .collect()
    } else if track.is_none() {
        sections
            .iter()
            .filter_map(|(k, _)| Some((seconds(k)?, *k)))
            .collect()
    } else {
        return None;
    };
    refs.sort_by_key(|v| v.0);
    if refs.len() < 2 || refs.windows(2).any(|p| p[0].0 == p[1].0) {
        return None;
    }
    let mut keys = Vec::with_capacity(refs.len());
    for (time, label) in refs {
        let (_, fields) = sections
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(label))?;
        let mut block = format!("[{label}]\n");
        let (mut heading, mut pitch) = (None, None);
        for &(k, value) in fields {
            let key = k.to_ascii_lowercase();
            let canonical = match key.as_str() {
                "ambient_color" => "ambient",
                "hemisphere_color" => "hemi_color",
                "thunderbolt_collection" => "thunderbolt",
                "thunderbolt_period" => "bolt_period",
                "thunderbolt_duration" => "bolt_duration",
                "sun" => "flares",
                "sun_altitude" => {
                    heading = Some(value);
                    continue;
                }
                "sun_longitude" => {
                    pitch = Some(value);
                    continue;
                }
                "ambient" if !value.contains(',') => continue,
                other => other,
            };
            block.push_str(&format!("{canonical}={value}\n"));
        }
        if let (Some(h), Some(p)) = (heading, pitch) {
            block.push_str(&format!("sun_dir={p},{h}\n"));
        }
        let sample = Weather::parse(name, &block)?;
        if sample.sky_texture.is_empty() {
            return None;
        }
        keys.push((time, sample));
    }
    Some(keys)
}

fn load(root: &str, selection: &str) -> Option<Vec<(u32, Weather)>> {
    let (name, track) = selection
        .split_once(':')
        .map_or((selection, None), |(n, t)| (n, Some(t)));
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return None;
    }
    let base = Path::new(root).join("gamedata/configs");
    for folder in ["environment/weather_effects", "weathers"] {
        if let Ok(bytes) = std::fs::read(base.join(folder).join(format!("{name}.ltx"))) {
            return parse(name, &String::from_utf8_lossy(&bytes), track);
        }
    }
    None
}

impl Playback {
    fn phase(&self, time: f32) -> f32 {
        let Some(((start, _), (end, _))) = self.keys.first().zip(self.keys.last()) else {
            return 0.;
        };
        ((time - self.start - *start as f32) / (end - start).max(1) as f32).clamp(0., 1.)
    }

    fn surge_glow(&self, frame: &Weather, phase: f32) -> f32 {
        if !(frame.name.contains("surge") || frame.name.contains("blowout")) {
            return 0.;
        }
        // The imported blowout tracks have grey fog even at peak. Fade the
        // extra light at both ends without changing the authored sky texture.
        let envelope = 4.0 * phase * (1.0 - phase);
        let red = (frame.fog_color[0] - frame.fog_color[1]).max(0.0);
        envelope * (0.78 + 2.0 * red).min(1.0)
    }

    // Keep nearest-key strings in the public sample, but give the sky pass
    // both adjacent keys and the continuous position between them.
    fn sample(&self, out: &mut Weather, time: f32) -> Option<(usize, f32)> {
        let t = (time - self.start).max(0.0);
        let end = self.keys.partition_point(|(at, _)| *at as f32 <= t);
        let (b, next) = self.keys.get(end)?;
        if end == 0 {
            math::copy_weather_into(out, next);
            return Some((0, 0.));
        }
        let (a, prev) = &self.keys[end - 1];
        let blend = (t - *a as f32) / (*b - *a) as f32;
        math::blend_weather_into(out, prev, next, blend);
        Some((end, blend))
    }
}

impl WeatherRuntime {
    pub(super) fn play_effect(
        &mut self,
        renderer: &mut Renderer,
        opts: &WeatherRuntimeCvars,
        t: f32,
        dt: f32,
        generation: u64,
    ) -> bool {
        let name = &opts.effect;
        let changed = self.effect.requested != *name;
        if changed {
            // Fixed-time headless captures can seek directly from startup.
            self.effect.start = if self.effect.requested.is_empty() {
                0.0
            } else {
                t
            };
            self.effect.requested.clone_from(name);
            self.effect.keys.clear();
            if !name.is_empty() && !name.eq_ignore_ascii_case("off") {
                let hour = if let Some(hour) = self.climate.hour() {
                    hour
                } else if self.cycle_secs > 0.0 {
                    (t / self.cycle_secs * 24.0).rem_euclid(24.0)
                } else {
                    opts.weather_hour as f32
                };
                let clip = if name.eq_ignore_ascii_case("blowout") {
                    if (5.0..22.0).contains(&hour) {
                        "fx_blowout_day"
                    } else {
                        "fx_blowout_night"
                    }
                } else {
                    name
                };
                if let Some(keys) = load(&self.root, clip) {
                    log::info!("weather effect '{name}': {} keys", keys.len());
                    self.effect.keys = keys;
                } else {
                    log::warn!("weather effect '{name}': missing or invalid clip");
                }
            }
        }
        if self.effect.keys.is_empty() && !self.effect.active {
            return false;
        }
        let Some((end, blend)) = self.effect.sample(&mut self.sample, t) else {
            self.effect.keys.clear();
            if self.effect.active {
                self.effect.active = false;
                renderer.set_weather_event(None);
                renderer.set_authored_sky(false);
                self.force_apply = true;
                self.texture_key_valid = false;
                self.profile_class.clear();
                self.last_fx_key.0 = f32::NAN;
                self.sample_valid = false;
                if !self.dynamic_active {
                    self.restore_weather(renderer, opts);
                    if self.renderer_cycle_on {
                        renderer.set_time(t);
                    }
                }
                log::info!("weather effect finished, restored weather");
            }
            return false;
        };
        if !self.effect.active || changed || self.effect.generation != generation {
            self.effect.active = true;
            self.effect.generation = generation;
            self.texture_key_valid = false;
            self.last_fx_key.0 = f32::NAN;
        }
        self.sample_valid = true;
        let frame = std::mem::replace(&mut self.sample, math::empty_weather());
        // The tint follows the authored fog during a surge. Other clips
        // keep their own lighting, including non-surge weather effects.
        let phase = self.effect.phase(t);
        let glow = self.effect.surge_glow(&frame, phase);
        renderer.set_weather_event(Some(glow));
        self.apply_owned(renderer, &frame);
        self.apply_fx(renderer, &frame);
        self.sample = frame;
        // Don't retain a decoded CPU copy of every cube in a long blowout.
        // The renderer requests only new names as the interval advances.
        let pair = [end.saturating_sub(1), end].map(|i| self.effect.keys[i].1.sky_texture.as_str());
        match renderer.set_event_sky_textures(pair, blend, phase, |name| {
            let tex = math::load_sky_texture(&self.root, name);
            if tex.is_none() {
                log::warn!("weather effect: sky texture '{name}' unavailable");
            }
            tex
        }) {
            Ok(true) => self.texture_reloads += 1,
            Ok(false) => {}
            Err(e) => log::warn!("weather effect: sky upload failed: {e}"),
        }
        renderer.set_authored_sky(true);
        self.set_visuals(renderer, &opts.visual, dt);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_tracks_follow_the_explicit_mapping_and_stop_at_the_last_key() {
        let config = "[first]\n00:00:00=b\n00:00:30=a\n[second]\n00:00:00=a\n00:00:20=b\n[a]\nsky_texture=sky_a\nsky_color=0,0,0\n[b]\nsky_texture=sky_b\nsky_color=1,1,1";
        let keys = parse("clip", config, Some("second")).unwrap();
        let clip = Playback {
            keys,
            start: 5.0,
            ..Default::default()
        };
        let mut sample = math::empty_weather();
        assert_eq!(clip.sample(&mut sample, 9.0), Some((1, 0.2)));
        assert_eq!(sample.sky_texture, "sky_a");
        assert!((sample.sky_color[0] - 0.2).abs() < 0.001);
        assert_eq!(clip.sample(&mut sample, 22.0), Some((1, 0.85)));
        assert_eq!(sample.sky_texture, "sky_b");
        assert!(clip.sample(&mut sample, 25.0).is_none());
        assert_eq!(clip.surge_glow(&sample, clip.phase(15.0)), 0.);
        sample.name = "fx_blowout_night".into();
        assert_eq!(clip.surge_glow(&sample, clip.phase(5.0)), 0.);
        assert!(clip.surge_glow(&sample, clip.phase(15.0)) > 0.7);
        assert_eq!(clip.surge_glow(&sample, clip.phase(25.0)), 0.);
        assert!(parse("clip", config, Some("absent")).is_none());
        assert!(parse("clip", &config.replace("00:00:30=a", "00:00:00=a"), None).is_none());
        assert!(load(".", "../clip").is_none());
        assert!(seconds("00:60:00").is_none());
    }

    #[test]
    fn event_pair_changes_only_on_key_boundaries_and_holds_before_the_first_key() {
        let text = "[00:01:00]\nsky_texture=a\nsky_color=1,1,1\n[00:02:00]\nsky_texture=b\nsky_color=1,1,1\n[00:04:00]\nsky_texture=c\nsky_color=1,1,1";
        let clip = Playback {
            keys: parse("weather_surge", text, None).unwrap(),
            start: 10.,
            ..Default::default()
        };
        let mut sample = math::empty_weather();
        assert_eq!(clip.sample(&mut sample, 20.), Some((0, 0.)));
        assert_eq!(clip.phase(20.), 0.);
        assert_eq!(clip.sample(&mut sample, 70.), Some((1, 0.)));
        assert_eq!(clip.sample(&mut sample, 85.), Some((1, 0.25)));
        assert_eq!(sample.sky_texture, "a");
        assert_eq!(clip.sample(&mut sample, 115.), Some((1, 0.75)));
        assert_eq!(sample.sky_texture, "b");
        assert_eq!(clip.sample(&mut sample, 130.), Some((2, 0.)));
        assert_eq!(sample.sky_texture, "b");
        assert_eq!(clip.phase(160.), 0.5);
        assert!(clip.sample(&mut sample, 250.).is_none());
        assert_eq!(clip.phase(260.), 1.);
    }

    #[test]
    fn direct_time_sections_translate_lightning_and_sun_keys() {
        let text = "[00:00:00]\nsky_texture=one\nsky_color=1,1,1\nsun_altitude=292\nsun_longitude=-26\nthunderbolt_collection=collection_surge\nthunderbolt_period=3\nthunderbolt_duration=0.25\n[00:02:30]\nsky_texture=two\nsky_color=0,0,0";
        let keys = parse("fx", text, None).unwrap();
        assert_eq!(keys[1].0, 150);
        let w = &keys[0].1;
        assert_eq!(w.sun_dir, [-26.0, 292.0]);
        assert_eq!(w.thunderbolt, "collection_surge");
        assert_eq!((w.bolt_period, w.bolt_duration), (3.0, 0.25));
        let fx = gwe_render::ThunderboltSettings::parse_ltx("[collection_surge]\nsurge_01 =\n");
        assert!(fx.has_collection(&w.thunderbolt));
        assert!(!fx.has_collection("collection_unknown"));
    }
}
