fn private_order_record(s: &str) -> bool {
    s.starts_with(super::PREFIX) || s.starts_with("@gwe/stash/")
}
impl SharedDialogs {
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
        w.bytes(&bag.into_vec());
        let private = inner.facts.iter().filter(|s| private_order_record(s));
        w.u32(private.clone().count() as u32);
        for f in private {
            w.str(f);
        }
        w.u32(inner.live.len() as u32);
        for o in &inner.live {
            for s in [&o.level, &o.target, &o.task, &o.item] {
                w.str(s);
            }
            w.u32(o.count);
            w.u32(o.reward);
            w.bool(o.kind == "gw_fetch");
            w.bool(o.stash);
            w.u64(o.repeat_secs);
            w.u32(o.prizes.len() as u32);
            for item in &o.prizes {
                w.str(item);
            }
        }
        let data = w.into_vec();
        if data.len() > 30720 {
            return Err("journal too large".into());
        }
        Ok(data)
    }
    /// Bounded owner snapshot for reliable delivery and session saves.
    pub fn apply_order_view(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > 30720 {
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
            for _ in 0..r.u32()? {
                facts.insert(r.str("fact")?.to_owned());
            }
            let mut offers = Offers::new();
            for _ in 0..r.u32()? {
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
                for _ in 0..r.u32()? {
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
