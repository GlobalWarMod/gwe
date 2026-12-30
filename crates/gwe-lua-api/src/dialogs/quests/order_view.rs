fn private_order_record(s: &str) -> bool {
    s.starts_with(super::PREFIX) || s.starts_with("@gwe/stash/")
}

fn write_order_string(w: &mut gwe_save::Writer, s: &str) -> Result<(), String> {
    if w.len().saturating_add(4).saturating_add(s.len()) > SharedDialogs::MAX_ORDER_VIEW_BYTES {
        return Err("journal too large".into());
    }
    w.str(s);
    Ok(())
}

fn read_order_count(
    r: &mut gwe_save::Reader<'_>,
    what: &'static str,
    min_bytes: usize,
) -> Result<usize, gwe_save::SaveError> {
    let count = r.u32()? as usize;
    let limit = r.remaining() / min_bytes;
    if count > limit {
        return Err(gwe_save::SaveError::LimitExceeded {
            what,
            value: count,
            limit,
        });
    }
    Ok(count)
}

impl SharedDialogs {
    /// Maximum encoded owner snapshot size for delivery and session saves.
    pub const MAX_ORDER_VIEW_BYTES: usize = 2 * 1024 * 1024;

    /// Bounded owner snapshot for reliable delivery and session saves.
    pub fn encode_order_view(&self) -> Result<Vec<u8>, String> {
        let mut w = gwe_save::Writer::new();
        let inner = self.lock();
        w.u8(1);
        w.bool(inner.quest_timers.now.is_some());
        w.u64(
            inner
                .quest_timers
                .now
                .unwrap_or_default()
                .min(u64::MAX as u128) as u64,
        );
        let mut bag = gwe_save::Writer::new();
        inner.inventory.encode_state(&mut bag)?;
        // The inventory size prefix and both journal counts must fit as well.
        if w.len() + 12 + bag.len() > Self::MAX_ORDER_VIEW_BYTES {
            return Err("journal too large".into());
        }
        w.bytes(bag.as_slice());
        let private = inner.facts.iter().filter(|s| private_order_record(s));
        w.u32(
            private
                .clone()
                .count()
                .try_into()
                .map_err(|_| "journal too large")?,
        );
        for f in private {
            write_order_string(&mut w, f)?;
        }
        w.u32(
            inner
                .live
                .len()
                .try_into()
                .map_err(|_| "journal too large")?,
        );
        for o in &inner.live {
            for s in [&o.level, &o.target, &o.task, &o.item] {
                write_order_string(&mut w, s)?;
            }
            w.u32(o.count);
            w.u32(o.reward);
            w.bool(o.kind == "gw_fetch");
            w.bool(o.stash);
            w.u64(o.repeat_secs);
            w.u32(o.prizes.len().try_into().map_err(|_| "journal too large")?);
            for item in &o.prizes {
                write_order_string(&mut w, item)?;
            }
        }
        if w.len() > Self::MAX_ORDER_VIEW_BYTES {
            return Err("journal too large".into());
        }
        Ok(w.into_vec())
    }
    /// Bounded owner snapshot for reliable delivery and session saves.
    pub fn apply_order_view(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > Self::MAX_ORDER_VIEW_BYTES {
            return Err("journal too large".into());
        }
        let mut r = gwe_save::Reader::new(data);
        if r.u8().ok() != Some(1) {
            return Err("invalid journal version".into());
        }
        let has_clock = r.bool().map_err(|e| e.to_string())?;
        let now = has_clock.then_some(r.u64().map_err(|e| e.to_string())? as u128);
        let temp = crate::SharedInventory::empty();
        let mut bag = gwe_save::Reader::new(r.bytes().map_err(|e| e.to_string())?);
        temp.decode_state(&mut bag)?;
        if bag.remaining() != 0 {
            return Err("trailing inventory".into());
        }
        let parse = |r: &mut gwe_save::Reader<'_>| -> Result<_, gwe_save::SaveError> {
            let mut facts = BTreeSet::new();
            for _ in 0..read_order_count(r, "journal facts", 4)? {
                facts.insert(r.str("fact")?.to_owned());
            }
            let mut offers = Offers::new();
            // Four string prefixes, two numbers, two flags, a timer and a prize count.
            const MIN_OFFER_BYTES: usize = 4 * 4 + 2 * 4 + 2 + 8 + 4;
            for _ in 0..read_order_count(r, "journal offers", MIN_OFFER_BYTES)? {
                let mut o = Offer {
                    level: r.str("level")?.into(),
                    target: r.str("target")?.into(),
                    task: r.str("task")?.into(),
                    item: r.str("item")?.into(),
                    count: r.u32()?,
                    reward: r.u32()?,
                    kind: if r.bool()? { "gw_fetch" } else { "gw_bounty" },
                    stash: r.bool()?,
                    repeat_secs: r.u64()?,
                    prizes: vec![],
                };
                for _ in 0..read_order_count(r, "journal prizes", 4)? {
                    o.prizes.push(r.str("prize")?.into());
                }
                offers.push_back(Arc::new(o));
            }
            Ok((facts, offers))
        };
        let (facts, offers) = parse(&mut r).map_err(|e| e.to_string())?;
        if r.remaining() != 0
            || facts.iter().any(|f| !private_order_record(f))
            || offers
                .iter()
                .any(|o| o.task.is_empty() || o.level.is_empty() || o.count == 0)
        {
            return Err("invalid journal content".into());
        }
        let mut inner = self.lock();
        inner.facts.retain(|f| !private_order_record(f));
        inner.facts.extend(facts);
        inner.quest_timers = super::QuestTimers::restore(&inner.facts);
        inner.quest_timers.now = now;
        inner.live = offers;
        inner.active = None;
        temp.with_lock(|src| inner.inventory.with_lock(|dst| std::mem::swap(src, dst)));
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn order_view_rejects_trailing_or_truncated_data_atomically() {
    let d = SharedDialogs::from_root("", crate::SharedInventory::empty());
    let bytes = d.encode_order_view().unwrap();
    d.lock().facts.insert("local".into());
    d.lock().facts.insert("@gwe/quest/1/old".into());
    for end in 0..bytes.len() {
        assert!(d.apply_order_view(&bytes[..end]).is_err());
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(d.apply_order_view(&trailing).is_err());
    assert_eq!(d.lock().facts.len(), 2);
    d.apply_order_view(&bytes).unwrap();
    assert_eq!(d.lock().facts.len(), 1);
    assert!(d.lock().facts.contains("local"));
}

#[cfg(test)]
#[test]
fn order_view_roundtrips_large_inventory_and_rejects_corruption() {
    let inventory = crate::SharedInventory::empty();
    inventory.try_add("wpn_ak74", 1_500).unwrap();
    inventory.set_money(12_345);
    inventory.with_lock(|bag| {
        for i in 0..1_500 {
            let id = bag.identify("wpn_ak74").unwrap();
            bag.wear(id, i);
        }
    });
    let source = SharedDialogs::from_root("", inventory.clone());
    source.lock().facts.insert("@gwe/quest/1/active".into());
    let data = source.encode_order_view().unwrap();
    assert!(data.len() > 30 * 1024);

    let restored = crate::SharedInventory::empty();
    restored.try_add("bandage", 2).unwrap();
    let destination = SharedDialogs::from_root("", restored.clone());
    destination.lock().facts.insert("local".into());
    let revision = restored.revision();

    let mut r = gwe_save::Reader::at(&data, 10).unwrap();
    r.bytes().unwrap();
    let fact_count = r.position();
    for offset in [10, fact_count, data.len() - 4] {
        let mut corrupt = data.clone();
        corrupt[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(destination.apply_order_view(&corrupt).is_err());
    }
    let mut corrupt = data.clone();
    corrupt[fact_count + 8] = 0xff;
    assert!(destination.apply_order_view(&corrupt).is_err());
    assert_eq!(restored.revision(), revision);
    assert_eq!(restored.list(), vec![("bandage".into(), 2)]);
    assert_eq!(destination.lock().facts.len(), 1);

    destination.apply_order_view(&data).unwrap();
    assert_eq!(restored.money(), 12_345);
    inventory.with_read(|expected| restored.with_read(|actual| assert_eq!(expected, actual)));
    assert!(destination.lock().facts.contains("local"));
    assert_eq!(destination.encode_order_view().unwrap(), data);
}

#[cfg(test)]
#[test]
fn order_view_enforces_exact_size_limit() {
    let dialogs = SharedDialogs::from_root("", crate::SharedInventory::empty());
    let empty_len = dialogs.encode_order_view().unwrap().len();
    let fact_len = SharedDialogs::MAX_ORDER_VIEW_BYTES - empty_len - 4;
    let prefix = "@gwe/quest/1/";
    let fact = format!("{prefix}{}", "x".repeat(fact_len - prefix.len()));
    dialogs.lock().facts.insert(fact);
    let mut data = dialogs.encode_order_view().unwrap();
    assert_eq!(data.len(), SharedDialogs::MAX_ORDER_VIEW_BYTES);
    dialogs.apply_order_view(&data).unwrap();

    data.push(0);
    assert_eq!(
        dialogs.apply_order_view(&data).unwrap_err(),
        "journal too large"
    );
    dialogs.lock().facts.insert("@gwe/quest/1/extra".into());
    assert_eq!(
        dialogs.encode_order_view().unwrap_err(),
        "journal too large"
    );
}
