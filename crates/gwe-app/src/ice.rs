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

    /// Reference fraction at median nucleation noise in each thermal band.
    /// This is a point diagnostic, never an estimate of lake area.
    pub(crate) fn reference_cover(&self) -> [f32; 3] {
        self.thickness_cm().map(|cm| {
            let t = ((cm - 0.136) / 0.22).clamp(0., 1.);
            t * t * (3. - 2. * t)
        })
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
        format!("v1,{shallow:e},{middle:e},{deep:e}")
    }

    pub(crate) fn restore(src: &str) -> Option<Self> {
        let mut fields = src.split(',');
        if fields.next()? != "v1" {
            return None;
        }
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
        if fields.next().is_some() {
            return None;
        }
        Some(Self { enthalpy })
    }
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
