//! X-Ray / GlobalWar format readers built on the `gwe-assets` contract.
//!
//! Formats (see `gwe/plans/01-assets-compat.md`):
//!
//! | Module | Format | Reference (`xray-16/src`) |
//! |---|---|---|
//! | [`dds`] | `.dds` header + first-mip RGBA8 decode (BC1..BC5, masked, DX10) | `xrRender/TextureDescrManager.*` |
//! | [`ogf`] | `.ogf` visual geometry (chunks, bones, textures, SWI, children) | `xrCore/FMesh.hpp`, `xrRender/FBasicVisual.cpp`, `FVisual.cpp`, `FProgressive.cpp`, `SkeletonCustom.cpp` |
//! | [`omf`] | `.omf` skeleton motion files (`S_SMPARAMS` + `S_MOTIONS`) | `xrCore/Animation/SkeletonMotions.cpp` |
//! | [`skeleton`] | shared skeleton motion params / motion defs / key channels | `xrCore/Animation/SkeletonMotions.*` |
//! | [`thm`] | `.thm` texture parameter files (`STextureParams`) | `xrRender/ETextureParams.*`, `TextureDescrManager.cpp` |
//! | [`level`] | `level.geom`, `level` (shaders/visuals/sectors), `level.cform`, `level.ai`, `level.game`, `level.spawn`, `all.spawn` | `Common/LevelStructure.hpp`, `xrRender_R2/r2_loader.cpp`, `xrCDB/xr_area.cpp` |
//! | [`materials`] | level texture scan (`lmap#*.dds`, LODs, details) + material resolution to `.dds`/`.thm` | `xrRender_R2/r2_loader.cpp`, `xrRender/ResourceManager.cpp`, `TextureDescrManager.cpp` |
//! | [`chunk`] | X-Ray chunk container (`u32 id`, `u32 size`, payload) + cursor | `xrCore/FS.cpp` |
//! | [`portal`] | sector / portal graph + conservative portal culling | `xrRender/r__sector.*`, `CPortalTraverser` |
//! | [`bc_mips`] | BC1..BC5 mip chain generation for no-mip DDS files | `xrRender/TextureDescrManager.*` |

pub mod bc_mips;
pub mod bounds;
pub mod chunk;
pub mod dds;
pub mod error;
pub mod level;
pub mod materials;
pub mod ogf;
pub mod omf;
pub mod shader_inventory;
pub mod skeleton;
pub mod portal;
pub mod thm;

pub use chunk::{ChunkInfo, Cursor};
pub use bounds::{
    assign_sectors, compute_sector_bounds, compute_visual_bounds, cull_visuals,
    cull_visuals_sphere, verify_visual_bounds, visible_batch_count, BoundsSource, CullStats,
    Frustum, LevelBounds, SectorAssignment, SectorBounds, VertexBoundsStats, VisualBounds,
};
pub use dds::{
    dds_cube_atlas, DdsCubeAtlas, DdsCubeInfo, DdsFile, DdsFormatClass, DdsHeader, DdsMip,
    DdsMipChain, DdsPixelFormat,
};
pub use error::{XrayError, XrayResult};
pub use level::{
    is_lightmap_name, AllSpawnHeader, CformFace, CformMesh, GeomIndexBuffer, GeomVertexBuffer,
    LevelAiHeader, LevelFile, LevelGeom, LevelGame, LevelPortal, LevelSector, LevelShader,
    LevelVisual, MaterialGroup, MaterialRange, SpawnSummary, VertexElement,
};
pub use materials::{
    parse_lmap_name, DdsInfo, LevelTextureFile, LevelTextures, LmapKey, MaterialResolver,
    ResolvedMaterial, ThmInfo,
};
pub use ogf::{
    FSlideWindow, FSlideWindowItem, OgfBone, OgfBoneIk, OgfDesc, OgfFastPath, OgfFile,
    OgfGeomContainer, OgfHeader, OgfIndices, OgfTexture, OgfVertices,
};
pub use omf::OmfFile;
pub use shader_inventory::{ShaderInventory, ShaderName};
pub use skeleton::{MotionChannel, MotionChunk, MotionDef, MotionMark, MotionSet, SmBone, SmParams};
pub use thm::ThmFile;

pub use bc_mips::{decode_bc_level, encode_bc, generate_bc_mips, BcMipLevel};
pub use portal::{
    visible_visuals, PortalCamera, PortalCullStats, PortalCuller, PortalNode, SectorGraph,
    SectorGraphStats, SectorNode, SectorPortal, VisibleVisualStats,
};
