//! Optional MT0 window trace. Keep the hot path bounded and export once at exit.
//! A jump is an accepted action edge, not the most recent arbitrary UI event.
//! The player clock and the NPC world clock advance independently.
use crate::frame_pace::FrameAttemptRecord;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

const CAPACITY: usize = 16384;

#[derive(Clone, Copy, Debug)]
struct Jump {
    id: u64,
    arrived: f64,
    player_tick: u64,
    applied: f64,
    attempt: u64,
}

#[derive(Clone, Copy, Debug)]
struct ClockSample {
    accepted_ms: f64,
    clipped_ms: f64,
    dropped_steps: u32,
    dropped_step_ms: f64,
    remainder_ms: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Links {
    phases: crate::frame_pace::FramePhases,
    finished_ms: f64,
    gpu_ms: Option<f64>,
    owner: &'static str,
    player_pose: Option<(u64, f64)>,
    drain_start: Option<u64>,
    stop_reason: &'static str,
    owner_dropped: u64,
    owner_clipped_ms: f64,
    clock: Option<ClockSample>,
    publication: Option<(u64, u64, f64)>,
    submit: Option<(u64, f64)>,
    gpu: Option<u64>,
    statistics_ms: Option<f64>,
    jump: Option<Jump>,
}

#[derive(Clone, Debug)]
struct Row {
    record: FrameAttemptRecord,
    epoch: u64,
    warmup: bool,
    interval: Option<f64>,
    links: Links,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Timeline {
    output: Option<PathBuf>,
    profile: Option<gwe_profiler::ProfileMode>,
    changed_profile: bool,
    warmup: u64,
    epoch: u64,
    presents: u64,
    previous: Option<f64>,
    first_submit: Option<u64>,
    player_ticks: u64,
    next_id: u64,
    pending: Option<(u64, f64)>,
    latched: Option<(u64, f64)>,
    links: Links,
    owner_dropped: u64,
    owner_clipped_ms: f64,
    dropped: usize,
    coalesced: usize,
    rows: VecDeque<Row>,
}

impl Timeline {
    pub fn from_env() -> Self {
        let mut t = Self::default();
        t.reset_world(1);
        let Some(path) = std::env::var_os("GWE_MT_TRACE") else {
            return t;
        };
        if !gwe_profiler::mode().collects_metrics() {
            log::warn!("GWE_MT_TRACE requires --profile metrics or all");
            return t;
        }
        t.output = Some(path.into());
        t.profile = Some(gwe_profiler::mode());
        t.warmup = std::env::var("GWE_MT_WARMUP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        t.rows.reserve(CAPACITY);
        t
    }

    pub fn reset_world(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.presents = 0;
        self.previous = None;
        self.first_submit = None;
        self.player_ticks = 0;
        self.pending = None;
        self.latched = None;
        self.links = Links::default();
    }

    pub fn jump_pressed(&mut self, arrived: f64) {
        self.next_id += 1;
        if self.pending.is_some() || self.latched.is_some() {
            self.coalesced += 1;
        } else {
            self.pending = Some((self.next_id, arrived));
        }
    }

    // Mirror PlayerSystem's one-shot latch. A zero-step call cannot consume
    // the jump. 'applied' is the end of the player batch, an upper bound.
    pub fn player(
        &mut self,
        attempt: u64,
        jump: bool,
        paused: bool,
        steps: Option<usize>,
        start: Instant,
    ) -> Option<(f64, f64)> {
        let edge = self.pending.take();
        if paused || steps.is_none() {
            self.latched = None;
            return None;
        }
        if jump && self.latched.is_none() {
            self.latched = edge;
        }
        let count = steps? as u64;
        if count == 0 {
            return None;
        }
        let player_tick = self.player_ticks + 1;
        self.player_ticks += count;
        let (id, arrived) = self.latched.take()?;
        let applied = ms(start.elapsed());
        if self.links.jump.is_some() {
            self.coalesced += 1;
        } else {
            self.links.jump = Some(Jump {
                id,
                arrived,
                player_tick,
                applied,
                attempt,
            });
        }
        Some((arrived, applied))
    }

    pub fn schedule(&mut self, plan: &gwe_core::fixed_clock::FrameSchedule) {
        if self.output.is_some() {
            let mut sample = ClockSample {
                accepted_ms: plan.accepted_dt * 1000.,
                clipped_ms: plan.clipped_time * 1000.,
                dropped_steps: plan.dropped_steps,
                dropped_step_ms: plan.dropped_step_time * 1000.,
                remainder_ms: plan.remainder * 1000.,
            };
            if self.links.drain_start.is_some() {
                if let Some(old) = self.links.clock {
                    sample.accepted_ms += old.accepted_ms;
                    sample.clipped_ms += old.clipped_ms;
                    sample.dropped_steps += old.dropped_steps;
                    sample.dropped_step_ms += old.dropped_step_ms;
                }
            }
            self.links.clock = Some(sample);
        }
    }

    pub fn publish(&mut self, seq: u64, tick: u64, start: Instant) {
        if self.output.is_some() {
            self.publish_at(seq, tick, start, Instant::now());
        }
    }

    pub fn owner_schedule(&mut self, plan: &gwe_core::fixed_clock::FrameSchedule) {
        if self.output.is_some() {
            self.links.owner_dropped += u64::from(plan.dropped_steps);
            self.links.owner_clipped_ms += plan.clipped_time * 1000.;
            self.owner_dropped += u64::from(plan.dropped_steps);
            self.owner_clipped_ms += plan.clipped_time * 1000.;
            self.schedule(plan);
        }
    }

    pub fn drain_owner(&mut self, tick: u64, pending: Option<gwe_core::fixed_clock::FrameSchedule>,
        reason: &'static str) {
        self.links.stop_reason = reason;
        self.links.owner = "drain";
        self.links.drain_start = Some(tick);
        if let Some(plan) = pending {
            self.owner_schedule(&plan);
        }
    }

    pub fn player_pose(&mut self, step: u64, published: Instant, start: Instant) {
        self.links.player_pose = Some((step, ms(published.saturating_duration_since(start))));
    }

    // Include the steps completed after the window pinned its last pose.
    pub fn finish_player(&mut self, step: u64) {
        self.player_ticks = step;
    }

    pub fn player_tick(&self) -> u64 {
        self.player_ticks
    }

    pub fn owner_input(&mut self, jump: bool) -> Option<(u64, f64)> {
        self.pending.take().filter(|_| jump)
    }

    pub fn owner_frame(&mut self, attempt: u64, tick: u64, start: Instant,
        edge: Option<(u64, f64, u64, Instant)>) -> Option<(f64, f64)> {
        self.links.owner = "thread";
        self.player_ticks = tick;
        let (id, arrived, player_tick, at) = edge?;
        let applied = ms(at.saturating_duration_since(start));
        if self.links.jump.is_some() {
            self.coalesced += 1;
        } else {
            self.links.jump = Some(Jump { id, arrived, player_tick, applied, attempt });
        }
        Some((arrived, applied))
    }

    pub fn held_view(&mut self, remainder: f64) {
        if self.output.is_some() {
            self.links.clock = Some(ClockSample {
                accepted_ms: 0.,
                clipped_ms: 0.,
                dropped_steps: 0,
                dropped_step_ms: 0.,
                remainder_ms: remainder * 1000.,
            });
        }
    }

    pub fn publish_at(&mut self, seq: u64, tick: u64, start: Instant, at: Instant) {
        if self.output.is_some() {
            self.links.publication = Some((seq, tick, ms(at.saturating_duration_since(start))));
        }
    }

    pub fn submit(&mut self, stamp: Option<(u64, Instant, Option<u64>)>, start: Instant) {
        if let Some((frame, at, gpu)) = stamp {
            let first = *self.first_submit.get_or_insert(frame);
            self.links.submit = Some((frame, ms(at.saturating_duration_since(start))));
            self.links.gpu = gpu.filter(|&index| index >= first && index <= frame);
        }
    }

    pub fn check_profile(&mut self, mode: gwe_profiler::ProfileMode) {
        if let Some(first) = self.profile {
            self.changed_profile |= mode != first;
        }
    }

    pub fn gpu_duration(&mut self, value: f64) {
        if self.output.is_some() && self.links.gpu.is_some() {
            self.links.gpu_ms = Some(value);
        }
    }

    pub fn phases(&mut self, value: &crate::frame_pace::FramePhases, finished_ms: f64) {
        if self.output.is_some() {
            self.links.phases = *value;
            self.links.finished_ms = finished_ms;
            self.check_profile(gwe_profiler::mode());
        }
    }

    pub fn statistics(&mut self, value: f64) {
        self.links.statistics_ms = Some(value);
    }

    pub fn complete(&mut self, record: &FrameAttemptRecord) {
        let links = std::mem::take(&mut self.links);
        // An acquire skip has no submit. Carry the applied edge until a
        // subsequent frame actually submits, even if its present fails.
        if links.submit.is_none() {
            self.links.jump = links.jump;
        }
        if self.output.is_none() {
            return;
        }
        let warmup = self.presents < self.warmup;
        let interval = record.present_ms.and_then(|now| {
            self.presents += 1;
            self.previous
                .replace(now)
                .filter(|_| self.presents.saturating_sub(self.warmup) > 1)
                .map(|p| now - p)
        });
        if self.rows.len() == CAPACITY {
            self.rows.pop_front();
            self.dropped += 1;
        }
        let mut record = *record;
        if let Some(start) = links.drain_start {
            record.attempt.tick_start = start;
        }
        self.rows.push_back(Row {
            record,
            epoch: self.epoch,
            warmup,
            interval,
            links,
        });
    }

    pub fn finish(&self, world: &str) -> io::Result<()> {
        let Some(path) = &self.output else {
            return Ok(());
        };
        // Exit and world replacement can drain without completing another attempt.
        let recorded: u64 = self.rows.iter().map(|r| r.links.owner_dropped).sum();
        let clipped: f64 = self.rows.iter().map(|r| r.links.owner_clipped_ms).sum();
        println!(
            "MT0 owner: dropped_steps={} clipped_ms={:.3} outside_rows_steps={} outside_rows_clipped_ms={:.3}",
            self.owner_dropped, self.owner_clipped_ms, self.owner_dropped.saturating_sub(recorded),
            (self.owner_clipped_ms - clipped).max(0.),
        );
        if self.changed_profile || self.dropped != 0 {
            return Err(io::Error::other("MT trace changed profile or lost attempts"));
        }
        let mut file = io::BufWriter::new(std::fs::File::create_new(path)?);
        self.write(&mut file, world)?;
        file.flush()?;
        println!(
            "MT0 trace: {} rows dropped={} coalesced={} file={}",
            self.rows.len(),
            self.dropped,
            self.coalesced,
            path.display()
        );
        Ok(())
    }

    fn write(&self, out: &mut impl Write, world: &str) -> io::Result<()> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let run = format!("{}-{timestamp}", std::process::id());
        let world = world.replace('"', "\"\"");
        writeln!(
            out,
            "run,world,epoch,attempt,warmup,paused,skip,started_ms,tick_start,tick_end,seq,published_tick,published_ms,submit_frame,submit_ms,gpu_source_frame,present_return_ms,interval_ms,cpu_ms,limiter_ms,jump_id,arrived_ms,player_tick,applied_by_ms,applied_attempt,statistics_ms,accepted_ms,clipped_ms,dropped_steps,dropped_step_ms,remainder_ms,owner,player_step,player_pose_ms,profile,finished_ms,pre_acquire_ms,autosave_ms,acquire_ms,encode_chain_ms,queue_submit_ms,present_call_ms,gpu_ms,owner_stop_reason,owner_dropped_steps,owner_clipped_ms"
        )?;
        for row in &self.rows {
            let r = &row.record;
            let a = r.attempt;
            let p = row.links.publication;
            let s = row.links.submit;
            let clock = row.links.clock;
            let j = row.links.jump.filter(|_| s.is_some());
            write!(
                out,
                "{run},\"{world}\",{},{},{},{},{},{:.6},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                row.epoch,
                a.attempt,
                row.warmup as u8,
                a.paused as u8,
                a.skip.map_or("", |v| v.as_str()),
                r.started_ms,
                a.tick_start,
                a.tick_end,
                opt(p.map(|v| v.0)),
                opt(p.map(|v| v.1)),
                opt(p.map(|v| v.2)),
                opt(s.map(|v| v.0)),
                opt(s.map(|v| v.1)),
                opt(row.links.gpu),
                opt(r.present_ms),
                opt(row.interval),
                r.cpu_ms,
                r.limiter_ms,
                opt(j.map(|v| v.id)),
                opt(j.map(|v| v.arrived)),
                opt(j.map(|v| v.player_tick)),
                opt(j.map(|v| v.applied)),
                opt(j.map(|v| v.attempt)),
                opt(row.links.statistics_ms),
                opt(clock.map(|c| c.accepted_ms)),
                opt(clock.map(|c| c.clipped_ms)),
                opt(clock.map(|c| c.dropped_steps)),
                opt(clock.map(|c| c.dropped_step_ms)),
                opt(clock.map(|c| c.remainder_ms)),
                row.links.owner,
                opt(row.links.player_pose.map(|v| v.0)),
                opt(row.links.player_pose.map(|v| v.1))
            )?;
            let f = row.links.phases;
            writeln!(out, ",{},{},{},{},{},{},{},{},{},{},{},{}",
                self.profile.map_or("", |v| v.as_str()), row.links.finished_ms,
                f.pre_acquire_ms, f.autosave_ms, f.acquire_ms, f.encode_ms, f.submit_ms,
                f.present_ms, opt(row.links.gpu_ms), row.links.stop_reason,
                row.links.owner_dropped, row.links.owner_clipped_ms)?;
        }
        Ok(())
    }
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
fn opt<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_pace::{FrameAttempt, SkipReason};

    fn trace() -> Timeline {
        Timeline {
            output: Some("unused".into()),
            epoch: 1,
            ..Timeline::default()
        }
    }

    fn record(number: u64, present_ms: Option<f64>) -> FrameAttemptRecord {
        FrameAttemptRecord {
            attempt: FrameAttempt {
                attempt: number,
                presented: present_ms.is_some(),
                skip: present_ms
                    .is_none()
                    .then_some(SkipReason::AcquireUnavailable),
                ..FrameAttempt::default()
            },
            present_ms,
            ..FrameAttemptRecord::default()
        }
    }

    #[test]
    fn hitch_loss_belongs_to_its_attempt_even_when_acquire_skips() {
        use gwe_core::fixed_clock::{FixedClock, PausePolicy};
        let mut clock = FixedClock::new(60, 4);
        let mut t = trace();
        let hitch = clock.schedule(0.5, PausePolicy::Run);
        t.schedule(&hitch);
        t.complete(&record(1, None));
        t.schedule(&clock.schedule(0.5, PausePolicy::Hold));
        t.complete(&record(2, Some(501.)));
        t.complete(&record(3, None));
        let mut csv = Vec::new();
        t.write(&mut csv, "factory").unwrap();
        let text = String::from_utf8(csv).unwrap();
        let rows: Vec<_> = text.lines().map(|l| l.split(',').collect::<Vec<_>>()).collect();
        assert_eq!(&rows[1][26..29], &["250", "250", "11"]);
        assert!((rows[1][29].parse::<f64>().unwrap() - 11. * 1000. / 60.).abs() < 1e-6);
        assert_eq!(&rows[2][26..30], &["0", "0", "0", "0"]);
        assert_eq!(&rows[3][26..31], &["", "", "", "", ""]);
    }

    #[test]
    fn owner_losses_survive_drain_and_exclude_local_steps() {
        use gwe_core::fixed_clock::{FixedClock, PausePolicy};
        let mut t = trace();
        let hitch = FixedClock::new(60, 4).schedule(0.5, PausePolicy::Run);
        t.drain_owner(0, Some(hitch), "autosave");
        t.schedule(&hitch);
        t.complete(&record(1, None));
        let links = t.rows[0].links;
        assert_eq!(links.stop_reason, "autosave");
        assert_eq!(links.clock.unwrap().dropped_steps, 22);
        assert_eq!(links.owner_dropped, 11);
        assert_eq!(links.owner_clipped_ms, 250.);
        t.drain_owner(4, Some(hitch), "exit");
        t.reset_world(2);
        assert_eq!(t.owner_dropped, 22);
        assert_eq!(t.owner_clipped_ms, 500.);
        assert_eq!(t.rows.len(), 1);
        assert_eq!(t.links.stop_reason, "");
    }

    #[test]
    fn a_changed_profile_cannot_export_a_mixed_series() {
        let mut t = trace();
        t.profile = Some(gwe_profiler::ProfileMode::Metrics);
        t.check_profile(gwe_profiler::ProfileMode::Off);
        t.check_profile(gwe_profiler::ProfileMode::Metrics);
        assert!(t.finish("factory").is_err());
    }

    #[test]
    fn zero_steps_latch_and_acquire_skip_preserves_the_applied_jump() {
        let start = Instant::now();
        let mut t = trace();
        t.jump_pressed(0.);
        assert!(t.player(1, true, false, Some(0), start).is_none());
        t.submit(Some((0, start, None)), start);
        t.complete(&record(1, Some(1.)));
        assert!(t.rows[0].links.jump.is_none());
        assert!(t.player(2, false, false, Some(4), start).is_some());
        t.complete(&record(2, None));
        t.publish(8, 103, start);
        t.submit(Some((1, Instant::now(), Some(0))), start);
        t.statistics(0.125);
        t.complete(&record(3, Some(8.)));
        let row = &t.rows[2];
        assert_eq!(row.interval, Some(7.));
        let j = row.links.jump.unwrap();
        assert_eq!((j.id, j.attempt, j.player_tick), (1, 2, 1));
        assert_eq!(row.links.gpu, Some(0));
        assert_eq!(row.links.publication.unwrap().1, 103);
        assert!(t.links.jump.is_none());
        let mut data = Vec::new();
        t.write(&mut data, "factory").unwrap();
        let s = String::from_utf8(data).unwrap();
        let lines: Vec<_> = s
            .lines()
            .map(|l| l.split(',').collect::<Vec<_>>())
            .collect();
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|l| l.len() == lines[0].len()));
        assert_eq!(lines[2][20], "");
        assert_eq!(lines[3][20], "1");
        assert_eq!(lines[3][25], "0.125");
    }

    #[test]
    fn epoch_cuts_off_old_readbacks_and_resets_the_warmup_and_player_clock() {
        let start = Instant::now();
        let mut t = trace();
        t.warmup = 1;
        t.jump_pressed(0.);
        t.player(1, true, false, Some(0), start);
        t.complete(&record(1, Some(2.)));
        t.reset_world(2);
        t.submit(Some((42, start, Some(41))), start);
        assert!(t.player(2, false, false, Some(2), start).is_none());
        t.complete(&record(2, Some(8.)));
        t.complete(&record(3, Some(10.)));
        t.complete(&record(4, None));
        t.complete(&record(5, Some(15.)));
        assert_eq!(t.rows[1].epoch, 2);
        assert!(t.rows[1].warmup && !t.rows[2].warmup);
        assert!(t.rows[1].links.gpu.is_none());
        assert!(t.rows[1].interval.is_none() && t.rows[2].interval.is_none());
        assert_eq!(t.rows[4].interval, Some(5.));
    }

    #[test]
    fn pause_error_and_unrouted_edges_do_not_survive() {
        let start = Instant::now();
        for (jump, paused, steps) in [
            (true, true, Some(0)),
            (true, false, None),
            (false, false, Some(2)),
        ] {
            let mut t = trace();
            t.jump_pressed(0.);
            assert!(t.player(1, jump, paused, steps, start).is_none());
            assert!(t.player(2, false, false, Some(1), start).is_none());
        }
    }

    #[test]
    fn bounded_overflow_is_visible_and_the_newest_attempt_is_retained() {
        let mut t = trace();
        for i in 1..=CAPACITY + 3 {
            t.complete(&record(i as u64, Some(i as f64)));
        }
        assert_eq!(t.dropped, 3);
        assert_eq!(t.rows.len(), CAPACITY);
        assert_eq!(t.rows[0].record.attempt.attempt, 4);
        assert_eq!(
            t.rows.back().unwrap().record.attempt.attempt,
            CAPACITY as u64 + 3
        );
    }
}
