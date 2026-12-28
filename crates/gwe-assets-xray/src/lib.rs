//! | [`details`] | `level.details` detail objects, slot grid + slot decompression | `xrRender/DetailFormat.h`, `DetailModel.cpp`, `DetailManager*.cpp` |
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
pub mod details;
pub mod dds;
pub mod error;
pub mod footsteps;
pub mod level;
pub mod materials;
pub mod ogf;
pub mod omf;
pub mod shader_inventory;
pub mod skeleton;
pub mod portal;
pub mod thm;
pub mod vegetation;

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
pub use details::{
    decompress_slot, d_size_for_density, bwdither_map, cell_slots, dither_map, DetailInstance,
    DetailModel, DetailSlot, DetailVertex, DetailsError, DetailsFile, DetailsHeader,
    DetailsInstances, DetailsResult, DecompressOptions, SplitMix64, DETAIL_CELL_SIZE,
    DETAIL_CELL_SLOTS, DETAIL_DITHER_LEVELS, DETAIL_HEADER_BYTES, DETAIL_OBJ_IN_SLOT,
    DETAIL_SLOT_BYTES, DETAIL_SLOT_ID_EMPTY, DETAIL_SLOT_SIZE, DETAIL_SLOT_SIZE_2,
    DETAIL_VERSION, DETAIL_VERTEX_BYTES, DEFAULT_DETAIL_DENSITY, DEFAULT_DETAIL_HEIGHT,
    DO_NO_WAVING, MAX_DETAIL_DENSITY, MIN_DETAIL_DENSITY, SHADER_BLEND, SHADER_SET,
    TEXTURE_ATLAS,
};
pub use error::{XrayError, XrayResult};
pub use level::{
    is_lightmap_name, select_swi_window, validate_cform_aabb, validate_swi_window,
    AllSpawnHeader, CheckedIndexRange, CheckedSwiWindow, CformFace, CformMesh, GeomIndexBuffer,
    GeomVertexBuffer, LevelAiHeader, LevelFile, LevelGeom, LevelGame, LevelPortal, LevelSector,
    LevelShader, LevelVisual, MaterialGroup, MaterialRange, SpawnSummary, SwiIndexView,
    SwiRangeError, SwiWindowError, SwiWindowSelection, VertexElement, CFORM_SUPPORTED_VERSIONS,
    HDR_CFORM_SIZE, MAX_CFORM_MEMORY_BYTES,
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
pub use vegetation::{
    build_cform_trimesh, build_solid_trimesh, classify_cform, classify_cform_detailed,
    duplicate_face_stats, foliage_triangles, is_foliage_material_name, parse_gamemtl_lenient,
    point_triangle_dist2, triangle_is_degenerate, ClassificationSource, CformRejects,
    CformSurface, CformTrimesh, CformVegetation, DuplicateFaceStats, FaceReject, FoliageField,
    GameMaterial, GameMaterials, MaterialClassStats, MaterialTable, RejectedFace,
    CFORM_MATERIAL_ID_MAX, DEGENERATE_TRIANGLE_REL, FALLBACK_FOLIAGE_IDS, FALLBACK_MIN_AVG_AREA,
    FALLBACK_MIN_FACES, FALLBACK_MIN_VERTICAL_FRAC, FOLIAGE_CELL_SIZE, FOLIAGE_MARGIN,
    GAMEMTL_CHUNK_FLAGS, GAMEMTL_CHUNK_MAIN, GAMEMTLS_CHUNK_MTLS, REJECT_SAMPLE_LIMIT,
};

pub use bc_mips::{decode_bc_level, encode_bc, generate_bc_mips, BcMipLevel};
pub use portal::{
    visible_visuals, PortalCamera, PortalCullStats, PortalCuller, PortalNode, SectorGraph,
    SectorGraphStats, SectorNode, SectorPortal, VisibleVisualStats,
};
