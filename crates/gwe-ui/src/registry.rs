//! UI registries: widget kinds, screens, themes and HUD widgets (plan 45 §4.9,
//! API-2a).
//!
//! The retained UI pipeline ([`crate::tree`], [`crate::layout`],
//! [`crate::draw`]) and the built-in screen builders are untouched; this
//! module adds owner-tagged registries over the built-in tables:
//!
//! * [`UiRegistries::builtin`] registers the **15** widget kinds of
//!   [`NodeKind`] (`view`, `text`, `image`, `button`, `spacer`, `scroll`,
//!   `virtual_list`, `slider`, `checkbox`, `tabs`, `modal`, `tooltip`,
//!   `edit_box`, `combo_box`, `progress_bar`), the
//!   **7** built-in screens (`hud`, `inventory`, `dialog`, `console`,
//!   `log_window`, `save_menu`, `stats_overlay`), the default theme as a
//!   [`ProviderSlot`] provider (`default`) and the **8** built-in HUD widgets
//!   as an ordered [`ListRegistry`] (draw order = list order).
//! * Addons register widgets/screens/themes/HUD widgets with
//!   [`UiRegistries::register_widget`], [`UiRegistries::register_screen`],
//!   [`UiRegistries::register_theme`] and
//!   [`UiRegistries::register_hud_widget`]; `remove_owner` drops them on
//!   unload.
//! * [`widget_value`] projects a widget definition to a patchable
//!   [`gwe_registry::Value`] map for `PatchLayer` data patches.
//!
//! Wiring `gwe.ui.*` (`screen/overlay/theme` hooks, declarative HUD widgets)
//! onto these registries is API-2b.

use gwe_registry::{
    Ctx, HubError, ListId, ListRegistry, Owner, ProviderSlot, Registry, RegistryError,
    RegistryHub, RegistryRef, RegisterOutcome, Value,
};

use crate::style::Theme;
use crate::tree::NodeKind;

/// Builtin provider id of the built-in UI tables.
pub const BUILTIN_PROVIDER: &str = "gwe-ui";

/// Kind of a UI widget (mirrors the 15 [`NodeKind`] variants).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WidgetKind {
    /// Plain container view.
    View,
    /// Text node.
    Text,
    /// Image node.
    Image,
    /// Button node.
    Button,
    /// Empty spacer.
    Spacer,
    /// Clipping scroll container.
    Scroll,
    /// Virtualised list.
    VirtualList,
    /// Slider.
    Slider,
    /// Checkbox.
    Checkbox,
    /// Tab header row.
    Tabs,
    /// Modal overlay.
    Modal,
    /// Tooltip overlay.
    Tooltip,
    /// Single-line text box.
    EditBox,
    /// Drop-down list.
    ComboBox,
    /// Progress bar.
    ProgressBar,
}

impl WidgetKind {
    /// Every widget kind in declaration order (the order of [`NodeKind`]).
    pub const ALL: &'static [WidgetKind] = &[
        WidgetKind::View,
        WidgetKind::Text,
        WidgetKind::Image,
        WidgetKind::Button,
        WidgetKind::Spacer,
        WidgetKind::Scroll,
        WidgetKind::VirtualList,
        WidgetKind::Slider,
        WidgetKind::Checkbox,
        WidgetKind::Tabs,
        WidgetKind::Modal,
        WidgetKind::Tooltip,
        WidgetKind::EditBox,
        WidgetKind::ComboBox,
        WidgetKind::ProgressBar,
    ];

    /// Stable snake_case name (`view`, `virtual_list`, ...).
    pub const fn name(self) -> &'static str {
        match self {
            WidgetKind::View => "view",
            WidgetKind::Text => "text",
            WidgetKind::Image => "image",
            WidgetKind::Button => "button",
            WidgetKind::Spacer => "spacer",
            WidgetKind::Scroll => "scroll",
            WidgetKind::VirtualList => "virtual_list",
            WidgetKind::Slider => "slider",
            WidgetKind::Checkbox => "checkbox",
            WidgetKind::Tabs => "tabs",
            WidgetKind::Modal => "modal",
            WidgetKind::Tooltip => "tooltip",
            WidgetKind::EditBox => "edit_box",
            WidgetKind::ComboBox => "combo_box",
            WidgetKind::ProgressBar => "progress_bar",
        }
    }

    /// Parses [`WidgetKind::name`].
    pub fn from_name(name: &str) -> Option<WidgetKind> {
        let lowered = name.trim().to_ascii_lowercase();
        WidgetKind::ALL.iter().copied().find(|k| k.name() == lowered)
    }

    /// Kind of a concrete node value.
    pub fn from_node_kind(kind: &NodeKind) -> Self {
        match kind {
            NodeKind::View => WidgetKind::View,
            NodeKind::Text(_) => WidgetKind::Text,
            NodeKind::Image(_) => WidgetKind::Image,
            NodeKind::Button(_) => WidgetKind::Button,
            NodeKind::Spacer => WidgetKind::Spacer,
            NodeKind::Scroll(_) => WidgetKind::Scroll,
            NodeKind::VirtualList(_) => WidgetKind::VirtualList,
            NodeKind::Slider(_) => WidgetKind::Slider,
            NodeKind::Checkbox(_) => WidgetKind::Checkbox,
            NodeKind::Tabs(_) => WidgetKind::Tabs,
            NodeKind::Modal(_) => WidgetKind::Modal,
            NodeKind::Tooltip(_) => WidgetKind::Tooltip,
            NodeKind::EditBox(_) => WidgetKind::EditBox,
            NodeKind::ComboBox(_) => WidgetKind::ComboBox,
            NodeKind::ProgressBar(_) => WidgetKind::ProgressBar,
        }
    }

    /// True for overlay kinds (modal, tooltip).
    pub const fn is_overlay(self) -> bool {
        matches!(self, WidgetKind::Modal | WidgetKind::Tooltip)
    }
}

/// One registered widget kind (plan 45 §4.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidgetDef {
    /// Kind of the widget.
    pub kind: WidgetKind,
    /// Stable name (`view`, `virtual_list`, ...).
    pub name: String,
    /// True when the kind is drawn in the overlay pass.
    pub overlay: bool,
    /// True when the widget handles pointer/keyboard input itself.
    pub interactive: bool,
}

/// One registered screen (plan 45 §4.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenDef {
    /// Screen id (`hud`, `inventory`, `dialog`, `console`, ...).
    pub name: String,
    /// Builder function name in this crate (`build_hud`, ...).
    pub builder: String,
    /// True when the screen is an overlay above the gameplay HUD.
    pub overlay: bool,
    /// Base order of the screen (ascending; overlays sit above).
    pub order: i32,
}

/// One HUD widget contribution (draw order = list order, plan 45 §4.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudWidgetDef {
    /// Widget id (`hp_bar`, `ammo_panel`, `crosshair`, ...).
    pub id: String,
    /// Anchor name (`top_left`, `bottom_left`, `center`, `bottom_right`,
    /// `bottom_center`).
    pub anchor: String,
    /// Draw layer (`0` = behind, higher = above).
    pub layer: i32,
}

/// Built-in screens: `(name, builder, overlay, order)`.
const BUILTIN_SCREENS: &[(&str, &str, bool, i32)] = &[
    ("hud", "build_hud", false, 0),
    ("inventory", "build_inventory", false, 10),
    ("dialog", "build_dialog", true, 20),
    ("console", "build_console", true, 30),
    ("log_window", "build_log_window", true, 40),
    ("save_menu", "build_save_menu", true, 50),
    ("stats_overlay", "build_stats_overlay", true, 60),
];

/// Built-in HUD widgets: `(id, anchor, layer)` in draw order.
const BUILTIN_HUD_WIDGETS: &[(&str, &str, i32)] = &[
    ("damage_flash", "fullscreen", 0),
    ("crosshair", "center", 1),
    ("hp_bar", "bottom_left", 2),
    ("stamina_bar", "bottom_left", 3),
    ("ammo_panel", "bottom_right", 4),
    ("money_readout", "top_right", 5),
    ("popups", "top_center", 6),
    ("hint_bar", "bottom_center", 7),
];

/// Interactive widget kinds (accept input through the node handler).
fn is_interactive(kind: WidgetKind) -> bool {
    matches!(
        kind,
        WidgetKind::Button
            | WidgetKind::Scroll
            | WidgetKind::VirtualList
            | WidgetKind::Slider
            | WidgetKind::Checkbox
            | WidgetKind::Tabs
            | WidgetKind::EditBox
            | WidgetKind::ComboBox
    )
}

/// UI widget, screen, theme and HUD-widget registries (plan 45 §4.9).
#[derive(Clone, Debug)]
pub struct UiRegistries {
    widgets: Registry<String, WidgetDef>,
    screens: Registry<String, ScreenDef>,
    themes: ProviderSlot<Theme>,
    hud_widgets: ListRegistry<HudWidgetDef>,
}

impl Default for UiRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl UiRegistries {
    /// Empty registries (no theme provider yet).
    pub fn empty() -> Self {
        Self {
            widgets: Registry::new("ui_widgets"),
            screens: Registry::new("ui_screens"),
            themes: ProviderSlot::new("ui.theme"),
            hud_widgets: ListRegistry::new("ui_hud_widgets"),
        }
    }

    /// Registries pre-populated with the built-in widget kinds, screens,
    /// default theme and HUD widgets (dogfooding: builtins are registered
    /// through the same calls addons use).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, kind) in WidgetKind::ALL.iter().enumerate() {
            let def = WidgetDef {
                kind: *kind,
                name: kind.name().to_string(),
                overlay: kind.is_overlay(),
                interactive: is_interactive(*kind),
            };
            let _ = out.widgets.register_ordered(
                kind.name().to_string(),
                def,
                index as i32,
                &mut ctx,
            );
        }
        for (index, (name, builder, overlay, order)) in BUILTIN_SCREENS.iter().enumerate() {
            let def = ScreenDef {
                name: (*name).to_string(),
                builder: (*builder).to_string(),
                overlay: *overlay,
                order: *order,
            };
            let _ = out.screens.register_ordered(
                (*name).to_string(),
                def,
                index as i32,
                &mut ctx,
            );
        }
        let _ = out
            .themes
            .register_ordered("default", Theme::default(), 0, &mut ctx);
        for (id, anchor, layer) in BUILTIN_HUD_WIDGETS {
            out.hud_widgets.push(
                HudWidgetDef {
                    id: (*id).to_string(),
                    anchor: (*anchor).to_string(),
                    layer: *layer,
                },
                *layer,
                &mut ctx,
            );
        }
        out
    }

    /// Register (or override) a widget kind in the context scope.
    pub fn register_widget(
        &mut self,
        def: WidgetDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.widgets.register(key, def, ctx)
    }

    /// Register (or override) a screen in the context scope.
    pub fn register_screen(
        &mut self,
        def: ScreenDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.screens.register(key, def, ctx)
    }

    /// Register (or override) a theme provider in the context scope.
    pub fn register_theme(
        &mut self,
        id: &str,
        theme: Theme,
        order: i32,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.themes.register_ordered(id, theme, order, ctx)
    }

    /// Append a HUD widget contribution; returns its list handle.
    pub fn register_hud_widget(&mut self, def: HudWidgetDef, ctx: &mut Ctx) -> ListId {
        let layer = def.layer;
        self.hud_widgets.push(def, layer, ctx)
    }

    /// Widget kind definition by name (ASCII case-insensitive).
    pub fn widget(&self, name: &str) -> Option<&WidgetDef> {
        self.widgets.get(&name.to_ascii_lowercase())
    }

    /// Screen definition by name (ASCII case-insensitive).
    pub fn screen(&self, name: &str) -> Option<&ScreenDef> {
        self.screens.get(&name.to_ascii_lowercase())
    }

    /// Theme provider by id.
    pub fn theme(&self, id: &str) -> Option<&Theme> {
        self.themes.get(id)
    }

    /// Active theme provider (`id`, `theme`): the pinned one or the
    /// highest-order registered provider.
    pub fn active_theme(&self) -> Option<(&str, &Theme)> {
        self.themes.active_provider()
    }

    /// Number of registered widget kinds.
    pub fn len(&self) -> usize {
        self.widgets.len()
    }

    /// True when no widget kind is registered.
    pub fn is_empty(&self) -> bool {
        self.widgets.is_empty()
    }

    /// Number of registered screens.
    pub fn screen_count(&self) -> usize {
        self.screens.len()
    }

    /// Number of registered theme providers.
    pub fn theme_count(&self) -> usize {
        self.themes.len()
    }

    /// Number of registered HUD widgets.
    pub fn hud_widget_count(&self) -> usize {
        self.hud_widgets.len()
    }

    /// Underlying widget registry.
    pub fn widgets(&self) -> &Registry<String, WidgetDef> {
        &self.widgets
    }

    /// Mutable access to the widget registry.
    pub fn widgets_mut(&mut self) -> &mut Registry<String, WidgetDef> {
        &mut self.widgets
    }

    /// Underlying screen registry.
    pub fn screens(&self) -> &Registry<String, ScreenDef> {
        &self.screens
    }

    /// Mutable access to the screen registry.
    pub fn screens_mut(&mut self) -> &mut Registry<String, ScreenDef> {
        &mut self.screens
    }

    /// Underlying theme slot.
    pub fn themes(&self) -> &ProviderSlot<Theme> {
        &self.themes
    }

    /// Mutable access to the theme slot.
    pub fn themes_mut(&mut self) -> &mut ProviderSlot<Theme> {
        &mut self.themes
    }

    /// Underlying HUD-widget list.
    pub fn hud_widgets(&self) -> &ListRegistry<HudWidgetDef> {
        &self.hud_widgets
    }

    /// Mutable access to the HUD-widget list.
    pub fn hud_widgets_mut(&mut self) -> &mut ListRegistry<HudWidgetDef> {
        &mut self.hud_widgets
    }

    /// Owner of a widget entry, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.widgets
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every widget/screen/theme/HUD widget owned by `owner`. Returns
    /// `(widgets, screens, themes, hud_widgets)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize, usize) {
        (
            self.widgets.remove_owner(owner),
            self.screens.remove_owner(owner),
            self.themes.remove_owner(owner),
            self.hud_widgets.remove_owner(owner),
        )
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-ui`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-ui.registries", self)
    }
}

/// Project a widget definition to a patchable [`Value`] map (`name`,
/// `overlay`, `interactive`).
pub fn widget_value(def: &WidgetDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("overlay", Value::Bool(def.overlay)),
        ("interactive", Value::Bool(def.interactive)),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_12_widget_kinds_7_screens_1_theme_and_8_hud_widgets() {
        let reg = UiRegistries::builtin();
        assert_eq!(WidgetKind::ALL.len(), 15);
        assert_eq!(reg.len(), 15);
        assert_eq!(reg.screen_count(), 7);
        assert_eq!(reg.theme_count(), 1);
        assert_eq!(reg.hud_widget_count(), 8);
        // Widgets in NodeKind declaration order.
        assert_eq!(
            reg.widgets().iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            WidgetKind::ALL.iter().map(|k| k.name()).collect::<Vec<_>>()
        );
        let text = reg.widget("text").unwrap();
        assert_eq!(text.kind, WidgetKind::Text);
        assert!(!text.interactive && !text.overlay);
        assert!(reg.widget("MODAL").unwrap().overlay);
        assert!(reg.widget("slider").unwrap().interactive);
        assert!(reg.widget("nope").is_none());
        for kind in WidgetKind::ALL {
            let defined = reg.widget(kind.name()).expect("builtin widget kind");
            assert_eq!(WidgetKind::from_name(kind.name()), Some(*kind));
            assert_eq!(defined.kind, *kind);
            assert_eq!(defined.overlay, kind.is_overlay());
        }
        assert_eq!(
            WidgetKind::from_node_kind(&NodeKind::Spacer),
            WidgetKind::Spacer
        );
        assert_eq!(
            WidgetKind::from_node_kind(&NodeKind::Text(String::new())),
            WidgetKind::Text
        );
        assert_eq!(reg.owner_of("text"), Some(&Owner::builtin(BUILTIN_PROVIDER)));
        assert!(reg.widgets().conflicts().is_empty());
        // Screens.
        let hud = reg.screen("hud").unwrap();
        assert_eq!(hud.builder, "build_hud");
        assert!(!hud.overlay);
        assert_eq!(hud.order, 0);
        let console = reg.screen("console").unwrap();
        assert!(console.overlay);
        assert!(reg.screen("dialog").unwrap().overlay);
        assert!(reg.screen("save_menu").unwrap().overlay);
        assert!(reg.screen("stats_overlay").unwrap().overlay);
        assert!(reg.screen("log_window").unwrap().overlay);
        assert!(!reg.screen("inventory").unwrap().overlay);
        assert!(reg.screen("nope").is_none());
        // Theme slot.
        assert_eq!(reg.themes().active_id(), Some("default"));
        let (id, theme) = reg.active_theme().unwrap();
        assert_eq!(id, "default");
        assert_eq!(theme.tokens.font_size_body, 16.0);
        assert!(reg.theme("default").is_some());
        assert!(reg.theme("missing").is_none());
        // HUD widgets in draw order.
        let ids: Vec<&str> = reg
            .hud_widgets()
            .iter()
            .map(|entry| entry.value.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "damage_flash",
                "crosshair",
                "hp_bar",
                "stamina_bar",
                "ammo_panel",
                "money_readout",
                "popups",
                "hint_bar"
            ]
        );
        assert_eq!(reg.hud_widgets().iter().next().unwrap().owner, Owner::builtin(BUILTIN_PROVIDER));
    }

    #[test]
    fn addon_screen_theme_hud_widget_added_and_removed_via_scope() {
        let mut reg = UiRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let before = (
            reg.len(),
            reg.screen_count(),
            reg.theme_count(),
            reg.hud_widget_count(),
        );
        assert_eq!(
            reg.register_screen(
                ScreenDef {
                    name: "pda".into(),
                    builder: "my_mod_pda".into(),
                    overlay: true,
                    order: 15,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.screen("pda").unwrap().builder, "my_mod_pda");
        assert_eq!(reg.screen_count(), before.1 + 1);
        let mut light = Theme::default();
        light.tokens.font_size_body = 18.0;
        assert_eq!(
            reg.register_theme("light", light, 10, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.theme_count(), 2);
        // Higher order provider wins automatically.
        assert_eq!(reg.themes().active_id(), Some("light"));
        assert_eq!(reg.active_theme().unwrap().1.tokens.font_size_body, 18.0);
        // Pin the default provider explicitly, then drop the pin.
        reg.themes_mut().select(Some("default")).unwrap();
        assert_eq!(reg.active_theme().unwrap().0, "default");
        reg.themes_mut().select(None).unwrap();
        let id = reg.register_hud_widget(
            HudWidgetDef {
                id: "radar".into(),
                anchor: "top_right".into(),
                layer: 8,
            },
            &mut ctx,
        );
        assert_eq!(reg.hud_widget_count(), before.3 + 1);
        assert_eq!(reg.hud_widgets().get(id).unwrap().id, "radar");
        // Scope cleanup removes everything the addon added.
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), (0, 1, 1, 1));
        assert_eq!(
            (
                reg.len(),
                reg.screen_count(),
                reg.theme_count(),
                reg.hud_widget_count()
            ),
            before
        );
        assert!(reg.screen("pda").is_none());
        assert!(reg.theme("light").is_none());
        assert_eq!(reg.themes().active_id(), Some("default"));
        assert!(reg.screen("hud").is_some(), "builtins stay");
    }

    #[test]
    fn conflict_policies_on_override_and_deny() {
        let mut reg = UiRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut def = reg.widget("button").unwrap().clone();
        def.interactive = false;
        assert_eq!(
            reg.register_widget(def.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert!(!reg.widget("button").unwrap().interactive);
        assert_eq!(reg.widgets().conflicts().len(), 1);
        assert_eq!(reg.owner_of("button"), Some(&Owner::addon(addon())));
        assert_eq!(
            reg.register_widget(def.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.widgets().conflicts().len(), 1);
        reg.widgets_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register_widget(def, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_a_widget_record() {
        let reg = UiRegistries::builtin();
        let def = reg.widget("slider").unwrap();
        let mut value = widget_value(def);
        assert_eq!(value.get("name").and_then(Value::as_str), Some("slider"));
        assert_eq!(value.get("overlay").and_then(Value::as_bool), Some(false));
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("ui_widgets", "slider", "interactive"),
            PatchOp::Set(Value::Bool(false)),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field("ui_widgets", "slider", "overlay"),
            PatchOp::Set(Value::Bool(true)),
            &mut ctx,
        );
        let report = layer
            .apply_record("ui_widgets", "slider", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(value.get("interactive").and_then(Value::as_bool), Some(false));
        assert_eq!(value.get("overlay").and_then(Value::as_bool), Some(true));
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("ui_widgets", "slider", "overlay"),
            PatchOp::Set(Value::Bool(false)),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("ui_widgets", "slider", "overlay"),
            PatchOp::Append(Value::Int(1)),
            &mut ctx,
        );
        assert!(bad
            .apply_record("ui_widgets", "slider", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn ui_registries_are_send_sync_and_fit_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<UiRegistries>();
        let hub = RegistryHub::new();
        let handle = UiRegistries::builtin().into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-ui.registries");
        assert_eq!(handle.read().len(), 15);
        assert!(hub.contains::<UiRegistries>());
    }
}
