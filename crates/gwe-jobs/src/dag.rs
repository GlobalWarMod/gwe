//! Minimal task DAG executed on a [`Jobs`] pool.
//!
//! Tasks are named closures with a static list of dependency names. The graph is validated once
//! per run (duplicate names, unknown dependencies, cycles), then executed in dependency levels:
//! tasks within a level whose dependencies succeeded run in parallel, and a failed or panicking
//! task causes its dependents to be skipped while independent branches still complete.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::Jobs;

/// Error returned by a task, or produced when a task panics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskError {
    message: String,
}

impl TaskError {
    /// Creates a task error with the given message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskError {}

impl From<String> for TaskError {
    fn from(message: String) -> Self {
        Self { message }
    }
}

impl From<&str> for TaskError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// Errors produced while validating or running a DAG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DagError {
    /// Two tasks were registered with the same name.
    DuplicateTask(String),
    /// A task depends on a name that was never registered.
    UnknownDependency {
        /// Task declaring the dependency.
        task: String,
        /// Missing dependency name.
        dependency: String,
    },
    /// The dependency graph contains a cycle.
    Cycle,
    /// A task returned an error or panicked; dependent tasks were skipped.
    TaskFailed {
        /// Name of the failed task.
        task: String,
        /// Task error (panic messages are captured here).
        error: TaskError,
    },
}

impl fmt::Display for DagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DagError::DuplicateTask(name) => write!(f, "duplicate task name: {name}"),
            DagError::UnknownDependency { task, dependency } => {
                write!(f, "task '{task}' depends on unknown task '{dependency}'")
            }
            DagError::Cycle => f.write_str("task graph contains a cycle"),
            DagError::TaskFailed { task, error } => write!(f, "task '{task}' failed: {error}"),
        }
    }
}

impl std::error::Error for DagError {}

/// Summary of a successful DAG run.
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Names of executed tasks, in a deterministic dependency-safe order.
    pub executed: Vec<String>,
    /// Names of tasks skipped because a dependency failed.
    pub skipped: Vec<String>,
    /// Wall-clock duration of the run.
    pub elapsed: Duration,
}

type TaskFn = Box<dyn Fn() -> Result<(), TaskError> + Send + Sync>;

struct Node {
    name: String,
    deps: Vec<String>,
    func: TaskFn,
    /// Leaked profiling zone name (`jobs/task/<name>`).
    zone: &'static str,
}

/// Validated execution plan: dependency levels with task indices, in deterministic order.
struct Plan {
    by_name: HashMap<String, usize>,
    levels: Vec<Vec<usize>>,
}

/// Named task DAG (also exported as [`Dag`]).
///
/// ```
/// use gwe_jobs::{Jobs, TaskGraph};
///
/// let mut graph = TaskGraph::new();
/// graph
///     .add_task("load", &[], || Ok(()))
///     .add_task("init", &["load"], || Ok(()));
/// let jobs = Jobs::new(2);
/// let report = graph.run(&jobs).unwrap();
/// assert_eq!(report.executed, vec!["load", "init"]);
/// ```
#[derive(Default)]
pub struct TaskGraph {
    nodes: Vec<Node>,
}

/// Short alias for [`TaskGraph`].
pub type Dag = TaskGraph;

impl TaskGraph {
    /// Creates an empty graph.
    pub fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    /// Number of registered tasks.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Returns `true` when no tasks are registered.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Registers a task: a unique name, the names of its dependencies and the work closure.
    ///
    /// Duplicate names, unknown dependencies and cycles are reported when the graph is ordered or
    /// run, so tasks may be declared in any order.
    pub fn add_task<F>(&mut self, name: impl Into<String>, deps: &[&str], func: F) -> &mut Self
    where
        F: Fn() -> Result<(), TaskError> + Send + Sync + 'static,
    {
        let name: String = name.into();
        // Zone names are `'static`; leak one per registered task (registration
        // happens once at graph construction, not on the hot path).
        let zone: &'static str =
            Box::leak(format!("jobs/task/{}", name).into_boxed_str());
        self.nodes.push(Node {
            name,
            deps: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            func: Box::new(func),
            zone,
        });
        self
    }

    /// Validates the graph and builds the level plan for parallel execution.
    fn plan(&self) -> Result<Plan, DagError> {
        let mut by_name: HashMap<String, usize> = HashMap::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            if by_name.insert(node.name.clone(), index).is_some() {
                return Err(DagError::DuplicateTask(node.name.clone()));
            }
        }

        let mut indegree = vec![0usize; self.nodes.len()];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); self.nodes.len()];
        for (index, node) in self.nodes.iter().enumerate() {
            for dep in &node.deps {
                let Some(&dep_index) = by_name.get(dep.as_str()) else {
                    return Err(DagError::UnknownDependency {
                        task: node.name.clone(),
                        dependency: dep.clone(),
                    });
                };
                indegree[index] += 1;
                dependents[dep_index].push(index);
            }
        }

        // Kahn's algorithm; ready queue preserves declaration order for determinism.
        let mut ready: VecDeque<usize> = (0..self.nodes.len())
            .filter(|&index| indegree[index] == 0)
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(index) = ready.pop_front() {
            order.push(index);
            for &dependent in &dependents[index] {
                indegree[dependent] -= 1;
                if indegree[dependent] == 0 {
                    ready.push_back(dependent);
                }
            }
        }
        if order.len() != self.nodes.len() {
            return Err(DagError::Cycle);
        }

        // Level of a task = 0 without dependencies, else max(dep level) + 1.
        let mut level = vec![0usize; self.nodes.len()];
        let mut max_level = 0usize;
        for &index in &order {
            let mut lvl = 0usize;
            for dep in &self.nodes[index].deps {
                let dep_index = by_name[dep.as_str()];
                lvl = lvl.max(level[dep_index] + 1);
            }
            level[index] = lvl;
            max_level = max_level.max(lvl);
        }
        let mut levels: Vec<Vec<usize>> = vec![Vec::new(); max_level + 1];
        for &index in &order {
            levels[level[index]].push(index);
        }
        for bucket in &mut levels {
            bucket.sort_unstable();
        }

        Ok(Plan { by_name, levels })
    }

    /// Returns task names in a deterministic topological order.
    pub fn topological_order(&self) -> Result<Vec<String>, DagError> {
        let plan = self.plan()?;
        let mut names = Vec::new();
        for bucket in &plan.levels {
            for &index in bucket {
                names.push(self.nodes[index].name.clone());
            }
        }
        Ok(names)
    }

    /// Runs the graph on `jobs`, executing independent tasks in parallel.
    ///
    /// Returns [`DagError::TaskFailed`] for the first failed (or panicked) task in deterministic
    /// order; tasks that depend on a failure are skipped while independent branches still
    /// complete. The graph is immutable and may be run repeatedly.
    pub fn run(&self, jobs: &Jobs) -> Result<RunReport, DagError> {
        let _z = gwe_profiler::zone!("jobs/dag/run");
        self.run_with(|runnable| {
            if runnable.len() <= 1 {
                return runnable
                    .iter()
                    .map(|&index| (index, execute_task(&self.nodes[index].func, self.nodes[index].zone)))
                    .collect();
            }
            let results: Mutex<Vec<(usize, Result<(), TaskError>)>> =
                Mutex::new(Vec::with_capacity(runnable.len()));
            jobs.scope(|scope| {
                for &index in runnable {
                    let func = &self.nodes[index].func;
                    let zone = self.nodes[index].zone;
                    let results = &results;
                    scope.spawn(move |_| {
                        let _task = gwe_profiler::tracy_zone!(rayon, "worker/jobs/dag");
                        let result = execute_task(func, zone);
                        results
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((index, result));
                    });
                }
            });
            results
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        })
    }

    /// Runs the graph sequentially on the calling thread (baseline and tests).
    pub fn run_serial(&self) -> Result<RunReport, DagError> {
        let _z = gwe_profiler::zone!("jobs/dag/run_serial");
        self.run_with(|runnable| {
            runnable
                .iter()
                .map(|&index| {
                    (
                        index,
                        execute_task(&self.nodes[index].func, self.nodes[index].zone),
                    )
                })
                .collect()
        })
    }

    fn run_with(
        &self,
        execute: impl Fn(&[usize]) -> Vec<(usize, Result<(), TaskError>)>,
    ) -> Result<RunReport, DagError> {
        let start = Instant::now();
        let plan = self.plan()?;
        let n = self.nodes.len();

        enum State {
            Ok,
            Failed,
            Skipped,
        }
        let mut states: Vec<Option<State>> = (0..n).map(|_| None).collect();
        let mut executed = Vec::new();
        let mut skipped = Vec::new();
        let mut first_error: Option<DagError> = None;

        for bucket in &plan.levels {
            let mut runnable = Vec::new();
            for &index in bucket {
                let deps_ok = self.nodes[index]
                    .deps
                    .iter()
                    .all(|dep| matches!(states[plan.by_name[dep.as_str()]], Some(State::Ok)));
                if deps_ok {
                    runnable.push(index);
                } else {
                    states[index] = Some(State::Skipped);
                    skipped.push(self.nodes[index].name.clone());
                }
            }
            if runnable.is_empty() {
                continue;
            }

            let mut results = execute(&runnable);
            results.sort_by_key(|(index, _)| *index);
            for (index, result) in results {
                match result {
                    Ok(()) => {
                        states[index] = Some(State::Ok);
                        executed.push(self.nodes[index].name.clone());
                    }
                    Err(error) => {
                        states[index] = Some(State::Failed);
                        if first_error.is_none() {
                            first_error = Some(DagError::TaskFailed {
                                task: self.nodes[index].name.clone(),
                                error,
                            });
                        }
                    }
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(RunReport {
            executed,
            skipped,
            elapsed: start.elapsed(),
        })
    }
}

fn execute_task(func: &TaskFn, zone: &'static str) -> Result<(), TaskError> {
    let _z = gwe_profiler::zone!(zone);
    match catch_unwind(AssertUnwindSafe(|| func())) {
        Ok(result) => result,
        Err(payload) => Err(TaskError::new(format!(
            "task panicked: {}",
            panic_message(payload)
        ))),
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn empty_graph_runs_ok() {
        let graph = TaskGraph::new();
        let jobs = Jobs::new(2);
        let report = graph.run(&jobs).unwrap();
        assert!(report.executed.is_empty());
        assert!(report.skipped.is_empty());
        assert!(graph.is_empty());
        assert_eq!(graph.len(), 0);
        assert!(graph.topological_order().unwrap().is_empty());
        let serial = graph.run_serial().unwrap();
        assert!(serial.executed.is_empty());
    }

    #[test]
    fn linear_chain_runs_in_dependency_order() {
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut graph = TaskGraph::new();
        // Declare out of order to exercise the topological sort.
        {
            let log = Arc::clone(&log);
            graph.add_task("c", &["b"], move || {
                log.lock().unwrap().push("c");
                Ok(())
            });
        }
        {
            let log = Arc::clone(&log);
            graph.add_task("a", &[], move || {
                log.lock().unwrap().push("a");
                Ok(())
            });
        }
        {
            let log = Arc::clone(&log);
            graph.add_task("b", &["a"], move || {
                log.lock().unwrap().push("b");
                Ok(())
            });
        }
        let jobs = Jobs::new(4);
        let report = graph.run(&jobs).unwrap();
        assert_eq!(report.executed, vec!["a", "b", "c"]);
        assert_eq!(*log.lock().unwrap(), vec!["a", "b", "c"]);
        assert_eq!(graph.topological_order().unwrap(), vec!["a", "b", "c"]);
    }

    #[test]
    fn diamond_dependencies() {
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut graph = TaskGraph::new();
        let mut add = |name: &'static str, deps: &[&str]| {
            let log = Arc::clone(&log);
            graph.add_task(name, deps, move || {
                log.lock().unwrap().push(name);
                Ok(())
            });
        };
        add("a", &[]);
        add("b", &["a"]);
        add("c", &["a"]);
        add("d", &["b", "c"]);
        let jobs = Jobs::new(4);
        let report = graph.run(&jobs).unwrap();
        assert_eq!(report.executed[0], "a");
        assert_eq!(report.executed[3], "d");
        let order = log.lock().unwrap().clone();
        let pos = |name: &str| order.iter().position(|n| *n == name).unwrap();
        assert!(pos("a") < pos("b"));
        assert!(pos("a") < pos("c"));
        assert!(pos("b") < pos("d"));
        assert!(pos("c") < pos("d"));
        assert_eq!(order.len(), 4);
    }

    #[test]
    fn independent_tasks_run_in_parallel() {
        let graph_holder = Arc::new(Mutex::new(TaskGraph::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        {
            let mut graph = graph_holder.lock().unwrap();
            for name in ["t1", "t2", "t3", "t4"] {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                graph.add_task(name, &[], move || {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(120));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                });
            }
        }
        let graph = graph_holder.lock().unwrap();
        let jobs = Jobs::new(4);
        let start = Instant::now();
        let report = graph.run(&jobs).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(report.executed.len(), 4);
        assert_eq!(peak.load(Ordering::SeqCst), 4, "all four tasks should overlap");
        assert!(
            elapsed < Duration::from_millis(350),
            "4x120ms in parallel should finish well under serial 480ms, took {elapsed:?}"
        );

        // Serial baseline is genuinely sequential.
        let start = Instant::now();
        let serial = graph.run_serial().unwrap();
        let serial_elapsed = start.elapsed();
        assert_eq!(serial.executed.len(), 4);
        assert!(
            serial_elapsed >= Duration::from_millis(470),
            "serial run took {serial_elapsed:?}"
        );
    }

    #[test]
    fn cycle_is_reported() {
        let mut graph = TaskGraph::new();
        graph
            .add_task("a", &["b"], || Ok(()))
            .add_task("b", &["a"], || Ok(()));
        let jobs = Jobs::new(2);
        assert_eq!(graph.run(&jobs).unwrap_err(), DagError::Cycle);
        assert_eq!(graph.topological_order().unwrap_err(), DagError::Cycle);
        assert_eq!(graph.run_serial().unwrap_err(), DagError::Cycle);
    }

    #[test]
    fn self_dependency_is_a_cycle() {
        let mut graph = TaskGraph::new();
        graph.add_task("loop", &["loop"], || Ok(()));
        assert_eq!(graph.topological_order().unwrap_err(), DagError::Cycle);
    }

    #[test]
    fn duplicate_task_name_is_reported() {
        let mut graph = TaskGraph::new();
        graph.add_task("dup", &[], || Ok(()));
        graph.add_task("dup", &[], || Ok(()));
        let jobs = Jobs::new(2);
        assert_eq!(
            graph.run(&jobs).unwrap_err(),
            DagError::DuplicateTask("dup".to_owned())
        );
    }

    #[test]
    fn unknown_dependency_is_reported() {
        let mut graph = TaskGraph::new();
        graph.add_task("a", &["missing"], || Ok(()));
        let jobs = Jobs::new(2);
        assert_eq!(
            graph.run(&jobs).unwrap_err(),
            DagError::UnknownDependency {
                task: "a".to_owned(),
                dependency: "missing".to_owned()
            }
        );
    }

    #[test]
    fn failed_task_skips_dependents_but_not_independent_branch() {
        let ran_after_failure = Arc::new(AtomicUsize::new(0));
        let independent_ran = Arc::new(AtomicUsize::new(0));
        let mut graph = TaskGraph::new();
        graph.add_task("load", &[], || Err(TaskError::new("disk on fire")));
        {
            let counter = Arc::clone(&ran_after_failure);
            graph.add_task("init", &["load"], move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        {
            let counter = Arc::clone(&ran_after_failure);
            graph.add_task("boot", &["init"], move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        {
            let counter = Arc::clone(&independent_ran);
            graph.add_task("audio", &[], move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        let jobs = Jobs::new(3);
        let err = graph.run(&jobs).unwrap_err();
        assert_eq!(
            err,
            DagError::TaskFailed {
                task: "load".to_owned(),
                error: TaskError::new("disk on fire")
            }
        );
        assert_eq!(ran_after_failure.load(Ordering::SeqCst), 0);
        assert_eq!(independent_ran.load(Ordering::SeqCst), 1);
        assert!(err.to_string().contains("load"));
    }

    #[test]
    fn panicking_task_becomes_error_and_siblings_still_run() {
        let sibling = Arc::new(AtomicUsize::new(0));
        let mut graph = TaskGraph::new();
        graph.add_task("boom", &[], || -> Result<(), TaskError> {
            panic!("kaboom");
        });
        {
            let sibling = Arc::clone(&sibling);
            graph.add_task("ok", &[], move || {
                sibling.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        graph.add_task("after_boom", &["boom"], || Ok(()));
        let jobs = Jobs::new(3);
        let err = graph.run(&jobs).unwrap_err();
        match err {
            DagError::TaskFailed { task, error } => {
                assert_eq!(task, "boom");
                assert!(error.message().contains("kaboom"), "{error}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(sibling.load(Ordering::SeqCst), 1);

        // Sequential execution reports the panic the same way.
        let serial = graph.run_serial().unwrap_err();
        assert!(matches!(serial, DagError::TaskFailed { ref task, .. } if task == "boom"));
    }

    #[test]
    fn graph_can_be_run_repeatedly() {
        let runs = Arc::new(AtomicUsize::new(0));
        let mut graph = TaskGraph::new();
        {
            let runs = Arc::clone(&runs);
            graph.add_task("a", &[], move || {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        {
            let runs = Arc::clone(&runs);
            graph.add_task("b", &["a"], move || {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        let jobs = Jobs::new(2);
        for expected_runs in 1..=3 {
            let report = graph.run(&jobs).unwrap();
            assert_eq!(report.executed, vec!["a", "b"]);
            assert_eq!(runs.load(Ordering::SeqCst), expected_runs * 2);
        }
        let report = graph.run_serial().unwrap();
        assert_eq!(report.executed, vec!["a", "b"]);
        assert_eq!(runs.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn report_has_deterministic_order_for_wide_graph() {
        let mut graph = TaskGraph::new();
        for i in 0..16 {
            graph.add_task(format!("root{i}"), &[], || Ok(()));
        }
        for i in 0..16 {
            graph.add_task(format!("leaf{i}"), &[&format!("root{i}")], || Ok(()));
        }
        let jobs = Jobs::new(4);
        let expected = graph.topological_order().unwrap();
        for _ in 0..3 {
            let report = graph.run(&jobs).unwrap();
            assert_eq!(report.executed, expected);
        }
    }
}
