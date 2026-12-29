//! Optional pure Lua predicate in gamedata/scripts/gwe_travel.lua.
//! Example: local from, to, kind, tick = ...; return to ~= "labx8" or tick >= 600
//! Evaluate only on an actual crossing, on the world authority. The caller must
//! reject errors before exporting an actor or publishing a replacement world.
use mlua::{chunk::ChunkMode, HookTriggers, Lua, LuaOptions, StdLib, Value};
use std::{io::Read, path::Path, sync::Arc};

const BYTES: usize = 64 * 1024;
const NAME: &str = "scripts/gwe_travel.lua";

#[derive(Clone, Debug, Default)]
pub struct Policy(Option<Arc<str>>);

impl Policy {
    pub fn load(root: &str) -> Result<Self, String> {
        let path = gwe_assets::resolve_gamedata_path(Path::new(root)).join(NAME);
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{NAME}: {e}")),
        };
        let mut source = String::new();
        file.take(BYTES as u64 + 1)
            .read_to_string(&mut source)
            .map_err(|e| format!("{NAME}: {e}"))?;
        Self::parse(&source)
    }

    pub(crate) fn parse(source: &str) -> Result<Self, String> {
        if source.len() > BYTES {
            return Err(format!("{NAME}: exceeds {BYTES} bytes"));
        }
        let text = source.trim_start_matches('\u{feff}');
        let lua = vm().map_err(|e| format!("{NAME}: {e}"))?;
        lua.load(text)
            .set_name(NAME)
            .set_mode(ChunkMode::Text)
            .into_function()
            .map_err(|e| e.to_string())?;
        Ok(Self(Some(Arc::from(text))))
    }

    pub fn require_player(&self, source: &str, destination: &str, tick: u64) -> Result<(), String> {
        if self.check(source, destination, "player", tick)? {
            Ok(())
        } else {
            Err(format!(
                "{NAME}: denied {source} -> {destination} at tick {tick}"
            ))
        }
    }

    pub fn check(
        &self,
        source: &str,
        destination: &str,
        kind: &str,
        tick: u64,
    ) -> Result<bool, String> {
        let Some(text) = &self.0 else { return Ok(true) };
        // A fresh state prevents mutable upvalues, globals and previous denials
        // from changing a later decision or the result after a save/load.
        let run = || -> mlua::Result<Value> {
            let lua = vm()?;
            let env = lua.create_table()?;
            lua.load(text.as_ref())
                .set_name(NAME)
                .set_mode(ChunkMode::Text)
                .set_environment(env)
                .call::<Value>((source, destination, kind, tick))
        };
        match run() {
            Ok(Value::Boolean(allow)) => Ok(allow),
            Ok(_) => Err(format!("{NAME}: expected a boolean result")),
            Err(e) => Err(format!("{NAME}: {e}")),
        }
    }
}

fn vm() -> mlua::Result<Lua> {
    let lua = Lua::new_with(StdLib::JIT, LuaOptions::default())?;
    // Count hooks do not fire on compiled traces.
    lua.load("jit.off()").exec()?;
    lua.set_memory_limit(2 * 1024 * 1024)?;
    lua.set_hook(HookTriggers::new().every_nth_instruction(20_000), |_, _| {
        Err(mlua::Error::RuntimeError(
            "travel predicate instruction limit".into(),
        ))
    })?;
    Ok(lua)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn travel_policy_checks_context_without_state_leaks() {
        let p=Policy::parse("local a,b,k,t=...; calls=(calls or 0)+1; return calls==1 and a=='a' and b=='b' and k=='player' and t>=7 and io==nil and os==nil and jit==nil").unwrap();
        for _ in 0..2 {
            assert!(p.check("a", "b", "player", 7).unwrap());
            assert!(!p.check("a", "b", "npc", 7).unwrap());
            assert!(!p.check("a", "b", "player", 6).unwrap());
        }
        assert!(Policy::default().check("a", "b", "player", 0).unwrap());
    }
    #[test]
    fn travel_policy_rechecks_authoritative_tick_before_commit() {
        let p = Policy::parse("local a,b,k,t=...; return k=='npc' or t<12").unwrap();
        p.require_player("a", "b", 11).unwrap();
        assert!(p.require_player("a", "b", 12).is_err());
        assert!(p.check("a", "b", "npc", 12).unwrap());
        assert!(Policy::parse("return 1")
            .unwrap()
            .require_player("a", "b", 1)
            .is_err());
    }
    #[test]
    fn travel_policy_rejects_bad_code_and_budget_overruns() {
        assert!(Policy::parse("return (").is_err());
        assert!(Policy::parse(&" ".repeat(BYTES + 1)).is_err());
        for body in [
            "return 1",
            "return nil",
            "return io.open('x')",
            "while true do end",
            "return {}",
        ] {
            assert!(Policy::parse(body)
                .unwrap()
                .check("a", "b", "npc", 0)
                .is_err());
        }
    }
}

/// A broken policy blocks crossings until the next campaign load.
#[derive(Default)]
pub struct Gate {
    policy: Policy,
    invalid: bool,
    reported: std::cell::Cell<bool>,
}
impl Gate {
    pub fn load(root: &str) -> Self {
        match Policy::load(root) {
            Ok(policy) => Self {
                policy,
                ..Default::default()
            },
            Err(e) => {
                log::error!("travel disabled: {e}");
                Self {
                    invalid: true,
                    ..Default::default()
                }
            }
        }
    }
    pub fn permits(&self, source: &str, dst: &str, kind: &str, tick: u64) -> bool {
        if self.invalid {
            return false;
        }
        match self.policy.check(source, dst, kind, tick) {
            Ok(ok) => ok,
            Err(e) => {
                if !self.reported.replace(true) {
                    log::error!("travel predicate failed: {e}");
                }
                false
            }
        }
    }
}
