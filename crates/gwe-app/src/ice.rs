//! Surface heat exchange for shallow edges, mid-depth water, and deep water.

const DEFAULT_WATER_C: f32 = 4.0;
const MIXED_DEPTH_M: [f64; 3] = [0.06, 0.30, 1.10];
const WATER_HEAT_CAPACITY: f64 = 4_180_000.0; // J/(m³ K)
const AIR_RESISTANCE: f64 = 1.0 / 18.0; // m² K/W
const ICE_CONDUCTIVITY: f64 = 2.2; // W/(m K)
const SNOW_CONDUCTIVITY: f64 = 0.25; // W/(m K)
const ICE_LATENT_HEAT: f64 = 917.0 * 334_000.0; // J/m³
const SNOW_LATENT_HEAT: f64 = 250.0 * 334_000.0; // J/m³
const SNOW_COUPLING_DEPTH_M: f64 = 0.10;
const MAX_ICE_M: f64 = 3.0;

#[derive(Debug, Clone)]
pub(crate) struct Ice {
    // Enthalpy per unit area relative to liquid water at 0 °C. Above zero it
    // stores sensible heat in the mixed layer, below zero it stores ice mass.
    enthalpy: [f64; 3],
    snow_cm: f64,
    fatigue: [f64; 3],
}

impl Default for Ice {
    fn default() -> Self {
        Self::new(DEFAULT_WATER_C)
    }
}

impl Ice {
    pub(crate) fn new(initial_c: f32) -> Self {
        let initial_c = if initial_c.is_finite() {
            initial_c.clamp(0.0, 30.0)
        } else {
            DEFAULT_WATER_C
        };
        Self {
            enthalpy: MIXED_DEPTH_M.map(|depth| depth * WATER_HEAT_CAPACITY * f64::from(initial_c)),
            snow_cm: 0.,
            fatigue: [0.; 3],
        }
    }

    pub(crate) fn advance(&mut self, seconds: f32, air_c: f32, exchange: f32, snow_cm: f32) {
        if !seconds.is_finite()
            || !air_c.is_finite()
            || !exchange.is_finite()
            || !snow_cm.is_finite()
            || seconds <= 0.0
            || exchange <= 0.0
        {
            return;
        }
        let seconds = f64::from(seconds) * f64::from(exchange.min(20.0));
        let air_c = f64::from(air_c);
        let snow_m = f64::from(snow_cm.max(0.0)) / 100.0;
        for (enthalpy, depth) in self.enthalpy.iter_mut().zip(MIXED_DEPTH_M) {
            *enthalpy = advance_layer(
                *enthalpy,
                depth * WATER_HEAT_CAPACITY,
                seconds,
                air_c,
                snow_m,
            );
        }
    }

    pub(crate) fn advance_snow_load(
        &mut self, seconds: f32, air: f32, exchange: f32, snowfall_cm_h: f32, melt_cm_h_per_c: f32,
    ) {
        let cover = self.bearing_thickness_cm().map(reference_fraction).into_iter().fold(0., f32::max);
        let hours = f64::from(seconds.max(0.)) / 3600.;
        let gain = f64::from(snowfall_cm_h * cover);
        let melt = f64::from(melt_cm_h_per_c * air.max(0.));
        if cover > 0. {
            self.snow_cm = (self.snow_cm + (gain - melt) * hours).clamp(0., 100.);
        } else {
            self.snow_cm = 0.;
        }
        let load_kg_m2 = self.snow_cm; // 1 cm of fresh snow at 100 kg/m³.
        for (thickness, fatigue) in self.thickness_cm().into_iter().zip(&mut self.fatigue) {
            if thickness <= 0. {
                *fatigue = 0.;
                continue;
            }
            // Distributed load capacity rises with the square of the sheet thickness.
            let capacity = 3. * f64::from(thickness).powi(2);
            let ratio = load_kg_m2 / capacity.max(0.25);
            let damage = ((ratio - 0.80) * 0.7).clamp(0., 1.);
            let repair = (1. - ratio).clamp(0., 1.) * f64::from((-air / 10.).clamp(0., 1.)) * 0.22;
            *fatigue = (*fatigue + (damage - repair) * hours).clamp(0., 1.);
        }
        self.advance(seconds, air, exchange, self.snow_cm());
        if self.thickness_cm() == [0.; 3] {
            self.clear_snow_load();
        }
    }

    pub(crate) fn clear_snow_load(&mut self) {
        self.snow_cm = 0.;
        self.fatigue = [0.; 3];
    }

    pub(crate) fn snow_cm(&self) -> f32 {
        self.snow_cm as f32
    }

    pub(crate) fn fatigue(&self) -> f32 {
        self.fatigue.into_iter().fold(0., f64::max) as f32
    }

    pub(crate) fn bearing_thickness_cm(&self) -> [f32; 3] {
        let cm = self.thickness_cm();
        std::array::from_fn(|i| cm[i] * (1. - self.fatigue[i] as f32))
    }

    /// Reference fraction at median nucleation noise in each thermal band.
    /// This is a point diagnostic, never an estimate of lake area.
    pub(crate) fn reference_cover(&self) -> [f32; 3] {
        self.thickness_cm().map(reference_fraction)
    }

    pub(crate) fn thickness_cm(&self) -> [f32; 3] {
        self.enthalpy
            .map(|heat| ((-heat).max(0.0) / ICE_LATENT_HEAT * 100.0) as f32)
    }

    pub(crate) fn temperature_c(&self) -> [f32; 3] {
        std::array::from_fn(|i| {
            (self.enthalpy[i].max(0.0) / (MIXED_DEPTH_M[i] * WATER_HEAT_CAPACITY)) as f32
        })
    }

    pub(crate) fn snapshot(&self) -> String {
        let [shallow, middle, deep] = self.enthalpy;
        if self.snow_cm == 0. && self.fatigue == [0.; 3] {
            format!("v1,{shallow:e},{middle:e},{deep:e}")
        } else {
            let [a, b, c] = self.fatigue;
            let snow = self.snow_cm;
            format!("v2,{shallow:e},{middle:e},{deep:e},{snow:e},{a:e},{b:e},{c:e}")
        }
    }

    pub(crate) fn restore(src: &str) -> Option<Self> {
        let mut fields = src.split(',');
        let loaded = match fields.next()? {
            "v1" => false,
            "v2" => true,
            _ => return None,
        };
        let mut enthalpy = [0.0; 3];
        for (heat, depth) in enthalpy.iter_mut().zip(MIXED_DEPTH_M) {
            let value: f64 = fields.next()?.parse().ok()?;
            let limits =
                -ICE_LATENT_HEAT * MAX_ICE_M..=depth * WATER_HEAT_CAPACITY * f64::from(f32::MAX);
            if !limits.contains(&value) {
                return None;
            }
            *heat = value;
        }
        let mut snow_cm = 0.;
        let mut fatigue = [0.; 3];
        if loaded {
            snow_cm = fields.next()?.parse().ok()?;
            if !(0. ..=100.).contains(&snow_cm) {
                return None;
            }
            for value in &mut fatigue {
                *value = fields.next()?.parse().ok()?;
                if !(0. ..=1.).contains(value) {
                    return None;
                }
            }
        }
        if fields.next().is_some() {
            return None;
        }
        Some(Self { enthalpy, snow_cm, fatigue })
    }
}

fn reference_fraction(cm: f32) -> f32 {
    let t = ((cm - 0.136) / 0.22).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn advance_layer(heat: f64, capacity: f64, mut seconds: f64, air: f64, snow_m: f64) -> f64 {
    let water_tau = capacity * AIR_RESISTANCE;
    if heat >= 0.0 {
        let water = heat / capacity;
        if air >= 0.0 {
            return exchange_water(water, air, seconds, water_tau) * capacity;
        }
        let until_freezing = water_tau * (water / -air).ln_1p();
        if seconds <= until_freezing {
            return exchange_water(water, air, seconds, water_tau) * capacity;
        }
        seconds -= until_freezing;
    } else if air == 0.0 {
        return heat;
    }

    let thickness = (-heat).max(0.0) / ICE_LATENT_HEAT;
    let base_resistance = AIR_RESISTANCE + snow_m / SNOW_CONDUCTIVITY;
    // The snow depth comes from the climate. Budget latent heat for snow
    // melting alongside the ice using the snow load per reference ice depth.
    let latent_heat = if air > 0.0 {
        ICE_LATENT_HEAT + SNOW_LATENT_HEAT * snow_m / SNOW_COUPLING_DEPTH_M
    } else {
        ICE_LATENT_HEAT
    };
    let resistance_integral = thickness * (base_resistance + thickness / (2.0 * ICE_CONDUCTIVITY));
    let forcing = air * seconds / latent_heat;
    if air > 0.0 && forcing >= resistance_integral {
        let until_thaw = resistance_integral * latent_heat / air;
        return exchange_water(0.0, air, (seconds - until_thaw).max(0.0), water_tau) * capacity;
    }

    // Integrate dh/dt = -air / (latent_heat * (base_resistance + h/k)).
    // Invert the quadratic in the change in thickness to avoid subtracting
    // two nearly equal square roots on short steps.
    let resistance = base_resistance + thickness / ICE_CONDUCTIVITY;
    let next_resistance = (resistance * resistance - 2.0 * forcing / ICE_CONDUCTIVITY).sqrt();
    let next_thickness = thickness - 2.0 * forcing / (resistance + next_resistance);
    -next_thickness.clamp(0.0, MAX_ICE_M) * ICE_LATENT_HEAT
}

fn exchange_water(water: f64, air: f64, seconds: f64, tau: f64) -> f64 {
    let elapsed = seconds / tau;
    let next = if elapsed < std::f64::consts::LN_2 {
        water - (air - water) * (-elapsed).exp_m1()
    } else {
        air + (water - air) * (-elapsed).exp()
    };
    next.clamp(air.min(water).max(0.0), air.max(water))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: f32 = 3600.0;

    #[test]
    fn snow_only_collects_on_ice_and_weakens_it_in_steps() {
        let mut ice = Ice::new(4.);
        ice.advance_snow_load(HOUR, 1., 1., 40., 1.);
        assert_eq!(ice.snow_cm(), 0.);
        ice.advance(3. * HOUR, -10., 1., 0.);
        ice.advance_snow_load(HOUR * 0.25, 0., 1., 400., 1.);
        assert!(ice.snow_cm() > 0.);
        assert!(ice.fatigue() > 0. && ice.fatigue() < 1.);
        let first = ice.bearing_thickness_cm();
        ice.advance_snow_load(HOUR, 0., 1., 0., 1.);
        let second = ice.bearing_thickness_cm();
        assert!(first.iter().zip(second).any(|(&before, after)| before > after));
        let restored = Ice::restore(&ice.snapshot()).unwrap();
        assert_eq!(restored.snow_cm(), ice.snow_cm());
        assert_eq!(restored.bearing_thickness_cm(), second);
        ice.advance_snow_load(360. * HOUR, 20., 1., 0., 1.);
        assert_eq!(ice.snow_cm(), 0.);
        assert_eq!(ice.fatigue(), 0.);
    }

    #[test]
    fn coverage_does_not_jump_when_the_first_ice_forms() {
        let mut ice = Ice::default();
        ice.advance(HOUR, -15., 1., 0.);
        assert!(ice.thickness_cm()[0] > 0.);
        assert_eq!(ice.reference_cover(), [0.; 3]);
        ice.advance(HOUR * 0.7, -15., 1., 0.);
        let [near, mid, deep] = ice.reference_cover();
        assert!(near > 0. && near < 1.);
        assert_eq!([mid, deep], [0.; 2]);
        ice.advance(HOUR * 24., -15., 1., 0.);
        assert_eq!(ice.reference_cover(), [1.; 3]);
    }

    #[test]
    fn cooling_precedes_freeze_in_depth_order_and_growth_slows() {
        let mut ice = Ice::default();
        ice.advance(HOUR / 2.0, -15.0, 1.0, 0.0);
        assert_eq!(ice.thickness_cm(), [0.0; 3]);
        let [shallow, middle, deep] = ice.temperature_c();
        assert!(0.0 < shallow && shallow < middle && middle < deep && deep < 4.0);

        ice.advance(HOUR, -15.0, 1.0, 0.0);
        let [shallow, middle, deep] = ice.thickness_cm();
        assert!(shallow > 0.0 && shallow < 1.0);
        assert_eq!([middle, deep], [0.0; 2]);
        assert_eq!(ice.temperature_c()[0], 0.0);

        ice.advance(24.0 * HOUR, -15.0, 1.0, 0.0);
        let [first, middle, deep] = ice.thickness_cm();
        assert!(first > middle && middle > deep && deep > 0.0);
        ice.advance(24.0 * HOUR, -15.0, 1.0, 0.0);
        let second = ice.thickness_cm()[0];
        ice.advance(24.0 * HOUR, -15.0, 1.0, 0.0);
        let third = ice.thickness_cm()[0];
        assert!(third - second < second - first);
    }

    #[test]
    fn snow_slows_freeze_and_thaw_and_the_water_rewarms() {
        let mut bare = Ice::default();
        let mut snowy = bare.clone();
        bare.advance(36.0 * HOUR, -15.0, 1.0, 0.0);
        snowy.advance(36.0 * HOUR, -15.0, 1.0, 5.0);
        assert!(snowy.thickness_cm()[0] < bare.thickness_cm()[0]);

        snowy = bare.clone();
        bare.advance(48.0 * HOUR, 4.0, 1.0, 0.0);
        snowy.advance(48.0 * HOUR, 4.0, 1.0, 5.0);
        assert!(snowy.thickness_cm()[0] > bare.thickness_cm()[0]);
        bare.advance(360.0 * HOUR, 4.0, 1.0, 0.0);
        assert_eq!(bare.thickness_cm(), [0.0; 3]);
        assert!(bare.temperature_c().iter().all(|water| *water > 3.9));
        bare.advance(36.0 * HOUR, -15.0, 1.0, 0.0);
        assert!(bare.thickness_cm()[2] > 0.0);
    }

    #[test]
    fn exact_steps_match_substeps_across_both_phase_boundaries() {
        let mut combined = Ice::default();
        let mut split = combined.clone();
        for (hours, air, exchange, snow) in [(48, -15.0, 1.0, 2.0), (120, 4.0, 2.0, 1.0)] {
            combined.advance(hours as f32 * HOUR, air, exchange, snow);
            for _ in 0..hours * 60 {
                split.advance(60.0, air, exchange, snow);
            }
            for (a, b) in combined.enthalpy.iter().zip(split.enthalpy) {
                assert!((a - b).abs() < 1e-4, "{a} vs {b}");
            }
        }
        assert_eq!(combined.thickness_cm(), [0.0; 3]);
        assert!(combined.temperature_c()[2] > 0.0);
    }

    #[test]
    fn limits_and_invalid_input_preserve_a_valid_state() {
        assert_eq!(Ice::new(-1.0).temperature_c(), [0.0; 3]);
        assert_eq!(Ice::new(31.0).temperature_c(), [30.0; 3]);
        assert_eq!(Ice::new(f32::NAN).temperature_c(), [4.0; 3]);
        let mut ice = Ice::default();
        let initial = ice.snapshot();
        for (seconds, air, exchange, snow) in [
            (-1.0, -15.0, 1.0, 0.0),
            (HOUR, -15.0, 0.0, 0.0),
            (f32::INFINITY, -15.0, 1.0, 0.0),
            (HOUR, f32::NAN, 1.0, 0.0),
            (HOUR, -15.0, f32::NAN, 0.0),
            (HOUR, -15.0, 1.0, f32::NAN),
        ] {
            ice.advance(seconds, air, exchange, snow);
            assert_eq!(ice.snapshot(), initial);
        }
        let mut capped = ice.clone();
        ice.advance(HOUR, -15.0, 20.0, 0.0);
        capped.advance(HOUR, -15.0, 21.0, -1.0);
        assert_eq!(capped.snapshot(), ice.snapshot());

        ice.advance(f32::MAX, -f32::MAX, 20.0, 0.0);
        assert_eq!(ice.thickness_cm(), [300.0; 3]);
        ice.advance(f32::MAX, f32::MAX, 20.0, 0.0);
        assert_eq!(ice.thickness_cm(), [0.0; 3]);
        assert_eq!(ice.temperature_c(), [f32::MAX; 3]);
        assert!(Ice::restore(&ice.snapshot()).is_some());
    }

    #[test]
    fn save_round_trips_mixed_phases_and_resumes_exactly() {
        let mut ice = Ice::default();
        ice.advance(2.0 * HOUR, -15.0, 1.0, 2.0);
        assert!(ice.thickness_cm()[0] > 0.0 && ice.temperature_c()[2] > 0.0);
        let snapshot = ice.snapshot();
        assert!(!snapshot.contains(';'));
        let mut restored = Ice::restore(&snapshot).unwrap();
        assert_eq!(ice.enthalpy, restored.enthalpy);
        for (hours, air) in [(0.8, 4.0), (8.3, -15.0), (72.0, 4.0)] {
            ice.advance(hours * HOUR, air, 1.0, 2.0);
            restored.advance(hours * HOUR, air, 1.0, 2.0);
            assert_eq!(ice.enthalpy, restored.enthalpy);
        }
        for invalid in [
            "",
            "v1,0,0",
            "v1,0,0,0,0",
            "v2,0,0,0",
            "v1,NaN,0,0",
            "v1,-1e10,0,0",
            "v1,0,inf,0",
        ] {
            assert!(Ice::restore(invalid).is_none(), "{invalid}");
        }
    }
}
