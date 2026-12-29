//! Domain registry sets of the application (plan 45, API-2b integration).
//!
//! `RegistryApp` owns the [`RegistryCatalog`] of `gwe-headless` (the eleven
//! sets of `gwe-core`, `gwe-items`, `gwe-render`, `gwe-world`, `gwe-save`,
//! `gwe-net`, `gwe-physics`, `gwe-alife`, `gwe-ai`, `gwe-goap`, `gwe-nav`)
//! plus the four sets only the application links:
//!
//! | crate | set | hub name |
//! |---|---|---|
//! | `gwe-ui` | [`UiRegistries`] | `gwe-ui.registries` |
//! | `gwe-input` | [`InputRegistries`] | `gwe-input.actions` |
//! | `gwe-sound` | [`SoundRegistries`] | `gwe-sound.registries` |
//! | `gwe-audio` | [`AudioRegistries`] | `gwe-audio.registries` |
//!
//! `gwe-configs`, `gwe-classes` and `gwe-dialogs` are not dependencies of the
//! application (their `ConfigRegistries`/`ClassRegistries`/`DialogRegistries`
//! are not created here; `gwe-configs`/`gwe-dialogs` data is loaded by the
//! game layer only).
//!
//! The catalog is built **once at start-up** (a few hundred built-in records,
//! well under a millisecond) and never touched by the frame loop: the
//! diagnostic view is read on demand by the console commands `registry_list`
//! and `registry_owner` only. `validate()` of every set that has one runs at
//! build time; issues go to the engine log (`log::warn!`) and to the start-up
//! summary, never a panic.
//!
//! The item registries are taken from the already loaded `ItemRegistry`
//! (`ItemRegistries::from_items`) so the item configs are not read twice; when
//! there is no loaded registry (missing root) the set stays empty.
//!
//! Level change: the registry hub keeps one instance per registry type, so a
//! new level rebuilds the catalog — [`RegistryApp::for_level`] fills the
//! ALife set from the loaded `LevelDataset` (`AlifeRegistries::from_dataset`)
//! or from the built-ins when there is none. `gwe-app` itself does not load a
//! `LevelDataset` today (`gwe-sim::alife_bridge` loads and drops it
//! internally), so start-up uses the built-ins; the hook is ready for the
//! level-switch path.

use gwe_alife::LevelDataset;
use gwe_audio::AudioRegistries;
use gwe_headless::registry_hub::RegistryCatalog;
use gwe_input::InputRegistries;
use gwe_items::ItemRegistries;
use gwe_sound::SoundRegistries;
use gwe_ui::UiRegistries;

/// Hub of the domain registry sets of the application plus the diagnostic
/// view behind `registry_list` / `registry_owner`.
pub struct RegistryApp {
    catalog: RegistryCatalog,
}

impl RegistryApp {
    /// Builds every set available to the application with its built-in
    /// records (`items` come from the loaded item registry).
    pub fn startup(items: ItemRegistries) -> Self {
        Self::for_level(items, None)
    }

    /// Builds every set of the application; the ALife set is filled from
    /// `dataset` when given and from the built-ins otherwise. Use it as the
    /// level-change hook: build a new `RegistryApp` and replace the old one
    /// (the previous hub, sets and views are dropped with it).
    pub fn for_level(items: ItemRegistries, dataset: Option<&LevelDataset>) -> Self {
        let mut catalog = RegistryCatalog::for_level(items, dataset);
        install_ui(&mut catalog);
        install_input(&mut catalog);
        install_sound(&mut catalog);
        install_audio(&mut catalog);
        Self { catalog }
    }

    /// Underlying catalog (hub, views, validation issues).
    pub fn catalog(&self) -> &RegistryCatalog {
        &self.catalog
    }
    /// Start-up summary line (`registries: N set(s), M registry(ies), ...`).
    pub fn summary_line(&self) -> String {
        self.catalog.summary_line()
    }

    /// Output of `registry_list [prefix]`.
    pub fn list_lines(&self, prefix: Option<&str>) -> Vec<String> {
        self.catalog.list_lines(prefix)
    }

    /// Output of `registry_owner <registry> [key]`.
    pub fn owner_line(&self, registry: &str, key: Option<&str>) -> Result<String, String> {
        self.catalog.owner_line(registry, key)
    }
}

/// `gwe-ui`: widget kinds, screens, the theme slot and the HUD widget list.
fn install_ui(catalog: &mut RegistryCatalog) {
    let Some(handle) = catalog.insert_set("gwe-ui.registries", UiRegistries::builtin()) else {
        return;
    };
    catalog.view_registry(&handle, UiRegistries::widgets);
    catalog.view_registry(&handle, UiRegistries::screens);
    catalog.view_slot(&handle, UiRegistries::themes);
    catalog.view_list(&handle, UiRegistries::hud_widgets, |widget: &gwe_ui::HudWidgetDef| {
        widget.id.clone()
    });
}

/// `gwe-input`: actions, contexts and groups.
fn install_input(catalog: &mut RegistryCatalog) {
    let Some(handle) = catalog.insert_set("gwe-input.actions", InputRegistries::builtin()) else {
        return;
    };
    catalog.view_registry(&handle, InputRegistries::actions);
    catalog.view_registry(&handle, InputRegistries::contexts);
    catalog.view_registry(&handle, InputRegistries::groups);
}

/// `gwe-sound`: sound banks, routing rules and music states.
fn install_sound(catalog: &mut RegistryCatalog) {
    let Some(handle) = catalog.insert_set("gwe-sound.registries", SoundRegistries::builtin())
    else {
        return;
    };
    catalog.view_registry(&handle, SoundRegistries::banks);
    catalog.view_registry(&handle, SoundRegistries::rules);
    catalog.view_registry(&handle, SoundRegistries::states);
}

/// `gwe-audio`: voice limits, sources, reverb zones and subtitles.
fn install_audio(catalog: &mut RegistryCatalog) {
    let Some(handle) = catalog.insert_set("gwe-audio.registries", AudioRegistries::builtin())
    else {
        return;
    };
    catalog.view_registry(&handle, AudioRegistries::voice_limits);
    catalog.view_registry(&handle, AudioRegistries::sources);
    catalog.view_registry(&handle, AudioRegistries::reverb_zones);
    catalog.view_registry(&handle, AudioRegistries::subtitles);
    catalog.add_issues("gwe-audio.registries", handle.read().validate());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> RegistryApp {
        RegistryApp::startup(ItemRegistries::empty())
    }

    #[test]
    fn startup_builds_all_fifteen_sets_and_validates_clean() {
        let app = app();
        let catalog = app.catalog();
        // 11 sets of `gwe-headless` + ui, input, sound, audio.
        assert_eq!(catalog.hub().len(), 15, "sets in the hub");
        assert_eq!(app.catalog().issues(), &[] as &[String], "builtins validate");
        let names: Vec<String> = catalog.hub().names().into_iter().map(|(n, _)| n).collect();
        for expected in [
            "gwe-core.cvars",
            "gwe-items.registries",
            "gwe-render.registries",
            "gwe-world.registries",
            "gwe-save.registries",
            "gwe-net.registries",
            "gwe-physics.registries",
            "gwe-alife.registries",
            "gwe-ai.registries",
            "gwe-goap.registries",
            "gwe-nav.registries",
            "gwe-ui.registries",
            "gwe-input.actions",
            "gwe-sound.registries",
            "gwe-audio.registries",
        ] {
            assert!(names.iter().any(|n| n == expected), "hub has {expected}: {names:?}");
        }
        let summary = catalog.summary();
        assert_eq!(summary.sets, 15);
        assert_eq!(summary.registries, catalog.views().len());
        assert!(summary.registries > 55, "sub-registries: {}", summary.registries);
        assert_eq!(summary.issues, 0);
        assert!(summary.records > 400, "records: {}", summary.records);
        assert!(
            app.summary_line().starts_with("registries: 15 set(s), "),
            "{}",
            app.summary_line()
        );
        assert!(app.summary_line().ends_with(" 0 issue(s)"), "{}", app.summary_line());
    }

    #[test]
    fn application_sets_carry_the_builtin_records() {
        let app = app();
        let count = |name: &str| {
            app.catalog()
                .views()
                .iter()
                .find(|view| view.name() == name)
                .unwrap_or_else(|| panic!("view {name}"))
                .rows()
                .len()
        };
        // gwe-ui: one record per `WidgetKind` (12 at API-2a, more since),
        // 7 screens, the default theme provider and the 8 built-in HUD
        // widgets.
        assert_eq!(count("ui_widgets"), gwe_ui::WidgetKind::ALL.len());
        assert_eq!(count("ui_screens"), 7);
        assert_eq!(count("ui.theme"), 1);
        assert!(count("ui_hud_widgets") >= 8, "hud widgets: {}", count("ui_hud_widgets"));
        // gwe-input: 25 actions (`ActionId::ALL`), 2 contexts, 5 groups.
        assert!(count("input_actions") >= gwe_input::ActionId::ALL.len(), "actions: {}", count("input_actions"));
        assert!(count("input_contexts") >= 2);
        assert!(count("input_groups") >= 5);
        // gwe-sound: 4 banks, 3 rules, 2 music states.
        assert!(count("sound_banks") >= 4);
        assert!(count("sound_rules") >= 3);
        assert!(count("music_states") >= 2);
        // gwe-audio: the default voice limit, empty source/subtitle tables.
        assert_eq!(count("audio_voice_limits"), 1);
        assert_eq!(count("audio_sources"), 0);
        assert_eq!(count("audio_subtitles"), 0);
    }

    #[test]
    fn list_lines_cover_the_application_sets() {
        let app = app();
        let lines = app.list_lines(None);
        assert!(lines[0].starts_with("registries: 15 set(s), "), "{}", lines[0]);
        assert!(lines
            .iter()
            .any(|l| l.contains("gwe-ui.registries/ui_widgets: ")
                && l.contains("[builtin:gwe-ui x")));
        assert!(lines
            .iter()
            .any(|l| l.contains("gwe-input.actions/input_actions: ")));
        // One line per sub-registry of the 15 sets.
        assert!(lines.len() > 55, "lines: {}", lines.len());
        // Prefix over an application set: 4 ui sub-registries.
        let ui = app.list_lines(Some("gwe-ui"));
        assert!(ui[0].starts_with("registries: 1 set(s), 4 registry(ies), "), "{}", ui[0]);
        assert!(ui[0].ends_with(" 0 issue(s)"), "{}", ui[0]);
        assert_eq!(ui.len(), 5, "summary + 4 ui registries: {ui:?}");
        // Prefix over a sub-registry name.
        let hud = app.list_lines(Some("ui_hud"));
        assert_eq!(hud.len(), 2, "{hud:?}");
        assert!(hud[1].contains("gwe-ui.registries/ui_hud_widgets: "), "{hud:?}");
        // No match.
        let none = app.list_lines(Some("nothing"));
        assert_eq!(none[1], "no registries matching 'nothing'");
    }

    #[test]
    fn owner_line_resolves_application_records_and_reports_errors() {
        let app = app();
        assert_eq!(
            app.owner_line("ui_screens", Some("console")).unwrap(),
            "gwe-ui.registries/ui_screens[console]: owner builtin:gwe-ui"
        );
        assert_eq!(
            app.owner_line("ui.theme", Some("default")).unwrap(),
            "gwe-ui.registries/ui.theme[default]: owner builtin:gwe-ui"
        );
        assert_eq!(
            app.owner_line("ui_hud_widgets", Some("hp_bar")).unwrap(),
            "gwe-ui.registries/ui_hud_widgets[hp_bar]: owner builtin:gwe-ui"
        );
        // Whole registry / whole set.
        assert_eq!(
            app.owner_line("input_contexts", None).unwrap(),
            "gwe-input.actions/input_contexts: 2 record(s) [builtin:gwe-input x2]"
        );
        let set = app.owner_line("gwe-sound.registries", None).unwrap();
        assert_eq!(set.lines().count(), 3, "{set}");
        // Errors.
        let err = app.owner_line("nope", None).unwrap_err();
        assert!(err.contains("unknown registry 'nope'"), "{err}");
        let err = app.owner_line("ui_screens", Some("nope")).unwrap_err();
        assert_eq!(err, "registry_owner: key 'nope' not found in ui_screens");
    }

    #[test]
    fn building_the_catalog_is_cheap() {
        // One-off start-up cost: the sets hold a few hundred built-in
        // records; the frame path never touches them.
        let t = std::time::Instant::now();
        let app = app();
        let elapsed = t.elapsed();
        assert!(
            elapsed.as_millis() < 250,
            "registry catalog build took {elapsed:?}"
        );
        assert!(app.catalog().hub().len() == 15);
    }

    #[test]
    fn for_level_rebuilds_the_catalog_without_leaking() {
        let first = app();
        // The hub keeps one strong reference per set; the diagnostic views
        // clone the handles, so a set lives exactly as long as its catalog.
        let handle = first
            .catalog()
            .hub()
            .get::<gwe_alife::AlifeRegistries>()
            .expect("alife set in the hub");
        let with_handle = handle.strong_count();
        drop(handle);
        assert!(with_handle > 2, "views hold the set: {with_handle}");
        // A level change builds a fresh catalog (new hub); the old one is
        // dropped by the caller, so nothing leaks.
        let rebuilt = RegistryApp::for_level(ItemRegistries::empty(), None);
        assert_eq!(rebuilt.catalog().hub().len(), 15);
        assert_eq!(rebuilt.catalog().issues(), &[] as &[String]);
        assert_eq!(
            rebuilt.owner_line("alife.job_types", None).unwrap(),
            "gwe-alife.registries/alife.job_types: 5 record(s) [builtin:gwe-alife x5]"
        );
        drop(first);
    }
}
