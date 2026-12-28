//! Deferred GPU timestamp mark accounting (plan 53 §2 M2 item 3).
//!
//! The renderer writes timestamp marks into a per-view slot layout and reads
//! them back `gpu_lag` frames later (`Device::resolve_gpu_timers` /
//! `poll_gpu_frame`). This module keeps the bookkeeping of that read-back
//! ring as pure arithmetic — no RHI / GPU types, so the whole accounting is
//! testable with deterministic synthetic marks:
//!
//! * every pending frame remembers its **originating frame index** and its
//!   **active-view mask**, so a harvested mark is attributed to the frame and
//!   the views that produced it (`Primary`, `RearView`, `ScopeLens`,
//!   `Present`);
//! * a harvest that returns no marks at all, or an active pass whose two
//!   marks are missing / not written, is counted as a **missing mark**; the
//!   coverage of frames and slots is reported instead of silently shrinking
//!   the averages;
//! * a harvest whose originating frame is older than the lag slot expects is
//!   counted as a **late mark** (the marks still belong to their originating
//!   frame);
//! * the **sum of measured passes** is kept per frame and averaged over the
//!   harvested frames only (`Σ(avg_pass × count_pass) / valid_frames` at full
//!   coverage). It is NOT the OS present interval: views with a frame
//!   interval (e.g. `RearView` every 2nd frame) are absent from half of the
//!   frames, the CPU overlaps GPU work and the present interval is paced by
//!   the display / limiter.

use std::collections::VecDeque;

use crate::frame_bits::ActiveMask;
use crate::renderer::GpuPassStat;

/// Mark spans at or below this (ms) are treated as "no GPU work" (an
/// unwritten slot or a pass that was skipped) and are not counted as samples.
pub const GPU_MIN_PASS_MS: f64 = 1e-6;
/// Upper bound of retained GPU samples per pass (percentile estimation).
pub const GPU_MAX_SAMPLES: usize = 1 << 16;

/// One timestamped pass of the mark layout: the two mark indices that bound
/// the pass and the mask slot of the view that owns it (the view index, or
/// `views.len()` for the present blit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkSlot {
    pub view: String,
    pub pass: &'static str,
    pub start_mark: u32,
    pub end_mark: u32,
    pub mask_slot: usize,
    /// The pass is encoded only on some frames (e.g. `Ui` when there is
    /// nothing to draw): absent marks are not counted as missing coverage.
    pub optional: bool,
}

/// A submitted frame waiting for its GPU marks in the lag queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingMarkFrame {
    /// Frame index of the renderer that wrote the marks.
    pub frame_index: u64,
    /// Views rendered in that frame (+ the present slot when a swapchain
    /// frame was presented).
    pub mask: ActiveMask,
}

/// Result of harvesting the marks of one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HarvestOutcome {
    /// Originating frame index when marks were received (`None` while the
    /// lag queue is still filling or when the harvest returned no marks).
    pub frame_index: Option<u64>,
    /// Sum of the measured passes of that frame (ms).
    pub measured_ms: f64,
    /// Active pass slots of that frame whose marks were absent / not written.
    pub missing_slots: u32,
    /// The harvested frame arrived later than the lag slot expected: its
    /// originating index is older than `current_frame_index - lag`.
    pub late: bool,
}

/// Cumulative coverage and timing counters of the GPU mark read-back ring.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuMarksReport {
    /// Frames submitted while GPU timers were active (with or without a
    /// swapchain present).
    pub frames_expected: u64,
    /// Subset of `frames_expected` submitted without a swapchain present
    /// (headless / offscreen).
    pub frames_without_present: u64,
    /// Harvests that returned marks for their originating frame.
    pub frames_harvested: u64,
    /// Harvest opportunities that returned no marks at all (a pending frame
    /// was popped but the read-back was empty: mapping not ready / skipped).
    pub harvests_empty: u64,
    /// Harvested frames whose originating index was older than expected.
    pub frames_late: u64,
    /// Pending frames dropped without a harvest (slot layout rebuilt).
    pub frames_lost: u64,
    /// Active pass slots measured (valid span above [`GPU_MIN_PASS_MS`]).
    pub slots_measured: u64,
    /// Active pass slots whose marks were absent / not written.
    pub slots_missing: u64,
    /// Sum of the per-frame sums of measured passes (ms).
    pub measured_total_ms: f64,
    /// Read-back lag in frames (`gpu_lag`).
    pub lag: usize,
}

impl GpuMarksReport {
    /// Share of submitted frames whose marks were harvested (`0..=100`).
    pub fn frame_coverage_pct(&self) -> f64 {
        if self.frames_expected == 0 {
            0.0
        } else {
            self.frames_harvested as f64 * 100.0 / self.frames_expected as f64
        }
    }

    /// Share of active pass slots that produced a valid sample (`0..=100`).
    pub fn slot_coverage_pct(&self) -> f64 {
        let total = self.slots_measured + self.slots_missing;
        if total == 0 {
            0.0
        } else {
            self.slots_measured as f64 * 100.0 / total as f64
        }
    }

    /// Average per-frame sum of measured passes over the harvested frames
    /// (`Σ(avg_pass × count_pass) / harvested_frames` at full coverage).
    pub fn avg_measured_ms_per_frame(&self) -> f64 {
        if self.frames_harvested == 0 {
            0.0
        } else {
            self.measured_total_ms / self.frames_harvested as f64
        }
    }

    /// One-line report printed by `gwe` and parsed by `tools/w20_baseline.py`.
    pub fn line(&self) -> String {
        format!(
            "gpu marks: frames expected {} | harvested {} ({:.2}%) | empty {} | late {} | lost {} | slots measured {} / missing {} ({:.2}%) | measured passes sum avg {:.4} ms/frame over {} harvested frames | lag {}",
            self.frames_expected,
            self.frames_harvested,
            self.frame_coverage_pct(),
            self.harvests_empty,
            self.frames_late,
            self.frames_lost,
            self.slots_measured,
            self.slots_missing,
            self.slot_coverage_pct(),
            self.avg_measured_ms_per_frame(),
            self.frames_harvested,
            self.lag
        )
    }
}

/// Duration between marks `from` and `to` of one harvested frame (ms), when
/// both marks are present.
pub fn span_ms(marks: &[Option<f64>], from: u32, to: u32) -> Option<f64> {
    let a = (*marks.get(from as usize)?)?;
    let b = (*marks.get(to as usize)?)?;
    Some((b - a).max(0.0))
}

/// Nearest-rank percentile of an ascending-sorted slice (`p` in `(0, 1]`).
pub fn nearest_rank(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

/// Accumulator of one [`MarkSlot`].
#[derive(Clone, Debug)]
struct PassAccumulator {
    count: u64,
    total_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples: Vec<f64>,
}

impl PassAccumulator {
    fn new() -> Self {
        Self {
            count: 0,
            total_ms: 0.0,
            min_ms: f64::MAX,
            max_ms: 0.0,
            samples: Vec::new(),
        }
    }

    fn add(&mut self, ms: f64) {
        self.count += 1;
        self.total_ms += ms;
        if ms < self.min_ms {
            self.min_ms = ms;
        }
        if ms > self.max_ms {
            self.max_ms = ms;
        }
        // Bounded sample list: the first `GPU_MAX_SAMPLES` samples are kept
        // (calls / total / min / max stay exact).
        if self.samples.len() < GPU_MAX_SAMPLES {
            self.samples.push(ms);
        }
    }

    fn avg_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total_ms / self.count as f64
        }
    }

    fn min_ms(&self) -> f64 {
        if self.count == 0 || self.min_ms == f64::MAX {
            0.0
        } else {
            self.min_ms
        }
    }

    fn p95_ms(&self) -> f64 {
        let mut sorted = self.samples.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        nearest_rank(&sorted, 0.95)
    }

    fn stat(&self, view: &str, pass: &'static str) -> GpuPassStat {
        GpuPassStat {
            view: view.to_owned(),
            pass,
            count: self.count,
            samples: self.samples.len(),
            avg_ms: self.avg_ms(),
            p95_ms: self.p95_ms(),
            max_ms: self.max_ms,
            min_ms: self.min_ms(),
        }
    }
}

/// Accounting of the deferred GPU timestamp marks: slot layout, lag queue,
/// per-pass samples and coverage counters.
pub struct GpuMarkAccounting {
    slots: Vec<MarkSlot>,
    acc: Vec<PassAccumulator>,
    /// Subspans of Shadow, excluded from frame sums and slot coverage.
    cascades: Vec<Vec<PassAccumulator>>,
    pending: VecDeque<PendingMarkFrame>,
    lag: usize,
    /// Passes measured in the last harvested frame: (slot index, ms).
    last_measured: Vec<(usize, f64)>,
    last_frame_index: Option<u64>,
    last_measured_ms: f64,
    last_missing_slots: u32,
    report: GpuMarksReport,
}

impl Default for GpuMarkAccounting {
    fn default() -> Self {
        Self::new(0)
    }
}

impl GpuMarkAccounting {
    /// New accounting with a read-back lag of `lag` frames (`0` = disabled;
    /// a lag below 1 is treated as 1 while harvesting).
    pub fn new(lag: usize) -> Self {
        Self {
            slots: Vec::new(),
            acc: Vec::new(),
            cascades: Vec::new(),
            pending: VecDeque::new(),
            lag,
            last_measured: Vec::new(),
            last_frame_index: None,
            last_measured_ms: 0.0,
            last_missing_slots: 0,
            report: GpuMarksReport {
                lag,
                ..GpuMarksReport::default()
            },
        }
    }

    /// Replaces the mark layout (shadow / deferred / water settings changed).
    /// Pending frames of the old layout can no longer be matched to marks and
    /// are counted as lost; per-pass samples start over.
    pub fn set_slots(&mut self, slots: Vec<MarkSlot>) {
        self.report.frames_lost += self.pending.len() as u64;
        self.pending.clear();
        self.acc = slots.iter().map(|_| PassAccumulator::new()).collect();
        self.cascades = slots
            .iter()
            .map(|s| {
                if s.pass == "Shadow" && self.lag > 0 {
                    let count = s.end_mark.saturating_sub(s.start_mark).min(crate::MAX_SHADOW_CASCADES);
                    vec![PassAccumulator::new(); count as usize]
                } else {
                    Vec::new()
                }
            })
            .collect();
        self.slots = slots;
        self.last_measured.clear();
        self.last_frame_index = None;
        self.last_measured_ms = 0.0;
        self.last_missing_slots = 0;
    }

    /// Current mark layout.
    pub fn slots(&self) -> &[MarkSlot] {
        &self.slots
    }

    /// Registers a frame that was submitted with GPU timers active. Its
    /// active-view mask and frame index wait in the lag queue for the marks.
    pub fn submit(&mut self, frame_index: u64, mask: ActiveMask, had_present: bool) {
        self.report.frames_expected += 1;
        if !had_present {
            self.report.frames_without_present += 1;
        }
        self.pending.push_back(PendingMarkFrame { frame_index, mask });
    }

    /// Harvests the marks polled for `current_frame_index`: pops the frame at
    /// the front of the lag queue once the queue holds `lag` frames (the same
    /// timing the renderer used before this accounting existed) and measures
    /// every active slot of that frame.
    ///
    /// `marks` is the raw `GpuTimingFrame::marks_ms` vector of the read-back;
    /// an empty vector means the read-back produced no frame (missing
    /// harvest), `None` entries are marks that were never written.
    pub fn harvest(&mut self, current_frame_index: u64, marks: &[Option<f64>]) -> HarvestOutcome {
        self.last_measured.clear();
        self.last_frame_index = None;
        self.last_measured_ms = 0.0;
        self.last_missing_slots = 0;
        let lag = self.lag.max(1);
        if self.pending.len() < lag {
            return HarvestOutcome::default();
        }
        let Some(pending) = self.pending.pop_front() else {
            return HarvestOutcome::default();
        };
        let expected = current_frame_index.saturating_sub(lag as u64);
        let late = pending.frame_index < expected;
        if late {
            self.report.frames_late += 1;
        }
        if marks.is_empty() {
            // Empty read-back: the frame's marks are missing as a whole.
            self.report.harvests_empty += 1;
            let active = self.active_slot_count(pending.mask);
            self.report.slots_missing += active;
            self.last_missing_slots = active as u32;
            return HarvestOutcome {
                frame_index: None,
                measured_ms: 0.0,
                missing_slots: active as u32,
                late,
            };
        }
        self.report.frames_harvested += 1;
        let mut frame_ms = 0.0f64;
        let mut missing = 0u32;
        for idx in 0..self.slots.len() {
            let (mask_slot, start_mark, end_mark, optional) = {
                let s = &self.slots[idx];
                (s.mask_slot, s.start_mark, s.end_mark, s.optional)
            };
            if !pending.mask.get(mask_slot) {
                // The view was not rendered in the originating frame
                // (e.g. RearView every 2nd frame): not a missing mark.
                continue;
            }
            let ms = span_ms(marks, start_mark, end_mark)
                .filter(|ms| ms.is_finite() && *ms > GPU_MIN_PASS_MS);
            match ms {
                Some(ms) => {
                    self.acc[idx].add(ms);
                    for (c, acc) in self.cascades[idx].iter_mut().enumerate() {
                        let start = start_mark + c as u32;
                        if let Some(dt) = span_ms(marks, start, start + 1)
                            .filter(|dt| dt.is_finite() && *dt > GPU_MIN_PASS_MS)
                        {
                            acc.add(dt);
                        }
                    }
                    self.last_measured.push((idx, ms));
                    frame_ms += ms;
                }
                None if !optional => missing += 1,
                None => {}
            }
        }
        self.report.slots_measured += self.last_measured.len() as u64;
        self.report.slots_missing += u64::from(missing);
        self.report.measured_total_ms += frame_ms;
        self.last_frame_index = Some(pending.frame_index);
        self.last_measured_ms = frame_ms;
        self.last_missing_slots = missing;
        HarvestOutcome {
            frame_index: Some(pending.frame_index),
            measured_ms: frame_ms,
            missing_slots: missing,
            late,
        }
    }

    /// Number of slots whose mask bit is set in `mask`.
    fn active_slot_count(&self, mask: ActiveMask) -> u64 {
        self.slots
            .iter()
            .filter(|s| mask.get(s.mask_slot) && !s.optional)
            .count() as u64
    }

    /// Originating frame index of the last harvested marks (`None` when the
    /// last harvest produced nothing).
    pub fn last_frame_index(&self) -> Option<u64> {
        self.last_frame_index
    }

    /// Sum of the measured passes of the last harvested frame (ms).
    pub fn last_measured_ms(&self) -> f64 {
        self.last_measured_ms
    }

    /// Active slots of the last harvested frame whose marks were missing.
    pub fn last_missing_slots(&self) -> u32 {
        self.last_missing_slots
    }

    /// Passes measured in the last harvested frame: `(view, pass, ms)`.
    pub fn last_measured(&self) -> impl Iterator<Item = (&str, &'static str, f64)> + '_ {
        self.last_measured.iter().map(move |&(idx, ms)| {
            let slot = &self.slots[idx];
            (slot.view.as_str(), slot.pass, ms)
        })
    }

    /// Cumulative counters of the read-back ring.
    pub fn report(&self) -> GpuMarksReport {
        self.report
    }

    /// Per-pass GPU timing statistics (empty until marks were harvested).
    pub fn stats(&self) -> Vec<GpuPassStat> {
        self.slots
            .iter()
            .zip(self.acc.iter())
            .filter(|(_, acc)| acc.count > 0)
            .map(|(slot, acc)| acc.stat(&slot.view, slot.pass))
            .collect()
    }

    pub(crate) fn cascade_stats(&self) -> Vec<GpuPassStat> {
        const NAMES: [&str; crate::MAX_SHADOW_CASCADES as usize] =
            ["Shadow0", "Shadow1", "Shadow2", "Shadow3"];
        self.slots
            .iter()
            .zip(&self.cascades)
            .flat_map(|(slot, parts)| {
                parts.iter().zip(NAMES).filter_map(move |(acc, name)| {
                    (acc.count > 0).then(|| acc.stat(&slot.view, name))
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Layout of the default views in forward mode: Primary (Scene,
    /// Composite, Ui), RearView (Scene, every 2nd frame) and the present
    /// blit.
    fn layout() -> Vec<MarkSlot> {
        vec![
            MarkSlot {
                view: "Primary".to_string(),
                pass: "Scene",
                start_mark: 0,
                end_mark: 1,
                mask_slot: 0,
                optional: false,
            },
            MarkSlot {
                view: "Primary".to_string(),
                pass: "Composite",
                start_mark: 1,
                end_mark: 2,
                mask_slot: 0,
                optional: false,
            },
            MarkSlot {
                view: "Primary".to_string(),
                pass: "Ui",
                start_mark: 2,
                end_mark: 3,
                mask_slot: 0,
                optional: false,
            },
            MarkSlot {
                view: "RearView".to_string(),
                pass: "Scene",
                start_mark: 12,
                end_mark: 13,
                mask_slot: 1,
                optional: false,
            },
            MarkSlot {
                view: "Present".to_string(),
                pass: "PresentBlit",
                start_mark: 24,
                end_mark: 25,
                mask_slot: 2,
                optional: false,
            },
        ]
    }

    /// Mask of frame `frame_index`: Primary + Present every frame, RearView on
    /// even frames (`frame_interval = 2`, `is_due` on `frame_index % 2 == 0`).
    fn mask_for(frame_index: u64) -> ActiveMask {
        let mut mask = ActiveMask::new();
        mask.set(0);
        mask.set(2);
        if frame_index % 2 == 0 {
            mask.set(1);
        }
        mask
    }

    /// Synthetic marks of frame `frame_index`:
    /// Primary Scene 1.0 ms, Composite 0.2 ms, Ui 0.1 ms, PresentBlit 0.1 ms;
    /// RearView Scene 0.5 ms on even frames. Returns the raw marks vector.
    fn marks_for(frame_index: u64) -> Vec<Option<f64>> {
        let mut marks: Vec<Option<f64>> = vec![None; 26];
        marks[0] = Some(0.0);
        marks[1] = Some(1.0);
        marks[2] = Some(1.2);
        marks[3] = Some(1.3);
        marks[24] = Some(0.0);
        marks[25] = Some(0.1);
        if frame_index % 2 == 0 {
            marks[12] = Some(0.0);
            marks[13] = Some(0.5);
        }
        marks
    }

    /// Runs `frames` submitted frames through the accounting with `lag = 2`
    /// and drains the queue afterwards. `marks_of(frame)` may return an empty
    /// vector (missing harvest) or a modified marks vector.
    fn run(
        frames: u64,
        mut marks_of: impl FnMut(u64) -> Vec<Option<f64>>,
    ) -> (GpuMarkAccounting, Vec<HarvestOutcome>) {
        let mut acc = GpuMarkAccounting::new(2);
        acc.set_slots(layout());
        let mut outcomes = Vec::new();
        let lag = 2u64;
        for f in 0..frames {
            // The read-back received with frame `f` belongs to the frame
            // submitted `lag` frames earlier.
            let marks = if f >= lag {
                marks_of(f - lag)
            } else {
                Vec::new()
            };
            let out = acc.harvest(f, &marks);
            if out.frame_index.is_some() || out.late || out.missing_slots > 0 {
                outcomes.push(out);
            }
            acc.submit(f, mask_for(f), true);
        }
        // The last `lag` submitted frames still wait for their read-back at
        // exit: they stay counted as `frames_expected`, not harvested.
        (acc, outcomes)
    }

    #[test]
    fn cascade_breakdown_respects_view_mask_and_missing_boundaries_without_double_counting() {
        let mut acc = GpuMarkAccounting::new(1);
        acc.set_slots(vec![MarkSlot {
            view: "RearView".into(),
            pass: "Shadow",
            start_mark: 2,
            end_mark: 5,
            mask_slot: 1,
            optional: false,
        }]);
        let mut marks = [None, None, Some(1.), Some(2.), Some(4.), Some(7.)];
        for frame in 0..3 {
            acc.submit(frame, mask_for(frame), false);
            if frame == 2 {
                marks[3] = None;
            }
            acc.harvest(frame + 1, &marks);
        }
        let parts = acc.cascade_stats();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].view, "RearView");
        assert_eq!(parts[1].pass, "Shadow1");
        assert_eq!(parts.iter().map(|s| (s.count, s.avg_ms)).collect::<Vec<_>>(),
            [(1, 1.), (1, 2.), (2, 3.)]);
        assert_eq!(acc.report().slots_measured, 2);
        assert_eq!(acc.report().measured_total_ms, 12.);
        assert_eq!(acc.stats().len(), 1);
        acc.set_slots(layout());
        assert!(acc.cascade_stats().is_empty());
    }

    #[test]
    fn rearview_every_other_frame_sums_per_frame_not_per_pass() {
        // 8 submitted frames with lag 2: frames 0..=5 are harvested in-stream.
        // RearView is rendered on even frames (0, 2, 4 = 3 of 6 harvested =
        // 0.5 frequency). Even frame sum = 1.0 + 0.2 + 0.1 + 0.5 + 0.1 = 1.9 ms;
        // odd frame sum = 1.4 ms; total = 3 * 1.9 + 3 * 1.4 = 9.9 ms.
        let (acc, _outcomes) = run(8, marks_for);
        let report = acc.report();
        assert_eq!(report.frames_expected, 8);
        assert_eq!(report.frames_harvested, 6);
        assert_eq!(report.harvests_empty, 0);
        assert_eq!(report.frames_late, 0);
        assert_eq!(report.slots_missing, 0);
        // Active slots: even 5, odd 4 -> 3 * 5 + 3 * 4 = 27.
        assert_eq!(report.slots_measured, 27);
        assert!((report.slot_coverage_pct() - 100.0).abs() < 1e-9);
        assert!((report.frame_coverage_pct() - 75.0).abs() < 1e-9);
        assert!(
            (report.measured_total_ms - 9.9).abs() < 1e-9,
            "total {}",
            report.measured_total_ms
        );
        assert!(
            (report.avg_measured_ms_per_frame() - 1.65).abs() < 1e-9,
            "avg {}",
            report.avg_measured_ms_per_frame()
        );

        let stats = acc.stats();
        let find = |view: &str, pass: &str| {
            stats
                .iter()
                .find(|s| s.view == view && s.pass == pass)
                .unwrap_or_else(|| panic!("no stat for {view}/{pass}"))
        };
        let primary_scene = find("Primary", "Scene");
        assert_eq!(primary_scene.count, 6);
        assert_eq!(primary_scene.samples, 6);
        assert!((primary_scene.avg_ms - 1.0).abs() < 1e-9);
        let rear = find("RearView", "Scene");
        assert_eq!(rear.count, 3, "RearView is measured on every 2nd frame");
        assert_eq!(rear.samples, 3);
        assert!((rear.avg_ms - 0.5).abs() < 1e-9);
        // Frequency of RearView = count / harvested frames = 0.5.
        let frequency = rear.count as f64 / report.frames_harvested as f64;
        assert!((frequency - 0.5).abs() < 1e-9);
        // Per-frame sum from the pass aggregates: Σ(avg × count) / frames.
        let per_frame: f64 = stats
            .iter()
            .map(|s| s.avg_ms * s.count as f64)
            .sum::<f64>()
            / report.frames_harvested as f64;
        assert!((per_frame - 1.65).abs() < 1e-9);
        // The naive sum of pass averages (what w20_baseline used to do)
        // over-counts RearView: 1.0 + 0.2 + 0.1 + 0.5 + 0.1 = 1.9 ms.
        let naive: f64 = stats.iter().map(|s| s.avg_ms).sum();
        assert!((naive - 1.9).abs() < 1e-9);
        assert!((naive - per_frame).abs() > 0.2, "naive sum must differ");

        let line = report.line();
        assert!(
            line.starts_with("gpu marks: frames expected 8 | harvested 6 (75.00%)"),
            "{line}"
        );
        assert!(
            line.contains("measured passes sum avg 1.6500 ms/frame"),
            "{line}"
        );
    }

    #[test]
    fn missing_mark_and_empty_harvest_reduce_coverage() {
        // Harvested frames are 0..=5. Frame 4 (even): the RearView marks were
        // not written (one missing slot). Frame 5 (odd): the read-back was
        // empty (4 active slots missing).
        let (acc, _outcomes) = run(8, |f| {
            if f == 5 {
                return Vec::new();
            }
            let mut marks = marks_for(f);
            if f == 4 {
                marks[12] = None;
                marks[13] = None;
            }
            marks
        });
        let report = acc.report();
        assert_eq!(report.frames_expected, 8);
        assert_eq!(report.frames_harvested, 5);
        assert_eq!(report.harvests_empty, 1);
        // Missing slots: 1 (RearView of frame 4) + 4 (all active slots of
        // frame 5: Primary x3 + Present) = 5.
        assert_eq!(report.slots_missing, 5);
        // Active slots of the harvested frames: 3 even * 5 + 3 odd * 4 = 27;
        // 27 - 5 = 22 measured.
        assert_eq!(report.slots_measured, 22);
        assert!((report.slot_coverage_pct() - 22.0 * 100.0 / 27.0).abs() < 1e-9);
        assert!((report.frame_coverage_pct() - 62.5).abs() < 1e-9);
        // Measured total: 1.9 (f0) + 1.4 (f1) + 1.9 (f2) + 1.4 (f3)
        // + 1.4 (f4 without RearView) + 0 (f5) = 8.0 ms over 5 harvested frames.
        assert!(
            (report.measured_total_ms - 8.0).abs() < 1e-9,
            "total {}",
            report.measured_total_ms
        );
        assert!((report.avg_measured_ms_per_frame() - 1.6).abs() < 1e-9);
        let stats = acc.stats();
        let rear = stats
            .iter()
            .find(|s| s.view == "RearView" && s.pass == "Scene")
            .unwrap();
        assert_eq!(rear.count, 2, "RearView missing on frame 4");
        assert_eq!(rear.samples, 2);
        let primary_scene = stats
            .iter()
            .find(|s| s.view == "Primary" && s.pass == "Scene")
            .unwrap();
        assert_eq!(primary_scene.count, 5, "frame 5 harvest was empty");
    }
    #[test]
    fn late_mark_is_attributed_to_its_originating_frame() {
        // lag = 2: submit frames 0..3 but skip the harvest call of frame 3,
        // so at frame 4 the queue front is frame 1 while the lag slot expects
        // frame 2: the marks of frame 1 arrived late.
        let mut acc = GpuMarkAccounting::new(2);
        acc.set_slots(layout());
        // Frame 0: queue fills, nothing harvested yet.
        let out = acc.harvest(0, &marks_for(0));
        assert_eq!(out, HarvestOutcome::default());
        acc.submit(0, mask_for(0), true);
        // Frame 1: queue still below lag.
        let out = acc.harvest(1, &marks_for(1));
        assert_eq!(out.frame_index, None);
        acc.submit(1, mask_for(1), true);
        // Frame 2: harvests frame 0 on time.
        let out = acc.harvest(2, &marks_for(0));
        assert_eq!(out.frame_index, Some(0));
        assert!(!out.late);
        assert!((out.measured_ms - 1.9).abs() < 1e-9);
        acc.submit(2, mask_for(2), true);
        // Frame 3: no harvest call at all (poll skipped), only submit.
        acc.submit(3, mask_for(3), true);
        // Frame 4: the front of the queue is frame 1, expected = 4 - 2 = 2:
        // the marks belong to frame 1 and arrived one harvest late.
        let out = acc.harvest(4, &marks_for(1));
        assert_eq!(out.frame_index, Some(1), "attributed to the originating frame");
        assert!(out.late, "frame 1 marks arrived at frame 4");
        assert!((out.measured_ms - 1.4).abs() < 1e-9);
        assert_eq!(acc.last_frame_index(), Some(1));
        let report = acc.report();
        assert_eq!(report.frames_late, 1);
        assert_eq!(report.frames_harvested, 2);
        assert_eq!(report.frames_expected, 4);
        // 1.9 (frame 0) + 1.4 (frame 1) = 3.3 ms over 2 harvested frames.
        assert!((report.measured_total_ms - 3.3).abs() < 1e-9);
        assert!((report.avg_measured_ms_per_frame() - 1.65).abs() < 1e-9);
        assert!((report.frame_coverage_pct() - 50.0).abs() < 1e-9);
        // Frame 2's marks were never harvested (its pending frame is still
        // in the queue): rebuilding the layout counts it as lost.
        acc.set_slots(layout());
        assert_eq!(acc.report().frames_lost, 2, "frames 2 and 3 dropped");
    }

    #[test]
    fn frames_without_present_are_counted_separately() {
        let mut acc = GpuMarkAccounting::new(1);
        acc.set_slots(layout());
        let mut mask = ActiveMask::new();
        mask.set(0);
        acc.submit(0, mask, false);
        acc.submit(1, mask, true);
        let report = acc.report();
        assert_eq!(report.frames_expected, 2);
        assert_eq!(report.frames_without_present, 1);
        // A frame without present has no Present slot in its mask: only the
        // three Primary slots are active.
        let out = acc.harvest(1, &marks_for(1));
        assert_eq!(out.frame_index, Some(0));
        assert_eq!(out.missing_slots, 0);
        assert!((out.measured_ms - 1.3).abs() < 1e-9);
    }

    #[test]
    fn samples_are_bounded_and_percentiles_match_nearest_rank() {
        assert_eq!(nearest_rank(&[], 0.95), 0.0);
        assert_eq!(nearest_rank(&[1.0, 2.0, 3.0, 4.0], 0.5), 2.0);
        assert_eq!(nearest_rank(&[1.0, 2.0, 3.0, 4.0], 0.95), 4.0);
        let mut acc = GpuMarkAccounting::new(1);
        acc.set_slots(vec![MarkSlot {
            view: "Primary".to_string(),
            pass: "Scene",
            start_mark: 0,
            end_mark: 1,
            mask_slot: 0,
            optional: false,
        }]);
        let mut mask = ActiveMask::new();
        mask.set(0);
        acc.submit(0, mask, true);
        // Frame 0 harvested at frame 1 with a 2.0 ms pass.
        let marks = [Some(1.0), Some(3.0)];
        let out = acc.harvest(1, &marks);
        assert_eq!(out.frame_index, Some(0));
        assert!((out.measured_ms - 2.0).abs() < 1e-9);
        let stats = acc.stats();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].samples, 1);
        assert!((stats[0].avg_ms - 2.0).abs() < 1e-9);
        assert!((stats[0].p95_ms - 2.0).abs() < 1e-9);
        assert!((stats[0].min_ms - 2.0).abs() < 1e-9);
        // Zero-length span (marks equal) is treated as an unwritten slot.
        acc.submit(1, mask, true);
        let flat = [Some(5.0), Some(5.0)];
        let out = acc.harvest(2, &flat);
        assert_eq!(out.frame_index, Some(1));
        assert_eq!(out.missing_slots, 1);
        assert_eq!(acc.report().slots_missing, 1);
        assert_eq!(acc.stats()[0].count, 1, "zero span is not a sample");
    }
}
