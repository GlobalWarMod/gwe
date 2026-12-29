//! MT6.2: fill the existing save identity cache while loading the simulation.
//! The worker has no access to the simulation, UI, or mounted world. Its scope
//! ends before either the CLI loader or the window can observe the store.

use super::SaveStore;

pub(crate) fn build_sim<T>(store: &mut SaveStore, prefetch: bool, build: impl FnOnce() -> T) -> T {
    let enabled = prefetch && std::env::var("GWE_MT_SAVE_IDENTITY").as_deref() != Ok("lazy");
    prepare(store, enabled, build)
}

fn prepare<T>(store: &mut SaveStore, enabled: bool, build: impl FnOnce() -> T) -> T {
    if !enabled {
        return build();
    }
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("gwe-save-identity".into())
            .spawn_scoped(scope, move || {
                #[cfg(feature = "tracy")]
                if let Some(client) = gwe_profiler::tracy_client::Client::running() {
                    client.set_thread_name("gwe-save-identity");
                }
                let _zone = gwe_profiler::zone!("worker/save/identity");
                // Only successful reads populate the cache. A missing file
                // is retried and diagnosed by the normal save/load path.
                let _ = store.identity();
            });
        let result = build();
        if let Ok(worker) = worker {
            let _zone = gwe_profiler::zone!("startup/save_identity_join");
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
        result
    })
}

/// Keep the worker scoped to one neighbor. Even cancellation and early
/// returns from the loader join it before another destination can start.
pub(crate) fn stage_neighbor<T>(
    root: &str,
    name: &str,
    enabled: bool,
    build: impl FnOnce() -> T,
) -> (T, Option<(String, super::SaveIdentity)>) {
    if !enabled || std::env::var("GWE_MT_SAVE_IDENTITY").as_deref() == Ok("lazy") {
        return (build(), None);
    }
    let mut scratch = SaveStore::new(root, Some(name));
    let scene = prepare(&mut scratch, true, build);
    let cached = scratch.take_cached_identity().map(|id| (root.to_owned(), id));
    (scene, cached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prefetch_retries_failures_and_obeys_normal_cache_invalidation() {
        let root = std::env::temp_dir().join(format!("gwe-mt6-identity-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let data = root.join("gamedata");
        let level = data.join("levels/factory");
        fs::create_dir_all(&level).unwrap();
        fs::create_dir(data.join("configs")).unwrap();
        let make = || SaveStore::new(root.to_str().unwrap(), Some("factory"));
        let mut retry = make();
        let owner = std::thread::current().id();
        assert_eq!(
            prepare(&mut retry, true, || std::thread::current().id()),
            owner
        );
        assert!(retry.identity().is_err());

        fs::write(level.join("level.geom"), b"geometry").unwrap();
        fs::write(level.join("level.cform"), b"collision").unwrap();
        fs::write(level.join("level.ltx"), b"level").unwrap();
        fs::write(data.join("configs/system.ltx"), b"system").unwrap();
        let original = retry.identity().unwrap();
        let (_, cached) = stage_neighbor(root.to_str().unwrap(), "factory", true, || ());
        let (source, id) = cached.unwrap();
        let mut destination = make();
        destination.install_travel_identity("wrong_root", id.clone());
        assert!(destination.take_cached_identity().is_none());
        destination.set_level(Some("other"));
        destination.install_travel_identity(&source, id.clone());
        assert!(destination.take_cached_identity().is_none());
        destination.set_level(Some("factory"));
        destination.install_travel_identity(&source, id);
        assert_eq!(destination.take_cached_identity(), Some(original.clone()));
        let mut warm = make();
        let mut lazy = make();
        prepare(&mut warm, true, || ());
        prepare(&mut lazy, false, || ());
        fs::write(level.join("level.geom"), b"new geometry").unwrap();
        assert_eq!(warm.identity().unwrap(), original);
        let changed = lazy.identity().unwrap();
        assert_ne!(original, changed);
        warm.invalidate_identity();
        assert_eq!(warm.identity().unwrap(), changed);
        warm.set_level(Some("other"));
        assert!(warm.identity().is_err());
        assert!(!root.join("appdata").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
