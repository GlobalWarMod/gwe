//! Stub plan executor: applies action effects step by step.
//!
//! In the engine, execution is asynchronous and lives in `gwe-ai` / ECS
//! systems; this module is the deterministic reference executor used to verify
//! plans, in tests and by tools.

use crate::domain::{ActionId, Domain, ExecutorKind};
use crate::state::WorldState;

/// Error returned by [`simulate_plan`] / [`StubExecutor::execute_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// The plan references an action id that does not exist in the domain.
    UnknownAction {
        /// Zero-based step index in the plan.
        step: usize,
        /// Invalid action id.
        action: ActionId,
    },
    /// The action precondition does not hold on the current state.
    PreconditionFailed {
        /// Zero-based step index in the plan.
        step: usize,
        /// Action whose precondition failed.
        action: ActionId,
    },
}

/// Applies `plan` to a copy of `start`, validating every precondition.
///
/// Returns the final state when all steps are applicable. This is the
/// "executor stub" of the spike: it only applies declared effects and ignores
/// the executor kind.
pub fn simulate_plan(
    domain: &Domain,
    start: &WorldState,
    plan: &[ActionId],
) -> Result<WorldState, ExecError> {
    let mut ws = *start;
    for (step, &id) in plan.iter().enumerate() {
        let action = domain
            .action(id)
            .ok_or(ExecError::UnknownAction { step, action: id })?;
        if !action.precondition.is_satisfied(&ws) {
            return Err(ExecError::PreconditionFailed { step, action: id });
        }
        action.effect.apply(&mut ws);
    }
    Ok(ws)
}

/// Stub executor that also records [`ExecutorKind::Scripted`] dispatches.
///
/// Native actions are applied immediately; scripted actions are applied with
/// their declared effect and additionally logged as `(script_id, action)`,
/// modelling the asynchronous script bridge of the real engine.
#[derive(Clone, Debug, Default)]
pub struct StubExecutor {
    scripted_log: Vec<(u16, ActionId)>,
}

impl StubExecutor {
    /// Creates an executor with an empty script log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Script dispatches recorded by the last/current execution.
    pub fn scripted_log(&self) -> &[(u16, ActionId)] {
        &self.scripted_log
    }

    /// Clears the script dispatch log.
    pub fn clear_log(&mut self) {
        self.scripted_log.clear();
    }

    /// Executes `plan` from a copy of `start`, validating preconditions and
    /// recording scripted action dispatches.
    pub fn execute_plan(
        &mut self,
        domain: &Domain,
        start: &WorldState,
        plan: &[ActionId],
    ) -> Result<WorldState, ExecError> {
        let mut ws = *start;
        for (step, &id) in plan.iter().enumerate() {
            let action = domain
                .action(id)
                .ok_or(ExecError::UnknownAction { step, action: id })?;
            if !action.precondition.is_satisfied(&ws) {
                return Err(ExecError::PreconditionFailed { step, action: id });
            }
            if let ExecutorKind::Scripted { script_id } = action.executor {
                self.scripted_log.push((script_id, id));
            }
            action.effect.apply(&mut ws);
        }
        Ok(ws)
    }
}
