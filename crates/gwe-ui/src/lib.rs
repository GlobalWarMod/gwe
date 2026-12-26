//! `gwe-ui` — new GWE UI core (UI-1, decision D19).
//!
//! CPU-only retained UI: tree → taffy layout → parley/swash text shaping and
//! glyph atlas → POD [`draw::UiDrawList`]. No GPU/wgpu types are used here
//! (contract R10).
//!
//! Pipeline:
//! 1. Build a [`tree::UiTree`] with [`tree::UiTree::view`], [`tree::UiTree::text`],
//!    [`tree::UiTree::image`], [`tree::UiTree::button`], [`tree::UiTree::spacer`]
//!    and [`tree::NodeProps`] builders (units in `dp`).
//! 2. [`layout::LayoutEngine::layout`] computes cached [`layout::UiLayout`]
//!    (physical-pixel rects) for a viewport and user scale.
//! 3. [`draw::UiDrawList::build_into`] emits vertices/indices/batches using a
//!    [`text::TextShaper`] (parley shaping cache + swash glyph atlas).
//! 4. Hit-testing and focus traversal live on [`tree::UiTree`].
//!
//! Legacy GW XML import (`quick-xml`/`ab_glyph`/`fonts.ltx`) lives in the
//! separate `gwe-ui-xray` crate.

pub mod dialog;
pub mod draw;
pub mod fields;
pub mod hud;
pub mod layout;
pub mod style;
pub mod text;
pub mod console;
pub mod log_window;
pub mod save_menu;
pub mod registry;
pub mod stats_overlay;

pub mod tree;
pub mod units;
pub mod widgets;

pub use registry::{
    widget_value, HudWidgetDef, ScreenDef, UiRegistries, WidgetDef, WidgetKind,
};

pub use draw::{
    emit_nine_slice_quads, ClipRange, TextBatch, TextureBatch, UiDrawList, UiVertex, MODE_QUAD,
    MODE_SDF, MODE_SOLID, MODE_TEXT, SOLID_TEXTURE,
};
pub use layout::{LayoutEngine, UiLayout};
pub use tree::rect_inside;
pub use style::{
    Border, Color, EdgeInsets, ResolvedStyle, State, Style, StyleOverride, TextAlign, TextStyle,
    TextWrap, Theme, Tokens,
};
pub use text::{
    AtlasInfo, AtlasPage, AtlasPageUpdate, FontBook, GlyphInfo, ShapeRequest, ShapedGlyph,
    ShapedLine, ShapedText, TextCacheStats, TextRun, TextShaper, ATLAS_LARGE_PAGE_SIZE,
    ATLAS_PAGE_SIZE, MAX_INTERNED_TEXTS, MAX_INTERNED_TEXT_BYTES, MAX_RUN_SIGNATURES,
    MAX_SHAPED_ENTRIES,
};
pub use tree::{
    AlignItems, Anchor, AnchorH, AnchorV, Display, FlexDirection, FlexProps, ImageData,
    JustifyContent, NodeId, NodeKind, NodeProps, UiNode, UiTree, When,
};
pub use units::{Dimension, Rect, UiScale};
pub use fields::{
    ComboBoxData, EditBoxData, ProgressBarData, TextInput, UiWidgetEvent, EDITBOX_BLINK_PERIOD,
};
pub use widgets::{
    CheckboxData, ModalData, PointerButton, ScrollData, SliderData, TabsData, TooltipData,
    UiAction, UiEvent, UiEventResult, UiKey, VirtualListData, VirtualListMetrics,
};
pub use dialog::{
    build_dialog, DialogModel, DialogNav, DialogNodes, DialogReplyRow, DIALOG_PANEL_HEIGHT,
    DIALOG_PANEL_WIDTH, DIALOG_PHRASE_HEIGHT, DIALOG_ROW_HEIGHT, LOCKED_MARK,
};
pub use console::{
    build_console, ConsoleInput, ConsoleLine, ConsoleLineKind, ConsoleMetrics, ConsoleModel,
    ConsoleNodes, ConsoleOutcome, ConsoleUiState, Suggestion, CONSOLE_FONT_SIZE,
    CONSOLE_HISTORY_LIMIT, CONSOLE_MAX_COMPLETIONS, CONSOLE_PAGE_LINES, CONSOLE_ROW_HEIGHT,
    MAX_CONSOLE_FONT_SCALE, MIN_CONSOLE_FONT_SCALE,
};
pub use log_window::{
    build_log_window, LogLineKind, LogWindowLine, LogWindowModel, LogWindowNodes, LogWindowState,
    LOG_WINDOW_PAGE_LINES, LOG_WINDOW_TITLE,
};
pub use stats_overlay::{
    build_stats_overlay, fps_color, window_stats, FrameSample, OverlayMode, StatsLineKind,
    StatsOverlay, StatsOverlayNodes, WindowStats, HITCH_16_MS, HITCH_33_MS, MAX_GPU_PASSES,
    STATS_EMA_TAU_SECS, STATS_OVERLAY_FONT_SIZE, STATS_OVERLAY_GAP, STATS_OVERLAY_MARGIN,
    STATS_OVERLAY_PADDING, STATS_OVERLAY_ROW_HEIGHT, STATS_RING_LEN, STATS_SPARK_LEN,
    STATS_TEXT_REFRESH_SECS,
};
pub use save_menu::{
    build_save_menu, SaveMenuModel, SaveMenuNodes, SaveSlotRow, AUTOSAVE_MARK, INVALID_MARK,
    QUICK_MARK, SAVE_DETAIL_HEIGHT, SAVE_PANEL_HEIGHT, SAVE_PANEL_WIDTH, SAVE_ROW_HEIGHT,
};
