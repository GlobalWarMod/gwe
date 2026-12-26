//! Node filters (floor/height band, plane, connected component, steep policy)
//! and steep-link thresholds of the `level.ai` graph.
//!
//! `level.ai` stores a 16-bit world height per node and a geometry `plane`
//! code, but no explicit floor/level id: levels are stacked by height. A floor
//! is therefore expressed as a height band relative to a reference point
//! ([`NodeFilter::floor`]) or as an absolute `[y_min, y_max]` range, optionally
//! narrowed to one connected component ([`NodeFilter::component`]) or one
//! geometry normal code ([`NodeFilter::plane`]).
//!
//! The `plane` field is **not** a floor or sector identifier: it is a
//! compressed surface normal of the ground triangle under the node
//! ([`decode_plane_normal`], the `pvCompress`/`pvDecompress` of
//! `xrCore/_compressed_normal.cpp`). Two parallel platforms, two storeys or a
//! ramp and a floor can share the same code, and one code can span many
//! metres of height (on `labx8` the 1 280 nodes with code 126 lie between
//! −36.72 m and −7.90 m). [`NodeFilter::plane`] therefore stays an exact
//! equality filter on the code; a floor test must use the height band and a
//! slope test must decode the normal ([`plane_slope_deg`]).
//!
//! Steep links are links with a large height step or a steep slope
//! ([`SteepThreshold`], default: `|dy| > 0.8 m` or slope `> 45°`). The default
//! threshold is evaluated once at parse time and stored as a per-node bitmask
//! (one bit per outgoing link slot), so the hot paths never recompute link
//! geometry.

use crate::graph::{NavGraph, NodeId};

/// Decodes a `level.ai` geometry `plane` code into its unit surface normal.
///
/// The 16-bit code is a compressed vector (`pvCompress` / `pvDecompress` of
/// `xrCore/_compressed_normal.cpp`): the upper three bits carry the signs of
/// `x`/`y`/`z`, the next six bits hold the projective `x` coordinate and the
/// low seven bits the `y` coordinate of the normal projected onto the
/// `(1,0,0)-(0,1,0)-(0,0,1)` triangle and normalized back onto the unit
/// sphere. `126` decodes to the flat-floor normal `(0, 1, 0)`, `125` to
/// `(0, 0.99997, 0.008)`, `0x1FBF` to the 45° normal `(0.7071, 0.7071, 0)` and
/// `0x1FFF` to the wall normal `(0.718, 0, 0.696)`. The degenerate code `0`
/// decodes to `(0, 0, 1)`; the folded triangle always has a non-zero norm, so
/// no code yields `NaN`.
pub fn decode_plane_normal(code: u16) -> [f32; 3] {
    let xbits_raw = ((code & 0x1F80) >> 7) as i32;
    let ybits_raw = (code & 0x007F) as i32;
    let (xbits, ybits) = if xbits_raw + ybits_raw >= 127 {
        (127 - xbits_raw, 127 - ybits_raw)
    } else {
        (xbits_raw, ybits_raw)
    };
    let x = xbits as f32;
    let y = ybits as f32;
    let z = (126 - xbits - ybits) as f32;
    let norm = (x * x + y * y + z * z).sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return [0.0, 0.0, 0.0];
    }
    let inv = 1.0 / norm;
    let mut normal = [x * inv, y * inv, z * inv];
    if code & 0x8000 != 0 {
        normal[0] = -normal[0];
    }
    if code & 0x4000 != 0 {
        normal[1] = -normal[1];
    }
    if code & 0x2000 != 0 {
        normal[2] = -normal[2];
    }
    normal
}

/// Slope in degrees of a `plane` code: the angle between its decoded normal
/// and the world up axis (`0` = flat floor, `45` = 45° ramp, `90` = wall).
pub fn plane_slope_deg(code: u16) -> f32 {
    let normal = decode_plane_normal(code);
    normal[1].clamp(-1.0, 1.0).acos().to_degrees()
}

/// Height/slope thresholds that make a graph link "steep".
///
/// A link `a -> b` is steep when `|b.y - a.y| > max_dy` **or** its slope
/// `atan2(|dy|, horizontal) > max_angle_deg`. A criterion is disabled by a
/// non-positive or non-finite value (`max_dy = 0` keeps only the angle test,
/// `max_angle_deg = 0` keeps only the height-step test; an angle `>= 90` is
/// never exceeded).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SteepThreshold {
    /// Height-step limit in metres (`|dy| > max_dy`; `<= 0` or non-finite = off).
    pub max_dy: f32,
    /// Slope limit in degrees (`> max_angle_deg`; `<= 0`, `>= 90` or non-finite = off).
    pub max_angle_deg: f32,
}

impl SteepThreshold {
    /// Default threshold: `|dy| > 0.8 m` or slope `> 45°` (matches the
    /// `NAV_STEEP_LINK` height step the headless sim used to check by hand).
    pub const DEFAULT: SteepThreshold = SteepThreshold {
        max_dy: 0.8,
        max_angle_deg: 45.0,
    };

    /// Explicit thresholds.
    pub fn new(max_dy: f32, max_angle_deg: f32) -> Self {
        SteepThreshold {
            max_dy,
            max_angle_deg,
        }
    }

    /// Height-step test only (`|dy| > max_dy`), no slope test.
    pub fn dy_only(max_dy: f32) -> Self {
        SteepThreshold {
            max_dy,
            max_angle_deg: 0.0,
        }
    }

    /// Sets [`SteepThreshold::max_dy`].
    pub fn max_dy(mut self, max_dy: f32) -> Self {
        self.max_dy = max_dy;
        self
    }

    /// Sets [`SteepThreshold::max_angle_deg`].
    pub fn max_angle_deg(mut self, max_angle_deg: f32) -> Self {
        self.max_angle_deg = max_angle_deg;
        self
    }

    /// Whether the link from `a` to `b` is steep under this threshold.
    #[inline]
    pub fn is_steep(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        PreparedSteep::new(self).is_steep_pos(a, b)
    }

    /// Whether a link with the given absolute height step and horizontal
    /// length is steep under this threshold.
    #[inline]
    pub fn is_steep_parts(&self, dy: f32, horizontal: f32) -> bool {
        PreparedSteep::new(self).is_steep(dy, horizontal)
    }
}

impl Default for SteepThreshold {
    fn default() -> Self {
        SteepThreshold::DEFAULT
    }
}

/// Branch-free (no `atan2`/`tan` per link) steep test of one threshold.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PreparedSteep {
    max_dy: f32,
    tan_max: f32,
    angle: bool,
}

impl PreparedSteep {
    pub(crate) fn new(t: &SteepThreshold) -> Self {
        let max_dy = if t.max_dy.is_finite() && t.max_dy > 0.0 {
            t.max_dy
        } else {
            f32::INFINITY
        };
        let angle = t.max_angle_deg.is_finite() && t.max_angle_deg > 0.0 && t.max_angle_deg < 90.0;
        let tan_max = if angle {
            t.max_angle_deg.to_radians().tan()
        } else {
            0.0
        };
        PreparedSteep {
            max_dy,
            tan_max,
            angle,
        }
    }

    #[inline]
    pub(crate) fn is_steep(&self, dy: f32, horizontal: f32) -> bool {
        dy > self.max_dy || (self.angle && dy > horizontal * self.tan_max)
    }

    #[inline]
    pub(crate) fn is_steep_pos(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        let dy = (b[1] - a[1]).abs();
        if dy > self.max_dy {
            return true;
        }
        if self.angle {
            let dx = b[0] - a[0];
            let dz = b[2] - a[2];
            return dy > (dx * dx + dz * dz).sqrt() * self.tan_max;
        }
        false
    }
}

/// Geometry of one directed link, see [`NavGraph::link_info`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkInfo {
    /// Source node.
    pub from: NodeId,
    /// Target node.
    pub to: NodeId,
    /// 3D length of the link in metres.
    pub length: f32,
    /// Absolute height step `|b.y - a.y|` in metres.
    pub dy: f32,
    /// Horizontal (xz) length in metres.
    pub horizontal: f32,
    /// Slope in degrees (`0` = horizontal, `90` = vertical drop).
    pub angle_deg: f32,
    /// Whether the link is steep under the queried [`SteepThreshold`].
    pub steep: bool,
}

/// Aggregate steep-link statistics of a graph, see
/// [`NavGraph::steep_link_stats`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SteepStats {
    /// Number of directed links.
    pub links: usize,
    /// Links that are steep (union of the height-step and slope criteria).
    pub steep: usize,
    /// Links over the `max_dy` criterion.
    pub steep_by_dy: usize,
    /// Links over the `max_angle_deg` criterion.
    pub steep_by_angle: usize,
    /// Largest height step of any link, metres.
    pub max_dy: f32,
    /// Largest slope of any link, degrees.
    pub max_angle_deg: f32,
}

/// Filter of candidate nodes in nearest-node / ring queries.
///
/// The default filter matches every node, so
/// `nearest_node_filtered(p, r, &NodeFilter::default())` is identical to
/// [`NavGraph::nearest_node`]. All criteria are combined with AND; the filter
/// is checked on the cheap height range first, then plane, component and steep
/// policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeFilter {
    /// Lower height bound (inclusive). `None` = unbounded.
    pub y_min: Option<f32>,
    /// Upper height bound (inclusive). `None` = unbounded.
    pub y_max: Option<f32>,
    /// Reference height of the floor (see [`NodeFilter::floor`]).
    pub reference_y: Option<f32>,
    /// Allowed `|node.y - reference_y|` distance in metres; `None` = `0.0`.
    pub y_tolerance: Option<f32>,
    /// Only nodes whose geometry normal code (`NodeCompressed::plane`) equals
    /// this value exactly.
    ///
    /// The code is a compressed surface normal ([`decode_plane_normal`]), not
    /// a floor identifier: two parallel platforms or two storeys share it and
    /// one code can cover a large height range (on `labx8` code 126 spans
    /// −36.72 m … −7.90 m). Combine it with a height band for a floor test;
    /// compare [`plane_slope_deg`] for a slope test.
    pub plane: Option<u16>,
    /// Only nodes of this weak (undirected) connected component, see
    /// [`NavGraph::weak_component`].
    pub component: Option<u32>,
    /// When `false`, a node whose outgoing links are all steep (it has at
    /// least one link) is rejected: a non-steep route cannot leave it.
    pub allow_steep: bool,
    /// Threshold of the steep policy above.
    pub steep: SteepThreshold,
}

impl Default for NodeFilter {
    fn default() -> Self {
        NodeFilter {
            y_min: None,
            y_max: None,
            reference_y: None,
            y_tolerance: None,
            plane: None,
            component: None,
            allow_steep: true,
            steep: SteepThreshold::DEFAULT,
        }
    }
}

impl NodeFilter {
    /// Unfiltered filter ([`NodeFilter::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Floor band: `|node.y - reference_y| <= tolerance` metres.
    pub fn floor(reference_y: f32, tolerance: f32) -> Self {
        NodeFilter {
            reference_y: Some(reference_y),
            y_tolerance: Some(tolerance),
            ..NodeFilter::default()
        }
    }

    /// Absolute height range `[y_min, y_max]` (both inclusive).
    pub fn height_range(y_min: f32, y_max: f32) -> Self {
        NodeFilter {
            y_min: Some(y_min),
            y_max: Some(y_max),
            ..NodeFilter::default()
        }
    }

    /// Sets [`NodeFilter::y_min`].
    pub fn min_y(mut self, y: f32) -> Self {
        self.y_min = Some(y);
        self
    }

    /// Sets [`NodeFilter::y_max`].
    pub fn max_y(mut self, y: f32) -> Self {
        self.y_max = Some(y);
        self
    }

    /// Sets the floor band [`NodeFilter::reference_y`] /
    /// [`NodeFilter::y_tolerance`].
    pub fn floor_band(mut self, reference_y: f32, tolerance: f32) -> Self {
        self.reference_y = Some(reference_y);
        self.y_tolerance = Some(tolerance);
        self
    }

    /// Sets [`NodeFilter::plane`].
    pub fn plane(mut self, plane: u16) -> Self {
        self.plane = Some(plane);
        self
    }

    /// Sets [`NodeFilter::component`] (weak connected component id).
    pub fn component(mut self, component: u32) -> Self {
        self.component = Some(component);
        self
    }

    /// Sets [`NodeFilter::allow_steep`].
    pub fn allow_steep(mut self, allow: bool) -> Self {
        self.allow_steep = allow;
        self
    }

    /// Sets [`NodeFilter::steep`].
    pub fn steep_threshold(mut self, steep: SteepThreshold) -> Self {
        self.steep = steep;
        self
    }

    /// `true` when every node passes the filter (cheap-path switch).
    #[inline]
    pub fn is_unfiltered(&self) -> bool {
        self.y_min.is_none()
            && self.y_max.is_none()
            && self.reference_y.is_none()
            && self.plane.is_none()
            && self.component.is_none()
            && self.allow_steep
    }

    /// Height part of the filter (`y_min`, `y_max`, floor band).
    #[inline]
    pub fn matches_height(&self, y: f32) -> bool {
        if let Some(min) = self.y_min {
            if y < min {
                return false;
            }
        }
        if let Some(max) = self.y_max {
            if y > max {
                return false;
            }
        }
        if let Some(reference) = self.reference_y {
            let tolerance = match self.y_tolerance {
                Some(t) if t.is_finite() && t >= 0.0 => t,
                None => 0.0,
                // A negative/NaN tolerance cannot be satisfied by distance.
                Some(_) => return false,
            };
            if (y - reference).abs() > tolerance {
                return false;
            }
        }
        true
    }

    /// Whether node `id` of `graph` passes every criterion of the filter.
    #[inline]
    pub fn matches(&self, graph: &NavGraph, id: NodeId) -> bool {
        graph.node_matches(id, self)
    }
}
