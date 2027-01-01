use gwe_physics::{PhysicsWorld, Vec3};

use crate::{items_app::ItemsApp, player, sim_app::SimRuntime, water_field::WaterField};

const DOCUMENT: &str = "main_story_5_lab_x8_documents";

pub(crate) fn prepare(
    rt: &mut SimRuntime,
    items: &ItemsApp,
    config: player::PlayerConfig,
    water: WaterField,
) -> Result<player::PlayerSystem, String> {
    if rt.level != "labx8" {
        return Err(format!("expected labx8, loaded {}", rt.level));
    }
    let document = items.world().iter().find(|item| item.section == DOCUMENT && !item.taken)
        .ok_or("labx8 level.spawn has no free documents")?;
    let [x, y, z] = document.position;
    let world = &mut rt.sim.physics;
    // The negative X approach places the document ahead of the other loose items.
    let approach = Vec3::new(x - 1.2, y, z);
    let down = Vec3::new(0.0, -1.0, 0.0);
    let floor = world.cast_ray_world(approach, down, 2.0);
    if !floor.hit {
        return Err("no floor on the approach to the documents".into());
    }
    let center = approach + down * floor.distance
        + Vec3::new(0.0, config.capsule_center_offset() + player::SPAWN_GAP, 0.0);
    if !player::spawn_pose_valid(world, center, &config) {
        return Err("no supported player pose on the approach to the documents".into());
    }
    let mut system = player::PlayerSystem::new_shared_at(world, config, center, rt.sim.foliage.clone(), water)?;
    let target = glam::Vec3::from_array(document.position);
    system.controller.face_point(target);
    let offset = target - system.controller.eye();
    system.controller.player.pitch = player::clamp_pitch(offset.y.atan2(offset.x.hypot(offset.z)), config.max_pitch);
    let candidate = items.pickup_candidate(system.controller.eye().to_array(), system.controller.player.yaw, Some(world), None);
    if !candidate.is_some_and(|index| items.world()[index].spawn_id == document.spawn_id) {
        return Err("the documents are not the first reachable pickup from the QA start".into());
    }

    // Let the usual first-update callbacks initialize the imported task manager.
    rt.tick_once();
    let bridge = rt.sim.lua().ok_or("campaign unavailable in labx8")?;
    bridge.api.eval(r#"
        local id = 'main_5_search_labx8'
        xr_effects.give_task(db.actor, db.actor, {id})
        local entry = assert(db.actor:get_task(id))
        assert(db.actor:is_active_task(entry))
        assert(not has_alife_info(id..'_task_done'))
        assert(not db.actor:object('main_story_5_lab_x8_documents'))
    "#).map_err(|error| error.to_string())?;
    log::info!("qa x8: ready, task main_5_search_labx8 active, document spawn {} at {:?}", document.spawn_id, document.position);
    Ok(system)
}
