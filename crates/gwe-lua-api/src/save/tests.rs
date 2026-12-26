//! Plan 62 §7 Q3.4: one save/load transaction owns its build context (raw
//! blocks + pending writer handles) for the whole call, keyed by its id. Two
//! interleaved transactions on `LuaSave` clones never see or corrupt each
//! other's state, a failed (cancelled) transaction leaves nothing behind and a
//! retry starts clean.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use gwe_save::lua::{LuaBlock, LuaSection};
use gwe_save::Writer;

use crate::{LuaApi, LuaApiConfig};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRoot {
    root: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gwe-lua-save-tx-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("gamedata").join("scripts")).expect("mkdir");
        Self { root }
    }

    fn open(&self) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new()).expect("open LuaApi")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn eval_i64(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

/// `hooks` `on_save` hooks, each writing the hook block `u32(index)` and the
/// raw block `r<index>` with `u32(index)`.
fn register_save_hooks(api: &LuaApi, hooks: usize) {
    for index in 1..=hooks {
        api.eval(&format!(
            r#"
gwe.save.on_save(function(w)
    w:u32({index})
    local ok = gwe.save.write("r{index}", function(w2) w2:u32({index}) end)
    if not ok then error("gwe.save.write failed for r{index}") end
end)
"#
        ))
        .unwrap_or_else(|error| panic!("register hook {index}: {error}"));
    }
}

fn expected_u32(value: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(value);
    w.into_vec()
}

#[test]
fn interleaved_saves_on_clones_keep_their_own_raw_blocks() {
    const HOOKS: usize = 4;
    let temp = TempRoot::new("interleaved");
    let api = temp.open();
    register_save_hooks(&api, HOOKS);
    // Two clones of the same save layer (one VM, one shared `SaveInner`).
    let first = api.save().clone();
    let second = api.save().clone();

    for round in 0..8 {
        let a = first.clone();
        let b = second.clone();
        let left = std::thread::spawn(move || a.collect_save_sections());
        let right = std::thread::spawn(move || b.collect_save_sections());
        let left = left.join().expect("join A").expect("collect A");
        let right = right.join().expect("join B").expect("collect B");
        for (side, collected) in [("A", &left), ("B", &right)] {
            assert_eq!(
                collected.hooks_called, HOOKS,
                "round {round} {side}: failures {:?}",
                collected.failures
            );
            assert!(
                collected.failures.is_empty(),
                "round {round} {side}: {:?}",
                collected.failures
            );
            let names: Vec<&str> = collected
                .section
                .raw
                .iter()
                .map(|block| block.name.as_str())
                .collect();
            let expected: Vec<String> = (1..=HOOKS).map(|i| format!("r{i}")).collect();
            assert_eq!(names, expected, "round {round} {side}: raw blocks");
            for (index, block) in collected.section.raw.iter().enumerate() {
                assert_eq!(
                    block.data,
                    expected_u32(index as u32 + 1),
                    "round {round} {side}: raw block {}",
                    block.name
                );
            }
            let hook_names: Vec<&str> = collected
                .section
                .hooks
                .iter()
                .map(|block| block.name.as_str())
                .collect();
            assert_eq!(hook_names.len(), HOOKS, "round {round} {side}: hook blocks");
        }
        // No transaction context survives the calls.
        assert!(
            api.save().inner.txs().is_empty(),
            "round {round}: transaction contexts leaked"
        );
        assert_eq!(
            api.save().inner.active_loads.load(Ordering::SeqCst),
            0,
            "round {round}: load counter leaked"
        );
    }
}

#[test]
fn failed_hook_transaction_leaves_no_state_and_retry_succeeds() {
    let temp = TempRoot::new("retry");
    let api = temp.open();
    api.eval(
        r#"
fail_second = true
gwe.save.on_save(function(w)
    w:u32(1)
    gwe.save.write("first", function(w2) w2:u8(0x11) end)
end)
gwe.save.on_save(function(w)
    w:u32(2)
    gwe.save.write("second", function(w2) w2:u8(0x22) end)
    if fail_second then
        error("hook 2 cancelled the save")
    end
end)
"#,
    )
    .unwrap();

    // Hook 2 fails after writing its raw block: that block is dropped, hook 1's
    // state stays, and the transaction context is removed.
    let failed = api.save().collect_save_sections().expect("collect");
    assert_eq!(failed.hooks_called, 1, "{:?}", failed.failures);
    assert_eq!(failed.failures.len(), 1);
    assert_eq!(failed.failures[0].error.contains("cancelled"), true);
    let names: Vec<&str> = failed
        .section
        .raw
        .iter()
        .map(|block| block.name.as_str())
        .collect();
    assert_eq!(names, vec!["first"]);
    assert_eq!(failed.section.raw[0].data, vec![0x11]);
    assert!(api.save().inner.txs().is_empty(), "failed tx context leaked");
    // Outside a save transaction `gwe.save.write` still reports the same error.
    let outside = api.eval(
        r#"local ok, e = pcall(function() gwe.save.write("x", function() end) end); return tostring(e)"#,
    );
    match outside {
        Ok(value) => {
            let text = value.as_str().unwrap_or_default().to_owned();
            assert!(
                text.contains("no save is in progress"),
                "unexpected: {text}"
            );
        }
        Err(error) => panic!("eval failed: {error}"),
    }

    // Retry after the failure (the hook no longer raises): a clean full save.
    let retried = api.save().collect_save_sections().expect("collect retry");
    assert_eq!(retried.hooks_called, 1, "{:?}", retried.failures);
    api.eval("fail_second = false").unwrap();
    let full = api.save().collect_save_sections().expect("collect full");
    assert_eq!(full.hooks_called, 2, "{:?}", full.failures);
    assert!(full.failures.is_empty());
    let names: Vec<&str> = full
        .section
        .raw
        .iter()
        .map(|block| block.name.as_str())
        .collect();
    assert_eq!(names, vec!["first", "second"]);
    assert_eq!(full.section.raw[1].data, vec![0x22]);
    assert!(api.save().inner.txs().is_empty());
}

#[test]
fn interleaved_load_and_save_see_only_their_own_context() {
    let temp = TempRoot::new("load-save");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_save(function(w)
    w:u32(7)
    _G.save_seen_loading = gwe.save.is_loading() and 1 or 0
    _G.save_seen_read = (gwe.save.read("loaded_raw") == nil) and 1 or 0
    gwe.save.write("saved_raw", function(w2) w2:u8(0x33) end)
end)
gwe.save.on_load(function(r)
    _G.load_seen_loading = gwe.save.is_loading() and 1 or 0
    local raw = gwe.save.read("loaded_raw")
    _G.load_seen_read_hex = (raw == nil) and "nil" or string.format("%02x", string.byte(raw))
    _G.load_seen_first = r:u32()
end)
"#,
    )
    .unwrap();

    let mut section = LuaSection::new();
    let mut w = Writer::new();
    w.u32(42);
    section
        .add_hook(LuaBlock::new("global", w.into_vec()))
        .unwrap();
    section
        .add_raw(LuaBlock::new("loaded_raw", vec![0xAB]))
        .unwrap();

    let saving = api.save().clone();
    let loading = api.save().clone();
    let section = Arc::new(section);
    let load_section = Arc::clone(&section);
    let save_thread = std::thread::spawn(move || saving.collect_save_sections());
    let load_thread =
        std::thread::spawn(move || loading.invoke_load_hooks(load_section.as_ref()));
    let collected = save_thread.join().expect("join save").expect("collect");
    let loaded = load_thread.join().expect("join load").expect("load");

    // Each transaction saw its own context.
    assert_eq!(collected.hooks_called, 1, "{:?}", collected.failures);
    let names: Vec<&str> = collected
        .section
        .raw
        .iter()
        .map(|block| block.name.as_str())
        .collect();
    assert_eq!(names, vec!["saved_raw"], "load blocks must not leak to save");
    assert_eq!(collected.section.raw[0].data, vec![0x33]);
    assert_eq!(loaded.hooks_called, 1, "{:?}", loaded.failures);
    assert!(loaded.failures.is_empty(), "{:?}", loaded.failures);
    assert_eq!(eval_i64(&api, "return _G.save_seen_loading"), 0);
    assert_eq!(eval_i64(&api, "return _G.save_seen_read"), 1);
    assert_eq!(eval_i64(&api, "return _G.load_seen_loading"), 1);
    assert_eq!(
        api.eval("return _G.load_seen_read_hex")
            .unwrap()
            .as_str()
            .map(str::to_owned),
        Some("ab".to_owned())
    );
    assert_eq!(eval_i64(&api, "return _G.load_seen_first"), 42);
    assert!(!api.save().is_loading(), "load state resets after load");
    assert!(api.save().inner.txs().is_empty(), "tx contexts leaked");
}

#[test]
fn two_interleaved_saves_where_one_fails_do_not_disturb_each_other() {
    const HOOKS: usize = 3;
    let temp = TempRoot::new("interleaved-fail");
    let api = temp.open();
    // Every hook writes its raw block; the last one raises (both transactions
    // record the same failure, each in its own context).
    for index in 1..=HOOKS {
        let fail = if index == HOOKS {
            "error(\"last hook fails\")"
        } else {
            ""
        };
        api.eval(&format!(
            r#"
gwe.save.on_save(function(w)
    w:u32({index})
    gwe.save.write("r{index}", function(w2) w2:u32({index}) end)
    {fail}
end)
"#
        ))
        .unwrap();
    }
    let first = api.save().clone();
    let second = api.save().clone();
    let left = std::thread::spawn(move || first.collect_save_sections());
    let right = std::thread::spawn(move || second.collect_save_sections());
    let left = left.join().expect("join A").expect("collect A");
    let right = right.join().expect("join B").expect("collect B");
    for (side, collected) in [("A", &left), ("B", &right)] {
        assert_eq!(collected.hooks_called, HOOKS - 1, "{side}");
        assert_eq!(collected.failures.len(), 1, "{side}");
        let names: Vec<&str> = collected
            .section
            .raw
            .iter()
            .map(|block| block.name.as_str())
            .collect();
        let expected: Vec<String> = (1..HOOKS).map(|i| format!("r{i}")).collect();
        assert_eq!(names, expected, "{side}: raw blocks");
    }
    assert!(api.save().inner.txs().is_empty(), "tx contexts leaked");
}
