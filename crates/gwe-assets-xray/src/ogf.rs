//! OGF (X-Ray / GlobalWar visual geometry) reader.
//!
//! Follows `xrCore/FMesh.hpp`, `xrRender/FBasicVisual.cpp`, `FVisual.cpp`,
//! `FHierrarhyVisual.cpp`, `FProgressive.cpp`, `SkeletonCustom.cpp`,
//! `SkeletonAnimated.cpp` and `level_preview_model.cpp`.
//!
//! The file is a stream of chunks: `OGF_HEADER` (format version 4, visual
//! type `MT_*`, shader id, bounding box, bounding sphere) followed by texture,
//! vertices/indices (inline or through VB/IB containers), slide windows,
//! children, skeleton bones, IK data, motion references and embedded motion
//! chunks. Unknown chunks are collected and skipped, never fatal.

use crate::chunk::{ChunkInfo, Cursor, chunk_payload, read_chunks_lenient};
use crate::error::{XrayError, XrayResult};
use crate::skeleton::{MotionSet, SmParams, parse_motions, parse_smparams};

/// OGF chunk ids (`enum OGF_Chuncks`, `xrCore/FMesh.hpp`).
pub mod chunk_id {
    pub const OGF_HEADER: u32 = 1;
    pub const OGF_TEXTURE: u32 = 2;
    pub const OGF_VERTICES: u32 = 3;
    pub const OGF_INDICES: u32 = 4;
    pub const OGF_P_MAP: u32 = 5;
    pub const OGF_SWIDATA: u32 = 6;
    pub const OGF_VCONTAINER: u32 = 7;
    pub const OGF_ICONTAINER: u32 = 8;
    pub const OGF_CHILDREN: u32 = 9;
    pub const OGF_CHILDREN_L: u32 = 10;
    pub const OGF_LODDEF2: u32 = 11;
    pub const OGF_TREEDEF2: u32 = 12;
    pub const OGF_S_BONE_NAMES: u32 = 13;
    pub const OGF_S_MOTIONS: u32 = 14;
    pub const OGF_S_SMPARAMS: u32 = 15;
    pub const OGF_S_IKDATA: u32 = 16;
    pub const OGF_S_USERDATA: u32 = 17;
    pub const OGF_S_DESC: u32 = 18;
    pub const OGF_S_MOTION_REFS: u32 = 19;
    pub const OGF_SWICONTAINER: u32 = 20;
    pub const OGF_GCONTAINER: u32 = 21;
    pub const OGF_FASTPATH: u32 = 22;
    pub const OGF_S_LODS: u32 = 23;
    pub const OGF_S_MOTION_REFS2: u32 = 24;
    pub const OGF_COLLISION_VERTICES: u32 = 25;
    pub const OGF_COLLISION_INDICES: u32 = 26;
}

/// Visual types (`enum MT`, `FMesh.hpp`).
pub mod mt_type {
    pub const MT_NORMAL: u8 = 0;
    pub const MT_HIERRARHY: u8 = 1;
    pub const MT_PROGRESSIVE: u8 = 2;
    pub const MT_SKELETON_ANIM: u8 = 3;
    pub const MT_SKELETON_GEOMDEF_PM: u8 = 4;
    pub const MT_SKELETON_GEOMDEF_ST: u8 = 5;
    pub const MT_LOD: u8 = 6;
    pub const MT_TREE_ST: u8 = 7;
    pub const MT_PARTICLE_EFFECT: u8 = 8;
    pub const MT_PARTICLE_GROUP: u8 = 9;
    pub const MT_SKELETON_RIGID: u8 = 10;
    pub const MT_TREE_PM: u8 = 11;
    pub const MT_3DFLUIDVOLUME: u8 = 12;
}

/// `MT_*` name.
pub fn mt_type_name(t: u8) -> &'static str {
    match t {
        0 => "MT_NORMAL",
        1 => "MT_HIERRARHY",
        2 => "MT_PROGRESSIVE",
        3 => "MT_SKELETON_ANIM",
        4 => "MT_SKELETON_GEOMDEF_PM",
        5 => "MT_SKELETON_GEOMDEF_ST",
        6 => "MT_LOD",
        7 => "MT_TREE_ST",
        8 => "MT_PARTICLE_EFFECT",
        9 => "MT_PARTICLE_GROUP",
        10 => "MT_SKELETON_RIGID",
        11 => "MT_TREE_PM",
        12 => "MT_3DFLUIDVOLUME",
        _ => "MT_UNKNOWN",
    }
}

/// Expected `ogf_header.format_version`.
pub const OGF_FORMAT_VERSION: u8 = 4;

/// Skeleton vertex format marks (`enum OGF_SkeletonVertType`).
pub const OGF_VERTEXFORMAT_FVF_1L: u32 = 1 * 0x1207_1980;
pub const OGF_VERTEXFORMAT_FVF_2L: u32 = 2 * 0x1207_1980;
pub const OGF_VERTEXFORMAT_FVF_NL: u32 = 3 * 0x1207_1980;
pub const OGF_VERTEXFORMAT_FVF_3L: u32 = 4 * 0x1207_1980;
pub const OGF_VERTEXFORMAT_FVF_4L: u32 = 5 * 0x1207_1980;

/// `ogf_header` (44 bytes).
#[derive(Debug, Clone, Copy, Default)]
pub struct OgfHeader {
    pub format_version: u8,
    /// `MT_*` visual type.
    pub vtype: u8,
    pub shader_id: u16,
    pub bbox_min: [f32; 3],
    pub bbox_max: [f32; 3],
    /// Bounding sphere: `[cx, cy, cz, radius]`.
    pub bsphere: [f32; 4],
}

impl OgfHeader {
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        if data.len() < 44 {
            return Err(XrayError::truncated("ogf_header", 44, data.len()));
        }
        let mut cur = Cursor::new(data);
        let format_version = cur.u8()?;
        let vtype = cur.u8()?;
        let shader_id = cur.u16()?;
        let bbox_min = cur.vec3()?;
        let bbox_max = cur.vec3()?;
        let bsphere = cur.vec4()?;
        Ok(Self {
            format_version,
            vtype,
            shader_id,
            bbox_min,
            bbox_max,
            bsphere,
        })
    }

    pub fn type_name(&self) -> &'static str {
        mt_type_name(self.vtype)
    }
}

/// `ogf_desc` (`OGF_S_DESC`).
#[derive(Debug, Clone, Default)]
pub struct OgfDesc {
    pub source_file: String,
    pub build_name: String,
    pub build_time: u64,
    pub create_name: String,
    pub create_time: u64,
    pub modif_name: String,
    pub modif_time: u64,
}

/// `OGF_TEXTURE` chunk.
#[derive(Debug, Clone, Default)]
pub struct OgfTexture {
    /// Raw texture list string as stored (comma separated).
    pub textures_raw: String,
    /// Split texture names (comma separated list, trimmed, empty entries dropped).
    pub textures: Vec<String>,
    /// Shader name (e.g. `models\xxx`).
    pub shader: String,
}

/// Inline vertex buffer (`OGF_VERTICES`).
#[derive(Debug, Clone, Default)]
pub struct OgfVertices {
    /// FVF or skeleton vertex format mark (`dwVertType`).
    pub format: u32,
    /// Vertex count (`dwVertCount`).
    pub count: u32,
    /// Computed vertex stride in bytes (0 when unknown).
    pub stride: u32,
    /// Format name for reports (`FVF ...` / `1L`, `2L`, ...).
    pub format_name: String,
    /// Raw vertex bytes as stored after the 8-byte header.
    pub raw: Vec<u8>,
}

/// Inline index buffer (`OGF_INDICES`).
#[derive(Debug, Clone, Default)]
pub struct OgfIndices {
    /// Number of 16-bit indices.
    pub count: u32,
    /// Raw index bytes (u16 little-endian).
    pub raw: Vec<u8>,
}

/// Reference to a shared VB/IB with base and count (`OGF_VCONTAINER`,
/// `OGF_ICONTAINER`, `OGF_GCONTAINER`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OgfBufferRef {
    pub id: u32,
    pub base: u32,
    pub count: u32,
}

/// `OGF_GCONTAINER`: vertex and index buffer references together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OgfGeomContainer {
    pub vertex: OgfBufferRef,
    pub index: OgfBufferRef,
}

/// `FSlideWindow` (8 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FSlideWindow {
    pub offset: u32,
    pub num_tris: u16,
    pub num_verts: u16,
}

/// `FSlideWindowItem` (`OGF_SWIDATA`).
#[derive(Debug, Clone, Default)]
pub struct FSlideWindowItem {
    pub reserved: [u32; 4],
    pub sw: Vec<FSlideWindow>,
}

impl FSlideWindowItem {
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let mut cur = Cursor::new(data);
        let mut reserved = [0u32; 4];
        for r in &mut reserved {
            *r = cur.u32()?;
        }
        let count = cur.u32()?;
        let need = (count as usize)
            .checked_mul(8)
            .ok_or_else(|| XrayError::invalid("swi", "byte count overflow"))?;
        if cur.remaining() < need {
            return Err(XrayError::truncated("swi", need, cur.remaining()));
        }
        let mut sw = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let offset = cur.u32()?;
            let num_tris = cur.u16()?;
            let num_verts = cur.u16()?;
            sw.push(FSlideWindow {
                offset,
                num_tris,
                num_verts,
            });
        }
        Ok(Self { reserved, sw })
    }
}

/// `OGF_TREEDEF2` (104-byte payload): per-instance placement of a tree visual
/// (`FTreeVisual::Load`, `Layers/xrRender/FTreeVisual.cpp`): `Fmatrix xform`
/// (16 floats, row-major, row 3 = translation), `c_scale[5]` (rgb + hemi +
/// sun) and `c_bias[5]` (rgb + hemi + sun). The `MT_TREE_ST` / `MT_TREE_PM`
/// container vertices are stored in local space; every instance shares the
/// container and is placed by its own `xform`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OgfTreeDef {
    /// Instance transform (`Fmatrix`, 16 floats row-major; row-vector
    /// convention `p'_j = sum_i p_i * m[i][j] + m[3][j]`).
    pub xform: [[f32; 4]; 4],
    /// Colour scale (rgb + hemi + sun).
    pub c_scale: [f32; 5],
    /// Colour bias (rgb + hemi + sun).
    pub c_bias: [f32; 5],
}

impl Default for OgfTreeDef {
    fn default() -> Self {
        Self {
            xform: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
            c_scale: [1.0; 5],
            c_bias: [0.0; 5],
        }
    }
}

impl OgfTreeDef {
    /// Size of the `OGF_TREEDEF2` payload (`sizeof(Fmatrix) + 10 floats`).
    pub const PAYLOAD_LEN: usize = 104;

    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        if data.len() < Self::PAYLOAD_LEN {
            return Err(XrayError::truncated(
                "OGF_TREEDEF2",
                Self::PAYLOAD_LEN,
                data.len(),
            ));
        }
        let mut cur = Cursor::new(data);
        let mut xform = [[0.0f32; 4]; 4];
        for row in &mut xform {
            for v in row.iter_mut() {
                *v = cur.f32()?;
            }
        }
        let mut c_scale = [0.0f32; 5];
        for v in &mut c_scale {
            *v = cur.f32()?;
        }
        let mut c_bias = [0.0f32; 5];
        for v in &mut c_bias {
            *v = cur.f32()?;
        }
        Ok(Self {
            xform,
            c_scale,
            c_bias,
        })
    }

    /// Whether the stored matrix is finite (usable for transforms).
    pub fn is_finite(&self) -> bool {
        self.xform
            .iter()
            .all(|row| row.iter().all(|v| v.is_finite()))
    }

    /// Transforms a point (`Fmatrix::transform_tiny`: row-vector form,
    /// translation in row 3).
    pub fn transform_point(&self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.xform;
        [
            p[0] * m[0][0] + p[1] * m[1][0] + p[2] * m[2][0] + m[3][0],
            p[0] * m[0][1] + p[1] * m[1][1] + p[2] * m[2][1] + m[3][1],
            p[0] * m[0][2] + p[1] * m[1][2] + p[2] * m[2][2] + m[3][2],
        ]
    }

    /// Transforms a direction (`Fmatrix::transform_dir`, no translation).
    pub fn transform_dir(&self, d: [f32; 3]) -> [f32; 3] {
        let m = &self.xform;
        [
            d[0] * m[0][0] + d[1] * m[1][0] + d[2] * m[2][0],
            d[0] * m[0][1] + d[1] * m[1][1] + d[2] * m[2][1],
            d[0] * m[0][2] + d[1] * m[1][2] + d[2] * m[2][2],
        ]
    }

    /// Transforms a normal: the upper 3x3 inverse-transpose (normals of a
    /// non-uniformly scaled/rotated instance stay perpendicular to the
    /// surface). Falls back to [`OgfTreeDef::transform_dir`] for singular or
    /// non-finite matrices. The result is normalised (`[0, 1, 0]` for a
    /// degenerate input).
    pub fn transform_normal(&self, n: [f32; 3]) -> [f32; 3] {
        let m = &self.xform;
        // Linear map on column vectors is `A = M3^T` (M3 = upper 3x3 rows
        // as stored); normals need `A^-T = M3^-1`.
        let a = [
            [m[0][0], m[0][1], m[0][2]],
            [m[1][0], m[1][1], m[1][2]],
            [m[2][0], m[2][1], m[2][2]],
        ];
        let c00 = a[1][1] * a[2][2] - a[1][2] * a[2][1];
        let c01 = a[1][2] * a[2][0] - a[1][0] * a[2][2];
        let c02 = a[1][0] * a[2][1] - a[1][1] * a[2][0];
        let det = a[0][0] * c00 + a[0][1] * c01 + a[0][2] * c02;
        let out = if det.is_finite() && det.abs() > 1e-12 {
            let inv_det = 1.0 / det;
            // Inverse of `a` (rows), then multiply by `n` as a column.
            let inv = [
                [
                    c00 * inv_det,
                    (a[0][2] * a[2][1] - a[0][1] * a[2][2]) * inv_det,
                    (a[0][1] * a[1][2] - a[0][2] * a[1][1]) * inv_det,
                ],
                [
                    c01 * inv_det,
                    (a[0][0] * a[2][2] - a[0][2] * a[2][0]) * inv_det,
                    (a[0][2] * a[1][0] - a[0][0] * a[1][2]) * inv_det,
                ],
                [
                    c02 * inv_det,
                    (a[0][1] * a[2][0] - a[0][0] * a[2][1]) * inv_det,
                    (a[0][0] * a[1][1] - a[0][1] * a[1][0]) * inv_det,
                ],
            ];
            [
                inv[0][0] * n[0] + inv[0][1] * n[1] + inv[0][2] * n[2],
                inv[1][0] * n[0] + inv[1][1] * n[1] + inv[1][2] * n[2],
                inv[2][0] * n[0] + inv[2][1] * n[1] + inv[2][2] * n[2],
            ]
        } else {
            self.transform_dir(n)
        };
        let len2 = out[0] * out[0] + out[1] * out[1] + out[2] * out[2];
        if len2.is_finite() && len2 > 1e-20 {
            let inv = 1.0 / len2.sqrt();
            [out[0] * inv, out[1] * inv, out[2] * inv]
        } else {
            [0.0, 1.0, 0.0]
        }
    }
}

/// `OGF_FASTPATH` (alternate fast geometry: container + SWI).
#[derive(Debug, Clone, Default)]
pub struct OgfFastPath {
    pub container: Option<OgfGeomContainer>,
    pub swi: Option<FSlideWindowItem>,
    pub chunks: Vec<ChunkInfo>,
}

/// `Fobb` as stored per bone (`OGF_S_BONE_NAMES`): 15 floats.
#[derive(Debug, Clone, Copy)]
pub struct Fobb {
    /// 3x3 rotation matrix rows (i, j, k).
    pub rotate: [[f32; 3]; 3],
    pub translate: [f32; 3],
    pub halfsize: [f32; 3],
}

impl Default for Fobb {
    fn default() -> Self {
        Self {
            rotate: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            translate: [0.0; 3],
            halfsize: [0.0; 3],
        }
    }
}

/// One bone of `OGF_S_BONE_NAMES`.
#[derive(Debug, Clone, Default)]
pub struct OgfBone {
    pub name: String,
    /// Parent bone name; empty for the root bone.
    pub parent: String,
    pub obb: Fobb,
}

/// One bone of `OGF_S_IKDATA` (`CKinematics::Load`,
/// `xrRender/SkeletonCustom.cpp`): game material, collision shape descriptor,
/// joint limits and the bone's local bind transform (`CBoneData`).
///
/// The bind rotation is stored as `XYZ` angles in **radians** and converted
/// by `Fmatrix::setXYZi` (`setHPB(-y, -x, -z)`); the translation is the bone
/// rest offset in the parent's space. `CKinematics::LL_GetBindTransform`
/// builds the global bind pose by multiplying these down the bone hierarchy.
#[derive(Debug, Clone, Default)]
pub struct OgfBoneIk {
    /// `OGF_IKDATA_VERSION` as stored (`0` or `1`); `friction` exists from 1.
    pub version: u32,
    /// Game material name (`game_mtl_name`).
    pub game_mtl: String,
    /// `SBoneShape::type` (`stNone`, `stBox`, `stSphere`, `stCylinder`).
    pub shape_type: u16,
    /// `SBoneShape::flags`.
    pub shape_flags: u16,
    /// `EJointType` (`jtRigid`, `jtCloth`, `jtJoint`, `jtWheel`, `jtNone`, `jtSlider`).
    pub joint_type: u32,
    pub ik_flags: u32,
    /// Joint limits per axis: `[lo, hi]`.
    pub limits: [[f32; 2]; 3],
    pub spring_factor: f32,
    pub damping_factor: f32,
    pub break_force: f32,
    pub break_torque: f32,
    pub friction: f32,
    /// Rest rotation `XYZ` in radians (`setXYZi` input).
    pub rest_rotate: [f32; 3],
    /// Rest translation (bone local, model units).
    pub rest_translate: [f32; 3],
    pub mass: f32,
    pub center_of_mass: [f32; 3],
}

/// Parse the `OGF_S_IKDATA` chunk payload: one record per bone, in the same
/// order as `OGF_S_BONE_NAMES`.
pub fn parse_ikdata(data: &[u8], bone_count: usize) -> XrayResult<Vec<OgfBoneIk>> {
    parse_ik_records::<false>(data, bone_count, |_, _| {})
}

/// Active SBoneShape payload, in bone coordinates. The unused variants of
/// the on-disk union can contain arbitrary values and are never validated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BonePrimitive {
    None,
    Box {
        basis: [[f32; 3]; 3],
        center: [f32; 3],
        half: [f32; 3],
    },
    Sphere {
        center: [f32; 3],
        radius: f32,
    },
    Cylinder {
        center: [f32; 3],
        axis: [f32; 3],
        height: f32,
        radius: f32,
    },
    Unknown(u16),
}

impl BonePrimitive {
    /// Reject degenerate geometry before passing a primitive to a physics backend.
    pub fn valid(self) -> bool {
        let finite = |v: [f32; 3]| v.into_iter().all(f32::is_finite);
        let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let unit = |v| (dot(v, v) - 1.).abs() < 0.01;
        let size = |v: f32| v.is_finite() && v > 0.;
        match self {
            Self::Box {
                basis: [a, b, c],
                center,
                half,
            } => {
                finite(center)
                    && half.into_iter().all(size)
                    && [a, b, c].into_iter().all(unit)
                    && [dot(a, b), dot(b, c), dot(a, c)]
                        .into_iter()
                        .all(|d| d.abs() < 0.01)
            }
            Self::Cylinder {
                center,
                axis,
                radius,
                height,
            } => finite(center) && unit(axis) && size(height) && size(radius),
            Self::Sphere { center, radius } => finite(center) && size(radius),
            Self::None => true,
            Self::Unknown(_) => false,
        }
    }
}

/// Read the shapes and original flags in bone order. Retain the same validation
/// of record boundaries as the animation reader without changing its layout.
pub fn bone_primitives(data: &[u8], count: usize) -> XrayResult<Vec<(BonePrimitive, u16)>> {
    let mut shapes = Vec::new();
    parse_ik_records::<true>(data, count, |shape, flags| shapes.push((shape, flags)))?;
    Ok(shapes)
}

fn parse_ik_records<const READ: bool>(
    data: &[u8],
    bone_count: usize,
    mut emit: impl FnMut(BonePrimitive, u16),
) -> XrayResult<Vec<OgfBoneIk>> {
    let mut cur = Cursor::new(data);
    let mut out = Vec::with_capacity(bone_count.min(data.len() / 112));
    for _ in 0..bone_count {
        let version = cur.u32()?;
        let game_mtl = cur.string_z()?;
        // SBoneShape (packed 1): type, flags, Fobb (15 floats), Fsphere (4),
        // Fcylinder (8) = 112 bytes.
        let shape_type = cur.u16()?;
        let shape_flags = cur.u16()?;
        if READ {
            let basis = [cur.vec3()?, cur.vec3()?, cur.vec3()?];
            let center = cur.vec3()?;
            let half = cur.vec3()?;
            let sphere = BonePrimitive::Sphere {
                center: cur.vec3()?,
                radius: cur.f32()?,
            };
            let cylinder = BonePrimitive::Cylinder {
                center: cur.vec3()?,
                axis: cur.vec3()?,
                height: cur.f32()?,
                radius: cur.f32()?,
            };
            emit(
                match shape_type {
                    0 => BonePrimitive::None,
                    1 => BonePrimitive::Box {
                        basis,
                        center,
                        half,
                    },
                    2 => sphere,
                    3 => cylinder,
                    n => BonePrimitive::Unknown(n),
                },
                shape_flags,
            );
        } else {
            cur.skip(108)?;
        }
        let joint_type = cur.u32()?;
        // SJointLimit[3]: each `Fvector2 limit` + spring + damping = 16 bytes.
        let mut limits = [[0.0f32; 2]; 3];
        for l in &mut limits {
            *l = [cur.f32()?, cur.f32()?];
            cur.skip(8)?;
        }
        let spring_factor = cur.f32()?;
        let damping_factor = cur.f32()?;
        let ik_flags = cur.u32()?;
        let break_force = cur.f32()?;
        let break_torque = cur.f32()?;
        let friction = if version > 0 { cur.f32()? } else { 0.0 };
        let rest_rotate = cur.vec3()?;
        let rest_translate = cur.vec3()?;
        let mass = cur.f32()?;
        let center_of_mass = cur.vec3()?;
        out.push(OgfBoneIk {
            version,
            game_mtl,
            shape_type,
            shape_flags,
            joint_type,
            ik_flags,
            limits,
            spring_factor,
            damping_factor,
            break_force,
            break_torque,
            friction,
            rest_rotate,
            rest_translate,
            mass,
            center_of_mass,
        });
    }
    Ok(out)
}

/// Parsed OGF file.
#[derive(Debug, Clone, Default)]
pub struct OgfFile {
    pub header: OgfHeader,
    pub total_bytes: usize,
    /// Top-level chunks of this OGF stream.
    pub chunks: Vec<ChunkInfo>,
    pub desc: Option<OgfDesc>,
    pub texture: Option<OgfTexture>,
    pub vertices: Option<OgfVertices>,
    pub indices: Option<OgfIndices>,
    pub vcontainer: Option<OgfBufferRef>,
    pub icontainer: Option<OgfBufferRef>,
    pub container: Option<OgfGeomContainer>,
    pub swi: Option<FSlideWindowItem>,
    pub fastpath: Option<OgfFastPath>,
    /// Child visuals (`OGF_CHILDREN`, nested chunk streams), parsed recursively.
    pub children: Vec<OgfFile>,
    /// Child visual ids (`OGF_CHILDREN_L`).
    pub children_links: Vec<u32>,
    pub bones: Vec<OgfBone>,
    pub smparams: Option<SmParams>,
    /// Embedded `OGF_S_MOTIONS` (rare; usually in `.omf` files).
    pub motions: Option<MotionSet>,
    /// `OGF_S_MOTION_REFS` / `OGF_S_MOTION_REFS2` (names of `.omf` files).
    pub motion_refs: Vec<String>,
    /// `OGF_S_USERDATA` text (model ini).
    pub userdata: Option<String>,
    /// `OGF_S_LODS` LOD model name.
    pub lod: Option<String>,
    pub ikdata_len: Option<usize>,
    /// `OGF_S_IKDATA` records, one per bone (`OGF_S_BONE_NAMES` order).
    pub ikdata: Vec<OgfBoneIk>,
    /// `OGF_SWICONTAINER` payload length (`4` when the id is present) and the
    /// id of the `fsL_SWIS` slide-window item in `level.geom` (`FTreeVisual_PM`).
    pub swicontainer_len: Option<usize>,
    /// `OGF_SWICONTAINER` slide-window item id (`level.geom` `fsL_SWIS` index).
    pub swicontainer: Option<u32>,
    pub loddef2_len: Option<usize>,
    /// `OGF_TREEDEF2` payload length (`104` when parsed) and the parsed
    /// per-instance placement of a tree visual (`None` when absent/invalid).
    pub treedef2_len: Option<usize>,
    /// Parsed `OGF_TREEDEF2` instancing transform + colour scale/bias.
    pub treedef: Option<OgfTreeDef>,
    pub collision_vertices: Option<Vec<u8>>,
    pub collision_indices: Option<Vec<u8>>,
    /// Chunks with ids not known to this reader (id, size).
    pub unknown_chunks: Vec<(u32, usize)>,
    /// Non-fatal parse diagnostics.
    pub warnings: Vec<String>,
}

impl OgfFile {
    /// Parse an OGF byte stream (recursively parses `OGF_CHILDREN` up to depth 4).
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        Self::parse_depth(data, 0, 4)
    }

    pub fn parse_depth(data: &[u8], depth: usize, max_depth: usize) -> XrayResult<Self> {
        Self::parse_inner(data, depth, max_depth, false)
    }

    pub(crate) fn parse_level_visual(data: &[u8]) -> XrayResult<Self> {
        Self::parse_inner(data, 0, 1, true)
    }

    fn parse_inner(data: &[u8], depth: usize, max_depth: usize, level: bool) -> XrayResult<Self> {
        if data.len() > 512 * 1024 * 1024 || depth > 16 {
            return Err(XrayError::invalid("ogf", "exceeds file or nesting budget"));
        }
        let (chunks, tail_err) = if level {
            (crate::chunk::read_chunks_bounded(data, 4096)?, None)
        } else {
            read_chunks_lenient(data)
        };
        let mut out = OgfFile {
            total_bytes: data.len(),
            chunks: chunks.clone(),
            ..Default::default()
        };
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }

        // Header first (needed to interpret vertices).
        let header_chunk = chunks
            .iter()
            .find(|c| c.id == chunk_id::OGF_HEADER)
            .copied();
        let Some(hc) = header_chunk else {
            return Err(XrayError::invalid(
                "ogf",
                "no OGF_HEADER chunk (not an OGF stream?)",
            ));
        };
        if hc.compressed {
            return Err(XrayError::CompressedChunk {
                context: "ogf header",
                id: hc.id,
            });
        }
        let hdr_payload = &data[hc.offset..hc.end()];
        let header = OgfHeader::parse(hdr_payload)?;
        if header.format_version != OGF_FORMAT_VERSION {
            out.warnings.push(format!(
                "unexpected OGF format version {}",
                header.format_version
            ));
        }
        out.header = header;

        let mut motions_raw = None;
        let mut ikdata_raw = None;

        for ch in &chunks {
            if ch.compressed {
                if level {
                    return Err(XrayError::CompressedChunk {
                        context: "level visual",
                        id: ch.id,
                    });
                }
                // Unknown-compressed payloads are skipped with a warning.
                if ch.id != chunk_id::OGF_HEADER {
                    out.warnings.push(format!(
                        "chunk 0x{:X} is compressed (unsupported, skipped)",
                        ch.id
                    ));
                }
                continue;
            }
            let payload = chunk_payload(data, *ch, "ogf chunk").unwrap_or(&[]);
            match ch.id {
                chunk_id::OGF_HEADER => {}
                chunk_id::OGF_TEXTURE => match parse_texture(payload) {
                    Ok(t) => out.texture = Some(t),
                    Err(e) => out.warnings.push(format!("OGF_TEXTURE: {e}")),
                },
                chunk_id::OGF_VERTICES => match parse_vertices(payload) {
                    Ok(v) => out.vertices = Some(v),
                    Err(e) => out.warnings.push(format!("OGF_VERTICES: {e}")),
                },
                chunk_id::OGF_INDICES => match parse_indices(payload) {
                    Ok(i) => out.indices = Some(i),
                    Err(e) => out.warnings.push(format!("OGF_INDICES: {e}")),
                },
                chunk_id::OGF_SWIDATA => match FSlideWindowItem::parse(payload) {
                    Ok(s) => out.swi = Some(s),
                    Err(e) => out.warnings.push(format!("OGF_SWIDATA: {e}")),
                },
                chunk_id::OGF_VCONTAINER => match parse_buffer_ref(payload) {
                    Ok(r) => out.vcontainer = Some(r),
                    Err(e) => out.warnings.push(format!("OGF_VCONTAINER: {e}")),
                },
                chunk_id::OGF_ICONTAINER => match parse_buffer_ref(payload) {
                    Ok(r) => out.icontainer = Some(r),
                    Err(e) => out.warnings.push(format!("OGF_ICONTAINER: {e}")),
                },
                chunk_id::OGF_GCONTAINER => match parse_geom_container(payload) {
                    Ok(c) => out.container = Some(c),
                    Err(e) if level => {
                        return Err(XrayError::invalid("OGF_GCONTAINER", e.to_string()));
                    }
                    Err(e) => out.warnings.push(format!("OGF_GCONTAINER: {e}")),
                },
                chunk_id::OGF_CHILDREN => parse_children(payload, depth, max_depth, &mut out),
                chunk_id::OGF_CHILDREN_L => match parse_children_links(payload) {
                    Ok(ids) => out.children_links = ids,
                    Err(e) if level => {
                        return Err(XrayError::invalid("OGF_CHILDREN_L", e.to_string()));
                    }
                    Err(e) => out.warnings.push(format!("OGF_CHILDREN_L: {e}")),
                },
                chunk_id::OGF_S_BONE_NAMES => match parse_bones(payload) {
                    Ok(b) => out.bones = b,
                    Err(e) => out.warnings.push(format!("OGF_S_BONE_NAMES: {e}")),
                },
                chunk_id::OGF_S_SMPARAMS => match parse_smparams(payload) {
                    Ok(p) => out.smparams = Some(p),
                    Err(e) => out.warnings.push(format!("OGF_S_SMPARAMS: {e}")),
                },
                chunk_id::OGF_S_MOTIONS => motions_raw = Some(payload),
                chunk_id::OGF_S_IKDATA => {
                    out.ikdata_len = Some(payload.len());
                    ikdata_raw = Some(payload);
                }
                chunk_id::OGF_S_USERDATA => {
                    out.userdata = Some(crate::chunk::bytes_to_string(payload));
                }
                chunk_id::OGF_S_DESC => match parse_desc(payload) {
                    Ok(d) => out.desc = Some(d),
                    Err(e) => out.warnings.push(format!("OGF_S_DESC: {e}")),
                },
                chunk_id::OGF_S_MOTION_REFS => match parse_string_list(payload) {
                    Ok(list) => out.motion_refs = list,
                    Err(e) => out.warnings.push(format!("OGF_S_MOTION_REFS: {e}")),
                },
                chunk_id::OGF_S_MOTION_REFS2 => match parse_motion_refs2(payload) {
                    Ok(list) => out.motion_refs = list,
                    Err(e) => out.warnings.push(format!("OGF_S_MOTION_REFS2: {e}")),
                },
                chunk_id::OGF_S_LODS => match parse_single_string(payload) {
                    Ok(s) => out.lod = Some(s),
                    Err(e) => out.warnings.push(format!("OGF_S_LODS: {e}")),
                },
                chunk_id::OGF_FASTPATH => match parse_fastpath(payload) {
                    Ok(fp) => out.fastpath = Some(fp),
                    Err(e) => out.warnings.push(format!("OGF_FASTPATH: {e}")),
                },
                chunk_id::OGF_SWICONTAINER => {
                    out.swicontainer_len = Some(payload.len());
                    match payload.get(..4) {
                        Some(b) => {
                            out.swicontainer = Some(u32::from_le_bytes(b.try_into().unwrap()));
                        }
                        None => out.warnings.push(format!(
                            "OGF_SWICONTAINER: payload {} bytes, expected 4",
                            payload.len()
                        )),
                    }
                }
                chunk_id::OGF_LODDEF2 => out.loddef2_len = Some(payload.len()),
                chunk_id::OGF_TREEDEF2 => {
                    out.treedef2_len = Some(payload.len());
                    match OgfTreeDef::parse(payload) {
                        Ok(t) => out.treedef = Some(t),
                        Err(e) => out.warnings.push(format!("OGF_TREEDEF2: {e}")),
                    }
                }
                chunk_id::OGF_COLLISION_VERTICES => out.collision_vertices = Some(payload.to_vec()),
                chunk_id::OGF_COLLISION_INDICES => out.collision_indices = Some(payload.to_vec()),
                chunk_id::OGF_P_MAP => {
                    // Rare/legacy, kept as unknown payload.
                    out.unknown_chunks.push((ch.id, ch.size));
                }
                other => out.unknown_chunks.push((other, ch.size)),
            }
        }

        if let Some(raw) = ikdata_raw {
            if !out.bones.is_empty() {
                match parse_ikdata(raw, out.bones.len()) {
                    Ok(ik) => out.ikdata = ik,
                    Err(e) => out.warnings.push(format!("OGF_S_IKDATA: {e}")),
                }
            }
        }

        if let Some(raw) = motions_raw {
            let slots = out
                .smparams
                .as_ref()
                .map(|p| p.slot_count)
                .filter(|&s| s > 0);
            match parse_motions(raw, slots) {
                Ok(m) => out.motions = Some(m),
                Err(e) => out.warnings.push(format!("OGF_S_MOTIONS: {e}")),
            }
        }

        Ok(out)
    }

    /// Number of vertices drawn by the main geometry (inline or container).
    pub fn vertex_count(&self) -> u32 {
        if let Some(v) = &self.vertices {
            v.count
        } else if let Some(c) = &self.container {
            c.vertex.count
        } else if let Some(v) = &self.vcontainer {
            v.count
        } else {
            0
        }
    }

    /// Number of indices drawn by the main geometry (inline or container).
    pub fn index_count(&self) -> u32 {
        if let Some(i) = &self.indices {
            i.count
        } else if let Some(c) = &self.container {
            c.index.count
        } else if let Some(i) = &self.icontainer {
            i.count
        } else {
            0
        }
    }

    /// Number of triangles of the main geometry.
    pub fn triangle_count(&self) -> u32 {
        self.index_count() / 3
    }

    /// Total vertices of this visual and all parsed children (recursively).
    pub fn total_vertex_count(&self) -> u64 {
        self.vertex_count() as u64
            + self
                .children
                .iter()
                .map(|c| c.total_vertex_count())
                .sum::<u64>()
    }

    /// Total indices of this visual and all parsed children (recursively).
    pub fn total_index_count(&self) -> u64 {
        self.index_count() as u64
            + self
                .children
                .iter()
                .map(|c| c.total_index_count())
                .sum::<u64>()
    }

    /// Whether the visual has a skeleton (`OGF_S_BONE_NAMES`).
    pub fn bone_count(&self) -> usize {
        self.bones.len()
    }

    /// Shader name if an `OGF_TEXTURE` chunk is present.
    pub fn shader_name(&self) -> Option<&str> {
        self.texture.as_ref().map(|t| t.shader.as_str())
    }

    /// Texture names if an `OGF_TEXTURE` chunk is present.
    pub fn texture_names(&self) -> &[String] {
        match &self.texture {
            Some(t) => &t.textures,
            None => &[],
        }
    }
}

/// D3D9 FVF vertex size in bytes (the subset X-Ray uses, 2D texture coords).
pub fn fvf_vertex_size(fvf: u32) -> u32 {
    let mut size = if fvf & 0x4002 == 0x4002 {
        // D3DFVF_XYZW
        16
    } else {
        match fvf & 0x00e {
            0x002 => 12, // XYZ
            0x004 => 16, // XYZRHW
            0x006 => 16, // XYZB1
            0x008 => 20, // XYZB2
            0x00a => 24, // XYZB3
            0x00c => 28, // XYZB4
            0x00e => 32, // XYZB5
            _ => 0,
        }
    };
    if fvf & 0x010 != 0 {
        size += 12; // NORMAL
    }
    if fvf & 0x020 != 0 {
        size += 4; // PSIZE
    }
    if fvf & 0x040 != 0 {
        size += 4; // DIFFUSE
    }
    if fvf & 0x080 != 0 {
        size += 4; // SPECULAR
    }
    let tex_count = (fvf & 0x0000_0f00) >> 8;
    size += tex_count * 8; // 2D texcoords (D3DFVF_TEXCOORDSIZE default)
    size
}

fn parse_texture(payload: &[u8]) -> XrayResult<OgfTexture> {
    let mut cur = Cursor::new(payload);
    let textures_raw = cur.string_z()?;
    let shader = match cur.string_z() {
        Ok(s) => s,
        Err(_) => String::new(),
    };
    let textures = textures_raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .collect();
    Ok(OgfTexture {
        textures_raw,
        textures,
        shader,
    })
}

/// Kind of an OGF vertex declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexFormatKind {
    /// Skeletal vertex (`vertBoned1W`..`vertBoned4W`, `vertBonedNeutral`).
    Skeleton,
    /// D3D9 FVF declaration (static / pre-transformed geometry).
    Fvf,
}

/// Resolved layout of one OGF vertex: total stride and byte offsets of the
/// fields the decoders read (`pos`, optional `normal`, optional `uv`).
///
/// Single source of truth shared by the OGF parser (payload length checks) and
/// the readers in `gwe-app` (`statics`, skinned meshes), so the format
/// declaration is never guessed from payload divisibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexFormatInfo {
    pub kind: VertexFormatKind,
    /// Vertex size in bytes.
    pub stride: usize,
    /// Byte offset of the 3 x f32 position.
    pub pos: usize,
    /// Byte offset of the 3 x f32 normal, when present.
    pub nrm: Option<usize>,
    /// Byte offset of the 2 x f32 texture coordinates, when present.
    pub uv: Option<usize>,
    /// Short format name for reports (`FVF` for FVF declarations).
    pub name: &'static str,
}

impl VertexFormatInfo {
    /// Report name (`skel 1L ...` / `FVF 0x00000112 (32B)`).
    pub fn display_name(&self, format: u32) -> String {
        match self.kind {
            VertexFormatKind::Skeleton => self.name.to_owned(),
            VertexFormatKind::Fvf => format!("FVF 0x{format:08X} ({}B)", self.stride),
        }
    }
}

/// Resolves an OGF vertex declaration (`dwVertType`) into a validated layout.
///
/// Skeleton formats (`1L..4L`, `NL`, both the `OGF_VERTEXFORMAT_FVF_*`
/// constants and the legacy `1..4` marks) have fixed layouts; anything else is
/// a D3D9 FVF whose stride and offsets follow from its bits. An unknown FVF or
/// one without a position returns a diagnostic error.
pub fn vertex_format_info(format: u32) -> Result<VertexFormatInfo, String> {
    // Skeleton formats: (stride, pos, nrm, uv, name). The `1..4` literals are
    // legacy enum marks some exporters write instead of the constants.
    let skel: Option<(usize, usize, Option<usize>, Option<usize>, &'static str)> = match format {
        OGF_VERTEXFORMAT_FVF_1L | 1 => {
            Some((60, 0, Some(12), Some(48), "skel 1L (vertBoned1W, 60B)"))
        }
        OGF_VERTEXFORMAT_FVF_2L | 2 => {
            Some((64, 4, Some(16), Some(56), "skel 2L (vertBoned2W, 64B)"))
        }
        3 | OGF_VERTEXFORMAT_FVF_3L => {
            Some((70, 6, Some(18), Some(62), "skel 3L (vertBoned3W, 70B)"))
        }
        OGF_VERTEXFORMAT_FVF_4L | 4 => {
            Some((76, 8, Some(20), Some(68), "skel 4L (vertBoned4W, 76B)"))
        }
        OGF_VERTEXFORMAT_FVF_NL => Some((56, 0, Some(12), Some(48), "skel NL (neutral)")),
        _ => None,
    };
    if let Some((stride, pos, nrm, uv, name)) = skel {
        return Ok(VertexFormatInfo {
            kind: VertexFormatKind::Skeleton,
            stride,
            pos,
            nrm,
            uv,
            name,
        });
    }

    let stride = fvf_vertex_size(format) as usize;
    if stride == 0 {
        return Err(format!(
            "unsupported vertex format 0x{format:08X} (FVF stride 0)"
        ));
    }
    let pos_size = if format & 0x4002 == 0x4002 {
        16usize
    } else {
        match format & 0x00e {
            0x002 => 12,
            0x004 => 16,
            0x006 => 16,
            0x008 => 20,
            0x00a => 24,
            0x00c => 28,
            0x00e => 32,
            _ => {
                return Err(format!(
                    "vertex format 0x{format:08X} has no position (stride {stride})"
                ));
            }
        }
    };
    if pos_size > stride {
        return Err(format!(
            "vertex format 0x{format:08X} position ({pos_size}B) exceeds stride {stride}"
        ));
    }
    let nrm = if format & 0x010 != 0 {
        Some(pos_size)
    } else {
        None
    };
    let mut off = pos_size + if nrm.is_some() { 12 } else { 0 };
    if format & 0x020 != 0 {
        off += 4; // PSIZE
    }
    if format & 0x040 != 0 {
        off += 4; // DIFFUSE
    }
    if format & 0x080 != 0 {
        off += 4; // SPECULAR
    }
    let tex_count = (format & 0x0f00) >> 8;
    let uv = if tex_count >= 1 && off + 8 <= stride {
        Some(off)
    } else {
        None
    };
    Ok(VertexFormatInfo {
        kind: VertexFormatKind::Fvf,
        stride,
        pos: 0,
        nrm: nrm.filter(|o| *o + 12 <= stride),
        uv,
        name: "FVF",
    })
}

/// Validates a vertex declaration and payload length without reading or
/// allocating the payload: `raw_len` must cover `count * stride`.
pub fn validate_vertex_payload(
    format: u32,
    count: u32,
    raw_len: usize,
) -> XrayResult<VertexFormatInfo> {
    let info =
        vertex_format_info(format).map_err(|reason| XrayError::invalid("ogf_vertices", reason))?;
    let need = u64::from(count)
        .checked_mul(info.stride as u64)
        .ok_or_else(|| {
            XrayError::invalid(
                "ogf_vertices",
                format!("vertex count {count} * stride {} overflows", info.stride),
            )
        })?;
    if need > raw_len as u64 {
        return Err(XrayError::invalid(
            "ogf_vertices",
            format!(
                "truncated vertex payload: count {count} * stride {} = {need} bytes needed, have {raw_len} bytes (format 0x{format:08X}, {})",
                info.stride,
                info.display_name(format),
            ),
        ));
    }
    Ok(info)
}

fn parse_vertices(payload: &[u8]) -> XrayResult<OgfVertices> {
    let mut cur = Cursor::new(payload);
    let format = cur.u32()?;
    let count = cur.u32()?;
    let raw = cur.rest();
    // The declared format decides the stride; the payload length must cover
    // the whole declared vertex array. Never derive the stride from
    // divisibility: a short slice would index past its end in the decoders.
    let info = validate_vertex_payload(format, count, raw.len())?;
    Ok(OgfVertices {
        format,
        count,
        stride: info.stride as u32,
        format_name: info.display_name(format),
        raw: raw.to_vec(),
    })
}

fn parse_indices(payload: &[u8]) -> XrayResult<OgfIndices> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    let want = (count as usize)
        .checked_mul(2)
        .ok_or_else(|| XrayError::invalid("OGF_INDICES", "byte count overflow"))?;
    let raw = cur.read_bytes(want)?.to_vec();
    Ok(OgfIndices { count, raw })
}

fn parse_buffer_ref(payload: &[u8]) -> XrayResult<OgfBufferRef> {
    let mut cur = Cursor::new(payload);
    Ok(OgfBufferRef {
        id: cur.u32()?,
        base: cur.u32()?,
        count: cur.u32()?,
    })
}

fn parse_geom_container(payload: &[u8]) -> XrayResult<OgfGeomContainer> {
    let mut cur = Cursor::new(payload);
    Ok(OgfGeomContainer {
        vertex: OgfBufferRef {
            id: cur.u32()?,
            base: cur.u32()?,
            count: cur.u32()?,
        },
        index: OgfBufferRef {
            id: cur.u32()?,
            base: cur.u32()?,
            count: cur.u32()?,
        },
    })
}

fn parse_children(payload: &[u8], depth: usize, max_depth: usize, out: &mut OgfFile) {
    let (child_chunks, tail_err) = read_chunks_lenient(payload);
    if let Some(e) = tail_err {
        out.warnings.push(format!("OGF_CHILDREN stream: {e}"));
    }
    if depth >= max_depth {
        out.warnings.push(format!(
            "OGF_CHILDREN depth limit {max_depth} reached ({} children skipped)",
            child_chunks.len()
        ));
        return;
    }
    for cc in child_chunks {
        if cc.compressed {
            out.warnings
                .push(format!("child chunk 0x{:X} is compressed (skipped)", cc.id));
            continue;
        }
        let child_payload = &payload[cc.offset..cc.end()];
        match OgfFile::parse_depth(child_payload, depth + 1, max_depth) {
            Ok(child) => out.children.push(child),
            Err(e) => out.warnings.push(format!("child {cc}: {e}")),
        }
    }
}

fn parse_children_links(payload: &[u8]) -> XrayResult<Vec<u32>> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    if count as usize > 1_000_000 {
        return Err(XrayError::invalid(
            "children_l",
            format!("count {count} is too large"),
        ));
    }
    if cur.remaining() < count as usize * 4 {
        return Err(XrayError::truncated(
            "children_l",
            count as usize * 4,
            cur.remaining(),
        ));
    }
    let mut ids = Vec::with_capacity(count as usize);
    for _ in 0..count {
        ids.push(cur.u32()?);
    }
    Ok(ids)
}

fn parse_bones(payload: &[u8]) -> XrayResult<Vec<OgfBone>> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    if count > 4096 {
        return Err(XrayError::invalid(
            "bone_names",
            format!("bone count {count} is too large"),
        ));
    }
    if cur.remaining() < count as usize * 62 {
        return Err(XrayError::truncated(
            "bone_names",
            count as usize * 62,
            cur.remaining(),
        ));
    }
    let mut bones = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name = cur.string_z()?.to_ascii_lowercase();
        let parent = cur.string_z()?.to_ascii_lowercase();
        let mut rotate = [[0f32; 3]; 3];
        for row in &mut rotate {
            *row = cur.vec3()?;
        }
        let translate = cur.vec3()?;
        let halfsize = cur.vec3()?;
        bones.push(OgfBone {
            name,
            parent,
            obb: Fobb {
                rotate,
                translate,
                halfsize,
            },
        });
    }
    Ok(bones)
}

fn parse_desc(payload: &[u8]) -> XrayResult<OgfDesc> {
    let mut cur = Cursor::new(payload);
    let source_file = cur.string_z()?;
    let build_name = cur.string_z()?;
    let build_time = cur.u64().unwrap_or(0);
    let create_name = cur.string_z()?;
    let create_time = cur.u64().unwrap_or(0);
    let modif_name = cur.string_z()?;
    let modif_time = cur.u64().unwrap_or(0);
    Ok(OgfDesc {
        source_file,
        build_name,
        build_time,
        create_name,
        create_time,
        modif_name,
        modif_time,
    })
}

fn parse_single_string(payload: &[u8]) -> XrayResult<String> {
    // `r_string`: reads up to NUL / CR / LF / end of buffer (OGF_S_LODS has
    // no NUL terminator; it is written with a trailing "\r\n").
    let end = payload
        .iter()
        .position(|&b| b == 0 || b == b'\r' || b == b'\n')
        .unwrap_or(payload.len());
    Ok(crate::chunk::bytes_to_string(&payload[..end]))
}
fn parse_string_list(payload: &[u8]) -> XrayResult<Vec<String>> {
    // OGF_S_MOTION_REFS is stored as a Z-string with comma separated names
    // (read with `r_stringZ` in `ModelPool.cpp` / `SkeletonAnimated.cpp`).
    let s = parse_single_string(payload)?;
    Ok(split_names(&s))
}

fn parse_motion_refs2(payload: &[u8]) -> XrayResult<Vec<String>> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    if count as usize > 4096 {
        return Err(XrayError::invalid(
            "motion_refs2",
            format!("count {count} is too large"),
        ));
    }
    if cur.remaining() < count as usize {
        return Err(XrayError::truncated(
            "motion_refs2",
            count as usize,
            cur.remaining(),
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(cur.string_z()?);
    }
    Ok(out)
}

fn split_names(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_owned())
        .collect()
}

fn parse_fastpath(payload: &[u8]) -> XrayResult<OgfFastPath> {
    let (chunks, tail_err) = read_chunks_lenient(payload);
    let mut fp = OgfFastPath {
        chunks,
        ..Default::default()
    };
    for ch in &fp.chunks {
        if ch.compressed {
            continue;
        }
        let p = &payload[ch.offset..ch.end()];
        match ch.id {
            chunk_id::OGF_GCONTAINER => {
                if let Ok(c) = parse_geom_container(p) {
                    fp.container = Some(c);
                }
            }
            chunk_id::OGF_SWIDATA => {
                if let Ok(s) = FSlideWindowItem::parse(p) {
                    fp.swi = Some(s);
                }
            }
            _ => {}
        }
    }
    let _ = tail_err;
    Ok(fp)
}

#[test]
fn sphere_record_checks_size_flags_and_truncation() {
    let mut data = [0u8; 229];
    data[5] = 2;
    data[7] = 4;
    data[81..85].copy_from_slice(&0.5f32.to_le_bytes());
    let shapes = bone_primitives(&data, 1).unwrap();
    assert_eq!(shapes[0].1, 4);
    assert!(matches!(
        shapes[0].0,
        BonePrimitive::Sphere { radius: 0.5, .. }
    ));
    assert!(shapes[0].0.valid());
    data[81..85].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(!bone_primitives(&data, 1).unwrap()[0].0.valid());
    assert!(bone_primitives(&data[..228], 1).is_err());
}
