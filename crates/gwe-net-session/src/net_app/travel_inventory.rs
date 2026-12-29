//! Same-host transfer of authoritative inventory. Both servers must share
//! a private campaign directory. Only a random single-use receipt travels
//! through the client. Never import client-supplied items or trust a name.
use super::*;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) type Ticket = [u8; 32];
type Entries = Vec<(String, u32)>;

pub(super) struct Outgoing {
    token: u64,
    path: PathBuf,
    since: Instant,
    seq: u64,
}

fn directory() -> Option<PathBuf> {
    std::env::var_os("GWE_TRAVEL_INVENTORY_DIR").map(PathBuf::from)
}

fn path(root: &Path, level: &str, ticket: Ticket) -> Result<PathBuf, String> {
    if !valid(level) || !root.is_absolute() {
        return Err("invalid inventory transfer configuration".into());
    }
    let id: String = ticket.iter().map(|b| format!("{b:02x}")).collect();
    Ok(root.join(format!("{level}-{id}.pending")))
}

fn publish(root: &Path, level: &str, ticket: Ticket, entries: &Entries) -> Result<PathBuf, String> {
    use std::io::Write;
    let data = server_save::encode_items_section(&server_save::SavedItems {
        items: vec![],
        inventories: vec![(PeerId::new(1), entries.clone())],
    })?;
    let file = path(root, level, ticket)?;
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut stream = fs::File::create_new(&file).map_err(|e| e.to_string())?;
    if let Err(e) = stream.write_all(&data).and_then(|_| stream.sync_data()) {
        drop(stream);
        let _ = fs::remove_file(&file);
        return Err(e.to_string());
    }
    Ok(file)
}

fn redeem(file: &Path, peer: PeerId, mut entries: Entries) -> Result<Entries, String> {
    let bytes = fs::read(file).map_err(|e| e.to_string())?;
    let mut saved = server_save::decode_items_section(&bytes)?;
    if !saved.items.is_empty() || saved.inventories.len() != 1 {
        return Err("invalid inventory envelope".into());
    }
    for (name, count) in saved.inventories.pop().unwrap().1 {
        if let Some((_, n)) = entries.iter_mut().find(|(k, _)| *k == name) {
            *n = n.checked_add(count).ok_or("inventory overflow")?;
        } else {
            entries.push((name, count))
        }
    }
    saved.inventories.push((peer, entries));
    server_save::validate_items(&saved)?;
    // Exactly one contender (destination or source rollback) wins the unlink.
    fs::remove_file(file).map_err(|e| e.to_string())?;
    Ok(saved.inventories.pop().unwrap().1)
}

impl NetSession {
    pub(super) fn export_inventory(
        &mut self,
        peer: PeerId,
        level: &str,
    ) -> Result<Option<Ticket>, String> {
        let Some(root) = directory() else {
            return Ok(None);
        };
        let token = self
            .peer_session_token(peer)
            .ok_or("travel requires session token")?;
        // A quick round trip can resume the same session before the timeout.
        // Check for a consumed ticket only on departure, never on every tick.
        self.travel.exports.retain(|e| {
            e.token != token || e.path.try_exists().unwrap_or(true)
        });
        if self.travel.exports.iter().any(|e| e.token == token) {
            return Err("inventory transfer pending".into());
        }
        let mut ticket = [0; 32];
        getrandom::fill(&mut ticket).map_err(|e| e.to_string())?;
        let items = self.wave22c.authority.items_mut();
        let entries = items.peer_inventory(peer).to_vec();
        let path = publish(&root, level, ticket, &entries)?;
        items.remove_peer(peer);
        self.travel.exports.push(Outgoing {
            token,
            path,
            since: Instant::now(),
            seq: self.travel.serial,
        });
        Ok(Some(ticket))
    }
    pub(super) fn import_inventory(&mut self, peer: PeerId, ticket: Ticket) -> Result<(), String> {
        let root = directory().ok_or("inventory transfer disabled")?;
        let file = path(&root, &self.identity.name, ticket)?;
        let items = self.wave22c.authority.items_mut();
        let entries = redeem(&file, peer, items.peer_inventory(peer).to_vec())?;
        log::info!(
            "transfer inventory received peer={} sections={}",
            peer.raw(),
            entries.len()
        );
        items.install_inventory(peer, entries);
        Ok(())
    }
    pub(super) fn settle_exports(&mut self, abort: Option<(u64, PeerId)>) {
        if self.travel.exports.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.travel.exports.len() {
            let e = &self.travel.exports[i];
            if !abort.is_some_and(|(seq, peer)| {
                seq == e.seq && self.peer_session_token(peer) == Some(e.token)
            }) && e.since.elapsed() < Duration::from_secs(65)
            {
                i += 1;
                continue;
            }
            let peer = self
                .clients
                .iter()
                .find(|c| self.peer_session_token(c.peer) == Some(e.token))
                .map(|c| c.peer)
                .or_else(|| {
                    self.reconnect
                        .grace_entries
                        .iter()
                        .find(|g| g.token == e.token)
                        .map(|g| g.peer)
                });
            if let Some(peer) = peer {
                let items = self.wave22c.authority.items_mut();
                if let Ok(entries) = redeem(&e.path, peer, items.peer_inventory(peer).to_vec()) {
                    items.install_inventory(peer, entries);
                    log::info!("travel inventory returned peer={}", peer.raw());
                }
            }
            self.travel.exports.swap_remove(i);
        }
    }
}

#[test]
fn travel_receipt_single_use_and_level_bound() {
    let mut id = [0; 32];
    getrandom::fill(&mut id).unwrap();
    let dir = std::env::temp_dir();
    let file = publish(&dir, "l02", id, &vec![("bread".into(), 2)]).unwrap();
    let peer = PeerId::new(7);
    assert!(redeem(&path(&dir, "l01", id).unwrap(), peer, vec![]).is_err());
    assert_eq!(
        redeem(&file, peer, vec![("bread".into(), 1)]).unwrap(),
        vec![("bread".into(), 3)]
    );
    assert!(redeem(&file, peer, vec![]).is_err());
}

#[test]
fn travel_inventory_roundtrip_and_refusal_preserve_counts() {
    let dir = std::env::temp_dir();
    let mut id = [0; 32];
    getrandom::fill(&mut id).unwrap();
    let original = vec![("bread".into(), 2), ("water".into(), 1)];
    let outbound = publish(&dir, "garbage", id, &original).unwrap();
    let a = PeerId::new(1);
    let b = PeerId::new(9);
    assert!(redeem(&outbound, b, vec![("bread".into(), u32::MAX)]).is_err());
    let restored = redeem(&outbound, a, vec![]).unwrap();
    assert_eq!(restored, original);
    let next = publish(&dir, "garbage", id, &restored).unwrap();
    let arrived = redeem(&next, b, vec![]).unwrap();
    let back = publish(&dir, "escape", id, &arrived).unwrap();
    assert_eq!(redeem(&back, a, vec![]).unwrap(), original);
    assert!(redeem(&back, a, vec![]).is_err());
}
