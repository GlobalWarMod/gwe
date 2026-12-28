//! Registry hub of the application (plan 45, API-2b integration).
//!
//! Every domain registry set of `gwe-registry` available to `gwe-headless`
//! (and, through this module, to `gwe-app`) is created once at start-up and
//! moved into one shared [`RegistryHub`]:
//!
//! | crate | set | hub name |
//! |---|---|---|
//! | `gwe-core` | [`CVarRegistry`] | `gwe-core.cvars` |
//! | `gwe-items` | [`ItemRegistries`] | `gwe-items.registries` |
//! | `gwe-render` | [`RenderRegistries`] | `gwe-render.registries` |
//! | `gwe-world` | [`WorldRegistries`] | `gwe-world.registries` |
//! | `gwe-save` | [`SaveRegistries`] | `gwe-save.registries` |
//! | `gwe-net` | [`NetRegistries`] | `gwe-net.registries` |
//! | `gwe-physics` | [`PhysicsRegistries`] | `gwe-physics.registries` |
//! | `gwe-alife` | [`AlifeRegistries`] | `gwe-alife.registries` |
//! | `gwe-ai` | [`AiRegistries`] | `gwe-ai.registries` |
//! | `gwe-goap` | [`GoapRegistries`] | `gwe-goap.registries` |
//! | `gwe-nav` | [`NavRegistries`] | `gwe-nav.registries` |
//!
//! Sets of crates that `gwe-headless` does not link (`gwe-ui`, `gwe-input`,
//! `gwe-sound`, `gwe-audio`; `gwe-configs`/`gwe-classes`/`gwe-dialogs` are not
//! in the application dependencies either) are installed by the application
//! through [`RegistryCatalog::insert_set`] + the `view_*` helpers.
//!
//! # Diagnostic view
//!
//! [`RegistryHub`] is typed (`TypeId` → `Arc<RwLock<T>>`), so it cannot be
//! enumerated with record keys and owners. Along with the sets the catalog
//! keeps one lightweight [`RegistryView`] per sub-registry: the owning set,
//! the sub-registry name and a snapshot source `() -> Vec<RegistryRow>`
//! (key + owner label). `registry_list` / `registry_owner` read exactly this
//! view; nothing on the frame path touches the catalog (zero cost).
//!
//! # Validation
//!
//! `validate()` of every set that has one runs at build time; the issues are
//! collected in [`RegistryCatalog::issues`] and reported by the caller
//! (`log::warn!`), never a panic. The built-in defaults validate clean.
//!
//! # Rebuilding on a level change
//!
//! [`RegistryHub`] rejects a second instance of the same registry type, so a
//! level change rebuilds the whole catalog ([`RegistryCatalog::for_level`]):
//! the ALife set is filled from the loaded `LevelDataset`
//! (`AlifeRegistries::from_dataset`) or from the built-ins when there is
//! none. The previous hub and views are dropped with the old catalog.

use std::any::Any;
use std::collections::BTreeMap;

use gwe_alife::{AlifeRegistries, LevelDataset};
use gwe_ai::AiRegistries;
use gwe_core::CVarRegistry;
use gwe_goap::registry::GoapRegistries;
use gwe_items::ItemRegistries;
use gwe_nav::NavRegistries;
use gwe_net::NetRegistries;
use gwe_physics::PhysicsRegistries;
use gwe_registry::{
    ListRegistry, ProviderSlot, Registry, RegistryHub, RegistryKey, RegistryRef,
};
use gwe_render::RenderRegistries;
use gwe_save::SaveRegistries;
use gwe_world::WorldRegistries;

/// One record of a [`RegistryView`]: its key and the label of its owner
/// (`base`, `builtin:<id>`, `addon:<id>`, `unknown`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryRow {
    /// Record key (registry key, list entry key or provider id).
    pub key: String,
    /// Owner label of the record.
    pub owner: String,
}

/// Diagnostic view of one sub-registry of a set stored in the hub.
pub struct RegistryView {
    set: String,
    name: String,
    source: Box<dyn Fn() -> Vec<RegistryRow> + Send + Sync>,
}

impl RegistryView {
    /// Hub name of the owning set (`gwe-render.registries`).
    pub fn set(&self) -> &str {
        &self.set
    }

    /// Name of the sub-registry (`render_materials`, `ui_widgets`, ...).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current records (key + owner label) in registry order.
    pub fn rows(&self) -> Vec<RegistryRow> {
        (self.source)()
    }

    /// `set/name` — the fully qualified name used by the console.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.set, self.name)
    }

    /// True when `query` (already lowercase) names this sub-registry by its
    /// own name, its `set/name` or its set.
    fn matches(&self, query: &str) -> bool {
        self.name.to_ascii_lowercase() == query
            || self.full_name().to_ascii_lowercase() == query
            || self.set.to_ascii_lowercase() == query
    }

    /// True when any of the three names starts with `prefix` (already
    /// lowercase); an empty prefix matches everything.
    fn matches_prefix(&self, prefix: &str) -> bool {
        prefix.is_empty()
            || self.name.to_ascii_lowercase().starts_with(prefix)
            || self.full_name().to_ascii_lowercase().starts_with(prefix)
            || self.set.to_ascii_lowercase().starts_with(prefix)
    }
}

/// Totals of a catalog (or of a filtered subset of its views).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegistrySummary {
    /// Number of distinct sets.
    pub sets: usize,
    /// Number of sub-registries.
    pub registries: usize,
    /// Number of records across the sub-registries.
    pub records: usize,
    /// Number of validation issues collected while building the catalog.
    pub issues: usize,
}

/// Hub of the domain registry sets plus their diagnostic views (plan 45).
#[derive(Default)]
pub struct RegistryCatalog {
    hub: RegistryHub,
    views: Vec<RegistryView>,
    issues: Vec<String>,
}

impl RegistryCatalog {
    /// Empty catalog (no sets, no views).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Catalog with every set available to `gwe-headless` and their built-in
    /// records; the item registries stay empty (no item configs are read).
    pub fn headless() -> Self {
        Self::for_level(ItemRegistries::empty(), None)
    }

    /// Same as [`RegistryCatalog::headless`] with the item registries taken
    /// from an already loaded item registry (the application path: no second
    /// read of the item configs).
    pub fn headless_with_items(items: ItemRegistries) -> Self {
        Self::for_level(items, None)
    }

    /// Every set of the catalog; the ALife set is filled from `dataset` when
    /// given (`AlifeRegistries::from_dataset`) and from the built-ins
    /// otherwise. Called at start-up with `dataset = None` and usable as the
    /// level-change hook (build a new catalog and replace the old one).
    pub fn for_level(items: ItemRegistries, dataset: Option<&LevelDataset>) -> Self {
        let mut catalog = Self::empty();
        catalog.install_core();
        catalog.install_items(items);
        catalog.install_render();
        catalog.install_world();
        catalog.install_save();
        catalog.install_net();
        catalog.install_physics();
        catalog.install_alife(dataset);
        catalog.install_ai();
        catalog.install_goap();
        catalog.install_nav();
        catalog
    }

    /// Shared hub of the sets.
    pub fn hub(&self) -> &RegistryHub {
        &self.hub
    }

    /// Diagnostic views in installation order.
    pub fn views(&self) -> &[RegistryView] {
        &self.views
    }

    /// Validation issues collected while building the catalog (`set: issue`).
    pub fn issues(&self) -> &[String] {
        &self.issues
    }

    /// Moves a set into the hub and returns its typed handle. A hub error
    /// (duplicate type or name) is recorded as an issue instead of failing.
    pub fn insert_set<T: Any + Send + Sync>(
        &mut self,
        name: &str,
        value: T,
    ) -> Option<RegistryRef<T>> {
        match self.hub.insert(name, value) {
            Ok(handle) => Some(handle),
            Err(error) => {
                self.issues.push(format!("{name}: {error}"));
                None
            }
        }
    }

    /// Records validation issues of `set` (`set: issue`).
    pub fn add_issues(&mut self, set: &str, issues: impl IntoIterator<Item = String>) {
        for issue in issues {
            self.issues.push(format!("{set}: {issue}"));
        }
    }

    /// Adds a view over a typed sub-registry of `handle`; the view name is
    /// taken from the registry itself (`Registry::name`).
    pub fn view_registry<X, K, T, F>(&mut self, handle: &RegistryRef<X>, get: F)
    where
        X: Any + Send + Sync,
        K: RegistryKey + Send + 'static,
        T: 'static,
        F: Fn(&X) -> &Registry<K, T> + Send + Sync + 'static,
    {
        let handle = handle.clone();
        let set = handle.name().to_owned();
        let name = get(&handle.read()).name().to_owned();
        let source = Box::new(move || {
            let guard = handle.read();
            get(&guard)
                .iter()
                .map(|(key, entry)| RegistryRow {
                    key: key.key_str().to_owned(),
                    owner: entry.owner.label(),
                })
                .collect()
        });
        self.views.push(RegistryView { set, name, source });
    }

    /// Adds a view over an ordered contribution list of `handle`; `key`
    /// names the entries for `registry_owner`.
    pub fn view_list<X, T, F, G>(&mut self, handle: &RegistryRef<X>, get: F, key: G)
    where
        X: Any + Send + Sync,
        T: 'static,
        F: Fn(&X) -> &ListRegistry<T> + Send + Sync + 'static,
        G: Fn(&T) -> String + Send + Sync + 'static,
    {
        let handle = handle.clone();
        let set = handle.name().to_owned();
        let name = get(&handle.read()).name().to_owned();
        let source = Box::new(move || {
            let guard = handle.read();
            get(&guard)
                .iter()
                .map(|entry| RegistryRow {
                    key: key(&entry.value),
                    owner: entry.owner.label(),
                })
                .collect()
        });
        self.views.push(RegistryView { set, name, source });
    }

    /// Adds a view over a provider slot of `handle` (provider ids).
    pub fn view_slot<X, T, F>(&mut self, handle: &RegistryRef<X>, get: F)
    where
        X: Any + Send + Sync,
        T: 'static,
        F: Fn(&X) -> &ProviderSlot<T> + Send + Sync + 'static,
    {
        let handle = handle.clone();
        let set = handle.name().to_owned();
        let name = get(&handle.read()).name().to_owned();
        let source = Box::new(move || {
            let guard = handle.read();
            get(&guard)
                .providers()
                .map(|(id, entry)| RegistryRow {
                    key: id.to_owned(),
                    owner: entry.owner.label(),
                })
                .collect()
        });
        self.views.push(RegistryView { set, name, source });
    }

    /// Totals of the whole catalog.
    pub fn summary(&self) -> RegistrySummary {
        let views: Vec<&RegistryView> = self.views.iter().collect();
        self.summary_of(&views)
    }

    fn summary_of(&self, views: &[&RegistryView]) -> RegistrySummary {
        let mut sets: Vec<&str> = Vec::new();
        let mut records = 0usize;
        for view in views {
            if !sets.contains(&view.set.as_str()) {
                sets.push(&view.set);
            }
            records += view.rows().len();
        }
        RegistrySummary {
            sets: sets.len(),
            registries: views.len(),
            records,
            issues: self.issues.len(),
        }
    }

    /// One-line start-up summary:
    /// `registries: N set(s), M registry(ies), K record(s), I issue(s)`.
    pub fn summary_line(&self) -> String {
        let summary = self.summary();
        format_summary(&summary)
    }

    /// Output of `registry_list [prefix]`: the summary line followed by one
    /// line per matching sub-registry (`set/name: N record(s) [owners]`).
    pub fn list_lines(&self, prefix: Option<&str>) -> Vec<String> {
        let prefix = prefix
            .map(|p| p.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let views: Vec<&RegistryView> = self
            .views
            .iter()
            .filter(|view| view.matches_prefix(&prefix))
            .collect();
        let summary = self.summary_of(&views);
        let mut out = vec![format_summary(&summary)];
        if views.is_empty() {
            if !prefix.is_empty() {
                out.push(format!("no registries matching '{prefix}'"));
            }
            return out;
        }
        for view in views {
            let rows = view.rows();
            out.push(format!(
                "  {}/{}: {} record(s) [{}]",
                view.set,
                view.name,
                rows.len(),
                owners_summary(&rows)
            ));
        }
        out
    }

    /// Output of `registry_owner <registry> [key]`: the owners of the whole
    /// registry, or the owner of one record.
    pub fn owner_line(&self, registry: &str, key: Option<&str>) -> Result<String, String> {
        let query = registry.trim();
        if query.is_empty() {
            return Err("usage: registry_owner <registry> [key]".to_owned());
        }
        let lowered = query.to_ascii_lowercase();
        let views: Vec<&RegistryView> = self
            .views
            .iter()
            .filter(|view| view.matches(&lowered))
            .collect();
        if views.is_empty() {
            return Err(format!(
                "registry_owner: unknown registry '{query}' (type `registry_list` to list the registries)"
            ));
        }
        let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
            return Ok(views
                .iter()
                .map(|view| {
                    let rows = view.rows();
                    format!(
                        "{}/{}: {} record(s) [{}]",
                        view.set,
                        view.name,
                        rows.len(),
                        owners_summary(&rows)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"));
        };
        let mut hits = Vec::new();
        for view in &views {
            for row in view.rows() {
                if row.key.eq_ignore_ascii_case(key) {
                    hits.push(format!(
                        "{}/{}[{}]: owner {}",
                        view.set, view.name, row.key, row.owner
                    ));
                }
            }
        }
        if hits.is_empty() {
            Err(format!("registry_owner: key '{key}' not found in {query}"))
        } else {
            Ok(hits.join("\n"))
        }
    }

    fn install_core(&mut self) {
        let Some(handle) = self.insert_set("gwe-core.cvars", CVarRegistry::with_engine_cvars())
        else {
            return;
        };
        self.view_registry(&handle, CVarRegistry::defs);
    }

    fn install_items(&mut self, items: ItemRegistries) {
        let Some(handle) = self.insert_set("gwe-items.registries", items) else {
            return;
        };
        self.view_registry(&handle, ItemRegistries::items);
        self.view_registry(&handle, ItemRegistries::weapons);
    }

    fn install_render(&mut self) {
        let Some(handle) =
            self.insert_set("gwe-render.registries", RenderRegistries::builtin())
        else {
            return;
        };
        self.view_registry(&handle, |r: &RenderRegistries| r.materials().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.shaders().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.passes().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.postfx().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.weather().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.clouds().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.water().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.fx().registry());
        self.view_registry(&handle, |r: &RenderRegistries| r.views().registry());
        self.add_issues("gwe-render.registries", handle.read().validate());
    }

    fn install_world(&mut self) {
        let Some(handle) =
            self.insert_set("gwe-world.registries", WorldRegistries::with_builtins())
        else {
            return;
        };
        self.view_registry(&handle, WorldRegistries::phases);
        self.view_registry(&handle, WorldRegistries::components);
        self.view_registry(&handle, WorldRegistries::systems);
        let issues = debug_issues(handle.read().validate());
        self.add_issues("gwe-world.registries", issues);
    }

    fn install_save(&mut self) {
        let Some(handle) = self.insert_set("gwe-save.registries", SaveRegistries::builtin())
        else {
            return;
        };
        self.view_registry(&handle, SaveRegistries::sections);
        self.view_registry(&handle, SaveRegistries::hooks);
        self.add_issues("gwe-save.registries", handle.read().validate());
    }

    fn install_net(&mut self) {
        let Some(handle) = self.insert_set("gwe-net.registries", NetRegistries::builtin())
        else {
            return;
        };
        self.view_registry(&handle, NetRegistries::messages);
        self.view_registry(&handle, NetRegistries::rpcs);
        self.view_registry(&handle, NetRegistries::events);
        self.view_registry(&handle, NetRegistries::rng_streams);
        self.add_issues("gwe-net.registries", handle.read().validate());
    }

    fn install_physics(&mut self) {
        let Some(handle) =
            self.insert_set("gwe-physics.registries", PhysicsRegistries::builtin())
        else {
            return;
        };
        self.view_registry(&handle, PhysicsRegistries::layers);
        self.view_registry(&handle, PhysicsRegistries::rules);
        self.view_registry(&handle, PhysicsRegistries::materials);
        self.view_registry(&handle, PhysicsRegistries::controllers);
        self.add_issues("gwe-physics.registries", handle.read().validate());
    }

    fn install_alife(&mut self, dataset: Option<&LevelDataset>) {
        let set = match dataset {
            Some(dataset) => AlifeRegistries::from_dataset(dataset),
            None => AlifeRegistries::with_builtins(),
        };
        let Some(handle) = self.insert_set("gwe-alife.registries", set) else {
            return;
        };
        self.view_registry(&handle, AlifeRegistries::terrains);
        self.view_registry(&handle, AlifeRegistries::squads);
        self.view_registry(&handle, AlifeRegistries::jobs);
        self.view_registry(&handle, AlifeRegistries::job_providers);
        self.view_registry(&handle, AlifeRegistries::story_objects);
        self.view_registry(&handle, AlifeRegistries::spawn_sections);
        self.view_registry(&handle, AlifeRegistries::levels);
        self.view_registry(&handle, AlifeRegistries::purposes);
        let issues = debug_issues(handle.read().validate());
        self.add_issues("gwe-alife.registries", issues);
    }

    fn install_ai(&mut self) {
        let Some(handle) = self.insert_set("gwe-ai.registries", AiRegistries::with_builtins())
        else {
            return;
        };
        self.view_registry(&handle, AiRegistries::schemes);
        self.view_registry(&handle, AiRegistries::selectors);
        self.view_registry(&handle, AiRegistries::evaluators);
        self.view_registry(&handle, AiRegistries::binders);
        self.view_registry(&handle, AiRegistries::perception);
        self.view_registry(&handle, AiRegistries::memory);
        let issues = debug_issues(handle.read().validate());
        self.add_issues("gwe-ai.registries", issues);
    }

    fn install_goap(&mut self) {
        let Some(handle) =
            self.insert_set("gwe-goap.registries", GoapRegistries::with_builtins())
        else {
            return;
        };
        self.view_registry(&handle, GoapRegistries::domains);
        self.view_registry(&handle, GoapRegistries::actions);
        self.view_registry(&handle, GoapRegistries::goals);
        self.view_registry(&handle, GoapRegistries::evaluators);
        self.view_registry(&handle, GoapRegistries::planners);
        self.view_registry(&handle, GoapRegistries::properties);
        let issues = debug_issues(handle.read().validate());
        self.add_issues("gwe-goap.registries", issues);
    }

    fn install_nav(&mut self) {
        let Some(handle) = self.insert_set("gwe-nav.registries", NavRegistries::with_builtins())
        else {
            return;
        };
        self.view_registry(&handle, NavRegistries::filters);
        self.view_registry(&handle, NavRegistries::links);
        self.view_registry(&handle, NavRegistries::areas);
        let issues = debug_issues(handle.read().validate());
        self.add_issues("gwe-nav.registries", issues);
    }
}

/// `registries: N set(s), M registry(ies), K record(s), I issue(s)`.
fn format_summary(summary: &RegistrySummary) -> String {
    format!(
        "registries: {} set(s), {} registry(ies), {} record(s), {} issue(s)",
        summary.sets, summary.registries, summary.records, summary.issues
    )
}

/// Distinct owners of `rows` with their record counts
/// (`builtin:gwe-ui x12, addon:foo x2`), `none` for an empty registry.
fn owners_summary(rows: &[RegistryRow]) -> String {
    if rows.is_empty() {
        return "none".to_owned();
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        *counts.entry(row.owner.as_str()).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .map(|(owner, count)| format!("{owner} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Maps `validate()` issue lists (the issue enums have no `Display`) to
/// diagnostic strings.
fn debug_issues<E: std::fmt::Debug>(result: Result<(), Vec<E>>) -> Vec<String> {
    match result {
        Ok(()) => Vec::new(),
        Err(issues) => issues.iter().map(|issue| format!("{issue:?}")).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_catalog_carries_every_set_and_validates_clean() {
        let catalog = RegistryCatalog::headless();
        // 11 sets: core, items, render, world, save, net, physics, alife, ai,
        // goap, nav.
        assert_eq!(catalog.hub().len(), 11, "sets in the hub");
        assert_eq!(catalog.issues(), &[] as &[String], "builtins validate");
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
        ] {
            assert!(names.iter().any(|n| n == expected), "hub has {expected}: {names:?}");
        }
        let summary = catalog.summary();
        assert_eq!(summary.sets, 11);
        assert_eq!(summary.registries, 48, "sub-registries");
        assert_eq!(summary.registries, catalog.views().len());
        assert_eq!(summary.issues, 0);
        // Built-in records are present: engine cvars, 34 ai records, 78
        // render records, 5 alife jobs, 45 goap actions, ...
        assert!(summary.records > 350, "records: {}", summary.records);
        assert!(catalog.summary_line().starts_with("registries: 11 set(s), "));
        assert!(catalog.summary_line().ends_with(" 0 issue(s)"));
    }

    #[test]
    fn views_carry_names_owners_and_records() {
        let catalog = RegistryCatalog::headless();
        let cvars = catalog
            .views()
            .iter()
            .find(|v| v.name() == "cvars")
            .expect("cvar view");
        assert_eq!(cvars.set(), "gwe-core.cvars");
        assert_eq!(cvars.full_name(), "gwe-core.cvars/cvars");
        let rows = cvars.rows();
        assert!(rows.len() > 80, "engine cvars: {}", rows.len());
        assert!(rows.iter().all(|row| row.owner == "builtin:gwe-core"));
        assert!(rows.iter().any(|row| row.key == "r_exposure"));
        // Render sub-registries are named by the registries themselves.
        let render: Vec<&str> = catalog
            .views()
            .iter()
            .filter(|v| v.set() == "gwe-render.registries")
            .map(RegistryView::name)
            .collect();
        assert_eq!(render.len(), 9, "render sub-registries: {render:?}");
        // AI/GOAP/ALife/Nav/World record counts.
        let count = |name: &str| {
            catalog
                .views()
                .iter()
                .find(|v| v.name() == name)
                .unwrap_or_else(|| panic!("view {name}"))
                .rows()
                .len()
        };
        assert_eq!(count("alife.job_types"), 5);
        assert_eq!(count("ai.schemes"), 8);
        assert_eq!(count("goap.planners"), 1);
        assert_eq!(count("nav.filters"), 2);
        assert_eq!(count("world.sim_phases"), 3);
        assert_eq!(count("save_hooks"), 2);
        assert_eq!(count("rng_streams"), 2);
        assert_eq!(count("collision_layers"), 4);
        // The item set is empty in the headless catalog (no item configs read).
        assert_eq!(count("items"), 0);
        assert_eq!(count("weapons"), 0);
    }

    #[test]
    fn list_lines_report_summary_records_and_owners() {
        let catalog = RegistryCatalog::headless();
        let lines = catalog.list_lines(None);
        assert!(lines[0].starts_with("registries: 11 set(s), "), "{}", lines[0]);
        assert!(lines.len() > 10, "one line per sub-registry: {lines:?}");
        let count = CVarRegistry::with_engine_cvars().len();
        let expected = format!("gwe-core.cvars/cvars: {count} record(s) [builtin:gwe-core x{count}]");
        assert!(
            lines
                .iter()
                .any(|l| l.trim() == expected),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("gwe-items.registries/items: 0 record(s) [none]")),
            "{lines:?}"
        );
        // Prefix filter: set name, sub-registry name and `set/name`.
        let alife = catalog.list_lines(Some("gwe-alife"));
        assert!(
            alife[0].starts_with("registries: 1 set(s), 8 registry(ies), "),
            "{}",
            alife[0]
        );
        assert!(alife[0].ends_with(" 0 issue(s)"), "{}", alife[0]);
        assert_eq!(alife.len(), 9, "summary + 8 alife registries: {alife:?}");
        let jobs = catalog.list_lines(Some("alife.job_types"));
        assert_eq!(jobs.len(), 2, "summary + alife.job_types: {jobs:?}");
        assert!(jobs[1].contains("alife.job_types: 5 record(s)"), "{jobs:?}");
        // A partial name matches every sub-registry with that prefix.
        let job_family = catalog.list_lines(Some("alife.job"));
        assert_eq!(job_family.len(), 3, "{job_family:?}");
        let none = catalog.list_lines(Some("nope"));
        assert_eq!(none.len(), 2);
        assert_eq!(none[1], "no registries matching 'nope'");
    }

    #[test]
    fn owner_line_reports_registry_and_record_owners_and_errors() {
        let catalog = RegistryCatalog::headless();
        let line = catalog
            .owner_line("cvars", Some("r_exposure"))
            .expect("record owner");
        assert_eq!(line, "gwe-core.cvars/cvars[r_exposure]: owner builtin:gwe-core");
        // Fully qualified name, case-insensitive key.
        let line = catalog
            .owner_line("gwe-core.cvars/cvars", Some("R_EXPOSURE"))
            .expect("qualified owner");
        assert!(line.ends_with("owner builtin:gwe-core"), "{line}");
        // Whole registry: record count and owners.
        let line = catalog.owner_line("alife.job_types", None).expect("registry owners");
        assert_eq!(line, "gwe-alife.registries/alife.job_types: 5 record(s) [builtin:gwe-alife x5]");
        // A set name reports every sub-registry of the set.
        let lines = catalog.owner_line("gwe-nav.registries", None).expect("set owners");
        assert_eq!(lines.lines().count(), 3, "{lines}");
        assert!(lines.contains("gwe-nav.registries/nav.filters: 2 record(s)"), "{lines}");
        // Errors.
        let err = catalog.owner_line("nope", None).unwrap_err();
        assert!(err.contains("unknown registry 'nope'"), "{err}");
        assert!(err.contains("registry_list"), "{err}");
        let err = catalog.owner_line("cvars", Some("nope")).unwrap_err();
        assert_eq!(err, "registry_owner: key 'nope' not found in cvars");
        let err = catalog.owner_line("  ", None).unwrap_err();
        assert_eq!(err, "usage: registry_owner <registry> [key]");
    }

    #[test]
    fn insert_set_records_hub_errors_as_issues() {
        let mut catalog = RegistryCatalog::headless();
        // Same type twice: the hub rejects it, the catalog records an issue.
        assert!(catalog
            .insert_set("gwe-core.cvars.again", CVarRegistry::with_engine_cvars())
            .is_none());
        assert_eq!(catalog.issues().len(), 1);
        assert!(catalog.issues()[0].starts_with("gwe-core.cvars.again: "), "{:?}", catalog.issues());
        assert_eq!(catalog.summary().issues, 1);
        // The rest of the catalog keeps working.
        assert!(catalog.owner_line("cvars", Some("r_exposure")).is_ok());
    }

    #[test]
    fn for_level_keeps_the_builtin_alife_set_without_a_dataset() {
        let catalog = RegistryCatalog::for_level(ItemRegistries::empty(), None);
        let jobs = catalog
            .views()
            .iter()
            .find(|v| v.name() == "alife.job_types")
            .expect("alife jobs")
            .rows();
        assert_eq!(jobs.len(), 5);
        assert_eq!(catalog.hub().len(), 11);
    }

    #[test]
    fn catalog_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RegistryCatalog>();
        assert_send_sync::<RegistryView>();
    }
}
