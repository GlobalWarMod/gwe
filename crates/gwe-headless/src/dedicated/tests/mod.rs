use std::path::{Path, PathBuf};
use std::time::Duration;

use gwe_net_session::net_app::{self, NetSession};
use gwe_net_session::player::PlayerConfig;

use super::*;

mod bench;
mod config;
mod integration;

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
    net_app::level_identity(REAL_ROOT, level).expect("level identity")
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
            config: None,
            send_budget_kbps: None,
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
    }
}
