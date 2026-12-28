use std::time::{Duration, Instant};

use gwe_net_session::net_app::{replication::InterestTier, NetSession};
use gwe_net_session::player::PlayerConfig;
use gwe_net_session::water_field::WaterField;
use gwe_render::ViewFocus;

use super::*;

/// Current process resident set size in KiB (Windows `GetProcessMemoryInfo`, Linux
/// `/proc/self/status`, `None` elsewhere).
#[cfg(windows)]
fn process_rss_kb() -> Option<u64> {
    use std::ffi::c_void;
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
    }
    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    // SAFETY: stack-allocated counter struct with its `cb` size filled in; the pseudo
    // handle needs no closing and the call only writes into the provided buffer.
    unsafe {
        let mut counters = std::mem::zeroed::<ProcessMemoryCounters>();
        counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            counters.cb,
        );
        if ok != 0 {
            Some((counters.working_set_size / 1024) as u64)
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn process_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<u64>().ok());
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_rss_kb() -> Option<u64> {
    None
}

#[derive(Default)]
struct DeliveryAge {
    applied: Vec<u64>,
    max_wait: u64,
    max_pending: usize,
}

impl DeliveryAge {
    fn report(&mut self, tier: &str) {
        self.applied.sort_unstable();
        let n = self.applied.len();
        let percentile = |p: usize| self.applied.get((n * p).div_ceil(100).saturating_sub(1)).copied();
        eprintln!(
            "dedicated 3C {tier} dirty-to-apply world ticks: n={n} p50={:?} p95={:?} max={:?} | max pending age={} ticks count/peer={}",
            percentile(50usize), percentile(95), self.applied.last(), self.max_wait, self.max_pending,
        );
    }
}

/// Wave 23B benchmark: 1000 agents + `clients_count` loopback clients (predictors +
/// synthetic inputs) over the real dedicated server. Ignored by default (heavy):
/// `cargo test -p gwe-headless --lib dedicated_1000_agents -- --ignored --nocapture`.
fn bench_dedicated_1000_agents(clients_count: usize, frames: u64) {
    if !real_assets() {
        return;
    }
    let level = "factory";
    let mut options = dedicated_options(level);
    options.sim.agents = 1000;
    options.sim.no_nav = false;
    options.sim.combat = true;
    options.cli.max_clients = Some(clients_count);
    options.demo_item = true;
    let mut server = DedicatedServer::start(&options).expect("start dedicated");
    let budget_kbps = server.settings().send_budget_kbps;
    let addr = server.connect_addr().expect("addr");
    let identity = real_identity(level);
    let client_cfg = PlayerConfig::default();
    let client_focus = ViewFocus::default();
    let admission = Instant::now();
    let mut milestones = vec![[None; 3]; clients_count];
    let mut clients: Vec<NetSession> = (0..clients_count)
        .map(|index| {
            let mut client =
                NetSession::client(&addr, &format!("Bot{index}"), identity.clone())
                    .expect("client");
            client
                .configure_players(
                    REAL_ROOT,
                    level,
                    client_cfg,
                    client_focus,
                    WaterField::default(),
                )
                .expect("predictor");
            client
        })
        .collect();
    let joined = pump_until(
        &mut server,
        &mut clients.iter_mut().collect::<Vec<_>>(),
        |session, clients| {
            for (marks, client) in milestones.iter_mut().zip(clients.iter()) {
                if client.is_connected() {
                    marks[0].get_or_insert_with(|| admission.elapsed().as_micros());
                }
                if client.replicated_tick().raw() != 0 {
                    marks[1].get_or_insert_with(|| admission.elapsed().as_micros());
                }
            }
            session.joined_count() == clients_count
                && clients.iter().all(|client| client.is_connected())
        },
    );
    assert!(joined, "{clients_count} clients must join");
    let join_transport = server.session().transport_stats();
    eprintln!(
        "dedicated 3C admission drops={} of which half-open cap={} retransmits={}",
        join_transport.dropped, server.session().half_open_drops(), join_transport.retransmits,
    );
    let peers: Vec<gwe_net::PeerId> = clients
        .iter()
        .map(|client| client.assigned_peer().expect("peer"))
        .collect();
    let mut players: Vec<_> = (0..clients_count)
        .map(|_| {
            let mut world = flat_world();
            let player = gwe_net_session::player::PlayerSystem::new_shared(
                &mut world,
                client_cfg,
                client_focus,
                gwe_assets_xray::FoliageField::empty(),
                WaterField::default(),
            )
            .expect("player");
            (world, player)
        })
        .collect();
    let peer_before: Vec<_> = peers
        .iter()
        .map(|&peer| server.session().peer_stats(peer))
        .collect();
    let rss_before = process_rss_kb();
    let fixed_dt = 1.0f32 / 60.0;
    let mut ages: [DeliveryAge; 3] = Default::default();
    let start = Instant::now();
    for frame in 0..frames {
        server.tick_once();
        for index in 0..clients_count {
            let before = clients[index].replicated_tick();
            clients[index].poll();
            // Observe actual client progress before its ACK can retire the host history.
            // Tick zero never names a snapshot; repeated polls must not double count it.
            let applied = clients[index].replicated_tick();
            let observed = if applied != before { applied } else { gwe_net::Tick::ZERO };
            let mut pending = [0usize; 3];
            for (since, tier, included) in server.session().host_pending_changes(peers[index], observed) {
                let slot = match tier {
                    InterestTier::Near => 0,
                    InterestTier::FarMoving => 1,
                    InterestTier::FarIdle => 2,
                };
                let age = server.sim().tick.saturating_sub(since.raw());
                if included {
                    ages[slot].applied.push(age);
                } else {
                    pending[slot] += 1;
                    ages[slot].max_wait = ages[slot].max_wait.max(age);
                }
            }
            for (stats, count) in ages.iter_mut().zip(pending) {
                stats.max_pending = stats.max_pending.max(count);
            }
            if clients[index].replicated_tick().raw() != 0 {
                milestones[index][1].get_or_insert_with(|| admission.elapsed().as_micros());
            }
            if server.session().server_players().unwrap().acked_seq(peers[index]) != 0 {
                milestones[index][2].get_or_insert_with(|| admission.elapsed().as_micros());
            }
            let (world, player) = &mut players[index];
            let _ = clients[index].step_local_player(
                &auto_input(frame + index as u64 * 13),
                fixed_dt,
                false,
                player,
                Some(world),
            );
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    eprintln!("dedicated 3C per-client [welcome, first applied snapshot, first input applied by server] us from start: {milestones:?}");
    assert!(milestones.iter().flatten().all(Option::is_some));
    let elapsed = start.elapsed().as_secs_f64();
    for (stats, tier) in ages.iter_mut().zip(["near", "far-moving", "far-idle"]) {
        stats.report(tier);
    }
    let transport = server.session().transport_stats();
    eprintln!(
        "dedicated 3C after admission drops={} retransmits={}",
        transport.dropped.saturating_sub(join_transport.dropped),
        transport.retransmits.saturating_sub(join_transport.retransmits),
    );
    let rss_after = process_rss_kb();
    let mut per_client_kb_s = Vec::with_capacity(clients_count);
    let mut per_client_dropped = Vec::with_capacity(clients_count);
    let mut per_client_coalesced = Vec::with_capacity(clients_count);
    let mut per_client_visible = Vec::with_capacity(clients_count);
    let mut per_client_retrans = Vec::with_capacity(clients_count);
    let mut per_client_rtt = Vec::with_capacity(clients_count);
    for (index, &peer) in peers.iter().enumerate() {
        let after = server.session().peer_stats(peer);
        let (bytes, retrans, rtt) = match (after, peer_before[index]) {
            (Some(after), Some(before)) => (
                after.bytes_sent.saturating_sub(before.bytes_sent),
                after.retransmits.saturating_sub(before.retransmits),
                after.rtt_ms_estimate,
            ),
            _ => (0, 0, 0.0),
        };
        per_client_kb_s.push(bytes as f64 / 1024.0 / elapsed);
        per_client_retrans.push(retrans);
        per_client_rtt.push(rtt);
        let traffic = server.session().host_client_traffic(peer);
        per_client_dropped.push(traffic.map(|t| t.dropped_records).unwrap_or(0));
        per_client_coalesced.push(traffic.map(|t| t.coalesced).unwrap_or(0));
        per_client_visible.push(traffic.map(|t| t.visible_entities).unwrap_or(0));
    }
    let summary = server.finish();
    let tx_kb_s_total = summary.bytes_tx as f64 / 1024.0 / elapsed;
    let avg_client_kb_s = if per_client_kb_s.is_empty() {
        0.0
    } else {
        per_client_kb_s.iter().sum::<f64>() / per_client_kb_s.len() as f64
    };
    let max_client_kb_s = per_client_kb_s
        .iter()
        .copied()
        .fold(0.0f64, f64::max);
    eprintln!("{}", format_summary(&summary, server.settings()));
    eprintln!(
        "dedicated 23B measurement: clients={} frames={} wall={:.1} s | tick avg {:.3} ms p95 {:.3} ms max {:.3} ms | poll avg {:.1} us p95 {:.1} us | players avg {:.1} us/tick | traffic tx {:.1} KB/s total, per-client avg {:.1} KB/s max {:.1} KB/s (budget {} KiB/s) | rx {:.1} KB/s | retransmits {} drops {} | visible/client avg {:.0} | dropped records {} coalesced {} | rtt host {:.1} ms per-client avg {:.1} ms | rss before {:?} KiB after {:?} KiB",
        clients_count,
        frames,
        elapsed,
        summary.tick_avg_ms,
        summary.tick_p95_ms,
        summary.tick_max_ms,
        summary.poll_avg_us,
        summary.poll_p95_us,
        summary.player_avg_tick_us,
        tx_kb_s_total,
        avg_client_kb_s,
        max_client_kb_s,
        budget_kbps,
        summary.bytes_rx as f64 / 1024.0 / elapsed,
        summary.retransmits,
        summary.drops,
        if per_client_visible.is_empty() {
            0.0
        } else {
            per_client_visible.iter().sum::<usize>() as f64 / per_client_visible.len() as f64
        },
        per_client_dropped.iter().sum::<u64>(),
        per_client_coalesced.iter().sum::<u64>(),
        summary.rtt_ms,
        if per_client_rtt.is_empty() {
            0.0
        } else {
            per_client_rtt.iter().sum::<f32>() / per_client_rtt.len() as f32
        },
        rss_before,
        rss_after
    );
    eprintln!(
        "dedicated 23B per-client: KB/s {:?} | retransmits {:?} | visible {:?} | dropped {:?}",
        per_client_kb_s
            .iter()
            .map(|value| (value * 10.0).round() / 10.0)
            .collect::<Vec<_>>(),
        per_client_retrans,
        per_client_visible,
        per_client_dropped
    );
    assert!(summary.joins >= clients_count as u64);
    assert!(summary.tick_avg_ms > 0.0 && summary.tick_p95_ms > 0.0);
    assert!(summary.bytes_tx > 0);
    assert!(summary.snapshots_sent > 0);
    if budget_kbps > 0.0 {
        // A full snapshot is a one-time burst and transport headers add a little on top of
        // the payload budget, so allow 20% + 6 KB/s over the configured budget.
        let limit = f64::from(budget_kbps) * 1.2 + 6.0;
        for (index, kb_s) in per_client_kb_s.iter().enumerate() {
            assert!(
                *kb_s <= limit,
                "client {index} traffic {kb_s:.1} KB/s exceeds budget {budget_kbps} KiB/s (limit {limit:.1})"
            );
        }
    }
}

/// Heavy measurement (23A baseline): 1000 agents + 4 loopback clients.
/// Ignored by default; run with `cargo test -p gwe-headless --lib dedicated_1000_agents -- --ignored --nocapture`.
#[test]
#[ignore = "heavy: 1000 agents + 4 loopback clients (~12 s)"]
fn dedicated_1000_agents_four_clients_cpu_and_traffic() {
    bench_dedicated_1000_agents(4, 600);
}

/// Heavy measurement (23B): 1000 agents + 8 loopback clients.
#[test]
#[ignore = "heavy: 1000 agents + 8 loopback clients (~15 s)"]
fn dedicated_1000_agents_eight_clients_cpu_and_traffic() {
    bench_dedicated_1000_agents(8, 600);
}

/// Heavy measurement (23B): 1000 agents + 16 loopback clients.
#[test]
#[ignore = "heavy: 1000 agents + 16 loopback clients (~20 s)"]
fn dedicated_1000_agents_sixteen_clients_cpu_and_traffic() {
    bench_dedicated_1000_agents(16, 600);
}
