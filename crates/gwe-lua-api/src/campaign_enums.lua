-- ai_stalker_script.cpp / stalker_decision_space.h
stalker_ids = {
  property_alive = 0,
  property_dead = 1,
  property_already_dead = 2,
  property_alife = 3,
  property_puzzle_solved = 4,
  property_smart_terrain_task = 5,
  property_items = 6,
  property_enemy = 7,
  property_danger = 8,
  property_item_to_kill = 9,
  property_found_item_to_kill = 10,
  property_item_can_kill = 11,
  property_found_ammo = 12,
  property_ready_to_kill = 13,
  property_ready_to_detour = 14,
  property_see_enemy = 15,
  property_panic = 17,
  property_in_cover = 18,
  property_looked_out = 19,
  property_position_holded = 20,
  property_enemy_detoured = 21,
  property_use_suddenness = 22,
  property_use_crouch_to_look_out = 24,
  property_critically_wounded = 29,
  property_enemy_critically_wounded = 30,
  property_danger_unknown = 38,
  property_danger_in_direction = 39,
  property_danger_grenade = 40,
  property_danger_by_sound = 41,
  property_cover_actual = 42,
  property_cover_reached = 43,
  property_looked_around = 44,
  property_grenade_exploded = 45,
  property_anomaly = 46,
  property_inside_anomaly = 47,
  property_pure_enemy = 23,
  property_script = 74,
  action_dead = 0,
  action_dying = 1,
  action_gather_items = 2,
  action_no_alife = 3,
  action_smart_terrain_task = 4,
  action_solve_zone_puzzle = 5,
  action_reach_task_location = 6,
  action_accomplish_task = 7,
  action_reach_customer_location = 8,
  action_communicate_with_customer = 9,
  get_out_of_anomaly = 10,
  detect_anomaly = 11,
  action_get_item_to_kill = 12,
  action_find_item_to_kill = 13,
  action_make_item_killing = 14,
  action_find_ammo = 15,
  action_aim_enemy = 16,
  action_get_ready_to_kill = 17,
  action_kill_enemy = 19,
  action_retreat_from_enemy = 20,
  action_take_cover = 21,
  action_look_out = 22,
  action_hold_position = 23,
  action_get_distance = 24,
  action_detour_enemy = 25,
  action_search_enemy = 26,
  action_sudden_attack = 28,
  action_kill_enemy_if_not_visible = 29,
  action_reach_wounded_enemy = 30,
  action_prepare_wounded_enemy = 32,
  action_kill_wounded_enemy = 33,
  action_kill_if_player_on_the_path = 35,
  action_critically_wounded = 36,
  action_kill_if_enemy_critically_wounded = 37,
  action_danger_unknown_planner = 70,
  action_danger_in_direction_planner = 71,
  action_danger_grenade_planner = 72,
  action_danger_by_sound_planner = 73,
  action_danger_unknown_take_cover = 74,
  action_danger_unknown_look_around = 75,
  action_danger_unknown_search = 76,
  action_danger_in_direction_take_cover = 77,
  action_danger_in_direction_look_out = 78,
  action_danger_in_direction_hold_position = 79,
  action_danger_in_direction_detour = 80,
  action_danger_in_direction_search = 81,
  action_danger_grenade_take_cover = 82,
  action_danger_grenade_wait_for_explosion = 83,
  action_danger_grenade_take_cover_after_explosion = 84,
  action_danger_grenade_look_around = 85,
  action_danger_grenade_search = 86,
  action_death_planner = 87,
  action_alife_planner = 88,
  action_combat_planner = 89,
  action_anomaly_planner = 90,
  action_danger_planner = 91,
  action_post_combat_wait = 34,
  action_script = 92,
  sound_die = 0,
  sound_die_in_anomaly = 1,
  sound_injuring = 2,
  sound_humming = 3,
  sound_alarm = 4,
  sound_attack_no_allies = 5,
  sound_attack_allies_single_enemy = 6,
  sound_attack_allies_several_enemies = 7,
  sound_backup = 8,
  sound_detour = 9,
  sound_search1_no_allies = 11,
  sound_search1_with_allies = 10,
  sound_enemy_lost_no_allies = 12,
  sound_enemy_lost_with_allies = 13,
  sound_injuring_by_friend = 14,
  sound_panic_human = 15,
  sound_panic_monster = 16,
  sound_tolls = 17,
  sound_wounded = 18,
  sound_grenade_alarm = 19,
  sound_friendly_grenade_alarm = 20,
  sound_need_backup = 21,
  sound_running_in_danger = 22,
  sound_kill_wounded = 23,
  sound_enemy_critically_wounded = 24,
  sound_enemy_killed_or_wounded = -805289984,
  sound_script = 27,
}

-- script_game_object_script.cpp / sight_manager_space.h
CSightParams = {
  eSightTypeCurrentDirection = 0,
  eSightTypePathDirection = 1,
  eSightTypeDirection = 2,
  eSightTypePosition = 3,
  eSightTypeObject = 4,
  eSightTypeCover = 5,
  eSightTypeSearch = 6,
  eSightTypeLookOver = 7,
  eSightTypeCoverLookOver = 8,
  eSightTypeFireObject = 9,
  eSightTypeFirePosition = 10,
  eSightTypeAnimationDirection = 11,
  eSightTypeDummy = -1,
}

-- script_animation_action_script.cpp / ai_monster_space.h
anim = {
  free = 1,
  danger = 0,
  panic = 2,
  stand_idle = 0,
  capture_prepare = 1,
  sit_idle = 2,
  lie_idle = 3,
  eat = 4,
  sleep = 5,
  rest = 6,
  attack = 7,
  look_around = 8,
  turn = 9,
}

-- script_hit_script.cpp / alife_space.h
hit = {
  burn = 0,
  shock = 1,
  strike = 7,
  wound = 5,
  radiation = 3,
  telepatic = 4,
  chemical_burn = 2,
  explosion = 8,
  fire_wound = 6,
  physic_strike = 11,
  light_burn = 10,
  dummy = 12,
}

-- memory_space_script.cpp / danger_object.h
danger_object = {
  bullet_ricochet = 0,
  attack_sound = 1,
  entity_attacked = 2,
  entity_death = 3,
  entity_corpse = 4,
  attacked = 5,
  grenade = 6,
  enemy_sound = 7,
  visual = 0,
  sound = 1,
  hit = 2,
}

-- script_movement_action_script.cpp / ai_monster_space.h
move = {
  crouch = 0,
  standing = 1,
  walk = 0,
  run = 1,
  stand = 2,
}

-- script_watch_action_script.cpp / sight_manager_space.h
look = {
  cur_dir = 0,
  fire_point = 10,
}

-- xr_statistic.script and stalker class IDs from class_registrator.script and object_factory_register.cpp.
-- GWE objects expose the normalized CLSID hash (gwe_classes::clsid_from_text).
clsid = clsid or {}
clsid.bloodsucker_s = 0xab4e9bd6 -- SM_BLOOD
clsid.boar_s = 0x0ab019db -- SM_BOARW
clsid.burer_s = 0x97eace68 -- SM_BURER
clsid.chimera_s = 0x8dd608f8 -- SM_CHIMS
clsid.controller_s = 0x2e88de88 -- SM_CONTR
clsid.dog_s = 0x24143636 -- SM_DOG_S
clsid.flesh_s = 0x1be89138 -- SM_FLESH
clsid.gigant_s = 0x2f63cb67 -- SM_GIANT
clsid.poltergeist_s = 0x658edee7 -- SM_POLTR
clsid.psy_dog_s = 0x231434a3 -- SM_DOG_P
clsid.pseudodog_s = 0x09c6ea5f -- SM_P_DOG
clsid.snork_s = 0xffa630fb -- SM_SNORK
clsid.tushkano_s = 0xf53e164b -- SM_TUSHK
clsid.cat_s = 0x97fc4e34 -- SM_CAT_S
clsid.rat_s = 0xf1b8fa51 -- SM_RAT
clsid.rat = 0x376326ab -- AI_RAT
clsid.zombie_s = 0xe0916601 -- SM_ZOMBI
clsid.fracture_s = 0x13e77c73 -- SM_IZLOM
clsid.script_stalker = 0x939dde1b -- AI_STL_S
