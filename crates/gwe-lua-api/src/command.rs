//! Commands issued by Lua into the world (`gwe.command`).
//!
//! Lua cannot write the simulation directly; every `gwe.command(...)` call is
//! queued on the host side and applied by the engine in its commit phase
//! (`LuaApi::take_commands` / `LuaApi::tick`).
//!
//! | Lua call | Command |
//! |---|---|
//! | `gwe.command("move_to", entity, x, y, z [, speed])` | [`GweCommand::MoveTo`] |
//! | `gwe.command("move_to", entity, vector [, speed])` | [`GweCommand::MoveTo`] |
//! | `gwe.command("set_goal", entity, "goal")` | [`GweCommand::SetGoal`] |
//! | `gwe.command("log", "message")` | [`GweCommand::Log`] |
//! | `gwe.command("set_timer", "name", delay [, repeat])` | [`GweCommand::SetTimer`] |
//!
//! `entity` is either an `Entity` userdata (`gwe.entity(id)`, `ev.subject`
//! wrapped with `gwe.entity`) or a numeric id; `vector` is a `Vector` userdata
//! or a `{x = ..., y = ..., z = ...}` table. `gwe.command` returns `true` when
//! the command was queued and `false` when the queue was full (the command is
//! dropped and counted in [`crate::LuaApi::commands_dropped`]).

use gwe_script::{ScriptError, ScriptResult, ScriptValue};
use gwe_script_lua::Vector;

/// A command from Lua to the world, applied by the engine on its own thread.
#[derive(Clone, Debug, PartialEq)]
pub enum GweCommand {
    /// Move `entity` towards `pos` (optionally at `speed` m/s).
    MoveTo {
        /// Target entity id.
        entity: u64,
        /// Destination position.
        pos: Vector,
        /// Optional movement speed override.
        speed: Option<f64>,
    },
    /// Set the AI goal of `entity` (goal name from the mod/GOAP domain).
    SetGoal {
        /// Target entity id.
        entity: u64,
        /// Goal name.
        goal: String,
    },
    /// Write a message into the host log.
    Log {
        /// Message text.
        msg: String,
    },
    /// Arm a named timer on the host side (`repeat = true` re-arms it).
    SetTimer {
        /// Timer name.
        name: String,
        /// Delay in seconds (must be finite and `>= 0`).
        delay: f64,
        /// Whether the timer repeats after firing.
        repeat: bool,
    },
}

impl GweCommand {
    /// Lua-side command name (`move_to`, `set_goal`, `log`, `set_timer`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MoveTo { .. } => "move_to",
            Self::SetGoal { .. } => "set_goal",
            Self::Log { .. } => "log",
            Self::SetTimer { .. } => "set_timer",
        }
    }
}

/// Parses `gwe.command(name, ...args)` from the script arguments.
pub(crate) fn parse_command(args: &[ScriptValue]) -> ScriptResult<GweCommand> {
    let name = args
        .first()
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native("gwe.command: expected a command name string"))?;
    let rest = args.get(1..).unwrap_or(&[]);
    match name {
        "move_to" => parse_move_to(rest),
        "set_goal" => {
            let entity = entity_arg(rest.first())?;
            let goal = string_arg(rest.get(1), "set_goal: goal")?;
            if goal.is_empty() {
                return Err(ScriptError::native("set_goal: goal must not be empty"));
            }
            Ok(GweCommand::SetGoal { entity, goal })
        }
        "log" => {
            let msg = string_arg(rest.first(), "log: message")?;
            Ok(GweCommand::Log { msg })
        }
        "set_timer" => {
            let name = string_arg(rest.first(), "set_timer: name")?;
            if name.is_empty() {
                return Err(ScriptError::native("set_timer: name must not be empty"));
            }
            let delay = number_arg(rest.get(1), "set_timer: delay")?;
            if delay < 0.0 {
                return Err(ScriptError::native(
                    "set_timer: delay must be >= 0 (seconds)",
                ));
            }
            let repeat = match rest.get(2) {
                None | Some(ScriptValue::Nil) => false,
                Some(ScriptValue::Bool(flag)) => *flag,
                Some(other) => {
                    return Err(ScriptError::native(format!(
                        "set_timer: repeat must be a boolean, got {}",
                        other.type_name()
                    )))
                }
            };
            Ok(GweCommand::SetTimer {
                name,
                delay,
                repeat,
            })
        }
        other => Err(ScriptError::native(format!(
            "gwe.command: unknown command `{other}` (expected move_to, set_goal, log, set_timer)"
        ))),
    }
}

fn parse_move_to(rest: &[ScriptValue]) -> ScriptResult<GweCommand> {
    let entity = entity_arg(rest.first())?;
    match rest.get(1) {
        Some(value @ (ScriptValue::Object(_) | ScriptValue::Table(_))) => {
            let pos = vector_arg(Some(value))?;
            let speed = optional_number(rest.get(2), "move_to: speed")?;
            Ok(GweCommand::MoveTo { entity, pos, speed })
        }
        Some(_) => {
            let x = number_arg(rest.get(1), "move_to: x")?;
            let y = number_arg(rest.get(2), "move_to: y")?;
            let z = number_arg(rest.get(3), "move_to: z")?;
            let speed = optional_number(rest.get(4), "move_to: speed")?;
            Ok(GweCommand::MoveTo {
                entity,
                pos: Vector::new(x as f32, y as f32, z as f32),
                speed,
            })
        }
        None => Err(ScriptError::native(
            "move_to expects (entity, x, y, z [, speed]) or (entity, vector [, speed])",
        )),
    }
}

fn number_arg(value: Option<&ScriptValue>, what: &str) -> ScriptResult<f64> {
    let number = value
        .and_then(ScriptValue::as_f64)
        .ok_or_else(|| ScriptError::native(format!("gwe.command: expected a number for `{what}`")))?;
    if !number.is_finite() {
        return Err(ScriptError::native(format!(
            "gwe.command: `{what}` must be a finite number"
        )));
    }
    Ok(number)
}

fn optional_number(value: Option<&ScriptValue>, what: &str) -> ScriptResult<Option<f64>> {
    match value {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(_) => number_arg(value, what).map(Some),
    }
}

fn string_arg(value: Option<&ScriptValue>, what: &str) -> ScriptResult<String> {
    value
        .and_then(ScriptValue::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ScriptError::native(format!("gwe.command: expected a string for `{what}`")))
}

/// Reads an entity argument: an `Entity` handle (its `id` field) or a numeric id.
pub(crate) fn entity_arg(value: Option<&ScriptValue>) -> ScriptResult<u64> {
    let value = value.ok_or_else(|| {
        ScriptError::native("gwe.command: expected an entity (Entity userdata or numeric id)")
    })?;
    let id = match value {
        ScriptValue::Int(id) if *id >= 0 => Some(*id as u64),
        ScriptValue::Number(n) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => {
            Some(*n as u64)
        }
        ScriptValue::Object(object) if object.type_name() == "Entity" => object
            .get_field("id")
            .and_then(|id| id.as_i64())
            .filter(|id| *id >= 0)
            .map(|id| id as u64),
        _ => None,
    };
    id.ok_or_else(|| {
        ScriptError::native(format!(
            "gwe.command: expected an entity (Entity userdata or numeric id), got {}",
            value.type_name()
        ))
    })
}

/// Reads a vector argument: a `Vector` handle (`x`/`y`/`z` fields) or a
/// `{x = ..., y = ..., z = ...}` table.
pub(crate) fn vector_arg(value: Option<&ScriptValue>) -> ScriptResult<Vector> {
    let value = value
        .ok_or_else(|| ScriptError::native("gwe.command: expected a Vector {x, y, z}"))?;
    let component = |name: &str| -> ScriptResult<f32> {
        let raw = match value {
            ScriptValue::Object(object) if object.type_name() == "Vector" => {
                object.get_field(name)
            }
            ScriptValue::Table(_) => value.table_get(name).cloned(),
            _ => None,
        };
        let number = raw
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite())
            .ok_or_else(|| {
                ScriptError::native(format!(
                    "gwe.command: expected a Vector (missing or invalid `{name}`)"
                ))
            })?;
        Ok(number as f32)
    };
    Ok(Vector::new(
        component("x")?,
        component("y")?,
        component("z")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> ScriptValue {
        ScriptValue::Str(text.to_owned())
    }

    #[test]
    fn parses_every_command_kind() {
        let command = parse_command(&[
            s("move_to"),
            ScriptValue::Int(7),
            ScriptValue::Number(1.0),
            ScriptValue::Number(2.5),
            ScriptValue::Number(-3.0),
            ScriptValue::Number(1.25),
        ])
        .unwrap();
        assert_eq!(
            command,
            GweCommand::MoveTo {
                entity: 7,
                pos: Vector::new(1.0, 2.5, -3.0),
                speed: Some(1.25)
            }
        );

        let table_vec = ScriptValue::Table(vec![
            (s("x"), ScriptValue::Number(4.0)),
            (s("y"), ScriptValue::Number(5.0)),
            (s("z"), ScriptValue::Number(6.0)),
        ]);
        let command = parse_command(&[s("move_to"), ScriptValue::Int(9), table_vec]).unwrap();
        assert_eq!(
            command,
            GweCommand::MoveTo {
                entity: 9,
                pos: Vector::new(4.0, 5.0, 6.0),
                speed: None
            }
        );

        assert_eq!(
            parse_command(&[s("set_goal"), ScriptValue::Int(3), s("patrol")]).unwrap(),
            GweCommand::SetGoal {
                entity: 3,
                goal: "patrol".to_owned()
            }
        );
        assert_eq!(
            parse_command(&[s("log"), s("hello")]).unwrap(),
            GweCommand::Log {
                msg: "hello".to_owned()
            }
        );
        assert_eq!(
            parse_command(&[
                s("set_timer"),
                s("retreat"),
                ScriptValue::Number(2.0),
                ScriptValue::Bool(true),
            ])
            .unwrap(),
            GweCommand::SetTimer {
                name: "retreat".to_owned(),
                delay: 2.0,
                repeat: true
            }
        );
        assert_eq!(
            parse_command(&[s("set_timer"), s("retreat"), ScriptValue::Number(0.5)]).unwrap(),
            GweCommand::SetTimer {
                name: "retreat".to_owned(),
                delay: 0.5,
                repeat: false
            }
        );
        assert_eq!(GweCommand::Log { msg: String::new() }.kind(), "log");
    }

    #[test]
    fn rejects_bad_arguments_with_native_errors() {
        let err = parse_command(&[s("bogus")]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[s("move_to"), ScriptValue::Int(1)]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[s("move_to"), s("not-an-entity"), ScriptValue::Int(1)]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[
            s("move_to"),
            ScriptValue::Int(1),
            ScriptValue::Number(1.0),
            ScriptValue::Number(2.0),
        ])
        .unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[s("set_goal"), ScriptValue::Int(1), s("")]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[s("set_timer"), s("t"), ScriptValue::Number(-1.0)]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[s("log"), ScriptValue::Int(5)]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
        let err = parse_command(&[]).unwrap_err();
        assert!(matches!(err, ScriptError::Native(_)));
    }
}
