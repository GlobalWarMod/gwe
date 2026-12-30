use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gwe_net_session::net_app::{self, NetSession};
use gwe_net_session::player::PlayerConfig;

use super::*;

mod bench;
mod config;
mod coop;
mod integration;
mod lifecycle;
mod save;

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "gwe-dedicated-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("appdata")).unwrap();
    root
}

fn write_config(root: &Path, text: &str) {
    std::fs::write(root.join("appdata").join("mp_server.ltx"), text).unwrap();
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Temporary profile root for tests that write save slots (plan 93 S0). `gamedata` is
/// linked to the read-only real asset root, while `appdata` (and therefore every
/// `appdata/saves` write, rename and delete) lives in a fresh `%TEMP%` directory unique
/// to the test (tag + PID + millisecond + counter). The directory is removed on drop.
/// A failed link aborts the test before any store opens, so no test can fall back to
/// writing into the real profile.
struct TempProfile {
    root: PathBuf,
    link: PathBuf,
}

impl TempProfile {
    fn new(tag: &str) -> Self {
        Self::from_assets(tag, Path::new(REAL_ROOT))
    }

    fn from_assets(tag: &str, assets: &Path) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let root = std::env::temp_dir().join(format!(
            "gwe-headless-{tag}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap_or_else(|error| {
            panic!("cannot create test profile {}: {error}", root.display())
        });
        let gamedata = assets.join("gamedata");
        let link = root.join("gamedata");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link)
                    .arg(&gamedata)
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&gamedata, &link).is_ok()
            }
            #[cfg(not(any(windows, unix)))]
            {
                false
            }
        };
        if !linked || !link.exists() {
            let _ = std::fs::remove_dir_all(&root);
            panic!(
                "cannot link {} into test profile {}",
                gamedata.display(),
                root.display()
            );
        }
        Self { root, link }
    }

    fn root(&self) -> &Path {
        &self.root
    }

    /// Root as passed to `DedicatedOptions::root` (assets through the link, saves under
    /// the isolated `appdata`).
    fn path_str(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    /// Slot manager over the isolated `<root>/appdata/saves` (the server namespace the
    /// dedicated save path uses).
    fn slot_manager(&self) -> gwe_save::SlotManager {
        gwe_save::SlotManager::for_appdata_kind(&self.root, gwe_save::slot::SlotKind::Server)
    }
}

impl Drop for TempProfile {
    fn drop(&mut self) {
        // Remove the link itself first so the real asset tree is never traversed.
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&self.link);
        #[cfg(not(windows))]
        let _ = std::fs::remove_file(&self.link);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- real-level loopback integration (skipped without the game assets) ----

const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

fn real_assets() -> bool {
    let ok = Path::new(REAL_ROOT)
        .join("gamedata")
        .join("levels")
        .join("factory")
        .join("level.cform")
        .is_file();
    if !ok {
        eprintln!("skipping dedicated integration test: {REAL_ROOT} is not present");
    }
    ok
}

fn real_identity(level: &str) -> net_app::LevelIdentity {
    net_app::session_map(REAL_ROOT, &net_app::WorldMap::ready(level))
        .expect("world profile").network_identity()
}

fn pump_client(client: &mut NetSession) {
    client.poll();
}

/// Pumps a few server ticks without advancing simulation time noticeably (for joining).
fn pump_until(
    server: &mut DedicatedServer,
    clients: &mut [&mut NetSession],
    mut done: impl FnMut(&NetSession, &mut [&mut NetSession]) -> bool,
) -> bool {
    for _ in 0..4000 {
        server.tick_once();
        for client in clients.iter_mut() {
            pump_client(client);
        }
        if done(server.session(), &mut clients[..]) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

/// Synthetic flat world with a floor plane at y = 0 (client-side prediction world of the
/// heavy measurement: the clients only need to emit inputs while the server runs the real
/// `factory` trimesh).
fn flat_world() -> gwe_physics_rapier::RapierPhysicsWorld {
    use gwe_physics::PhysicsWorld;
    let cfg = PlayerConfig::default();
    let mut world = gwe_physics_rapier::RapierPhysicsWorld::with_gravity(gwe_physics::Vec3::new(
        0.0,
        cfg.gravity,
        0.0,
    ));
    world
        .add_body(
            &gwe_physics::BodyDesc::static_body(gwe_physics::ColliderShape::cuboid(
                80.0, 0.5, 80.0,
            ))
            .at(gwe_physics::Vec3::new(0.0, -0.5, 0.0))
            .with_material(0.9, 0.0),
        )
        .expect("flat floor");
    world.step(1.0 / 60.0);
    world
}

fn auto_input(frame: u64) -> gwe_net_session::player::PlayerInput {
    use gwe_net_session::player::PlayerInput;
    PlayerInput {
        forward: 1.0,
        strafe: if frame % 97 > 60 { 0.5 } else { 0.0 },
        run: true,
        sprint: false,
        jump: frame % 180 == 30,
        jump_held: frame % 180 == 30,
        jump_release: false,
    }
}

fn dedicated_options(level: &str) -> DedicatedOptions {
    DedicatedOptions {
        root: REAL_ROOT.to_owned(),
        cli: CliOverrides {
            port: Some(0),
            max_clients: Some(2),
            name: Some("DedicatedTest".to_owned()),
            level: Some(level.to_owned()),
            ..CliOverrides::default()
        },
        sim: SimSettings {
            agents: 64,
            no_nav: true,
            combat: true,
            ..SimSettings::default()
        },
        frames: 0,
        save: None,
        load: None,
        demo_item: true,
        travel_route: Vec::new(),
        travel_wait_peers: 1,
        travel_squad: Vec::new(),
    }
}
