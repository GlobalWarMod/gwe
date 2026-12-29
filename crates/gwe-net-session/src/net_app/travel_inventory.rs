//! Same-host transfer of authoritative inventory. Both servers must share
//! a private campaign directory. Only a random single-use receipt travels
//! through the client. Never import client-supplied items or trust a name.
use super::*;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) type Ticket = [u8; 32];
type Entries = Vec<(String, u32)>;

pub(super) struct Outgoing {
    ticket: Ticket,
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
    let temp = file.with_extension("writing");
    let mut stream = fs::File::create_new(&temp).map_err(|e| e.to_string())?;
    if let Err(e) = stream.write_all(&data).and_then(|_| stream.sync_data()) {
        drop(stream);
        let _ = fs::remove_file(&temp);
        return Err(e.to_string());
    }
    drop(stream);
    fs::rename(temp, &file).map_err(|e| e.to_string())?;
    Ok(file)
}

fn redeem(file: &Path, peer: PeerId, entries: Entries) -> Result<Entries, String> {
    let result = merge_entries(file, peer, entries)?;
    fs::remove_file(file).map_err(|e| e.to_string())?;
    Ok(result)
}
fn merge_entries(file: &Path, peer: PeerId, mut entries: Entries) -> Result<Entries, String> {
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
        let seen = &mut self.travel.receipts;
        self.travel.exports.retain(|e| {
            if e.token == token && e.path.with_extension("committed").exists() {
                seen.insert(e.ticket);
                return false;
            }
            e.token != token || e.path.try_exists().unwrap_or(true)
        });
        if self.travel.exports.iter().any(|e| e.token == token) {
            return Err("inventory transfer pending".into());
        }
        let mut ticket = [0; 32];
        getrandom::fill(&mut ticket).map_err(|e| e.to_string())?;
        let items = self.wave22c.authority.items_mut();
        let entries = items.peer_inventory(peer).to_vec();
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        durable(
            &path(&root, level, ticket)?.with_extension("sender"),
            &[&token.to_le_bytes()[..], self.identity.name.as_bytes()].concat(),
        )?;
        let path = publish(&root, level, ticket, &entries)?;
        items.remove_peer(peer);
        self.travel.exports.push(Outgoing {
            ticket,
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
        let entries = merge_entries(&file, peer, items.peer_inventory(peer).to_vec())?;
        let token = self
            .peer_session_token(peer)
            .ok_or("missing recipient token")?;
        commit(&file, token)?;
        self.travel.receipts.insert(ticket);
        let items = self.wave22c.authority.items_mut();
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
            if e.path.with_extension("committed").exists() {
                self.travel.receipts.insert(e.ticket);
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

// The pending file is the exclusive ownership latch. Only a successful
// rename commits the transaction. The saved cursor tracks committed receipts
// already reflected in that particular snapshot, including after slot rollback.
fn durable(file: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut f = fs::File::create_new(file).map_err(|e| e.to_string())?;
    f.write_all(bytes)
        .and_then(|_| f.sync_data())
        .map_err(|e| e.to_string())
}
fn commit(file: &Path, token: u64) -> Result<(), String> {
    durable(&file.with_extension("recipient"), &token.to_le_bytes())?;
    fs::rename(file, file.with_extension("committed")).map_err(|e| e.to_string())
}
fn recover(
    root: &Path,
    level: &str,
    peers: &[(u64, PeerId)],
    items: &mut server_save::SavedItems,
    seen: &mut std::collections::BTreeSet<Ticket>,
) -> Result<(), String> {
    let mut balances = std::collections::BTreeMap::<(PeerId, String), i64>::new();
    if !root.is_absolute() {
        return Err("invalid inventory directory".into());
    }
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    items.inventories.sort_by_key(|row| row.0);
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let file = entry.map_err(|e| e.to_string())?.path();
        if file.extension().and_then(|v| v.to_str()) != Some("sender") {
            continue;
        }
        let stem = file
            .file_stem()
            .and_then(|v| v.to_str())
            .ok_or("invalid inventory journal")?;
        let (dest, hex) = stem.rsplit_once('-').ok_or("invalid transfer key")?;
        if hex.len() != 64 || !hex.is_ascii() {
            return Err("invalid receipt".into());
        }
        let mut ticket = [0; 32];
        for (i, b) in ticket.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|_| "invalid ticket")?;
        }
        if seen.contains(&ticket) {
            continue;
        }
        let done = file.with_extension("committed");
        let pending = file.with_extension("pending");
        if !done.try_exists().map_err(|e| e.to_string())?
            && !pending.try_exists().map_err(|e| e.to_string())?
            && !done.try_exists().map_err(|e| e.to_string())?
        {
            continue;
        }
        let sender = fs::read(&file).map_err(|e| e.to_string())?;
        if sender.len() < 9 {
            return Err("invalid sender".into());
        }
        let outgoing = &sender[8..] == level.as_bytes();
        if !outgoing && dest != level {
            continue;
        }
        // On source restart, cancel an unclaimed offer. If the receiver
        // raced us, its rename wins and we replay the committed debit.
        if outgoing {
            match fs::remove_file(&pending) {
                Ok(()) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.to_string()),
            }
        }
        if !done.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        let token = if outgoing {
            u64::from_le_bytes(sender[..8].try_into().unwrap())
        } else {
            u64::from_le_bytes(
                fs::read(file.with_extension("recipient"))
                    .map_err(|e| e.to_string())?
                    .try_into()
                    .map_err(|_| "invalid recipient")?,
            )
        };
        let Some(&(_, peer)) = peers.iter().find(|(t, _)| *t == token) else {
            continue;
        };
        let saved = server_save::decode_items_section(&fs::read(done).map_err(|e| e.to_string())?)?;
        if saved.inventories.len() != 1 || !saved.items.is_empty() {
            return Err("invalid committed inventory".into());
        }
        for (key, n) in &saved.inventories[0].1 {
            *balances.entry((peer, key.clone())).or_default() += if outgoing {
                -i64::from(*n)
            } else {
                i64::from(*n)
            };
        }
        seen.insert(ticket);
    }
    for ((peer, key), delta) in balances {
        if delta == 0 {
            continue;
        }
        let index = items
            .inventories
            .binary_search_by_key(&peer, |x| x.0)
            .unwrap_or_else(|i| {
                items.inventories.insert(i, (peer, vec![]));
                i
            });
        let rows = &mut items.inventories[index].1;
        let old = rows.iter().find(|r| r.0 == key).map_or(0, |r| r.1);
        let new =
            u32::try_from(i64::from(old) + delta).map_err(|_| "inventory checkpoint conflict")?;
        rows.retain(|r| r.0 != key);
        if new > 0 {
            rows.push((key, new))
        }
    }
    server_save::validate_items(items)
}

impl NetSession {
    /// Capture the replay boundary in the same file as the authoritative inventory.
    pub fn inventory_cursor(&self) -> Result<Option<Vec<u8>>, String> {
        if directory().is_none() {
            return Ok(None);
        }
        let mut seen = self.travel.receipts.clone();
        for e in &self.travel.exports {
            if !e
                .path
                .with_extension("committed")
                .try_exists()
                .map_err(|e| e.to_string())?
            {
                return Err("unsettled inventory transfer, retry checkpoint".into());
            }
            seen.insert(e.ticket);
        }
        Ok(Some(seen.into_iter().flatten().collect()))
    }
    /// Reconcile committed transfers before publishing the decoded checkpoint.
    pub fn restore_inventory_cursor(
        &mut self,
        cursor: Option<&[u8]>,
        decoded: &mut server_save::DecodedServerSections,
    ) -> Result<(), String> {
        let Some(root) = directory() else {
            if cursor.is_some() {
                return Err("missing GWE_TRAVEL_INVENTORY_DIR".into());
            }
            return Ok(());
        };
        let bytes = cursor.unwrap_or_default();
        if bytes.len() % 32 != 0 {
            return Err("invalid inventory cursor".into());
        }
        let mut seen = bytes
            .chunks_exact(32)
            .map(|c| Ticket::try_from(c).unwrap())
            .collect();
        let peers: Vec<_> = decoded
            .session
            .grace
            .iter()
            .map(|g| (g.token, g.peer))
            .collect();
        recover(
            &root,
            &self.identity.name,
            &peers,
            &mut decoded.items,
            &mut seen,
        )?;
        self.travel.receipts = seen;
        Ok(())
    }
}
#[test]
fn travel_inventory_crash_replay() {
    let mut id = [0; 32];
    getrandom::fill(&mut id).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "gwe-recovery-{:x}",
        u64::from_le_bytes(id[..8].try_into().unwrap())
    ));
    let peer = PeerId::new(1);
    let entries = vec![("bread".into(), 2)];
    let file = publish(&dir, "b", id, &entries).unwrap();
    durable(
        &file.with_extension("sender"),
        &[&1u64.to_le_bytes()[..], b"a"].concat(),
    )
    .unwrap();
    // Before redemption the persisted source still owns its inventory.
    let mut stale = id;
    stale[0] ^= 1;
    let pending = publish(&dir, "b", stale, &entries).unwrap();
    durable(
        &pending.with_extension("sender"),
        &[&1u64.to_le_bytes()[..], b"a"].concat(),
    )
    .unwrap();
    commit(&file, 2).unwrap();
    let mut source = server_save::SavedItems {
        items: vec![],
        inventories: vec![(peer, entries.clone())],
    };
    let mut dest = server_save::SavedItems::default();
    let mut cursor = Default::default();
    recover(
        &dir,
        "a",
        &[(1, peer)],
        &mut source,
        &mut Default::default(),
    )
    .unwrap();
    assert!(!pending.exists());
    assert!(redeem(&pending, peer, vec![]).is_err());
    fs::remove_file(pending.with_extension("sender")).unwrap();
    assert!(source.inventories[0].1.is_empty());
    for _ in 0..2 {
        recover(&dir, "b", &[(2, peer)], &mut dest, &mut cursor).unwrap();
    }
    assert_eq!(dest.inventories[0].1, entries);
    for ext in ["sender", "recipient", "committed"] {
        fs::remove_file(file.with_extension(ext)).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}
