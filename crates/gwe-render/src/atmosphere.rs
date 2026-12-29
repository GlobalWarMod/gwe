//! Sea-level sky lookup shared by the sky and its reflection. Distances in km.
//! Tabulate phase-independent scattering, so even the narrow solar aureole
//! needs no azimuth samples. Rebuild only on environment writes.
use glam::Vec3;

const ROWS: usize = 24;
pub(crate) const FLOATS: usize = ROWS * 12;
const RADIUS: f32 = 6371.;
const RAYLEIGH: Vec3 = Vec3::new(0.0058, 0.0135, 0.0331);

// Slant optical column in an exponential spherical atmosphere. Match the
// tangent Gaussian integral at the horizon and the flat limit near zenith.
fn column(h: f32, sun: f32, scale: f32) -> f32 {
    let grazing = 2. * scale / (std::f32::consts::PI * RADIUS);
    let half = |y: f32| scale / (y * y + grazing).sqrt();
    if sun >= 0. {
        return (-h / scale).exp() * half(sun);
    }
    let tangent = h - 0.5 * (RADIUS + h) * sun * sun;
    if tangent <= 0. {
        return 1e5;
    }
    2. * (-tangent / scale).exp() * half(0.) - (-h / scale).exp() * half(sun)
}

fn integrate(y: f32, sun: f32, aerosol: f32) -> [Vec3; 3] {
    // Solve h = sy + s²(1-y²)/(2R) for a 64 km atmosphere.
    let end = 128. / (y + (y * y + (128. / RADIUS) * (1. - y * y)).sqrt());
    let mut through = Vec3::ONE;
    let mut ray = Vec3::ZERO;
    let mut mie = Vec3::ZERO;
    let mut start = 0.;
    const STEPS: usize = 24;
    for i in 1..=STEPS {
        let stop = end * (i as f32 / STEPS as f32).powi(2);
        let s = 0.5 * (start + stop);
        let h = s * (y + s * (1. - y * y) / (2. * RADIUS));
        let molecular = RAYLEIGH * (-h / 8.).exp();
        let dust = Vec3::splat(aerosol * (-h / 1.2).exp());
        let extinction = molecular + dust;
        let segment = (-extinction * (stop - start)).exp();
        let solar =
            (-RAYLEIGH * column(h, sun, 8.) - Vec3::splat(aerosol * column(h, sun, 1.2))).exp();
        let source = through * solar * (Vec3::ONE - segment) / extinction;
        ray += source * molecular;
        mie += source * dust * 0.9;
        through *= segment;
        start = stop;
    }
    [ray, mie, through]
}

pub(crate) fn pack(dst: &mut [f32], sun_y: f32, haze: f32) {
    debug_assert_eq!(dst.len(), FLOATS);
    let aerosol = 0.004 + 0.046 * haze.clamp(0., 2.);
    for (i, row) in dst.chunks_exact_mut(12).enumerate() {
        let y = (i as f32 / (ROWS - 1) as f32).powi(2);
        for (slot, rgb) in row.chunks_exact_mut(4).zip(integrate(y, sun_y, aerosol)) {
            slot[..3].copy_from_slice(&rgb.to_array());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optical_columns_conserve_energy_and_redden_at_dusk() {
        for sun in [-1., -0.07, 0., 0.25, 1.] {
            for y in [0., 0.005, 0.1, 0.5, 1.] {
                let [r, m, t] = integrate(y, sun, 0.024);
                for v in [r, m, t] {
                    assert!(v.is_finite() && v.min_element() >= 0.);
                }
                assert!((r + m + t).max_element() <= 1.00001);
            }
        }
        let [day, _, top] = integrate(1., 1., 0.024);
        let [dusk, _, rim] = integrate(0., 0., 0.024);
        assert!(day.z > day.x && dusk.x > dusk.z);
        assert!(rim.cmplt(top).all() && top.x > top.z);
    }

    #[test]
    fn lut_matches_shader_stride_and_endpoints() {
        let mut lut = [0.; FLOATS];
        pack(&mut lut, 0.3, 0.5);
        assert_eq!(lut.len(), 72 * 4);
        assert!(lut[8] < lut[FLOATS - 4]);
        assert!(lut.chunks_exact(4).all(|v| v[3] == 0.));
    }
}
