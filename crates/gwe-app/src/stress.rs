//! Plan 111/0A. Optional, bounded, offline trace. One fixed player/world
//! step per frame. Never infer physical display time from a headless submit.
use crate::{
    player::{PlayerInput, PlayerSystem},
    sim_app::SimRuntime,
    sim_view::SimNpcView,
    Config,
};
use gwe_render::{FrameReport, Renderer};
use std::io::{BufWriter, Read, Write};
use std::time::Instant;

const MAX_FRAMES: u64 = 65_536;
const HEADER: &str = "tick,forward,strafe,run,sprint,jump,look_x";

pub(super) fn validate_config(cfg: &Config) -> Result<(), String> {
    if cfg.stress_trace.is_none() && cfg.stress_tape.is_none() {
        return Ok(());
    }
    if !cfg.play
        || !cfg.sim
        || !cfg.headless
        || cfg.net_auto_move
        || cfg.net_host
        || cfg.net_connect.is_some()
        || cfg.load.is_some()
        || cfg.free_cam
        || cfg.allow_fallback
        || cfg.stress_trace.is_none()
        || !cfg.profile.collects_metrics()
        || !(1..=MAX_FRAMES).contains(&cfg.frames)
    {
        return Err("stress replay requires local --headless --play --sim --profile metrics --stress-trace FILE --frames 1..65536 without load, fallback or networking".into());
    }
    Ok(())
}

#[derive(Clone, Copy, Default, Debug)]
struct Command {
    input: PlayerInput,
    look_x: f32,
    scopes: Option<bool>,
}

fn commands(text: &str, count: usize) -> Result<Vec<Command>, String> {
    let mut lines = text.lines();
    // A replay can exercise the same live cvar path as console input.
    // Old seven-column recordings keep the configured mode.
    let with_scopes = match lines.next() {
        Some(HEADER) => false,
        Some("tick,forward,strafe,run,sprint,jump,look_x,g_3d_scopes") => true,
        _ => return Err(format!("expected stress tape header {HEADER}[,g_3d_scopes]")),
    };
    let mut out = Vec::with_capacity(count);
    let mut held = false;
    for (i, line) in lines.enumerate() {
        let invalid = || format!("invalid stress command at line {}", i + 2);
        let mut fields = line.split(',');
        let mut number = || fields.next()?.parse::<i32>().ok();
        let tick = number().ok_or_else(invalid)?;
        let forward = number().ok_or_else(invalid)?;
        let strafe = number().ok_or_else(invalid)?;
        let run = number().ok_or_else(invalid)?;
        let sprint = number().ok_or_else(invalid)?;
        let jump = number().ok_or_else(invalid)?;
        let dx = number().ok_or_else(invalid)?;
        let scopes = if with_scopes {
            match fields.next() {
                Some("0") => Some(false),
                Some("1") => Some(true),
                _ => return Err(invalid()),
            }
        } else {
            None
        };
        if i >= count
            || tick != (i + 1) as i32
            || fields.next().is_some()
            || !(-1..=1).contains(&forward)
            || !(-1..=1).contains(&strafe)
            || ![run, sprint, jump].iter().all(|v| (0..=1).contains(v))
            || sprint > run
            || !(-4096..=4096).contains(&dx)
        {
            return Err(invalid());
        }
        let pressed = jump == 1;
        out.push(Command {
            input: PlayerInput {
                forward: forward as f32,
                strafe: strafe as f32,
                run: run == 1,
                sprint: sprint == 1,
                jump: pressed && !held,
                jump_held: pressed,
                jump_release: held && !pressed,
            },
            look_x: dx as f32,
            scopes,
        });
        held = pressed;
    }
    if out.len() != count {
        return Err(format!("expected {count} stress ticks, got {}", out.len()));
    }
    Ok(out)
}

struct Row {
    tick: u64,
    frame: u64,
    input: f64,
    tick_end: f64,
    submit: f64,
    returned: f64,
    tick_ms: f64,
    render_ms: f64,
    submit_ms: f64,
    gpu: Option<(u64, f64)>,
    views: usize,
    spawned: usize,
    online: u64,
    alive: u64,
    bodies: u64,
    in_cone: usize,
    selected: usize,
    submitted: [usize; 4],
    color_instances: u64,
    draws: u32,
    pose: [u32; 5],
}

pub(super) struct Replay {
    path: String,
    tape: Vec<Command>,
    rows: Vec<Row>,
    seen: Vec<u8>,
    input_at: Instant,
    tick_end: Instant,
}

impl Replay {
    pub(super) fn open(cfg: &Config) -> Result<Option<Self>, String> {
        let Some(path) = &cfg.stress_trace else {
            return Ok(None);
        };
        validate_config(cfg)?;
        if std::path::Path::new(path)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err(format!("stress output already exists: {path}"));
        }
        let n = cfg.frames as usize;
        let tape = if let Some(source) = &cfg.stress_tape {
            let mut s = String::new();
            let limit = cfg.frames * 64 + 128;
            std::fs::File::open(source)
                .and_then(|f| f.take(limit + 1).read_to_string(&mut s))
                .map_err(|e| format!("stress tape {source}: {e}"))?;
            if s.len() as u64 > limit {
                return Err("stress tape too large".into());
            }
            commands(&s, n)?
        } else {
            vec![Command::default(); n]
        };
        let now = Instant::now();
        Ok(Some(Self {
            path: path.clone(),
            tape,
            rows: Vec::with_capacity(n),
            seen: Vec::new(),
            input_at: now,
            tick_end: now,
        }))
    }

    pub(super) fn input(
        &mut self,
        completed: u64,
        pl: &mut PlayerSystem,
        cvars: &gwe_core::SharedCVars,
    ) -> Result<PlayerInput, String> {
        if completed != self.rows.len() as u64 {
            return Err("stress tape/world tick mismatch".into());
        }
        let cmd = self
            .tape
            .get(self.rows.len())
            .ok_or("stress tape exhausted")?;
        if let Some(enabled) = cmd.scopes {
            let mut registry = crate::cvars_app::lock(cvars);
            if registry.get_bool("g_3d_scopes") != Some(enabled) {
                registry.set("g_3d_scopes", if enabled { "1" } else { "0" })
                    .map_err(|e| e.to_string())?;
            }
        }
        self.input_at = Instant::now();
        if cmd.look_x != 0.0 {
            pl.controller.look(cmd.look_x, 0.0);
        }
        Ok(cmd.input)
    }

    pub(super) fn after_tick(&mut self, tick: u64, ran: u64) -> Result<(), String> {
        self.tick_end = Instant::now();
        if ran != 1 || tick != self.rows.len() as u64 + 1 {
            return Err("stress replay requires exactly one step per frame".into());
        }
        Ok(())
    }

    pub(super) fn record(
        &mut self,
        rt: &SimRuntime,
        view: Option<&SimNpcView>,
        pl: &PlayerSystem,
        renderer: &Renderer,
        report: &FrameReport,
        start: Instant,
    ) -> Result<(), String> {
        let returned = Instant::now();
        let (frame, submit, gpu) = renderer
            .submit_stamp()
            .ok_or("stress trace missing submit stamp")?;
        if frame != report.frame_index || submit < self.tick_end || self.input_at > self.tick_end {
            return Err("inconsistent stress clock or frame identity".into());
        }
        let work = rt.sim.workload();
        let (in_cone, selected) = view
            .map(|v| {
                let s = v.selection_last();
                (s.in_cone, s.visible)
            })
            .unwrap_or_default();
        let p = &pl.controller.player;
        let time = |t: Instant| t.duration_since(start).as_secs_f64() * 1000.;
        let pose = [p.position.x, p.position.y, p.position.z, p.yaw, p.pitch].map(f32::to_bits);
        self.rows.push(Row {
            tick: rt.ticks(),
            frame,
            input: time(self.input_at),
            tick_end: time(self.tick_end),
            submit: time(submit),
            returned: time(returned),
            tick_ms: rt.last_tick_ms(),
            render_ms: report.cpu_ms,
            submit_ms: report.submit_ms,
            gpu: gpu.map(|id| (id, report.gpu_frame_ms)),
            views: report.views.iter().filter(|v| v.rendered).count(),
            spawned: rt.sim.agent_count(),
            online: work.agents_online,
            alive: work.agents_alive,
            bodies: work.active_bodies,
            in_cone,
            selected,
            submitted: renderer.submitted_crowd_counts(report, &mut self.seen),
            color_instances: renderer.crowd_stats().color_lods.iter().sum(),
            draws: report.draw_calls,
            pose,
        });
        Ok(())
    }

    pub(super) fn finish(self) -> Result<(), String> {
        if self.rows.len() != self.tape.len() {
            return Err("partial stress run".into());
        }
        self.write()
            .map_err(|e| format!("stress trace {}: {e}", self.path))
    }

    fn write(&self) -> std::io::Result<()> {
        let mut out = BufWriter::new(std::fs::File::create_new(&self.path)?);
        writeln!(out,"tick,frame,input_ms,tick_end_ms,submit_at_ms,returned_ms,tick_ms,render_ms,submit_ms,gpu_source_frame,gpu_ms,views,spawned,online,alive,bodies,in_cone,selected,submitted,primary,scope,rear,color_instances,draws,x_bits,y_bits,z_bits,yaw_bits,pitch_bits")?;
        for r in &self.rows {
            write!(
                out,
                "{},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},",
                r.tick,
                r.frame,
                r.input,
                r.tick_end,
                r.submit,
                r.returned,
                r.tick_ms,
                r.render_ms,
                r.submit_ms
            )?;
            if let Some((id, duration)) = r.gpu {
                write!(out, "{id},{duration:.6}")?;
            } else {
                write!(out, ",")?;
            }
            let [x, y, z, yaw, pitch] = r.pose;
            let [total, primary, scope, rear] = r.submitted;
            writeln!(
                out,
                ",{},{},{},{},{},{},{},{total},{primary},{scope},{rear},{},{},{x},{y},{z},{yaw},{pitch}",
                r.views,
                r.spawned,
                r.online,
                r.alive,
                r.bodies,
                r.in_cone,
                r.selected,
                r.color_instances,
                r.draws
            )?;
        }
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edges_follow_ticks_instead_of_wall_time() {
        let text = format!("{HEADER}\r\n1,1,0,0,0,1,2\r\n2,1,0,1,0,1,0\n3,0,-1,0,0,0,-3\n");
        let v = commands(&text, 3).unwrap();
        assert!(
            v[0].input.jump && v[1].input.jump_held && !v[1].input.jump && v[2].input.jump_release
        );
        assert_eq!(v[2].look_x, -3.);
        assert!(commands(&text, 2).is_err());
        assert!(commands(&text, 4).is_err());
    }
    #[test]
    fn scope_column_is_optional_and_strict() {
        let row = "1,0,0,0,0,0,0";
        let old = commands(&format!("{HEADER}\n{row}"), 1).unwrap();
        assert_eq!(old[0].scopes, None);
        let prefix = format!("{HEADER},g_3d_scopes\n{row}");
        for (suffix, value) in [(",0", false), (",1", true)] {
            assert_eq!(commands(&format!("{prefix}{suffix}"), 1).unwrap()[0].scopes, Some(value));
        }
        for suffix in ["", ",", ",2", ",0,1"] {
            assert!(commands(&format!("{prefix}{suffix}"), 1).is_err());
        }
    }

    #[test]
    fn reject_gaps_and_malformed_commands() {
        for row in [
            "2,1,0,0,0,0,0",
            "1,1,0,0,1,0,0",
            "1,1,0,0,0,0,0,0",
            "1,1,0,0,0,0,NaN",
            "1,-2,0,0,0,0,0",
        ] {
            assert!(commands(&format!("{HEADER}\n{row}"), 1).is_err());
        }
    }
}
