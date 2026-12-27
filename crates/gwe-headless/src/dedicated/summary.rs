use super::config::ServerSettings;

/// Refused mandatory `--save` at shutdown (plan 66 §8 C6): the slot was requested but
/// `save::save_save` returned an error. The previous slot file is left untouched and the
/// process must exit non-zero; the final summary line is still logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveFailure {
    /// Requested slot name (`<slot>.gwesave`).
    pub slot: String,
    /// Error reported by the save writer.
    pub error: String,
}

/// Final counters of a dedicated run (`finish` / CLI summary).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DedicatedSummary {
    /// Server ticks executed.
    pub ticks: u64,
    /// Plan 100A/S3: tick attempts blocked after stopping/finish (the world stays unchanged).
    pub blocked_ticks: u64,
    /// Plan 100A/S2a: periodic checkpoints written while running.
    pub checkpoints_written: u64,
    /// Plan 100A/S2a: failed periodic checkpoint attempts.
    pub checkpoint_failures: u64,
    /// `WorldSim` tick counter at shutdown.
    pub sim_tick: u64,
    /// Simulated agents.
    pub agents: usize,
    /// Accepted client joins since start.
    pub joins: u64,
    /// Client leaves since start.
    pub leaves: u64,
    /// Rejected handshakes since start.
    pub rejects: u64,
    /// Clients still joined at shutdown.
    pub clients: usize,
    /// Intents received (accepted + rejected).
    pub intents_received: u64,
    /// Intents accepted.
    pub intents_accepted: u64,
    /// Intents rejected.
    pub intents_rejected: u64,
    /// Accepted intents by kind: `(fire, reload, interact, use, pickup)`.
    pub intents_by_kind: [u64; 5],
    /// Damage applied by accepted shots.
    pub damage: f32,
    /// NPC kills by accepted shots.
    pub kills: u64,
    /// Gameplay events broadcast (batched).
    pub events_sent: u64,
    /// `GameEvents` packets sent.
    pub event_packets: u64,
    /// Replication snapshots sent (full + delta).
    pub snapshots_sent: u64,
    /// Full snapshots sent.
    pub full_snapshots: u64,
    /// Snapshots sent broken down per client: `(full, delta, changed objects)`.
    pub replication_spawns: u64,
    /// Spawn records sent.
    pub replication_despawns: u64,
    /// Server player simulation ticks.
    pub player_ticks: u64,
    /// Server player ticks simulated on the connected peers (average µs per tick).
    pub player_avg_tick_us: f64,
    /// RPC calls dispatched into the dedicated Lua bridge (host side).
    pub lua_rpcs: u64,
    /// Named events dispatched into the dedicated Lua bridge (host side).
    pub lua_events: u64,
    /// Server tick wall time: average / p95 / max (ms).
    pub tick_avg_ms: f64,
    pub tick_p95_ms: f64,
    pub tick_max_ms: f64,
    /// `NetSession::poll` wall time: average / p95 (µs).
    pub poll_avg_us: f64,
    pub poll_p95_us: f64,
    /// UDP transport counters.
    pub packets_tx: u64,
    pub packets_rx: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub retransmits: u64,
    pub drops: u64,
    /// Transport RTT estimate at shutdown (ms, `0.0` without samples).
    pub rtt_ms: f32,
    /// Wave 23B: replication records deferred by the per-client budget.
    pub replication_dropped: u64,
    /// Wave 23B: identical unacknowledged deltas coalesced.
    pub replication_coalesced: u64,
    /// Wave 23B: far entity records skipped by the cadence divisors.
    pub replication_rate_skipped: u64,
    /// Wave 23B: far position-only changes skipped below the epsilon.
    pub replication_epsilon_skipped: u64,
    /// Wave 23C: reconnect grace window in seconds (`[server] reconnect_grace_s`).
    pub reconnect_grace_s: u32,
    /// Wave 23C: successful client session resumes.
    pub reconnect_resumed: u64,
    /// Wave 23C: held sessions finalized after the grace window expired.
    pub reconnect_expired: u64,
    /// Wave 23C: LAN beacon enabled (`[server] lan_beacon`).
    pub lan_beacon: bool,
    /// Wave 23C: LAN beacon / discovery port.
    pub lan_port: u16,
    /// Wave 23C: LAN beacon datagrams sent (broadcast + loopback).
    pub beacon_packets: u64,
    /// Wave 23C: LAN beacon payload bytes sent.
    pub beacon_bytes: u64,
    /// Wall-clock duration of the run (seconds).
    pub elapsed_s: f64,
    /// Wave 44E: server save written at shutdown (`--save <slot>`).
    pub save: Option<super::save::SaveWriteInfo>,
    /// Plan 66 §8 C6: mandatory `--save` refused at shutdown (with reason). Three distinct
    /// states: `save == None && save_failure == None` = save not requested; `save == Some`
    /// = written; `save_failure == Some` = requested but refused.
    pub save_failure: Option<SaveFailure>,
}

pub(super) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

/// Formats the final `dedicated: summary` line (also used by tests/reports).
pub fn format_summary(summary: &DedicatedSummary, settings: &ServerSettings) -> String {
    let elapsed = summary.elapsed_s.max(1e-3);
    let tx_kb_s = summary.bytes_tx as f64 / 1024.0 / elapsed;
    let rx_kb_s = summary.bytes_rx as f64 / 1024.0 / elapsed;
    let save_part = match (&summary.save, &summary.save_failure) {
        (Some(info), _) => format!(
            " | save slot='{}' bytes={} sections={} tick={} players={} items={} encode={:.2} ms write={:.2} ms",
            info.slot,
            info.bytes,
            info.sections.len(),
            info.tick,
            info.players,
            info.items,
            info.encode_ms,
            info.write_ms
        ),
        (None, Some(failure)) => format!(
            " | save failed slot='{}': {}",
            failure.slot, failure.error
        ),
        (None, None) => String::new(),
    };
    format!(
        "dedicated: summary ticks={} blocked={} sim_tick={} agents={} elapsed={:.2}s | peers joins={} leaves={} rejects={} clients_at_stop={} (max {}) | intents recv={} accepted={} rejected={} [fire={} reload={} interact={} use={} pickup={}] dmg={:.1} kills={} | events tx={} in {} packet(s) | replication snapshots={} full={} spawns={} despawns={} dropped={} coalesced={} rate_skipped={} eps_skipped={} | players ticks={} avg={:.1} us/tick | lua rpc={} events={} | reconnect grace={}s resumed={} expired={} | checkpoints={} failed={} | lan_beacon {} port={} beacon_tx={} B({}) | tick avg={:.3} ms p95={:.3} ms max={:.3} ms | poll avg={:.1} us p95={:.1} us | udp tx={} pkt / {} B ({:.1} KB/s) rx={} pkt / {} B ({:.1} KB/s) retransmits={} drops={} rtt={:.1} ms | name='{}' level='{}' port={}{}",
        summary.ticks,
        summary.blocked_ticks,
        summary.sim_tick,
        summary.agents,
        elapsed,
        summary.joins,
        summary.leaves,
        summary.rejects,
        summary.clients,
        settings.max_clients,
        summary.intents_received,
        summary.intents_accepted,
        summary.intents_rejected,
        summary.intents_by_kind[0],
        summary.intents_by_kind[1],
        summary.intents_by_kind[2],
        summary.intents_by_kind[3],
        summary.intents_by_kind[4],
        summary.damage,
        summary.kills,
        summary.events_sent,
        summary.event_packets,
        summary.snapshots_sent,
        summary.full_snapshots,
        summary.replication_spawns,
        summary.replication_despawns,
        summary.replication_dropped,
        summary.replication_coalesced,
        summary.replication_rate_skipped,
        summary.replication_epsilon_skipped,
        summary.player_ticks,
        summary.player_avg_tick_us,
        summary.lua_rpcs,
        summary.lua_events,
        summary.reconnect_grace_s,
        summary.reconnect_resumed,
        summary.reconnect_expired,
        summary.checkpoints_written,
        summary.checkpoint_failures,
        if summary.lan_beacon { "on" } else { "off" },
        summary.lan_port,
        summary.beacon_bytes,
        summary.beacon_packets,
        summary.tick_avg_ms,
        summary.tick_p95_ms,
        summary.tick_max_ms,
        summary.poll_avg_us,
        summary.poll_p95_us,
        summary.packets_tx,
        summary.bytes_tx,
        tx_kb_s,
        summary.packets_rx,
        summary.bytes_rx,
        rx_kb_s,
        summary.retransmits,
        summary.drops,
        summary.rtt_ms,
        settings.name,
        settings.level,
        settings.port,
        save_part
    )
}
