//! Game actions and the contexts that own their bindings.
//!
//! Game code never reads raw [`gwe_platform::Key`] values: all gameplay and UI
//! input is expressed through [`ActionId`]. The application maps actions to
//! concrete behaviour (move forward, pause, UI navigation, ...).

/// A semantic input action (decision D20: no raw keys in game code).
///
/// Every action can carry several bindings (primary, alternate, ...) per
/// [`Context`] and several actions may share one key (ordered by binding
/// priority); see [`crate::BindingMap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ActionId {
    MoveForward,
    MoveBack,
    MoveLeft,
    MoveRight,
    Jump,
    Sprint,
    Crouch,
    Interact,
    Use,
    Aim,
    Fire,
    Reload,
    Inventory,
    Pause,
    UiAccept,
    UiCancel,
    UiUp,
    UiDown,
    UiLeft,
    UiRight,
    UiTab,
    UiBackTab,
    /// F5 (plan 44D): write the world save to the quick slot.
    QuickSave,
    /// F9 (plan 44D): restore the world save from the quick slot.
    QuickLoad,
    Flashlight,
    ThrowGrenade,
}

impl ActionId {
    /// Every action in declaration order (the tie-break order of equal
    /// priorities in [`crate::BindingMap::actions_for`]).
    pub const ALL: &'static [ActionId] = &[
        ActionId::MoveForward,
        ActionId::MoveBack,
        ActionId::MoveLeft,
        ActionId::MoveRight,
        ActionId::Jump,
        ActionId::Sprint,
        ActionId::Crouch,
        ActionId::Interact,
        ActionId::Use,
        ActionId::Aim,
        ActionId::Fire,
        ActionId::Reload,
        ActionId::Inventory,
        ActionId::Pause,
        ActionId::UiAccept,
        ActionId::UiCancel,
        ActionId::UiUp,
        ActionId::UiDown,
        ActionId::UiLeft,
        ActionId::UiRight,
        ActionId::UiTab,
        ActionId::UiBackTab,
        ActionId::QuickSave,
        ActionId::QuickLoad,
        ActionId::Flashlight,
        ActionId::ThrowGrenade,
    ];

    /// Stable snake_case name (`move_forward`, `ui_accept`, ...) used by the
    /// saved `controls.ltx` and the `--bind` CLI flag.
    pub const fn name(self) -> &'static str {
        match self {
            ActionId::MoveForward => "move_forward",
            ActionId::MoveBack => "move_back",
            ActionId::MoveLeft => "move_left",
            ActionId::MoveRight => "move_right",
            ActionId::Jump => "jump",
            ActionId::Sprint => "sprint",
            ActionId::Crouch => "crouch",
            ActionId::Interact => "interact",
            ActionId::Use => "use",
            ActionId::Aim => "aim",
            ActionId::Fire => "fire",
            ActionId::Reload => "reload",
            ActionId::Inventory => "inventory",
            ActionId::Pause => "pause",
            ActionId::UiAccept => "ui_accept",
            ActionId::UiCancel => "ui_cancel",
            ActionId::UiUp => "ui_up",
            ActionId::UiDown => "ui_down",
            ActionId::UiLeft => "ui_left",
            ActionId::UiRight => "ui_right",
            ActionId::UiTab => "ui_tab",
            ActionId::UiBackTab => "ui_back_tab",
            ActionId::QuickSave => "quick_save",
            ActionId::QuickLoad => "quick_load",
            ActionId::Flashlight => "flashlight",
            ActionId::ThrowGrenade => "throw_grenade",
        }
    }

    /// Parses [`ActionId::name`]; case, `_` and `-` are ignored, so
    /// `move_forward`, `moveforward` and `MoveForward` all resolve to
    /// [`ActionId::MoveForward`].
    pub fn from_name(name: &str) -> Option<ActionId> {
        let wanted = normalize(name);
        if wanted.is_empty() {
            return None;
        }
        ActionId::ALL
            .iter()
            .copied()
            .find(|action| normalize(action.name()) == wanted)
    }

    /// `true` for UI navigation actions (`UiAccept`, `UiCancel`, arrows, tabs).
    pub const fn is_ui(self) -> bool {
        matches!(
            self,
            ActionId::UiAccept
                | ActionId::UiCancel
                | ActionId::UiUp
                | ActionId::UiDown
                | ActionId::UiLeft
                | ActionId::UiRight
                | ActionId::UiTab
                | ActionId::UiBackTab
        )
    }

    /// Context a `--bind <action>=<binding>` entry targets when no explicit
    /// `gameplay.` / `menu.` prefix is given: UI actions go to [`Context::Menu`],
    /// everything else to [`Context::Gameplay`].
    pub const fn default_context(self) -> Context {
        if self.is_ui() {
            Context::Menu
        } else {
            Context::Gameplay
        }
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Binding context selected by the application (D20).
///
/// `Gameplay` owns first-person controls, `Menu` owns UI navigation. A key can
/// be bound to different actions in each context (`Escape` = `Pause` in
/// game, `UiCancel` in menus).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Context {
    Gameplay,
    Menu,
}

impl Context {
    /// Both contexts in the order sections are written to `controls.ltx`.
    pub const ALL: &'static [Context] = &[Context::Gameplay, Context::Menu];

    /// Stable name (`gameplay` / `menu`) used by `controls.ltx` and `--bind`.
    pub const fn name(self) -> &'static str {
        match self {
            Context::Gameplay => "gameplay",
            Context::Menu => "menu",
        }
    }

    /// Parses [`Context::name`] (case-insensitive).
    pub fn from_name(name: &str) -> Option<Context> {
        let lowered = name.trim().to_ascii_lowercase();
        Context::ALL
            .iter()
            .copied()
            .find(|context| context.name() == lowered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_names_roundtrip() {
        for action in ActionId::ALL {
            let name = action.name();
            assert_eq!(ActionId::from_name(name), Some(*action), "name {name}");
        }
        assert_eq!(ActionId::from_name("MoveForward"), Some(ActionId::MoveForward));
        assert_eq!(ActionId::from_name("move-forward"), Some(ActionId::MoveForward));
        assert_eq!(ActionId::from_name("ui_back_tab"), Some(ActionId::UiBackTab));
        assert_eq!(ActionId::from_name("nope"), None);
        assert_eq!(ActionId::from_name(""), None);
    }

    #[test]
    fn action_names_unique_and_contexts_parse() {
        let mut names: Vec<&str> = ActionId::ALL.iter().map(|a| a.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ActionId::ALL.len());
        assert_eq!(Context::from_name("gameplay"), Some(Context::Gameplay));
        assert_eq!(Context::from_name(" MENU "), Some(Context::Menu));
        assert_eq!(Context::from_name("osd"), None);
        assert_eq!(ActionId::Jump.default_context(), Context::Gameplay);
        assert_eq!(ActionId::UiAccept.default_context(), Context::Menu);
    }
}
