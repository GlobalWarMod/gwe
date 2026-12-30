//! Installed plan 115 resources. Isolate engine inputs, run the shipped functions.
use gwe_lua_api::{LuaApi, LuaApiConfig, XrayCompat};

fn check(module: &str, body: &str) {
    check_args(module, body, "")
}

fn check_args(module: &str, body: &str, args: &str) {
    let root = std::env::var("GWE_ROOT").unwrap();
    let api = LuaApi::open(
        std::path::Path::new(&root),
        LuaApiConfig::new()
            .with_level_name("factory")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_command_line(args)
                    .with_preload(["utils", "db"])
                    .with_actor_id(0),
            ),
    )
    .unwrap();
    api.load_global_script("_g").unwrap();
    if module == "sim_garrison_pack" {
        api.load_script_namespace("sim_squad").unwrap();
    }
    api.load_script_namespace(module).unwrap();
    api.eval(body).unwrap();
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_live_factions() {
    check(
        "sim_factions",
        r#"
        sim_tables.active_factions = {"none","absent","dead","eco","duty"}
        local info = sim_factions.faction_information
        info.none, info.dead, info.eco, info.duty = {total_power=1},{active_npc=0},{passive_npc=1},{total_power=2}
        assert(sim_factions.get_rand_live_faction("eco") == "duty")
        assert(sim_factions.get_rand_live_faction(nil,"duty") == "eco")
        assert(sim_factions.get_rand_live_faction("duty","eco") == nil)
        sim_tables.active_factions = {}
        assert(sim_factions.get_rand_live_faction() == nil)
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_garrison_changes_owner() {
    check(
        "sim_garrison_pack",
        r#"
        local smart = {id=31, owning_faction="duty"}
        local squad = {id=5, faction="duty"}
        function squad:get_squad_community() return self.faction end
        function squad:set_squad_community(f) self.faction=f end
        IsSmart = function(v) return v==smart end
        IsSquad = function(v) return v==squad end
        local entry = {section="duty_sim_squad_advanced",faction="stalker",npc_count=3}
        SIMBOARD = {smarts={[31]={meta={entry}, squads={}}}}
        sim_tables.registered_squads = {duty={[5]=squad}}
        squad_community_by_behaviour = {stalker="stalker"}
        sim_squad.create_squad = function() return squad end
        utils.debug_obj_name = tostring
        utils.squad_debug_desc = tostring
        local next_base = {id=32}
        local reached, assigned = 0, 0
        function next_base:on_reach_target(s)
            assert(s == squad and s.faction=="stalker" and #SIMBOARD.smarts[31].meta==0)
            reached=reached+1
        end
        function squad:squad_members() local done=false return function() if not done then done=true return {object={id=42}} end end end
        function SIMBOARD:setup_squad_and_group(member)
            assert(member.id==42)
            assigned=assigned+1
        end
        IsSmart=function(v) return v==smart or v==next_base end
        IsLeaderSquad=function() return false end
        sim_squad.alife_object=function(id) if id==32 then return next_base end end
        sim_squad.get_follow_target=function() return nil end
        sim_smart.already_captured_smarts={[31]=true}
        squad.current_target_id=31
        local count = sim_garrison_pack.spawn_for_order_from_meta(smart,32,nil,"One","stalker",true)
        assert(not sim_smart.already_captured_smarts[31] and reached==1 and assigned==1)
        assert(squad.current_target_id==32 and squad.assigned_target_id==32 and squad.latest_target_id==32)
        assert(sim_tables.registered_squads.stalker[5].target==32)
        assert(count==1 and squad.faction=="stalker")
        local reg = sim_tables.registered_squads
        assert(reg.stalker[5]==squad and not reg.duty[5])
        assert(#SIMBOARD.smarts[31].meta==0)
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_doors() {
    check(
        "ph_door",
        r#"
        assert(vector():set(1,2,3):distance_to(vector():set(4,6,3)) == 5)
        local count, combat, now = 0,false,100
        time_global = function() return now end
        local pos = vector():set(0,0,0)
        local npc = {position=function() return pos end,has_best_enemy=function() return combat end}
        local action = {st={closed=true,locked=true,not_for_npc=false}}
        function action:use_callback() count=count+1 self.st.closed=not self.st.closed end
        db.storage[7]={ph_door={door_action=action}}
        db.level_doors = {[7]=vector():set(3,0,0)}
        local p = {1,0,0}
        ph_door.door_xyz[7]=p
        local doors={}
        ph_door.try_to_open_door(npc,doors)
        action.st.locked=false
        p[2]=2
        ph_door.try_to_open_door(npc,doors)
        p[1],p[2]=3,0
        ph_door.try_to_open_door(npc,doors)
        assert(count==0)
        combat=true
        ph_door.try_to_open_door(npc,doors)
        assert(count==1 and doors[7])
        now=8099
        ph_door.try_to_close_door(npc,doors)
        assert(count==1)
        now=8100
        ph_door.try_to_close_door(npc,doors)
        assert(count==2 and not doors[7])
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_escort() {
    check(
        "xr_conditions",
        r#"
        local alive, now = true, 6000
        local target = {id=function() return 7 end,alive=function() return alive end}
        local companion = {id=function() return 9 end,has_info=function(_,s) return s=="npcx_is_companion" end}
        time_global=function() return now end
        xr_combat_ignore.fighting_with_actor_npcs={}
        db.storage[7]={__escort_actor_alert=1001}
        axr_companions.non_task_companions={[9]=true}
        local check=xr_conditions.is_enemy_fighting_actor
        assert(check(target,companion) and not check(target,nil))
        now=6001
        assert(not check(target,companion))
        now=1000
        assert(not check(target,companion))
        xr_combat_ignore.fighting_with_actor_npcs[7]=true
        assert(check(target,companion))
        alive=false
        assert(not check(target,companion))
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_sector() {
    check(
        "sim_squad",
        r#"
        gw_last_stand.active = function() return false end
        sim_factions.faction_information.monster = {base_count=29}
        for _, name in ipairs({"default","prefix_vs_monster","vs_","vs_stalker"}) do
            gw_game_state.set("sector", name)
            assert(sim_squad.get_spawn_section_name("monster") == "monster_sim_squad_rybech")
        end
        gw_game_state.set("sector","vs_monster")
        assert(sim_squad.get_spawn_section_name("monster") == "monster_sim_squad_legend")
        sim_factions.faction_information.monster.base_count=30
        assert(sim_squad.get_spawn_section_name("monster") == "monster_sim_squad_master")
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_leader_id_forms() {
    check(
        "gm_faction_leaders_events_after_dead",
        r#"
        local events = gm_faction_leaders_events_after_dead
        utils.actor_base_faction = function() return "stalker" end
        local victim = {id=17}
        for _, who in ipairs({{}, {id=17}, {id=function() return 17 end}, {id=23}, {id=0}}) do
            events.hegemony(victim,who,"stalker")
        end
        for _, who in ipairs({{id=23},{id=function() return 23 end}}) do
            events.vendeta(victim,who,"stalker")
            events.punishment(victim,who,"stalker")
        end
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_offline_faction_removal() {
    check(
        "sim_combat_manager",
        r#"
        local squad={id=7,name=function() return "loser" end,npc_count=function() return 1 end,
            remove_npc=function() error("removed squad used after callback") end}
        local victim={id=12,group_id=7,section_name=function() return "test_leader" end,
            community=function() return "duty" end,character_name=function() return "Captain" end}
        local commander={id=13}
        local winner={id=8,commander_id=function() return 13 end}
        local objects={[7]=squad,[8]=winner,[12]=victim,[13]=commander}
        alife_object=function(id) assert(id~=65535) return objects[id] end
        IsSquad=function(o) return o==squad or o==winner end
        ui_mm_faction_editor.GetLeaderName=function() return "Captain" end
        local deaths,news=0,0
        gm_faction_leaders.notify_leader_dead_offline_empty_squad=function() news=news+1 end
        RegisterScriptCallback("npc_on_death_offline",function(dead,who)
            assert(dead==victim and who==commander)
            deaths=deaths+1
            objects[7],objects[12]=nil,nil
        end)
        sim_combat_manager.on_game_start()
        local loss={4,7,12,8,1,1,1,1}
        SendScriptCallback("gw_eoc_offline_combat_result",{{4,65535,12,8},loss,loss})
        assert(event_bus.callback_errors()==0)
        assert(deaths==1 and news==1)
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_danger() {
    check(
        "xr_danger",
        r#"
        local kind = danger_object.entity_corpse
        local obj = {death_time=function() return 7 end, name=function() return "body" end}
        local d={type=function() return kind end, time=function() return 43 end,
            object=function() return obj end, dependent_object=function() return {name=function() return "source" end} end}
        assert(xr_danger.get_danger_time(d)==7)
        kind=danger_object.grenade
        assert(xr_danger.get_danger_name(d)=="body")
        kind=danger_object.attack_sound
        assert(xr_danger.get_danger_time(d)==43 and xr_danger.get_danger_name(d)=="source")
        kind=danger_object.entity_corpse
        obj=nil
        assert(xr_danger.get_danger_time(d)==0)
        -- The perception enum reuses 0..2. Radius rules must use danger keys.
        xr_danger.DangerIgnore={bullet_ricochet=4, attack_sound=9, entity_attacked=16}
        xr_danger.xr_logic={
            parse_condlist=function(_,key,section,value)
                assert(section=="danger_object")
                return value
            end,
            pick_section_from_condlist=function(_,_,value) return value end
        }
        local npc={id=function() return 7 end}
        for i,k in ipairs({danger_object.visual,danger_object.sound,danger_object.hit}) do
            local function within(x)
                return xr_danger.danger_in_radius(npc,d,k,vector():set(0,0,0),vector():set(x,0,0),1000)
            end
            assert(within(i) and not within(i+1))
        end
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_cover() {
    check(
        "smart_terrain",
        r#"
        local job={missing_cover="late"}
        local smart={is_on_actor_level=true, npc_by_job_section={guard=2},
            npc_info={[0]={job={relieve_section="guard"}}, [2]={job=job}}}
        local npc={id=function() return 0 end}
        local covers={}
        se_smart_cover.registered_smartcovers=covers
        gulag_general.get_job_precondition=function() return nil end
        local switch=smart_terrain.se_smart_terrain.switch_to_desired_job
        switch(smart,npc)
        assert(not smart.npc_info[0].need_job and job.missing_cover=="late")
        covers.late={m_game_vertex_id=18,m_level_vertex_id=23}
        CALifeSmartTerrainTask=function(g,l)
            assert(g==18 and l==23)
            return {game_vertex_id=function() return g end,position=function() return vector():set(1,2,3) end}
        end
        game_graph=function() return {vertex=function() return {level_id=function() return 5 end} end} end
        switch(smart,npc)
        assert(smart.npc_info[0].need_job=="guard" and not job.missing_cover)
        assert(job.game_vertex_id==18 and job.level_id==5 and job.position.z==3)
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_regroup() {
    check(
        "sim_squad_scripted",
        r#"
        local now, moved=1,{}
        time_global=function() return now end
        sim_brain.initialized=true
        utils.debug_enabled=function() return false end
        utils.squad_debug_desc=tostring
        local squad={id=50,first_update=true,npc_count=function() return 4 end,
            commander_id=function() return 2 end, refresh=function() end,
            distance_to=function() return 10 end}
        function squad:squad_members()
            local i=0
            return function()
                i=i+1
                if i<=4 then return {id=i} end
            end
        end
        for id,x in ipairs({0,2,8,4}) do
            local p=vector():set(x,0,0)
            db.storage[id]={object={
                position=function() return p end, id=function() return id end,
                is_builded_path_failed=function() return id<=2 end,
                alive=function() return true end, accessible=function() return true end,
                set_npc_position=function(_,v) moved[id]=v.x end}}
        end
        alife_object=function() return squad end
        IsSquad=function(o) return o==squad end
        local tick=sim_squad_scripted.native_hook_begin
        assert(tick(50,false,nil))
        assert(not moved[1])
        now=10001
        assert(tick(50,false,nil))
        assert(moved[1]==4 and moved[2]==4)
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_save_thresholds() {
    check(
        "savegame_conditions",
        r#"
        savegame_conditions.db = {actor={alive=function() return true end, bleeding=0, radiation=0}}
        local db = savegame_conditions.db
        level.present=function() return true end
        alife_storage_manager={get_state=function() return {enable_conditions_mode=true} end}
        xr_conditions={surge_started=function() return false end}
        psi_storm_manager={is_started=function() return false end}
        xr_combat_ignore={fighting_with_actor_npcs={}}
        GetString=function(k) return k end
        local msg
        SetHudMsg=function(s) msg=s end
        get_console().execute=function() end
        db.actor.health=0.5
        assert(not savegame_conditions.check_and_apply("st_ui_save"))
        for i,h in ipairs({0.49,0.40,0.25,0.10}) do
            db.actor.health=h
            assert(savegame_conditions.check_and_apply("st_ui_save"))
            assert(msg=="st_ui_no_save_injury_"..i, tostring(msg))
        end
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_ssfx_console() {
    check(
        "ssfx_001_mcm",
        r#"
        local calls=0
        gwe.cvars.get=function(k) if k=="known" then return "on" end end
        get_console().execute=function(_,s) assert(s=="known 1") calls=calls+1 end
        ssfx_001_mcm.execute_if_supported("unknown 1")
        ssfx_001_mcm.execute_if_supported("known 1")
        assert(calls==1 and get_console():get_bool("known"))
    "#,
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_no_sound() {
    check_args(
        "sound_theme",
        "sound_theme.npc_sound.init_npc({},nil)",
        "-nosound",
    );
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn p115_faction_leader_repair_is_idempotent() {
    check(
        "ui_mm_faction_editor",
        r#"
        local m=require("scripts.gw_faction_editor.state_config")
        local rows={stalker="", bandit="custom", killer=""}
        local saves, reloads=0, 0
        reload_faction_editor_config=function() reloads=reloads+1 end
        local c={
            section_exist=function() return true end,
            get_sections=function() return {"stalker","bandit","killer"} end,
            line_exist=function(_,s) return rows[s]~=nil end,
            r_value=function(_,s) return rows[s] end,
            w_value=function(_,s,k,v) assert(k=="name_leader") rows[s]=v end,
            remove_line=function(_,s) rows[s]=nil end,
            save=function() saves=saves+1 end,
        }
        local defaults={r_value=function(_,s) return s=="stalker" and "default" or "" end}
        m.prepare_config(c,defaults)
        m.prepare_config(c,defaults)
        assert(rows.stalker=="default" and rows.bandit=="custom" and rows.killer==nil)
        assert(saves==1 and reloads==1)
    "#,
    );
}
