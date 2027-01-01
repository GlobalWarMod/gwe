//! Reliable point-to-point snapshots. A client submits an action, never a
//! player ID, position, item, price or journal.
use super::*;

const TAKEN: &str = "gwe_order_taken_v1";
const PART: &str = "gwe_order_part_v1";
const NEXT: &str = "gwe_order_next_v1";
const CHUNK: usize = 16 * 1024;
const MAX_VIEW: usize = gwe_lua_api::SharedDialogs::MAX_ORDER_VIEW_BYTES;

pub(super) struct Transfer {
    bytes: Vec<u8>,
    offset: usize,
}

const REQUEST: &str = "gwe_order_req_v1";
const VIEW: &str = "gwe_order_view_v1";

impl NetSession {
    pub(super) fn prepare_order_books(&mut self, root: &str, level: &str) {
        self.order_root = root.to_owned();
        self.order_template =
            gwe_lua_api::SharedDialogs::from_root(root, gwe_lua_api::SharedInventory::empty());
        if std::path::Path::new(root)
            .join("gamedata/configs/gameplay/dialogs_gwe_dynamic.xml")
            .is_file()
        {
            self.order_template.warm_order_catalog(level);
        }
    }

    pub(super) fn discard_orders(&mut self, peer: PeerId) {
        self.order_parts.remove(&peer);
        if self.order_books.remove(&peer).is_some() {
            self.escort_changes.push((peer, None));
        }
        self.order_revisions.remove(&peer);
        self.order_inventories.remove(&peer);
        self.order_requests.retain(|(p, ..)| *p != peer);
    }

    pub(super) fn move_orders(&mut self, old: PeerId, new: PeerId) {
        if old == new {
            return;
        }
        self.discard_orders(new);
        if let Some(book) = self.order_books.remove(&old) {
            self.escort_changes.push((old, Some(new)));
            self.order_books.insert(new, book);
        }
        if let Some(inv) = self.order_inventories.remove(&old) {
            self.order_inventories.insert(new, inv);
        }
        if let Some(rev) = self.order_revisions.remove(&old) {
            self.order_revisions.insert(new, rev);
        }
    }

    fn enqueue_order(
        &mut self,
        peer: PeerId,
        revision: u32,
        action: u8,
        spawn: Option<u32>,
    ) -> bool {
        if !matches!((action, spawn), (0..=4 | 10..=12 | 14 | 15,None) | (13,Some(_)))
            || self.order_requests.len() >= 256
            || self
                .order_requests
                .iter()
                .filter(|(p, ..)| *p == peer)
                .count()
                >= 4
        {
            return false;
        }
        self.order_requests
            .push_back((peer, revision, action, spawn));
        true
    }

    /// Select a displayed reply (0–4), talk (10), collect (11), or refresh (12).
    pub fn request_order(&mut self, action: u8) -> bool {
        self.send_order_action(action, None)
    }

    pub fn request_campaign_pickup(&mut self, spawn: u32) -> bool {
        self.send_order_action(13, Some(spawn))
    }
    pub fn take_campaign_pickup(&mut self) -> Option<u32> {
        self.order_pickups.pop_front()
    }

    pub(super) fn campaign_taken(&mut self, spawn: u32) {
        if self.order_pickups.len() < 4096 {
            self.order_pickups.push_back(spawn);
        }
        let msg = NetMessage::Rpc(RpcCall {
            name: TAKEN.into(),
            args: spawn.to_le_bytes().to_vec(),
        });
        for peer in self.joined_peers() {
            if let Err(e) = self.send(peer, Channel::ReliableOrdered, &msg) {
                log::warn!("campaign pickup: {e}");
            }
        }
    }

    fn send_order_action(&mut self, action: u8, spawn: Option<u32>) -> bool {
        if self.closed || self.travel_target().is_some() {
            return false;
        }
        if self.role == NetRole::Host {
            return self.enqueue_order(PeerId::SERVER, self.order_revision, action, spawn);
        }
        if !self.is_connected() {
            return false;
        }
        let mut args = self.order_revision.to_le_bytes().to_vec();
        args.push(action);
        if let Some(id) = spawn {
            args.extend(id.to_le_bytes());
        }
        let msg = NetMessage::Rpc(RpcCall {
            name: REQUEST.into(),
            args,
        });
        self.send(PeerId::SERVER, Channel::ReliableOrdered, &msg)
            .is_ok()
    }

    pub(super) fn handle_order_rpc(&mut self, sender: PeerId, call: &RpcCall) -> bool {
        match call.name.as_str() {
            TAKEN => {
                if self.role == NetRole::Client
                    && sender == PeerId::SERVER
                    && call.args.len() == 4
                    && self.order_pickups.len() < 4096
                {
                    self.order_pickups
                        .push_back(u32::from_le_bytes(call.args[..].try_into().unwrap()));
                }
            }
            REQUEST => {
                if self.role == NetRole::Host
                    && self.travel_target().is_none()
                    && matches!(call.args.len(), 5 | 9)
                {
                    let revision = u32::from_le_bytes(call.args[..4].try_into().unwrap());
                    let spawn = call.args[5..].try_into().ok().map(u32::from_le_bytes);
                    self.enqueue_order(sender, revision, call.args[4], spawn);
                }
            }
            NEXT => {
                if self.role == NetRole::Host && call.args.len() == 8 {
                    if self.order_parts.get(&sender).is_some_and(|t| {
                        t.bytes[..4] == call.args[..4]
                            && (t.offset as u32).to_le_bytes() == call.args[4..]
                    }) {
                        self.send_order_part(sender);
                    }
                }
            }
            PART => {
                if self.role == NetRole::Client && sender == PeerId::SERVER && self.is_connected() {
                    self.accept_order_part(&call.args);
                }
            }
            VIEW => {
                if self.role == NetRole::Client
                    && sender == PeerId::SERVER
                    && self.is_connected()
                    && (6..=32768).contains(&call.args.len())
                    && matches!(call.args[4], 0 | 1 | 14 | 15)
                    && call.args[5] <= 1
                {
                    self.order_partial.clear();
                    self.order_inbox = Some(call.args.clone());
                }
            }
            _ => return false,
        }
        true
    }

    // Pace snapshots by acknowledgements so a large bag cannot fill the reliable
    // window. Only one revision per peer can be in flight.
    fn send_order_part(&mut self, peer: PeerId) {
        let Some(t) = self.order_parts.get_mut(&peer) else {
            return;
        };
        let end = (t.offset + CHUNK).min(t.bytes.len());
        let mut args = Vec::with_capacity(12 + end - t.offset);
        args.extend_from_slice(&t.bytes[..4]);
        args.extend((t.offset as u32).to_le_bytes());
        args.extend((t.bytes.len() as u32).to_le_bytes());
        args.extend_from_slice(&t.bytes[t.offset..end]);
        t.offset = end;
        let done = end == t.bytes.len();
        let msg = NetMessage::Rpc(RpcCall {
            name: PART.into(),
            args,
        });
        if let Err(e) = self.send(peer, Channel::ReliableOrdered, &msg) {
            log::warn!("order part failed: {e}");
            self.order_parts.remove(&peer);
        } else if done {
            self.order_parts.remove(&peer);
        }
    }

    fn accept_order_part(&mut self, args: &[u8]) {
        if !(13..=12 + CHUNK).contains(&args.len()) {
            return;
        }
        let offset = u32::from_le_bytes(args[4..8].try_into().unwrap()) as usize;
        let total = u32::from_le_bytes(args[8..12].try_into().unwrap()) as usize;
        if !(CHUNK + 1..=MAX_VIEW + 6).contains(&total)
            || offset >= total
            || args.len() - 12 != CHUNK.min(total - offset)
        {
            return;
        }
        if offset == 0 {
            if args[12..16] != args[..4] || !matches!(args[16], 0 | 1 | 14 | 15) || args[17] > 1 {
                return;
            }
            self.order_partial.clear();
            self.order_total = total;
        } else if self.order_total != total
            || self.order_partial.len() != offset
            || self.order_partial.get(..4) != Some(&args[..4])
        {
            return;
        }
        self.order_partial.extend_from_slice(&args[12..]);
        if self.order_partial.len() == total {
            self.order_inbox = Some(std::mem::take(&mut self.order_partial));
        } else {
            let mut ack = args[..4].to_vec();
            ack.extend((self.order_partial.len() as u32).to_le_bytes());
            let msg = NetMessage::Rpc(RpcCall {
                name: NEXT.into(),
                args: ack,
            });
            if let Err(e) = self.send(PeerId::SERVER, Channel::ReliableOrdered, &msg) {
                log::warn!("order continuation failed: {e}");
            }
        }
    }

    pub(super) fn send_order_view(&mut self, peer: PeerId, open: bool, success: bool) {
        self.send_order_offer(peer, open, success, 0)
    }

    pub(super) fn send_order_offer(&mut self, peer: PeerId, open: bool, success: bool, offer: u8) {
        let rev = self.order_revisions.get(&peer).copied().unwrap_or_default();
        let mut args = rev.to_le_bytes().to_vec();
        args.extend([offer.max(open as u8), success as u8]);
        if let Some(book) = self.order_books.get(&peer) {
            match book.encode_order_view() {
                Ok(data) if data.len() <= MAX_VIEW => args.extend(data),
                _ => {
                    log::warn!("order snapshot rejected for peer {}", peer.raw());
                    return;
                }
            }
        }
        if peer == PeerId::SERVER {
            self.order_inbox = Some(args);
        } else if self.clients.iter().any(|c| c.peer == peer) {
            self.order_parts.remove(&peer);
            if args.len() > CHUNK {
                self.order_parts.insert(
                    peer,
                    Transfer {
                        bytes: args,
                        offset: 0,
                    },
                );
                self.send_order_part(peer);
                return;
            }
            let msg = NetMessage::Rpc(RpcCall {
                name: VIEW.into(),
                args,
            });
            if let Err(e) = self.send(peer, Channel::ReliableOrdered, &msg) {
                log::warn!("order snapshot failed: {e}");
            }
        }
    }

    /// Install the newest authoritative view before opening the dialogue.
    pub fn receive_order(&mut self, dialogs: &gwe_lua_api::SharedDialogs) -> Option<(bool, bool)> {
        self.receive_order_with_offer(dialogs)
            .map(|(open, ok, _)| (open, ok))
    }

    /// Open flag, action result and authoritative companion action.
    pub fn receive_order_with_offer(
        &mut self,
        dialogs: &gwe_lua_api::SharedDialogs,
    ) -> Option<(bool, bool, u8)> {
        let bytes = self.order_inbox.take()?;
        if bytes.len() > 6 {
            if let Err(e) = dialogs.apply_order_view(&bytes[6..]) {
                log::warn!("invalid order snapshot: {e}");
                return Some((false, false, 0));
            }
        }
        self.order_revision = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        Some((
            bytes[4] != 0 && bytes.len() > 6,
            bytes[5] != 0,
            if bytes[4] > 1 { bytes[4] } else { 0 },
        ))
    }
}

impl NetSession {
    /// Only resumable sessions own durable orders. Use the same token and slot
    /// as the players section, never the display name or a reused UDP ID.
    pub fn save_orders(&self) -> Result<Option<Vec<u8>>, String> {
        let mut entries = self.save_grace_snapshot(Instant::now());
        entries.retain(|e| self.order_books.contains_key(&e.peer));
        if entries.is_empty() {
            return Ok(None);
        }
        entries.sort_by_key(|e| e.peer.raw());
        let mut w = gwe_save::Writer::new();
        w.u32(entries.len() as u32);
        for e in entries {
            w.u16(e.peer.raw());
            w.u64(e.token);
            w.bytes(&self.order_books[&e.peer].encode_order_view()?);
        }
        Ok(Some(w.into_vec()))
    }

    /// Restore after installing the validated player section. A disabled or
    /// expired resume window must not expose the old player's book.
    pub fn restore_orders(&mut self, data: &[u8]) -> Result<(), String> {
        let grace = self.save_grace_snapshot(Instant::now());
        let mut r = gwe_save::Reader::new(data);
        let count = r.u32().map_err(|e| e.to_string())?;
        if count > 64 {
            return Err("too many player journals".into());
        }
        let mut loaded = HashMap::new();
        for _ in 0..count {
            let peer = PeerId::new(r.u16().map_err(|e| e.to_string())?);
            let token = r.u64().map_err(|e| e.to_string())?;
            let payload = r
                .bytes_limited(MAX_VIEW, "player journal")
                .map_err(|e| e.to_string())?;
            if !grace.iter().any(|e| e.peer == peer && e.token == token) {
                continue;
            }
            let inv = gwe_lua_api::SharedInventory::empty();
            let book = self.order_template.fork_order_book(inv.clone());
            book.apply_order_view(payload)?;
            book.set_live_speaker(None);
            if loaded.insert(peer, (book, inv)).is_some() {
                return Err("duplicate player journal".into());
            }
        }
        if r.remaining() != 0 {
            return Err("trailing player journal data".into());
        }
        for (peer, (book, inv)) in loaded {
            self.order_books.insert(peer, book);
            self.order_inventories.insert(peer, inv);
        }
        Ok(())
    }

    /// Reconcile offline deaths after the travel barrier. The facts travel
    /// with the session, while a live speaker belongs only to its level.
    pub fn travel_orders(&mut self, level: &str, deaths: &[(u32, u32)], now: Option<u128>) {
        self.order_requests.clear();
        let peers: Vec<_> = self.order_books.keys().copied().collect();
        for peer in peers {
            let book = &self.order_books[&peer];
            book.advance_quest_clock(now);
            book.observe_quest_actor_deaths(level, deaths);
            // Remote clients request an up-to-date view after installing
            // their epoch. A listen host has no remote endpoint.
            if peer == PeerId::SERVER {
                self.send_order_view(peer, false, true);
            }
        }
    }
}
