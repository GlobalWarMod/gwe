//! Console host of the application (plan 40 §2): implements the
//! [`ConsoleHost`] callbacks the console cannot provide itself
//! (`console_app::ConsoleHost`).
//!
//! * `lua <code>` — evaluated in the Lua VM of the UI pass (`--ui-lua` / the
//!   overlay-only pass created for `--console`, `--exec`, F3). The command
//!   shows the value the snippet evaluates to; `print(...)` output is not
//!   captured (the VM has no print sink), `gwe.log(...)` goes to the engine
//!   log (target `gwe_lua`).
//! * `stats` — prints the last [`crate::stats_app::StatsSummary`] /
//!   `stats <mode>` sets `r_showfps` (`off|compact|detailed|full` / `0..3`).
//! * `profile` — prints / sets the profiler mode (`r_profile`, applied at
//!   once through `gwe_profiler::set_mode`).
//! * `cam x y z yaw pitch` — camera override of every view (same pose format
//!   as `--camera`); `cam` prints it, `cam off` clears it.
//! * `weather <name>` / `time <hour>` / `clouds ...` / `water ...` — write
//!   the matching cvars (`r_weather`, `r_weather_hour`, `r_cloud*`,
//!   `r_water`, `r_water_mode`); the runtime cvar layer applies them on the
//!   next frame.
//! * `cutaway ...` — cutaway occlusion status / cvars (`cutaway*`: on/off,
//!   mode, rays, alpha, radius, recast, budgets, all-npcs).
//! * `net` — network session status (`NetSession::status_line`: role, peers,
//!   RTT, packets/s, drops); without `--host` / `--connect` it reports no session.
//! * `save <slot>`, `load <slot>`, `saves` — world saves (plan 44A):
//!   `save <slot>` writes `<root>/appdata/saves/<slot>.gwesave` (the bare
//!   `save` built-in still writes the cvar archive), `load <slot>` validates
//!   and applies a slot to the live world/player/items/Lua state, `saves`
//!   lists the slots with metadata or parse errors.
//! * `log` — every console output line is written to the engine log
//!   (target `gwe_console`); with `echo` set (start-up `--exec`) it is also
//!   printed to stdout.
//!
//! The clipboard methods keep the trait defaults (the console pastes its own
//! internal buffer; there is no OS clipboard integration yet).

use gwe_ui::ConsoleLineKind;

use super::console_app::{ConsoleApp, ConsoleHost, LineOutcome};
use super::cvars_app;
use super::net_app::NetSession;
use super::save_app;
use super::stats_app::{self, SharedStatsSummary};
use super::ui_lua_app::LuaUiApp;

/// Console host over the live application state.
pub struct AppConsoleHost<'a> {
    pub(crate) props: Option<&'a mut crate::moving_prop::Props>,
    /// Lua VM of the UI pass (`lua <code>`); `None` when no VM is loaded.
    pub lua: Option<&'a mut LuaUiApp>,
    /// Camera override applied by the frame loop (`cam ...`).
    pub camera: &'a mut Option<[f32; 5]>,
    /// Shared cvar registry (all subsystem commands write cvars here).
    pub cvars: gwe_core::SharedCVars,
    /// Last statistics summary filled by the frame loop.
    pub stats: SharedStatsSummary,
    /// Also print every console line to stdout (start-up `--exec`).
    pub echo: bool,
    /// Network session (`net` command); `None` without `--host` / `--connect`.
    pub net: Option<&'a NetSession>,
    /// World simulation (`save` / `load`).
    pub sim: Option<&'a mut crate::sim_app::SimRuntime>,
    /// First-person player (`save` / `load`).
    pub player: Option<&'a mut crate::player::PlayerSystem>,
    /// Items app (`save` / `load`).
    pub items: Option<&'a mut crate::items_app::ItemsApp>,
    /// Per-view culler (`load` refreshes the hidden pickup visuals).
    pub cull: Option<&'a mut crate::cull::CullContext>,
    /// Save store (`save` / `load` / `saves`); `None` = saves unavailable.
    pub save_store: Option<&'a mut save_app::SaveStore>,
    /// Startup exec runs before the live weather owner exists.
    pub weather_owner: Option<&'a mut crate::weather_app::WeatherRuntime>,
    pub save_renderer: Option<&'a gwe_render::Renderer>,
    /// Registry hub of the application (`registry_list` / `registry_owner`,
    /// plan 45 API-2b); `None` = the hub is not available in this session.
    pub registries: Option<&'a crate::registry_app::RegistryApp>,
    /// Typed mandatory failure of the last `load` (plan 85 C1): set when the
    /// loader summary reports failed Lua `on_load` hooks, taken by the
    /// console dispatcher through [`ConsoleHost::take_mandatory_failure`].
    pub mandatory_failure: Option<String>,
}

impl AppConsoleHost<'_> {
    fn set_cvar(&self, name: &str, value: &str) -> Result<String, String> {
        let mut reg = cvars_app::lock(&self.cvars);
        match reg.set(name, value) {
            Ok(outcome) => {
                let now = reg.get(name).unwrap_or("").to_owned();
                Ok(if outcome.changed {
                    format!("{name} = {now}")
                } else {
                    format!("{name} = {now} (unchanged)")
                })
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn get_cvar(&self, name: &str) -> String {
        cvars_app::lock(&self.cvars)
            .get(name)
            .unwrap_or("?")
            .to_owned()
    }

    fn external_stats(&mut self, args: &[String]) -> Result<String, String> {
        if let Some(mode) = args.first() {
            let value = cvars_app::showfps_value(mode)?;
            return self.set_cvar("r_showfps", &value);
        }
        let mode = {
            let reg = cvars_app::lock(&self.cvars);
            cvars_app::overlay_mode_from_cvars(&reg).as_str().to_owned()
        };
        let summary = self.stats.get();
        Ok(stats_app::report_lines(&summary, &mode).join("\n"))
    }

    fn external_profile(&mut self, args: &[String]) -> Result<String, String> {
        let Some(mode) = args.first() else {
            return Ok(format!("profile mode {}", gwe_profiler::mode().as_str()));
        };
        let parsed = gwe_profiler::ProfileMode::parse(mode).ok_or_else(|| {
            format!("bad profile mode '{mode}' (expected off|metrics|tracy|all)")
        })?;
        let out = self.set_cvar("r_profile", parsed.as_str())?;
        gwe_profiler::set_mode(parsed);
        Ok(out)
    }

    fn external_cam(&mut self, args: &[String]) -> Result<String, String> {
        if args.is_empty() {
            return Ok(match *self.camera {
                Some([x, y, z, yaw, pitch]) => {
                    format!("cam {x:.2} {y:.2} {z:.2} {yaw:.1} {pitch:.1}")
                }
                None => "cam: default camera (no override)".to_owned(),
            });
        }
        if args.len() == 1 && matches!(args[0].as_str(), "off" | "reset" | "default" | "none") {
            *self.camera = None;
            return Ok("cam: override cleared (default camera)".to_owned());
        }
        let pose = super::parse_camera(&args.join(","))?;
        *self.camera = Some(pose);
        Ok(format!(
            "cam {:.2} {:.2} {:.2} {:.1} {:.1}",
            pose[0], pose[1], pose[2], pose[3], pose[4]
        ))
    }

    fn external_net(&mut self, _args: &[String]) -> Result<String, String> {
        match self.net {
            Some(session) => Ok(session.status_line()),
            None => Ok("net: no session (start with --host or --connect)".to_owned()),
        }
    }

    fn external_save(&mut self, args: &[String]) -> Result<String, String> {
        if args.len() > 1 {
            return Err("usage: save [slot]".to_owned());
        }
        let slot = args.first().map(String::as_str);
        let Self {
            props,
            sim,
            player,
            items,
            lua,
            save_store,
            weather_owner,
            save_renderer,
            cvars,
            ..
        } = self;
        let Some(store) = save_store.as_deref_mut() else {
            return Err("save: no save store configured for this session".to_owned());
        };
        if let Some(weather) = weather_owner.as_deref_mut() {
            weather.sync_state(cvars);
        }
        save_app::console_save(
            store,
            slot,
            props.as_deref(),
            sim.as_deref(),
            player.as_deref(),
            items.as_deref(),
            lua.as_deref(),
            *save_renderer,
            cvars,
        )
    }

    fn external_load(&mut self, args: &[String]) -> Result<String, String> {
        let Some(slot) = args.first() else {
            return Err("usage: load <slot>".to_owned());
        };
        if args.len() > 1 {
            return Err("usage: load <slot>".to_owned());
        }
        let Self {
            props,
            sim,
            player,
            items,
            lua,
            cull,
            save_store,
            cvars,
            mandatory_failure,
            ..
        } = self;
        *mandatory_failure = None;
        let Some(store) = save_store.as_deref_mut() else {
            return Err("load: no save store configured for this session".to_owned());
        };
        // Typed loader data (`LoadSummary::lua_failures`) drives the strict
        // sequence stop; the printed output line is never parsed (plan 85 C1).
        let (line, summary) = save_app::console_load_summary(
            store,
            slot,
            props.as_deref_mut(),
            sim.as_deref_mut(),
            player.as_deref_mut(),
            items.as_deref_mut(),
            lua.as_deref_mut(),
            cull.as_deref_mut(),
            cvars,
        )?;
        if summary.lua_failures > 0 {
            *mandatory_failure = Some(format!(
                "mandatory load reported failed Lua on_load hook(s): {line}"
            ));
        }
        Ok(line)
    }

    fn external_saves(&mut self, args: &[String]) -> Result<String, String> {
        let Some(store) = self.save_store.as_deref() else {
            return Err("saves: no save store configured for this session".to_owned());
        };
        save_app::console_saves(store, args)
    }

    /// `savemenu [on|off|toggle|status]`: toggles the save / load menu panel
    /// in the UI pass (`--save-menu`, `--exec "savemenu on"`, interactive).
    fn external_savemenu(&mut self, args: &[String]) -> Result<String, String> {
        let Self {
            lua, save_store, ..
        } = self;
        let Some(ui) = lua.as_deref_mut() else {
            return Err(
                "savemenu: no UI pass is loaded (windowed run with --ui-lua / --save-menu)"
                    .to_owned(),
            );
        };
        let action = args
            .first()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "toggle".to_owned());
        if args.len() > 1 {
            return Err("usage: savemenu [on|off|toggle|status]".to_owned());
        }
        match action.as_str() {
            "status" => Ok(format!(
                "save menu: {}",
                if ui.save_menu_open() { "open" } else { "closed" }
            )),
            "off" | "close" => {
                if ui.save_menu_open() {
                    ui.close_save_menu();
                    Ok("save menu: closed".to_owned())
                } else {
                    Ok("save menu: already closed".to_owned())
                }
            }
            "on" | "open" | "toggle" => {
                if action == "toggle" && ui.save_menu_open() {
                    ui.close_save_menu();
                    return Ok("save menu: closed".to_owned());
                }
                let Some(store) = save_store.as_deref() else {
                    return Err("savemenu: no save store configured for this session".to_owned());
                };
                let note = format!("reading slots in {}", store.slot_manager().dir().display());
                ui.open_save_menu(&[], note.clone()).request_scan(true);
                Ok(format!("save menu: open ({note})"))
            }
            other => Err(format!(
                "unknown savemenu option '{other}' (expected on|off|toggle|status)"
            )),
        }
    }

    fn weather_dynamic_status(&self) -> String {
        let reg = cvars_app::lock(&self.cvars);
        let state = reg.get(crate::weather_app::DYNAMIC_STATE_CVAR).unwrap_or("");
        format!(
            "weather dynamic: on={} seed={} hold={} blend={} state={}",
            reg.get("r_weather_dynamic").unwrap_or("0"),
            reg.get("r_weather_dynamic_seed").unwrap_or("1"),
            reg.get("r_weather_dynamic_hold").unwrap_or("240"),
            reg.get("r_weather_dynamic_blend").unwrap_or("10"),
            if state.is_empty() {
                "(none)".to_owned()
            } else {
                format!("{} char(s)", state.len())
            }
        )
    }

    /// `weather dynamic [on|off|status|seed N|hold S|blend S]`: dynamic
    /// weather transitions (plan 38 §2). Writes the `r_weather_dynamic*`
    /// cvars; the runtime cvar layer and the weather runtime apply them on
    /// the next frame.
    fn external_weather_dynamic(&mut self, args: &[String]) -> Result<String, String> {
        let Some(first) = args.first() else {
            return Ok(self.weather_dynamic_status());
        };
        let option = first.to_ascii_lowercase();
        match option.as_str() {
            "status" => return Ok(self.weather_dynamic_status()),
            "on" => return self.set_cvar("r_weather_dynamic", "1"),
            "off" => return self.set_cvar("r_weather_dynamic", "0"),
            "seed" | "hold" | "blend" => {}
            other => {
                return Err(format!(
                    "unknown weather dynamic option '{other}' (expected on|off|status|seed N|hold S|blend S)"
                ))
            }
        }
        let Some(value) = args.get(1) else {
            return Err(format!("usage: weather dynamic {option} <value>"));
        };
        let cvar = match option.as_str() {
            "seed" => "r_weather_dynamic_seed",
            "hold" => "r_weather_dynamic_hold",
            _ => "r_weather_dynamic_blend",
        };
        self.set_cvar(cvar, value)
    }

    fn weather_visual_status(&self) -> String {
        let reg = cvars_app::lock(&self.cvars);
        format!(
            "weather visual: on={} fog={} fog_density={} fog_falloff={} fog_base={} fog_top={} wet={} rain_layers={} gust={} gust_period={}",
            reg.get("r_weather_visual").unwrap_or("1"),
            reg.get("r_weather_fog").unwrap_or("0"),
            reg.get("r_weather_fog_density").unwrap_or("0"),
            reg.get("r_weather_fog_falloff").unwrap_or("0.12"),
            reg.get("r_weather_fog_base").unwrap_or("0"),
            reg.get("r_weather_fog_top").unwrap_or("300"),
            reg.get("r_weather_wet").unwrap_or("-1"),
            reg.get("r_weather_rain_layers").unwrap_or("1"),
            reg.get("r_weather_gust").unwrap_or("0"),
            reg.get("r_weather_gust_period").unwrap_or("4"),
        )
    }

    /// `weather visual [...]`: weather visual v2 settings (`r_weather_visual`
    /// master, height fog, wet surfaces, rain layers, wind gusts).
    fn external_weather_visual(&mut self, args: &[String]) -> Result<String, String> {
        let Some(first) = args.first() else {
            return Ok(self.weather_visual_status());
        };
        let option = first.to_ascii_lowercase();
        match option.as_str() {
            "status" => return Ok(self.weather_visual_status()),
            "on" => return self.set_cvar("r_weather_visual", "1"),
            "off" => return self.set_cvar("r_weather_visual", "0"),
            "fog" => {
                let Some(flag) = args.get(1) else {
                    return Err("usage: weather visual fog <on|off>".to_owned());
                };
                let value = match flag.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" | "yes" => "1",
                    "off" | "0" | "false" | "no" => "0",
                    other => {
                        return Err(format!(
                            "bad weather visual fog '{other}' (expected on|off)"
                        ))
                    }
                };
                return self.set_cvar("r_weather_fog", value);
            }
            "density" | "falloff" | "base" | "top" | "wet" | "layers" | "gust" | "period"
            | "gust-period" => {}
            other => {
                return Err(format!(
                    "unknown weather visual option '{other}' (expected on|off|status|fog on|off|density F|falloff F|base M|top M|wet F|layers N|gust F|gust-period S)"
                ))
            }
        }
        let Some(value) = args.get(1) else {
            return Err(format!("usage: weather visual {option} <value>"));
        };
        let cvar = match option.as_str() {
            "density" => "r_weather_fog_density",
            "falloff" => "r_weather_fog_falloff",
            "base" => "r_weather_fog_base",
            "top" => "r_weather_fog_top",
            "wet" => "r_weather_wet",
            "layers" => "r_weather_rain_layers",
            "gust" => "r_weather_gust",
            _ => "r_weather_gust_period",
        };
        self.set_cvar(cvar, value)
    }

    fn external_weather(&mut self, args: &[String]) -> Result<String, String> {
        if let Some(first) = args.first() {
            if first.eq_ignore_ascii_case("dynamic") {
                return self.external_weather_dynamic(&args[1..]);
            }
            if first.eq_ignore_ascii_case("visual") {
                return self.external_weather_visual(&args[1..]);
            }
        }
        let Some(name) = args.first() else {
            let w = self.get_cvar("r_weather");
            return Ok(if w.is_empty() {
                "weather: default clear sky".to_owned()
            } else {
                format!("weather: {w}")
            });
        };
        if name.eq_ignore_ascii_case("off") || name.eq_ignore_ascii_case("default") {
            return self.set_cvar("r_weather", "");
        }
        if name.contains(['/', '\\']) || name.chars().any(|c| c.is_whitespace()) {
            return Err(format!("bad weather '{name}' (expected a weather file name)"));
        }
        self.set_cvar("r_weather", name)
    }

    fn external_time(&mut self, args: &[String]) -> Result<String, String> {
        let Some(first) = args.first() else {
            return Ok(format!(
                "time: hour {} (fixed time {})",
                self.get_cvar("r_weather_hour"),
                self.get_cvar("r_fixed_time")
            ));
        };
        if first.eq_ignore_ascii_case("fixed") {
            let Some(value) = args.get(1) else {
                return Err("usage: time fixed <seconds|off>".to_owned());
            };
            if value.eq_ignore_ascii_case("off") {
                return self.set_cvar("r_fixed_time", "-1");
            }
            let secs: f32 = value
                .parse()
                .map_err(|_| format!("bad time fixed '{value}' (expected seconds)"))?;
            return self.set_cvar("r_fixed_time", &format!("{secs}"));
        }
        let hour: u32 = first
            .parse()
            .map_err(|_| format!("bad time '{first}' (expected an hour 0..23)"))?;
        if hour > 23 {
            return Err(format!("bad time '{first}' (expected 0..23)"));
        }
        self.set_cvar("r_weather_hour", &hour.to_string())
    }

    fn external_clouds(&mut self, args: &[String]) -> Result<String, String> {
        let list = |host: &Self| {
            let reg = cvars_app::lock(&host.cvars);
            format!(
                "clouds: on={} mode={} density={} opacity={} shadow={} (strength {}) speed={} scale={} quality={}",
                reg.get("r_clouds").unwrap_or("?"),
                reg.get("r_clouds_mode").unwrap_or("?"),
                reg.get("r_cloud_density").unwrap_or("?"),
                reg.get("r_cloud_opacity").unwrap_or("?"),
                reg.get("r_cloud_shadow").unwrap_or("?"),
                reg.get("r_cloud_shadow_strength").unwrap_or("?"),
                reg.get("r_cloud_speed").unwrap_or("?"),
                reg.get("r_cloud_scale").unwrap_or("?"),
                reg.get("r_clouds_quality").unwrap_or("?"),
            )
        };
        let Some(first) = args.first() else {
            return Ok(list(self));
        };
        match first.to_ascii_lowercase().as_str() {
            "on" => self.set_cvar("r_clouds", "1"),
            "off" => self.set_cvar("r_clouds", "0"),
            "mode" => {
                let Some(mode) = args.get(1) else {
                    return Err(
                        "usage: clouds mode <auto|off|legacy|cirrus|altocumulus|cumulus|mixed|stratus|nimbus|storm|rts|cinematic>"
                            .to_owned(),
                    );
                };
                self.set_cvar("r_clouds_mode", mode)
            }
            "density" => self.cloud_value(args, "r_cloud_density"),
            "opacity" => self.cloud_value(args, "r_cloud_opacity"),
            "shadow" => self.cloud_value(args, "r_cloud_shadow_strength"),
            "speed" => self.cloud_value(args, "r_cloud_speed"),
            "scale" => self.cloud_value(args, "r_cloud_scale"),
            "quality" => {
                let Some(q) = args.get(1) else {
                    return Err("usage: clouds quality <low|high>".to_owned());
                };
                self.set_cvar("r_clouds_quality", q)
            }
            other => Err(format!("unknown clouds option '{other}' (type `clouds` for values)")),
        }
    }

    fn cloud_value(&self, args: &[String], cvar: &str) -> Result<String, String> {
        let Some(value) = args.get(1) else {
            return Err(format!("usage: clouds {} <value>", args[0]));
        };
        self.set_cvar(cvar, value)
    }

    /// Effective/reason suffix of the `water` status line (plan 68 §7 W1):
    /// the renderer publishes its [`gwe_render::water::WaterStatus`] on this
    /// thread, so the console reports the mode that is really active and,
    /// after a failed `high` preparation, why it fell back.
    fn water_status_suffix() -> String {
        match gwe_render::water::last_water_status() {
            Some(status) => {
                let mut out = format!(" effective={}", status.effective.as_str());
                if status.is_preparing() {
                    out.push_str(" (preparing)");
                }
                if let Some(reason) = &status.error {
                    out.push_str(&format!(" failed: {reason}"));
                }
                out
            }
            None => String::new(),
        }
    }

    fn external_water(&mut self, args: &[String]) -> Result<String, String> {
        let Some(first) = args.first() else {
            return Ok(format!(
                "water: on={} mode={}{}",
                self.get_cvar("r_water"),
                self.get_cvar("r_water_mode"),
                Self::water_status_suffix()
            ));
        };
        match first.to_ascii_lowercase().as_str() {
            "on" => self.set_cvar("r_water", "1"),
            "off" => self.set_cvar("r_water", "0"),
            "xray" => {
                let a = self.set_cvar("r_water_mode", "xray")?;
                let _ = self.set_cvar("r_water", "1")?;
                Ok(a)
            }
            "high" => {
                let a = self.set_cvar("r_water_mode", "high")?;
                let _ = self.set_cvar("r_water", "1")?;
                Ok(a)
            }
            other => Err(format!(
                "unknown water option '{other}' (expected on|off|xray|high)"
            )),
        }
    }

    fn external_cutaway(&mut self, args: &[String]) -> Result<String, String> {
        let list = |host: &Self| {
            format!(
                "cutaway: on={} mode={} rays={} alpha={} radius={} recast_ms={} max_height={} targets={} points={} all_npcs={}",
                host.get_cvar("cutaway"),
                host.get_cvar("cutaway_mode"),
                host.get_cvar("cutaway_rays"),
                host.get_cvar("cutaway_alpha"),
                host.get_cvar("cutaway_radius"),
                host.get_cvar("cutaway_recast_ms"),
                host.get_cvar("cutaway_max_height"),
                host.get_cvar("cutaway_max_targets"),
                host.get_cvar("cutaway_max_points"),
                host.get_cvar("cutaway_all_npcs"),
            )
        };
        let Some(first) = args.first() else {
            return Ok(list(self));
        };
        let value_cvar = |option: &str| -> Result<&'static str, String> {
            match option {
                "mode" => Ok("cutaway_mode"),
                "alpha" => Ok("cutaway_alpha"),
                "radius" => Ok("cutaway_radius"),
                "rays" => Ok("cutaway_rays"),
                "recast" | "recast-ms" => Ok("cutaway_recast_ms"),
                "max-height" => Ok("cutaway_max_height"),
                "max-targets" => Ok("cutaway_max_targets"),
                "max-points" => Ok("cutaway_max_points"),
                other => Err(other.to_owned()),
            }
        };
        match first.to_ascii_lowercase().as_str() {
            "on" => self.set_cvar("cutaway", "1"),
            "off" => self.set_cvar("cutaway", "0"),
            "all-npcs" => {
                let Some(flag) = args.get(1) else {
                    return Err("usage: cutaway all-npcs <on|off>".to_owned());
                };
                let value = match flag.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" | "yes" => "1",
                    "off" | "0" | "false" | "no" => "0",
                    other => {
                        return Err(format!(
                            "bad cutaway all-npcs '{other}' (expected on|off)"
                        ))
                    }
                };
                self.set_cvar("cutaway_all_npcs", value)
            }
            option => {
                let cvar = value_cvar(option).map_err(|_| {
                    format!(
                        "unknown cutaway option '{option}' (expected on|off|mode|alpha|radius|rays|recast|max-height|max-targets|max-points|all-npcs)"
                    )
                })?;
                let Some(value) = args.get(1) else {
                    return Err(format!(
                        "usage: cutaway {} <value>",
                        first.to_ascii_lowercase()
                    ));
                };
                self.set_cvar(cvar, value)
            }
        }
    }

    /// `registry_list [prefix]`: the domain registries of the registry hub
    /// (plan 45 API-2b) — summary line plus one line per sub-registry
    /// (`set/name: N record(s) [owners]`).
    fn external_registry_list(&mut self, args: &[String]) -> Result<String, String> {
        if args.len() > 1 {
            return Err("usage: registry_list [prefix]".to_owned());
        }
        let Some(app) = self.registries else {
            return Err("registry_list: the registry hub is not available in this session".to_owned());
        };
        Ok(app.list_lines(args.first().map(String::as_str)).join("\n"))
    }

    /// `registry_owner <registry> [key]`: owners of a registry or of one of
    /// its records.
    fn external_registry_owner(&mut self, args: &[String]) -> Result<String, String> {
        if args.is_empty() || args.len() > 2 {
            return Err("usage: registry_owner <registry> [key]".to_owned());
        }
        let Some(app) = self.registries else {
            return Err(
                "registry_owner: the registry hub is not available in this session".to_owned(),
            );
        };
        app.owner_line(&args[0], args.get(1).map(String::as_str))
    }
}

impl ConsoleHost for AppConsoleHost<'_> {
    fn lua(&mut self, code: &str) -> Result<String, String> {
        match self.lua.as_deref_mut() {
            Some(ui) => ui.eval_lua_output(code),
            None => Err(
                "lua: no Lua VM is loaded (start with --ui-lua / --console, or the VM failed to load)"
                    .to_owned(),
            ),
        }
    }

    fn execute_external(&mut self, name: &str, args: &[String]) -> Option<Result<String, String>> {
        Some(match name {
            "stats" => self.external_stats(args),
            "profile" => self.external_profile(args),
            "cam" => self.external_cam(args),
            "weather" => self.external_weather(args),
            "time" => self.external_time(args),
            "clouds" => self.external_clouds(args),
            "water" => self.external_water(args),
            "net" => self.external_net(args),
            "save" => self.external_save(args),
            "load" => self.external_load(args),
            "saves" => self.external_saves(args),
            "savemenu" => self.external_savemenu(args),
            "cutaway" => self.external_cutaway(args),
            "registry_list" => self.external_registry_list(args),
            "registry_owner" => self.external_registry_owner(args),
            other => Err(format!("unknown command `{other}`")),
        })
    }

    fn log(&mut self, line: &str, kind: ConsoleLineKind) {
        if self.echo {
            println!("{line}");
        }
        match kind {
            ConsoleLineKind::Error => log::warn!(target: "gwe_console", "{line}"),
            _ => log::info!(target: "gwe_console", "{line}"),
        }
    }

    fn take_mandatory_failure(&mut self) -> Option<String> {
        self.mandatory_failure.take()
    }
}

/// Outcome of one start-up `--exec` spec under the strict rules of plans
/// 67 V4, 70 S3 and 85 C1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecOutcome {
    /// Every command succeeded and no `quit` ran: start-up continues.
    Continue,
    /// `quit` / `exit` ran (possibly inside a nested `exec` file) and no
    /// command failed before it: the process performs the optional exit
    /// `--save` and exits with code 0.
    Quit,
    /// A command failed: the sequence is stopped at once, the dependent exit
    /// `--save` is skipped and the process exits with a non-zero code. The
    /// message is the failing command's error text (or the typed mandatory
    /// loader failure, e.g. failed Lua `on_load` hooks).
    Failed(String),
}

/// Runs one `--exec` value: an existing file path (`<root>/<spec>` or an
/// absolute path) is read line by line, anything else is an inline command
/// line (`cmd; cmd`).
///
/// Strict batch rules (plans 67 V4, 70 S3, 85 C1): every line runs under
/// [`ConsoleApp::execute_line_strict`] — the first failed command (missing /
/// rejected slot, incompatible profile, failed Lua `on_load` hook, unknown
/// command, unreadable `exec` path, ...) stops the whole sequence at once
/// and returns [`ExecOutcome::Failed`] with the reason. No later line, no
/// later command of the same `;` line and no tail of an enclosing `exec`
/// file runs after it, so the dependent exit `--save` is never performed and
/// no later handler (cvar change, Lua, slot delete) is called.
/// [`ExecOutcome::Quit`] is only returned when no command failed before the
/// `quit`. `Err(message)` means the exec spec file could not be read.
pub fn run_exec(
    console: &mut ConsoleApp,
    host: &mut impl ConsoleHost,
    root: &str,
    spec: &str,
) -> Result<ExecOutcome, String> {
    let raw = std::path::Path::new(spec);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::path::Path::new(root).join(raw)
    };
    let to_exec = |outcome: LineOutcome| match outcome {
        LineOutcome::Continue => ExecOutcome::Continue,
        LineOutcome::Quit => ExecOutcome::Quit,
        LineOutcome::Failed(reason) => ExecOutcome::Failed(reason),
    };
    if path.is_file() {
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("exec {}: {error}", path.display()))?;
        for line in text.lines() {
            match to_exec(console.execute_line_strict(line, host)) {
                ExecOutcome::Continue => {}
                stop => return Ok(stop),
            }
        }
        return Ok(ExecOutcome::Continue);
    }
    Ok(to_exec(console.execute_line_strict(spec, host)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_commands_write_cvars() {
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let stats = stats_app::shared_summary();
        let registries = crate::registry_app::RegistryApp::startup(
            gwe_items::ItemRegistries::empty(),
        );
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats.clone(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: Some(&registries),
            mandatory_failure: None,
        };
        let last = |console: &ConsoleApp| -> String {
            console
                .log()
                .last()
                .map(|l| l.text.clone())
                .unwrap_or_default()
        };
        // `stats <mode>` writes r_showfps; `stats` prints the summary.
        assert!(!console.execute_line("stats detailed", &mut host));
        assert_eq!(cvars_app::lock(&cvars).get_i32("r_showfps"), Some(2));
        console.execute_line("stats", &mut host);
        let report = console.log().iter().map(|l| l.text.clone()).collect::<Vec<_>>().join("\n");
        assert!(report.contains("stats: overlay mode detailed"), "{report}");
        // `profile <mode>` writes r_profile and switches the profiler.
        console.execute_line("profile off", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_enum("r_profile"), Some("off"));
        console.execute_line("profile", &mut host);
        assert!(last(&console).contains("profile mode off"), "{}", last(&console));
        assert!(console.execute_line("profile loud", &mut host) == false);
        assert!(last(&console).contains("bad profile mode"), "{}", last(&console));
        // `cam` pose / print / clear.
        console.execute_line("cam", &mut host);
        assert!(last(&console).contains("default camera"), "{}", last(&console));
        console.execute_line("cam 1 2 3 45 10", &mut host);
        assert!(last(&console).contains("cam 1.00 2.00 3.00 45.0 10.0"), "{}", last(&console));
        console.execute_line("cam", &mut host);
        assert!(last(&console).contains("cam 1.00 2.00 3.00 45.0 10.0"), "{}", last(&console));
        console.execute_line("cam off", &mut host);
        console.execute_line("cam", &mut host);
        assert!(last(&console).contains("default camera"), "{}", last(&console));
        // Weather / time / clouds / water write their cvars.
        console.execute_line("weather weather_default_clear", &mut host);
        assert_eq!(
            cvars_app::lock(&cvars).get("r_weather"),
            Some("weather_default_clear")
        );
        console.execute_line("weather", &mut host);
        assert!(last(&console).contains("weather: weather_default_clear"), "{}", last(&console));
        console.execute_line("time 20", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_i32("r_weather_hour"), Some(20));
        console.execute_line("time fixed 12.5", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_fixed_time"), Some(12.5));
        console.execute_line("time fixed off", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_fixed_time"), Some(-1.0));
        console.execute_line("clouds density 0.5", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_cloud_density"), Some(0.5));
        console.execute_line("clouds mode cirrus", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_enum("r_clouds_mode"), Some("cirrus"));
        console.execute_line("clouds", &mut host);
        assert!(last(&console).contains("clouds: on=1 mode=cirrus density=0.5"), "{}", last(&console));
        console.execute_line("water high", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_enum("r_water_mode"), Some("high"));
        assert_eq!(cvars_app::lock(&cvars).get_bool("r_water"), Some(true));
        console.execute_line("water off", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_bool("r_water"), Some(false));
        console.execute_line("water", &mut host);
        assert!(last(&console).contains("water: on=0 mode=high"), "{}", last(&console));
        // `cutaway`: status and cvar toggles (plan 39 phase 2).
        console.execute_line("cutaway", &mut host);
        assert!(
            last(&console).contains("cutaway: on=0 mode=dither rays=both alpha=0.75 radius=1.5"),
            "{}",
            last(&console)
        );
        assert!(
            last(&console).contains("targets=8 points=32 all_npcs=0"),
            "{}",
            last(&console)
        );
        console.execute_line("cutaway on", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_bool("cutaway"), Some(true));
        console.execute_line("cutaway mode hide", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_enum("cutaway_mode"), Some("hide"));
        console.execute_line("cutaway rays camera", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_enum("cutaway_rays"), Some("camera"));
        console.execute_line("cutaway alpha 0.5", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_f32("cutaway_alpha"), Some(0.5));
        console.execute_line("cutaway radius 2.5", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_f32("cutaway_radius"), Some(2.5));
        console.execute_line("cutaway recast 100", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_i32("cutaway_recast_ms"), Some(100));
        console.execute_line("cutaway max-targets 4", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_i32("cutaway_max_targets"), Some(4));
        console.execute_line("cutaway all-npcs on", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_bool("cutaway_all_npcs"), Some(true));
        console.execute_line("cutaway", &mut host);
        assert!(
            last(&console).contains("cutaway: on=1 mode=hide rays=camera alpha=0.5 radius=2.5"),
            "{}",
            last(&console)
        );
        assert!(last(&console).contains("targets=4 points=32 all_npcs=1"), "{}", last(&console));
        console.execute_line("cutaway bogon", &mut host);
        assert!(last(&console).contains("unknown cutaway option"), "{}", last(&console));
        console.execute_line("cutaway off", &mut host);
        assert_eq!(cvars_app::lock(&cvars).get_bool("cutaway"), Some(false));
        // `lua` without a VM reports it.
        console.execute_line("lua 1+1", &mut host);
        assert!(last(&console).contains("no Lua VM is loaded"), "{}", last(&console));
        // `net` without a session reports it (the session is created by `--host`/`--connect`).
        console.execute_line("net", &mut host);
        assert!(last(&console).contains("net: no session"), "{}", last(&console));
    }

    #[test]
    fn exec_runs_inline_lines_and_files() {
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let stats = stats_app::shared_summary();
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats,
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: None,
            mandatory_failure: None,
        };
        // Inline: `cmd; cmd` with a quoted argument and `//` comment.
        let outcome = run_exec(
            &mut console,
            &mut host,
            ".",
            "set r_exposure 1.5; set r_sky 0 // comment",
        )
        .expect("inline exec");
        assert_eq!(outcome, ExecOutcome::Continue);
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_exposure"), Some(1.5));
        assert_eq!(cvars_app::lock(&cvars).get_bool("r_sky"), Some(false));
        // File: lines executed in order until `quit`.
        let dir = std::env::temp_dir().join(format!("gwe-exec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cmds.cfg");
        std::fs::write(&file, "set r_exposure 2\necho hello world\nquit\nset r_sky 1\n").unwrap();
        let outcome =
            run_exec(&mut console, &mut host, ".", &file.to_string_lossy()).expect("file exec");
        assert_eq!(outcome, ExecOutcome::Quit, "quit stops the file");
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_exposure"), Some(2.0));
        assert_eq!(
            cvars_app::lock(&cvars).get_bool("r_sky"),
            Some(false),
            "lines after quit are not run"
        );
        assert!(console.log().iter().any(|l| l.text == "hello world"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_and_saves_commands() {
        let root =
            std::env::temp_dir().join(format!("gwe-console-saves-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let cvars = cvars_app::new_registry();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), None);
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let stats = stats_app::shared_summary();
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats,
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: Some(&mut store),
            registries: None,
            mandatory_failure: None,
        };
        let last = |console: &ConsoleApp| -> String {
            console
                .log()
                .last()
                .map(|l| l.text.clone())
                .unwrap_or_default()
        };
        console.execute_line("saves", &mut host);
        assert!(
            last(&console).contains("saves: 0 slot(s)"),
            "{}",
            last(&console)
        );
        console.execute_line("save quick", &mut host);
        assert!(
            last(&console).contains("no loaded level"),
            "{}",
            last(&console)
        );
        console.execute_line("load missing", &mut host);
        assert!(
            last(&console).contains("does not exist"),
            "{}",
            last(&console)
        );
        console.execute_line("load", &mut host);
        assert!(
            last(&console).contains("usage: load <slot>"),
            "{}",
            last(&console)
        );
        // Bare `save` still writes the cvar archive when a settings path is set.
        let mut console2 =
            ConsoleApp::new(cvars.clone()).with_settings_path(root.join("gwe_settings.ltx"));
        let mut host2 = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: None,
            mandatory_failure: None,
        };
        console2.execute_line("save", &mut host2);
        assert!(root.join("gwe_settings.ltx").is_file());
        assert!(console2
            .log()
            .last()
            .map_or(false, |l| l.text.starts_with("saved cvars to")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_commands_list_and_report_owners() {
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let registries =
            crate::registry_app::RegistryApp::startup(gwe_items::ItemRegistries::empty());
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: Some(&registries),
            mandatory_failure: None,
        };
        // Runs one command and returns its output lines (the `> command`
        // echo and the previous log are dropped).
        let run = |console: &mut ConsoleApp, host: &mut AppConsoleHost<'_>, line: &str| -> String {
            console.execute_line("clear", host);
            console.execute_line(line, host);
            let text = console
                .log()
                .iter()
                .map(|l| l.text.clone())
                .collect::<Vec<_>>()
                .join("\n");
            text.lines()
                .filter(|l| !l.starts_with("> "))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // `registry_list`: summary line plus one line per sub-registry.
        let text = run(&mut console, &mut host, "registry_list");
        assert!(text.starts_with("registries: 15 set(s), "), "{text}");
        assert!(
            text.contains("gwe-ui.registries/ui_widgets: ")
                && text.contains("[builtin:gwe-ui x"),
            "{text}"
        );
        assert!(text.contains("gwe-core.cvars/cvars: "), "{text}");
        assert!(
            text.lines().count() > 40,
            "one line per sub-registry: {text}"
        );
        // Prefix filter.
        let text = run(&mut console, &mut host, "registry_list alife.job_types");
        assert_eq!(
            text,
            "registries: 1 set(s), 1 registry(ies), 5 record(s), 0 issue(s)\n  \
             gwe-alife.registries/alife.job_types: 5 record(s) [builtin:gwe-alife x5]"
        );
        // Unknown prefix: the summary and the note.
        let text = run(&mut console, &mut host, "registry_list nope");
        assert!(text.ends_with("no registries matching 'nope'"), "{text}");
        // Too many arguments.
        assert_eq!(
            run(&mut console, &mut host, "registry_list a b"),
            "usage: registry_list [prefix]"
        );
        // `registry_owner`: a record, a registry, a set and the errors.
        assert_eq!(
            run(&mut console, &mut host, "registry_owner ui_screens console"),
            "gwe-ui.registries/ui_screens[console]: owner builtin:gwe-ui"
        );
        assert_eq!(
            run(&mut console, &mut host, "registry_owner input_contexts"),
            "gwe-input.actions/input_contexts: 2 record(s) [builtin:gwe-input x2]"
        );
        assert_eq!(
            run(&mut console, &mut host, "registry_owner cvars r_exposure"),
            "gwe-core.cvars/cvars[r_exposure]: owner builtin:gwe-core"
        );
        let text = run(&mut console, &mut host, "registry_owner nope");
        assert!(text.contains("unknown registry 'nope'"), "{text}");
        assert_eq!(
            run(&mut console, &mut host, "registry_owner ui_screens nope"),
            "registry_owner: key 'nope' not found in ui_screens"
        );
        assert_eq!(
            run(&mut console, &mut host, "registry_owner"),
            "usage: registry_owner <registry> [key]"
        );
        // `help` lists the new commands (recognised externals).
        let help = run(&mut console, &mut host, "help");
        assert!(help.contains("registry_list"), "{help}");
        assert!(help.contains("registry_owner"), "{help}");
    }

    #[test]
    fn registry_commands_report_a_missing_hub() {
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: None,
            mandatory_failure: None,
        };
        console.execute_line("registry_list", &mut host);
        let text = console
            .log()
            .last()
            .map(|l| l.text.clone())
            .unwrap_or_default();
        assert!(text.contains("registry hub is not available"), "{text}");
        console.execute_line("registry_owner cvars", &mut host);
        let text = console
            .log()
            .last()
            .map(|l| l.text.clone())
            .unwrap_or_default();
        assert!(text.contains("registry hub is not available"), "{text}");
    }

    #[test]
    fn water_status_reports_the_effective_mode_and_failure_reason() {
        use gwe_render::water::{publish_water_status, WaterMode, WaterStatus};
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: None,
            registries: None,
            mandatory_failure: None,
        };
        let last = |console: &ConsoleApp| -> String {
            console
                .log()
                .last()
                .map(|l| l.text.clone())
                .unwrap_or_default()
        };
        // `water high` requests the mode through the cvar; the status line
        // shows the requested mode from the cvar.
        console.execute_line("water high", &mut host);
        console.execute_line("water", &mut host);
        assert!(
            last(&console).contains("water: on=1 mode=high"),
            "{}",
            last(&console)
        );
        // Failed preparation: the effective mode (xray) and the reason are
        // shown, not only the requested `high`.
        publish_water_status(WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::Xray,
            preparing: None,
            error: Some("water-depth-copy-v1: out of memory".to_owned()),
        });
        console.execute_line("water", &mut host);
        let text = last(&console);
        assert!(
            text.contains("water: on=1 mode=high effective=xray failed: water-depth-copy-v1"),
            "{text}"
        );
        // Pending rebuild: the status flags the preparation.
        publish_water_status(WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::High,
            preparing: Some(WaterMode::High),
            error: None,
        });
        console.execute_line("water", &mut host);
        let text = last(&console);
        assert!(
            text.contains("water: on=1 mode=high effective=high (preparing)"),
            "{text}"
        );
        // Active high: effective equals the request, no reason.
        publish_water_status(WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::High,
            preparing: None,
            error: None,
        });
        console.execute_line("water", &mut host);
        let text = last(&console);
        assert!(text.contains("effective=high"), "{text}");
        assert!(!text.contains("failed") && !text.contains("preparing"), "{text}");
    }

    /// Minimal synthetic level root for the strict `--exec` tests (plan 70
    /// S3: the level identity only hashes the four files).
    fn plan70_level_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gwe-plan70-s3-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let level_dir = dir.join("gamedata").join("levels").join("testlevel");
        std::fs::create_dir_all(&level_dir).unwrap();
        let configs = dir.join("gamedata").join("configs");
        std::fs::create_dir_all(&configs).unwrap();
        std::fs::write(level_dir.join("level.geom"), b"geom-v1").unwrap();
        std::fs::write(level_dir.join("level.cform"), b"cform-v1").unwrap();
        std::fs::write(level_dir.join("level.ltx"), b"[level]\nname = testlevel\n").unwrap();
        std::fs::write(configs.join("system.ltx"), b"[system]\n").unwrap();
        dir
    }

    fn plan70_inputs(cvars: &gwe_core::SharedCVars) -> save_app::SaveInputs<'_> {
        save_app::SaveInputs {
            renderer: None,
            props: None,
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cvars,
        }
    }

    fn plan70_set_weather(cvars: &gwe_core::SharedCVars, weather: &str, hour: &str) {
        let mut reg = cvars_app::lock(cvars);
        reg.set("r_weather", weather).unwrap();
        reg.set("r_weather_hour", hour).unwrap();
    }

    fn plan70_weather(cvars: &gwe_core::SharedCVars) -> (String, i32) {
        let reg = cvars_app::lock(cvars);
        (
            reg.get("r_weather").unwrap_or_default().to_owned(),
            reg.get_i32("r_weather_hour").unwrap_or(-1),
        )
    }

    /// Runs one strict `--exec` spec over the test store (no Lua VM).
    fn plan70_exec(
        root: &std::path::Path,
        store: &mut save_app::SaveStore,
        cvars: &gwe_core::SharedCVars,
        console: &mut ConsoleApp,
        spec: &str,
    ) -> ExecOutcome {
        let mut cam: Option<[f32; 5]> = None;
        let mut host = AppConsoleHost {
            props: None,
            lua: None,
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: Some(store),
            registries: None,
            mandatory_failure: None,
        };
        run_exec(console, &mut host, &root.to_string_lossy(), spec).expect("exec spec")
    }

    #[test]
    fn plan70_s3_strict_exec_success_loads_then_performs_the_exit_save() {
        let root = plan70_level_root("success");
        let cvars = cvars_app::new_registry();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        plan70_set_weather(&cvars, "weather_a", "3");
        save_app::save_to_slot(&mut store, "safe", &plan70_inputs(&cvars)).expect("seed slot");
        // The live world diverges from the saved slot.
        plan70_set_weather(&cvars, "weather_live", "19");
        let mut console = ConsoleApp::new(cvars.clone());
        let outcome = plan70_exec(&root, &mut store, &cvars, &mut console, "load safe; quit");
        assert_eq!(crate::exec_step(Ok(outcome)), crate::ExecStep::QuitSave);
        assert_eq!(plan70_weather(&cvars), ("weather_a".to_owned(), 3));
        // The exit `--save` of the quit path: the process exits with code 0
        // and the slot file is complete when it returns.
        save_app::save_mandatory_and_wait(&mut store, "after", &plan70_inputs(&cvars))
            .expect("exit save after a successful load");
        let after_path = store.slot_manager().path_for("after").expect("after path");
        assert!(after_path.is_file(), "exit save wrote the slot file");
        // The written file carries the restored world.
        let fresh_cvars = cvars_app::new_registry();
        plan70_set_weather(&fresh_cvars, "weather_live", "1");
        let mut fresh_store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        let mut targets = save_app::LoadTargets {
            props: None,
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cull: None,
            cvars: &fresh_cvars,
        };
        save_app::load_slot(&mut fresh_store, "after", &mut targets).expect("load after");
        assert_eq!(plan70_weather(&fresh_cvars), ("weather_a".to_owned(), 3));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan70_s3_strict_exec_missing_load_stops_and_keeps_the_slot() {
        let root = plan70_level_root("missing");
        let cvars = cvars_app::new_registry();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        plan70_set_weather(&cvars, "weather_a", "6");
        save_app::save_to_slot(&mut store, "safe", &plan70_inputs(&cvars)).expect("seed slot");
        let before = store.slot_manager().load_bytes("safe").expect("slot bytes");
        let mut console = ConsoleApp::new(cvars.clone());
        // `quit` in the same line never turns the failed load into a success.
        let outcome = plan70_exec(&root, &mut store, &cvars, &mut console, "load missing70; quit");
        match crate::exec_step(Ok(outcome)) {
            crate::ExecStep::Failed(error) => {
                assert!(error.contains("does not exist"), "{error}")
            }
            other => panic!("expected a failed strict sequence, got {other:?}"),
        }
        assert_ne!(
            crate::EXEC_FAILED_EXIT_CODE, 0,
            "a failed mandatory load exits non-zero"
        );
        assert_eq!(
            store.slot_manager().load_bytes("safe").expect("slot bytes"),
            before,
            "the previous slot file is unchanged (the exit save was skipped)"
        );
        // A dependent save in the same line is refused too.
        let mut console = ConsoleApp::new(cvars.clone());
        let outcome = plan70_exec(
            &root,
            &mut store,
            &cvars,
            &mut console,
            "load missing70; save other; quit",
        );
        assert!(matches!(outcome, ExecOutcome::Failed(_)));
        assert!(
            !store.slot_manager().exists("other").unwrap(),
            "the dependent save after a failed load must not run"
        );
        assert_eq!(
            store.slot_manager().load_bytes("safe").expect("slot bytes"),
            before
        );
        // Plan 85 C1: a slot deletion after the failed load never reaches the
        // save store either (real storage, disposable slot) — the slot keeps
        // its exact bytes.
        let mut console = ConsoleApp::new(cvars.clone());
        let outcome = plan70_exec(
            &root,
            &mut store,
            &cvars,
            &mut console,
            "load missing70; saves delete safe; save other; quit",
        );
        assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
        assert!(
            store.slot_manager().exists("safe").unwrap(),
            "the slot deletion after a failed load must not run"
        );
        assert_eq!(
            store.slot_manager().load_bytes("safe").expect("slot bytes"),
            before
        );
        assert!(!store.slot_manager().exists("other").unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan70_s3_strict_exec_profile_mismatch_keeps_the_slot() {
        let root = plan70_level_root("profile");
        let cvars = cvars_app::new_registry();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        plan70_set_weather(&cvars, "weather_a", "4");
        save_app::save_to_slot(&mut store, "safe", &plan70_inputs(&cvars)).expect("seed slot");
        let before = store.slot_manager().load_bytes("safe").expect("slot bytes");
        // Change a hashed level file: the level profile fingerprint changes.
        std::fs::write(
            root.join("gamedata/levels/testlevel/level.geom"),
            b"geom-v2-changed",
        )
        .unwrap();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        let mut console = ConsoleApp::new(cvars.clone());
        let outcome = plan70_exec(&root, &mut store, &cvars, &mut console, "load safe; quit");
        match crate::exec_step(Ok(outcome)) {
            crate::ExecStep::Failed(error) => {
                assert!(error.contains("fingerprint mismatch"), "{error}")
            }
            other => panic!("expected a profile mismatch failure, got {other:?}"),
        }
        assert_eq!(
            store.slot_manager().load_bytes("safe").expect("slot bytes"),
            before,
            "the slot file of the rejected profile is unchanged"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan70_s3_strict_exec_lua_on_load_hook_failure_stops_the_sequence() {
        let root = plan70_level_root("hook");
        let cvars = cvars_app::new_registry();
        let inventory = gwe_lua_api::SharedInventory::empty();
        let actor = gwe_lua_api::SharedActor::new(Default::default(), inventory.clone());
        let mut ui = crate::ui_lua_app::LuaUiApp::load_overlay_only(
            &root.to_string_lossy(),
            "rus",
            gwe_lua_api::SharedInput::default_map(),
            gwe_lua_api::SharedItems::empty(),
            inventory,
            actor,
            cvars.clone(),
        )
        .expect("overlay Lua pass on the synthetic root");
        ui.eval_lua_output(
            r#"
gwe.save.on_save(function(w) w:u32(7) end)
gwe.save.on_load(function(r) r:u32(); error("boom in on_load") end)
"#,
        )
        .expect("register save hooks");
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        save_app::save_to_slot(
            &mut store,
            "hookslot",
            &save_app::SaveInputs {
                renderer: None,
                props: None,
                sim: None,
                player: None,
                items: None,
                ui_lua: Some(&ui),
                cvars: &cvars,
            },
        )
        .expect("seed slot with Lua hook data");
        let before = store
            .slot_manager()
            .load_bytes("hookslot")
            .expect("slot bytes");
        let mut console = ConsoleApp::new(cvars.clone());
        let mut cam: Option<[f32; 5]> = None;
        let mut host = AppConsoleHost {
            props: None,
            lua: Some(&mut ui),
            camera: &mut cam,
            cvars: cvars.clone(),
            stats: stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: Some(&mut store),
            registries: None,
            mandatory_failure: None,
        };
        let outcome = run_exec(
            &mut console,
            &mut host,
            &root.to_string_lossy(),
            "load hookslot; quit",
        )
        .expect("exec spec");
        match crate::exec_step(Ok(outcome)) {
            crate::ExecStep::Failed(error) => {
                assert!(error.contains("on_load"), "{error}");
                assert!(error.contains("1 lua failure(s)"), "{error}");
            }
            other => panic!("expected a hook failure, got {other:?}"),
        }
        assert_eq!(
            store
                .slot_manager()
                .load_bytes("hookslot")
                .expect("slot bytes"),
            before,
            "the failed hook load wrote nothing"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan70_s3_strict_exec_new_command_loads_after_a_previous_failure() {
        let root = plan70_level_root("recover");
        let cvars = cvars_app::new_registry();
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        plan70_set_weather(&cvars, "weather_a", "8");
        save_app::save_to_slot(&mut store, "safe", &plan70_inputs(&cvars)).expect("seed slot");
        // First command: the failed load stops the sequence, no exit save.
        let mut console = ConsoleApp::new(cvars.clone());
        let first = plan70_exec(&root, &mut store, &cvars, &mut console, "load missing70; quit");
        assert!(matches!(first, ExecOutcome::Failed(_)));
        assert!(!store.slot_manager().exists("after").unwrap());
        // A new command (new console and store) loads the same slot and its
        // exit save writes the restored world.
        plan70_set_weather(&cvars, "weather_live", "23");
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        let mut console = ConsoleApp::new(cvars.clone());
        let second = plan70_exec(&root, &mut store, &cvars, &mut console, "load safe; quit");
        assert_eq!(crate::exec_step(Ok(second)), crate::ExecStep::QuitSave);
        assert_eq!(plan70_weather(&cvars), ("weather_a".to_owned(), 8));
        save_app::save_mandatory_and_wait(&mut store, "after", &plan70_inputs(&cvars))
            .expect("exit save of the new command");
        assert!(store.slot_manager().path_for("after").unwrap().is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- plan 85 C1: no command runs after a failure ------------------------

    /// Records every external command the console host is asked to run and
    /// fails `load` (the batch matrix of plan 85 C1; no real saves).
    struct BatchRecorder {
        calls: Vec<String>,
        lua_calls: Vec<String>,
    }

    impl BatchRecorder {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                lua_calls: Vec::new(),
            }
        }
    }

    impl ConsoleHost for BatchRecorder {
        fn lua(&mut self, code: &str) -> Result<String, String> {
            self.lua_calls.push(code.to_owned());
            Ok("lua ok".to_owned())
        }

        fn execute_external(
            &mut self,
            name: &str,
            args: &[String],
        ) -> Option<Result<String, String>> {
            self.calls
                .push(format!("{name} {}", args.join(" ")).trim().to_owned());
            Some(if name == "load" {
                Err("simulated load failure".to_owned())
            } else {
                Ok("test".to_owned())
            })
        }

        fn log(&mut self, _line: &str, _kind: ConsoleLineKind) {}
    }

    #[test]
    fn plan85_c1_batch_sequence_stops_at_the_first_failure() {
        let dir = std::env::temp_dir().join(format!(
            "gwe-plan85-c1-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();
        let cvars = cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone()).with_exec_root(&dir);

        // 1) One inline line: the failed `load` stops everything after it —
        //    no host command (`save`, `saves delete`), no Lua, no built-in
        //    cvar change (`set r_exposure 3`) and no `echo`.
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            "load missing; save blocked; saves delete sentinel; lua 1+1; set r_exposure 3; echo tail",
        )
        .expect("exec spec");
        match outcome {
            ExecOutcome::Failed(reason) => {
                assert!(reason.contains("simulated load failure"), "{reason}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(rec.calls, vec!["load missing".to_owned()], "no handler after the failure");
        assert!(rec.lua_calls.is_empty(), "lua handler not called: {:?}", rec.lua_calls);
        assert_eq!(
            cvars_app::lock(&cvars).get("r_exposure"),
            Some("1"),
            "the built-in command after the failure did not run"
        );
        assert!(!console.log().iter().any(|l| l.text == "tail"));
        assert!(console
            .log()
            .iter()
            .any(|l| l.kind == ConsoleLineKind::Error && l.text.contains("simulated load failure")));

        // 2) A failed built-in before any host command: the host is not called.
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            "set r_exposure 99; saves delete sentinel",
        )
        .expect("exec spec");
        match outcome {
            ExecOutcome::Failed(reason) => {
                assert!(reason.contains("bad value for r_exposure"), "{reason}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(rec.calls.is_empty(), "{:?}", rec.calls);
        assert_eq!(cvars_app::lock(&cvars).get("r_exposure"), Some("1"));

        // 3) Wrong `exec` path: the unreadable file fails the command and the
        //    rest of the line does not run.
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            "exec missing.cfg; saves delete sentinel",
        )
        .expect("exec spec");
        match outcome {
            ExecOutcome::Failed(reason) => assert!(reason.starts_with("exec "), "{reason}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(rec.calls.is_empty(), "{:?}", rec.calls);

        // 4) Script file: the failing line stops the following lines.
        std::fs::write(
            dir.join("lines.cfg"),
            "set r_exposure 2\nload missing\nset r_exposure 3\nsaves delete sentinel\n",
        )
        .unwrap();
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            &dir.join("lines.cfg").to_string_lossy(),
        )
        .expect("exec spec");
        assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
        assert_eq!(
            cvars_app::lock(&cvars).get("r_exposure"),
            Some("2"),
            "line 1 ran, line 3 did not"
        );
        assert_eq!(rec.calls, vec!["load missing".to_owned()]);

        // 5) Nested exec: a failure inside b.cfg stops the tail of a.cfg, the
        //    tail of the outer line and the rest of a script file.
        std::fs::write(dir.join("b.cfg"), "load missing\necho b-tail\n").unwrap();
        std::fs::write(dir.join("a.cfg"), "exec b.cfg\necho a-tail\n").unwrap();
        std::fs::write(
            dir.join("outer.cfg"),
            "exec a.cfg\necho outer-file-tail\n",
        )
        .unwrap();
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            &format!("exec {}; echo line-tail", dir.join("a.cfg").display()),
        )
        .expect("exec spec");
        assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
        for tail in ["b-tail", "a-tail", "line-tail", "outer-file-tail"] {
            assert!(
                !console.log().iter().any(|l| l.text == tail),
                "tail `{tail}` ran after the nested failure"
            );
        }
        assert_eq!(rec.calls, vec!["load missing".to_owned()]);
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            &dir.join("outer.cfg").to_string_lossy(),
        )
        .expect("exec spec");
        assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
        assert!(!console.log().iter().any(|l| l.text == "outer-file-tail"));
        assert_eq!(rec.calls, vec!["load missing".to_owned()]);

        // 6) Successful sequence is unchanged: Continue, every command runs.
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            "set r_exposure 1.5; echo success-line; saves list",
        )
        .expect("exec spec");
        assert_eq!(outcome, ExecOutcome::Continue);
        assert_eq!(rec.calls, vec!["saves list".to_owned()]);
        assert_eq!(cvars_app::lock(&cvars).get("r_exposure"), Some("1.5"));
        assert!(console.log().iter().any(|l| l.text == "success-line"));

        // 7) Nested quit: the outer tail of the line and of the enclosing
        //    files does not run, the outcome is Quit (not Continue).
        std::fs::write(dir.join("q.cfg"), "quit\n").unwrap();
        std::fs::write(dir.join("qa.cfg"), "exec q.cfg\necho after-quit-a\n").unwrap();
        let mut rec = BatchRecorder::new();
        let outcome = run_exec(
            &mut console,
            &mut rec,
            &root,
            &format!("exec {}; echo after-quit-line", dir.join("qa.cfg").display()),
        )
        .expect("exec spec");
        assert_eq!(outcome, ExecOutcome::Quit);
        assert!(!console.log().iter().any(|l| l.text == "after-quit-a"));
        assert!(!console.log().iter().any(|l| l.text == "after-quit-line"));
        assert!(console.log().iter().any(|l| l.text.contains("quit requested")));
        assert!(rec.calls.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
