//! Wave 23C: `gwe-headless --lan-discover` probe mode.
//!
//! Binds the LAN discovery port and prints every `GWE1` beacon found within the timeout
//! (used to verify a dedicated server's LAN beacon from the CLI without the windowed app).

use std::time::{Duration, Instant};

use gwe_net_session::net_app::discovery::{self, LanDiscovery, DEFAULT_TTL_MS};

/// Runs the LAN discovery probe for `timeout_ms` on `lan_port` and prints the results.
/// Returns the number of discovered servers.
pub fn run_lan_discover(lan_port: u16, timeout_ms: u64) -> Result<usize, String> {
    let timeout_ms = timeout_ms.max(50);
    let started = Instant::now();
    let mut discovery = LanDiscovery::bind(lan_port)?;
    discovery.set_ttl_ms(DEFAULT_TTL_MS.max(timeout_ms));
    println!(
        "lan-discover: listening on 0.0.0.0:{lan_port} for {timeout_ms} ms (expected protocol v{})",
        gwe_net::PROTOCOL_VERSION
    );
    let mut last_count: usize;
    let mut announced = std::collections::HashSet::new();
    loop {
        let now_ms = started.elapsed().as_millis() as u64;
        discovery.poll(now_ms);
        let servers = discovery.servers(now_ms);
        last_count = servers.len();
        for server in &servers {
            let key = (server.addr, server.beacon.instance);
            if announced.insert(key) {
                println!(
                    "lan-discover: server '{}' at {} level '{}' players {}/{} protocol {} hash {:#018x} instance {:#018x} (age {} ms)",
                    server.beacon.name,
                    server.addr,
                    server.beacon.level,
                    server.beacon.players,
                    server.beacon.max_clients,
                    server.beacon.protocol,
                    server.beacon.level_hash,
                    server.beacon.instance,
                    server.age_ms(now_ms)
                );
            }
        }
        if started.elapsed() >= Duration::from_millis(timeout_ms) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats = discovery.stats();
    println!(
        "lan-discover: {} server(s) found in {} ms | packets {} valid {} invalid {} ignored_protocol {} rate_limited {} deduped {} expired {} overflow {}",
        last_count,
        started.elapsed().as_millis(),
        stats.packets,
        stats.valid,
        stats.invalid,
        stats.ignored_protocol,
        stats.rate_limited,
        stats.deduped,
        stats.expired,
        stats.overflow
    );
    let _ = discovery::MAX_SERVERS;
    Ok(last_count)
}
