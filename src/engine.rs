//! Task execution engine: owns the task list, plan cache, and the
//! per-module run/queue bookkeeping needed to keep at most one task running
//! (and at most one more queued) per module directory.
//!
//! Shared by the TUI (via `App::engine`, polled non-blocking through
//! `drain_events`) and headless mode (polled blocking through `next_update`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};

use crate::plan_cache::{PlanCache, PlanHandle};
use crate::runner::spawn_task;
use crate::task::{Origin, Task, TaskEvent, TaskEventReceiver, TaskEventSender, TaskStatus};

/// Parameters for a task that is queued behind a running task on the same module.
struct QueuedTask {
    task_id: usize,
    command: String,
    args: Vec<String>,
    /// The plan fd the child needs when this task eventually spawns (a
    /// plan's output fd or an apply's input fd). The clone held here pins
    /// the fd number so the `/dev/fd/N` baked into `args` stays valid.
    plan_fd: Option<PlanHandle>,
}

/// Everything needed to enqueue a new task.
pub struct TaskSpec {
    pub module_path: PathBuf,
    pub module_name: String,
    pub command: String,
    pub args: Vec<String>,
    /// For plan tasks: the anonymous file terraform writes via `-out /dev/fd/N`.
    pub plan_output: Option<PlanHandle>,
    /// The `-target=` addresses this task was scoped to (any command). Empty =
    /// untargeted. For plan tasks it is also registered into the plan cache
    /// alongside `plan_output`.
    pub targets: Vec<String>,
    /// For apply tasks consuming a cached plan: dropped (fd closed) once the
    /// task reaches a terminal state.
    pub apply_plan: Option<PlanHandle>,
    pub origin: Origin,
}

/// A processed engine event, returned to headless mode so it can print lines as
/// they come. The TUI reads `tasks` instead.
#[derive(Debug, Clone, Copy)]
pub enum EngineUpdate {
    Started,
    Line { task_id: usize },
    Finished,
}

/// Owns task execution: the task list, the plan cache, and per-module
/// run/queue state. At most one task runs per module at a time; at most one
/// more is queued behind it (a new enqueue replaces and cancels any
/// previously-queued task for that module).
pub struct TaskEngine {
    pub tasks: Vec<Task>,
    /// In-session plan cache; plans live in anonymous fds, never on disk.
    pub plan_cache: PlanCache,
    next_task_id: usize,
    event_tx: TaskEventSender,
    event_rx: TaskEventReceiver,
    semaphore: Arc<Semaphore>,
    binary: String,
    /// Modules that currently have a running task.
    running_modules: HashSet<PathBuf>,
    /// At most one pending task per module, waiting for the running task to
    /// finish. A new enqueue replaces (and cancels) any existing entry.
    module_queues: HashMap<PathBuf, QueuedTask>,
    /// Set by `shutdown` and never cleared: from then on nothing new spawns.
    shutting_down: bool,
}

impl TaskEngine {
    pub fn new(binary: String, parallelism: usize) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            tasks: Vec::new(),
            plan_cache: PlanCache::new(),
            next_task_id: 0,
            event_tx,
            event_rx,
            // `Semaphore::new` panics above its own maximum.
            semaphore: Arc::new(Semaphore::new(parallelism.min(Semaphore::MAX_PERMITS))),
            binary,
            running_modules: HashSet::new(),
            module_queues: HashMap::new(),
            shutting_down: false,
        }
    }

    /// Push a task onto `self.tasks` and either start it immediately (if the
    /// module is idle) or slot it as the single pending task for the module
    /// (replacing and cancelling any previously-queued task). Returns the
    /// new task's id.
    ///
    /// Once `shutdown` has been called the task is recorded as `Cancelled`
    /// and never spawns.
    pub fn push_task(&mut self, spec: TaskSpec) -> usize {
        let task_id = self.next_task_id;
        self.next_task_id += 1;

        if self.shutting_down {
            // The spec's plan handles drop here (fd closed): a terminal row
            // must not hold one.
            self.tasks.push(Task {
                id: task_id,
                module_path: spec.module_path,
                module_name: spec.module_name,
                command: spec.command,
                status: TaskStatus::Cancelled,
                output_lines: Vec::new(),
                started_at: None,
                finished_at: Some(std::time::Instant::now()),
                plan_output: None,
                targets: spec.targets,
                apply_plan: None,
                resource_counts: None,
                cancel_handle: None,
                origin: spec.origin,
            });
            return task_id;
        }

        let child_fd = spec.plan_output.clone().or_else(|| spec.apply_plan.clone());

        self.tasks.push(Task {
            id: task_id,
            module_path: spec.module_path.clone(),
            module_name: spec.module_name.clone(),
            command: spec.command.clone(),
            status: TaskStatus::Pending,
            output_lines: Vec::new(),
            started_at: None,
            finished_at: None,
            plan_output: spec.plan_output,
            targets: spec.targets,
            apply_plan: spec.apply_plan,
            resource_counts: None,
            cancel_handle: None,
            origin: spec.origin,
        });

        if !self.running_modules.contains(&spec.module_path) {
            // Module is idle: start immediately.
            self.running_modules.insert(spec.module_path.clone());
            let handle = spawn_task(
                task_id,
                spec.module_path,
                self.binary.clone(),
                spec.command,
                spec.args,
                child_fd,
                self.event_tx.clone(),
                self.semaphore.clone(),
            );
            if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                t.cancel_handle = Some(handle);
            }
        } else if let Some(old) = self.module_queues.insert(
            spec.module_path,
            QueuedTask {
                task_id,
                command: spec.command,
                args: spec.args,
                plan_fd: child_fd,
            },
        ) {
            // Module is busy: slot as the single pending task, cancelling any
            // previously-queued task that hasn't started yet. The displaced
            // task's plan handles drop with it (fd closed, bytes reclaimed).
            if let Some(t) = self.tasks.iter_mut().find(|t| t.id == old.task_id) {
                t.status = TaskStatus::Cancelled;
                t.finished_at = Some(std::time::Instant::now());
                t.plan_output = None;
                t.apply_plan = None;
            }
        }

        task_id
    }

    /// Drain all currently-pending task events (non-blocking). Used by the TUI.
    pub fn drain_events(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            self.apply_event(event);
        }
    }

    /// Wait for the next task event (blocking). Used by headless mode.
    /// Returns `None` once the event channel has closed (all senders dropped).
    pub async fn next_update(&mut self) -> Option<EngineUpdate> {
        loop {
            let event = self.event_rx.recv().await?;
            if let Some(update) = self.apply_event(event) {
                return Some(update);
            }
            // Stale-Finished events (see apply_event) produce no update;
            // keep waiting for the next one instead of returning None early.
        }
    }

    /// Apply a single raw task event to `self.tasks` (and plan cache / queue
    /// bookkeeping), returning the corresponding `EngineUpdate` — or `None`
    /// for a stale `Finished` event that should be skipped entirely.
    fn apply_event(&mut self, event: TaskEvent) -> Option<EngineUpdate> {
        match event {
            TaskEvent::Started { task_id, at } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    // A cancel can land before this event is read. Going back
                    // to `Running` would hide the task from `force_shutdown`
                    // and record it as failed instead of cancelled.
                    if task.status == TaskStatus::Pending {
                        task.status = TaskStatus::Running;
                    }
                    task.started_at = Some(at);
                }
                Some(EngineUpdate::Started)
            }
            TaskEvent::Line { task_id, line } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    task.read_counts(&line);
                    task.output_lines.push(line);
                }
                Some(EngineUpdate::Line { task_id })
            }
            TaskEvent::Finished {
                task_id,
                success,
                at,
            } => {
                // Skip stale Finished events for tasks that were already
                // fully cancelled (e.g. task completed just before SIGINT).
                // Cancelling tasks are NOT skipped — we need the event to
                // transition them to Cancelled and clean up the module queue.
                // This check (and the early return) must happen before ANY
                // bookkeeping below, including module-queue dequeue.
                let already_cancelled = self
                    .tasks
                    .iter()
                    .find(|t| t.id == task_id)
                    .map(|t| t.status == TaskStatus::Cancelled)
                    .unwrap_or(false);
                if already_cancelled {
                    return None;
                }

                let is_cancelling = self
                    .tasks
                    .iter()
                    .find(|t| t.id == task_id)
                    .map(|t| t.status == TaskStatus::Cancelling)
                    .unwrap_or(false);

                let mut plan_to_register = None;
                let mut module_path = None;
                let mut plan_is_stale = false;
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    module_path = Some(task.module_path.clone());
                    // An interrupted task that still exited with success did
                    // its work, so this does not look at `is_cancelling`.
                    plan_is_stale = success && task.changed_state();
                    // Terminal task rows must not retain plan handles: they
                    // live forever as session history, and a lingering clone
                    // would pin the fd open past cache eviction.
                    task.apply_plan = None;
                    let plan_output = task.plan_output.take();
                    if success && !is_cancelling {
                        if let Some(handle) = plan_output {
                            plan_to_register = Some((
                                task.module_path.clone(),
                                handle,
                                task.id,
                                task.targets.clone(),
                                task.origin,
                                task.resource_counts.clone().filter(|c| c.has_summary),
                            ));
                        }
                    }
                    task.cancel_handle = None;
                    task.status = if is_cancelling {
                        TaskStatus::Cancelled
                    } else if success {
                        TaskStatus::Success
                    } else {
                        TaskStatus::Failed
                    };
                    task.finished_at = Some(at);
                    // An apply that did not get to its own summary still has
                    // the counts of its `Plan:` line: what it meant to do.
                    // Next to `failed` they would read as what it did.
                    if task.status != TaskStatus::Success
                        && matches!(task.command.as_str(), "apply" | "destroy")
                        && !task.resource_counts.as_ref().is_some_and(|c| c.applied)
                    {
                        task.resource_counts = None;
                    }
                }

                // Register the plan now that the mutable borrow is released.
                if let Some((mp, handle, id, targets, origin, changes)) = plan_to_register {
                    self.plan_cache
                        .register(mp, handle, id, targets, origin, changes)
                        .created_at = at;
                }

                // Dequeue the next task for this module, or mark it idle.
                if let Some(path) = module_path {
                    // Whatever is cached was planned before this task ran, as a
                    // module runs one at a time: terraform would refuse it. A
                    // plan queued behind this task is not cached yet.
                    if plan_is_stale {
                        self.plan_cache.take(&path);
                    }
                    if let Some(queued) = self.module_queues.remove(&path) {
                        let handle = spawn_task(
                            queued.task_id,
                            path.clone(),
                            self.binary.clone(),
                            queued.command,
                            queued.args,
                            queued.plan_fd,
                            self.event_tx.clone(),
                            self.semaphore.clone(),
                        );
                        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == queued.task_id) {
                            t.cancel_handle = Some(handle);
                        }
                    } else {
                        self.running_modules.remove(&path);
                    }
                }

                Some(EngineUpdate::Finished)
            }
        }
    }

    /// Cancel a single task by ID.
    ///
    /// - Queued (not yet spawned): removed from the module queue immediately.
    /// - Pending/Running (spawned, first call): sends SIGINT for graceful
    ///   shutdown; status becomes `Cancelling`. Module cleanup happens when
    ///   the process actually exits (via the `Finished` event in `apply_event`).
    /// - Cancelling (spawned, second call): sends SIGKILL immediately.
    pub fn cancel_task(&mut self, task_id: usize) {
        let (status, module_path) = match self.tasks.iter().find(|t| t.id == task_id) {
            Some(t) => (t.status.clone(), t.module_path.clone()),
            None => return,
        };

        if status.is_terminal() {
            return;
        }

        // Case 1: task is queued (not yet spawned).
        if let Some(queued) = self.module_queues.get(&module_path) {
            if queued.task_id == task_id {
                self.module_queues.remove(&module_path);
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    t.status = TaskStatus::Cancelled;
                    t.finished_at = Some(std::time::Instant::now());
                    // Drop plan handles: fd closes, bytes are reclaimed.
                    t.plan_output = None;
                    t.apply_plan = None;
                }
                return;
            }
        }

        // Case 2: already cancelling — escalate to SIGKILL.
        if status == TaskStatus::Cancelling {
            if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                if let Some(handle) = t.cancel_handle.as_mut() {
                    handle.force_kill();
                }
            }
            return;
        }

        // Case 3: spawned and running — send SIGINT, enter Cancelling state.
        // Module queue cleanup is deferred until the Finished event arrives.
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
            if let Some(handle) = t.cancel_handle.as_mut() {
                handle.cancel();
            }
            t.status = TaskStatus::Cancelling;
        }
    }

    /// Begin shutting the engine down: the first cancel level for every
    /// active task (SIGINT to what is running, queued tasks dropped), and no
    /// new task spawns from here on — a follow-up a front end chains off a
    /// `Finished` update would otherwise outlive the shutdown that was meant
    /// to end it. Tasks already `Cancelling` are left alone, so calling this
    /// again never escalates. Both front ends leave through here; the caller
    /// keeps draining events until `has_active_tasks` is false.
    pub fn shutdown(&mut self) {
        self.shutting_down = true;
        let ids: Vec<usize> = self
            .tasks
            .iter()
            .filter(|t| !t.status.is_terminal() && t.status != TaskStatus::Cancelling)
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.cancel_task(id);
        }
    }

    /// Escalate a shutdown: SIGKILL every task still `Cancelling`. A task
    /// that was never interrupted is not touched — the engine never sends
    /// SIGKILL first — so this is a no-op before `shutdown`.
    pub fn force_shutdown(&mut self) {
        let ids: Vec<usize> = self
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Cancelling)
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.cancel_task(id);
        }
    }

    /// True once `shutdown` has been called.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// True if a task for `path` is waiting behind the one running there,
    /// which the next task pushed for it would displace.
    pub fn has_queued(&self, path: &std::path::Path) -> bool {
        self.module_queues.contains_key(path)
    }

    /// The task waiting behind the one running in `path`, if any.
    pub fn queued_task(&self, path: &std::path::Path) -> Option<&Task> {
        self.task(self.module_queues.get(path)?.task_id)
    }

    /// The task that tells how things stand in `path`, out of those with id
    /// `from` or higher: the one running there, however many came after it;
    /// else the last that ran; else, if all were cancelled before they could
    /// start, the last of them. Ids go up, and a module's tasks run in order.
    ///
    /// Drawn for every row on every frame, so it stops at the first task that
    /// started, from the end: those before it are over.
    pub fn module_task(&self, path: &Path, from: usize) -> Option<&Task> {
        let mut waiting = None;
        let mut newest = None;
        for task in self.module_tasks(path, from, usize::MAX).rev() {
            newest = newest.or(Some(task));
            let active = !task.status.is_terminal();
            if task.started_at.is_some() {
                return if active {
                    Some(task)
                } else {
                    waiting.or(Some(task))
                };
            }
            if active {
                waiting = Some(task);
            }
        }
        waiting.or(newest)
    }

    /// The tasks of `path` with an id in `from..to`, oldest first.
    fn module_tasks(
        &self,
        path: &Path,
        from: usize,
        to: usize,
    ) -> impl DoubleEndedIterator<Item = &Task> + Clone {
        let start = self.tasks.partition_point(|t| t.id < from);
        let end = self.tasks.partition_point(|t| t.id < to);
        let tasks = self.tasks.get(start..end).unwrap_or_default().iter();
        // As strings: a module's path is always spelled the same, and `Path`
        // compares component by component, which is many times slower.
        let path = path.as_os_str().to_owned();
        tasks.filter(move |t| t.module_path.as_os_str() == path)
    }

    /// The last task that failed in `shown`'s module before it, from id `from`
    /// on, unless the same command has finished there since: then that result is
    /// the one that counts. Untargeted, it also stands for a targeted one.
    pub fn failure_before(&self, shown: &Task, from: usize) -> Option<&Task> {
        let path = &shown.module_path;
        let mut failed = self
            .module_tasks(path, from, shown.id)
            .filter(|t| t.status == TaskStatus::Failed);
        failed.rfind(|t| {
            !self.module_tasks(path, t.id + 1, usize::MAX).any(|later| {
                later.command == t.command
                    && matches!(later.status, TaskStatus::Success | TaskStatus::Failed)
                    && (later.targets.is_empty() || later.targets == t.targets)
            })
        })
    }

    /// The id the next task will get.
    pub fn next_task_id(&self) -> usize {
        self.next_task_id
    }

    pub fn task(&self, id: usize) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == id)
    }

    /// True if any task is still Pending or Running (i.e. not yet terminal).
    pub fn has_active_tasks(&self) -> bool {
        self.tasks.iter().any(|t| !t.status.is_terminal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Same module, three tasks pushed back-to-back: the first runs
    /// immediately, the second is queued, and the third displaces (cancels)
    /// the second before it ever starts. After draining, the first and third
    /// should both complete successfully; the second stays Cancelled.
    #[cfg(unix)]
    #[tokio::test]
    async fn same_module_queue_replaces_displaced_task() {
        let tmp = tempfile::tempdir().unwrap();
        let module_path = tmp.path().to_path_buf();

        let mut engine = TaskEngine::new("echo".to_string(), 1);

        let spec = |command: &str| TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: command.to_string(),
            args: Vec::new(),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        };

        let a = engine.push_task(spec("a"));
        let b = engine.push_task(spec("b"));
        let c = engine.push_task(spec("c"));

        // b was displaced by c before it ever started running.
        assert_eq!(engine.task(b).unwrap().status, TaskStatus::Cancelled);
        assert_eq!(engine.task(c).unwrap().status, TaskStatus::Pending);

        let drain = async {
            while engine.has_active_tasks() {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");

        assert_eq!(engine.task(a).unwrap().status, TaskStatus::Success);
        assert_eq!(engine.task(c).unwrap().status, TaskStatus::Success);
        assert_eq!(engine.task(b).unwrap().status, TaskStatus::Cancelled);
    }

    /// A successful plan task moves its handle into the plan cache; the task
    /// row itself keeps no clone (terminal rows must not pin fds open).
    #[cfg(unix)]
    #[tokio::test]
    async fn successful_plan_registers_handle_in_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let module_path = tmp.path().to_path_buf();

        let mut engine = TaskEngine::new("echo".to_string(), 1);
        let handle = PlanHandle::anonymous().unwrap();

        let id = engine.push_task(TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: "plan".to_string(),
            args: vec!["-out".to_string(), handle.dev_fd_path()],
            plan_output: Some(handle.clone()),
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        });

        let drain = async {
            while engine.has_active_tasks() {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");

        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Success);
        let entry = engine
            .plan_cache
            .get(&module_path)
            .expect("plan not cached");
        assert_eq!(entry.task_id, id);
        assert!(engine.task(id).unwrap().plan_output.is_none());
        // Only the test's clone and the cache's clone remain.
        assert_eq!(handle.ref_count(), 2);
    }

    /// A task that changed the state drops the plan made before it, which
    /// terraform would refuse as stale. One that changed nothing, or failed,
    /// leaves it. `sh destroy` runs the file `destroy` in the module.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_changed_state_drops_the_plan_made_before() {
        for (command, script, kept) in [
            (
                "destroy",
                "echo 'Destroy complete! Resources: 2 destroyed.'",
                false,
            ),
            (
                "destroy",
                "echo 'Destroy complete! Resources: 0 destroyed.'",
                true,
            ),
            (
                "destroy",
                "echo 'Plan: 0 to add, 0 to change, 2 to destroy.'; exit 1",
                true,
            ),
            (
                "apply",
                "echo 'Apply complete! Resources: 0 added, 1 changed, 0 destroyed.'",
                false,
            ),
            (
                "state",
                "echo 'Successfully removed 1 resource instance(s).'",
                false,
            ),
            (
                "taint",
                "echo 'Resource instance a has been marked as tainted.'",
                false,
            ),
            ("init", "echo ok", true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("plan"), "echo planned").unwrap();
            std::fs::write(tmp.path().join(command), script).unwrap();
            let spec = |command: &str| TaskSpec {
                command: command.to_string(),
                args: Vec::new(),
                ..sh_spec(tmp.path(), "")
            };
            let plan = || TaskSpec {
                plan_output: Some(PlanHandle::anonymous().unwrap()),
                ..spec("plan")
            };
            let mut engine = TaskEngine::new("sh".to_string(), 1);
            let before = engine.push_task(plan());
            engine.push_task(spec(command));
            settle(&mut engine).await;
            let cached = engine.plan_cache.get(tmp.path()).map(|p| p.task_id);
            assert_eq!(cached, kept.then_some(before), "{command}: {script}");

            // A plan queued behind it is of the state it left.
            engine.push_task(spec(command));
            let after = engine.push_task(plan());
            settle(&mut engine).await;
            let cached = engine.plan_cache.get(tmp.path()).map(|p| p.task_id);
            assert_eq!(cached, Some(after), "{command}: {script}");
        }
    }

    /// terraform finishes a `state rm` in spite of an interrupt. The task is
    /// cancelled, and the plan from before is as stale as without one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_task_that_did_its_work_drops_the_plan() {
        for (exit, kept) in [(0, false), (1, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let script = format!("trap '' INT; echo ready; sleep 0.2; exit {exit}");
            std::fs::write(tmp.path().join("state"), script).unwrap();
            let mut engine = TaskEngine::new("sh".to_string(), 1);
            let handle = PlanHandle::anonymous().unwrap();
            let dir = tmp.path().to_path_buf();
            let cache = &mut engine.plan_cache;
            cache.register(dir, handle, 99, Vec::new(), Origin::User, None);
            let id = engine.push_task(TaskSpec {
                command: "state".to_string(),
                args: Vec::new(),
                ..sh_spec(tmp.path(), "")
            });
            wait_for_line(&mut engine, id, "ready").await;
            engine.cancel_task(id);
            settle(&mut engine).await;
            assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelled);
            assert_eq!(engine.plan_cache.get(tmp.path()).is_some(), kept, "{exit}");
        }
    }

    /// Only the command's own summary counts, not one quoted in a value or a
    /// warning below it. The outputs are as tofu prints them. `sh plan`
    /// runs the file `plan` in the module's directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_commands_own_summary_counts() {
        let plan = "\x1b[1mPlan:\x1b[0m 0 to add, 0 to change, 2 to destroy.\n\x1b[0m\n";
        let done =
            "\x1b[0m\x1b[1m\x1b[32m\nApply complete! Resources: 1 added, 0 changed, 2 destroyed.\n";
        let none = "\x1b[0m\x1b[1m\x1b[32mNo changes.\x1b[0m\x1b[1m Your infrastructure matches.\n";
        let outputs = "Changes to Outputs:\n  + a = <<-EOT\n        No changes.\n    EOT\n\n\
                       You can apply this plan to save these new output values to the OpenTofu\n";
        // Below a plan without colour, or among the values after an apply.
        let quoted = "Warning: Check block assertion failed\n\nNo changes. All is well.\n\
                      Plan: 9 to add, 9 to change, 9 to destroy.\n\
                      Apply complete! Resources: 9 added, 9 changed, 9 destroyed.\n\
                      You can apply this plan to save these new output values\n";
        for (command, own, expected) in [
            ("plan", plan.to_string(), "+0 -2"),
            ("plan", none.to_string(), "no changes"),
            ("plan", outputs.to_string(), "outputs only"),
            ("apply", format!("{plan}{done}"), "+1 -2"),
            (
                "apply",
                format!("{plan}No changes. A warning.\n{done}"),
                "+1 -2",
            ),
            // A saved plan is not shown again.
            ("apply", done.to_string(), "+1 -2"),
            ("destroy", format!("{plan}{done}"), "+1 -2"),
            ("validate", String::new(), "none"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("out"), format!("{own}{quoted}")).unwrap();
            std::fs::write(tmp.path().join(command), "cat out").unwrap();
            let mut engine = TaskEngine::new("sh".to_string(), 1);
            let id = engine.push_task(TaskSpec {
                command: command.to_string(),
                args: Vec::new(),
                ..sh_spec(tmp.path(), "")
            });
            settle(&mut engine).await;
            let got = match &engine.task(id).unwrap().resource_counts {
                None => "none".to_string(),
                Some(c) if c.no_changes => "no changes".to_string(),
                Some(c) if c.outputs_only => "outputs only".to_string(),
                Some(c) => format!("+{} -{}", c.add, c.destroy),
            };
            assert_eq!(got, expected, "{command}: {own:?}");
        }
    }

    /// Times are when the task started and ended, not when the front end got
    /// round to reading about it. A binary that can't be spawned has both too.
    #[cfg(unix)]
    #[tokio::test]
    async fn times_do_not_depend_on_when_events_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        for binary in ["echo", "rug-test-no-such-binary"] {
            let mut engine = TaskEngine::new(binary.to_string(), 1);
            let id = engine.push_task(TaskSpec {
                module_path: tmp.path().to_path_buf(),
                module_name: "m".to_string(),
                command: "plan".to_string(),
                args: Vec::new(),
                plan_output: Some(PlanHandle::anonymous().unwrap()),
                targets: Vec::new(),
                apply_plan: None,
                origin: Origin::User,
            });

            // Started, one line of output, Finished: all sent, none read.
            let all_sent = async {
                while engine.event_rx.len() < 3 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), all_sent)
                .await
                .expect("task did not finish within 10s");
            let read_at = std::time::Instant::now();
            engine.drain_events();

            let task = engine.task(id).unwrap();
            assert!(task.status.is_terminal(), "{binary}");
            assert!(task.started_at.unwrap() < task.finished_at.unwrap());
            assert!(task.finished_at.unwrap() <= read_at, "{binary}");
            if let Some(plan) = engine.plan_cache.get(tmp.path()) {
                assert_eq!(Some(plan.created_at), task.finished_at);
            }
            assert_eq!(
                engine.plan_cache.entry_count(),
                usize::from(binary == "echo")
            );
        }
    }

    /// What an apply planned is not what it did: unless it printed its own
    /// summary, one that failed has no counts. A failed plan keeps them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_apply_does_not_show_its_plan_as_done() {
        let plan = "Plan: 0 to add, 0 to change, 2 to destroy.";
        let done = "Destroy complete! Resources: 1 destroyed.";
        for (command, second, expected) in [
            ("apply", "Error: no", None),
            ("destroy", "Error: no", None),
            ("destroy", done, Some(1)),
            ("plan", "Error: no", Some(2)),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let script = format!("echo '{plan}'; echo '{second}'; exit 1");
            std::fs::write(tmp.path().join(command), script).unwrap();
            let mut engine = TaskEngine::new("sh".to_string(), 1);
            let id = engine.push_task(TaskSpec {
                command: command.to_string(),
                args: Vec::new(),
                ..sh_spec(tmp.path(), "")
            });
            let drain = async {
                while engine.has_active_tasks() {
                    engine.next_update().await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), drain)
                .await
                .expect("engine did not settle within 10s");
            let task = engine.task(id).unwrap();
            assert_eq!(task.status, TaskStatus::Failed);
            let destroyed = task.resource_counts.as_ref().map(|c| c.destroy);
            assert_eq!(destroyed, expected, "{command}: {second}");
        }
    }

    /// A failed plan registers nothing, and every clone of its handle is
    /// dropped (fd closed) once the task is terminal.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_plan_registers_nothing_and_drops_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let module_path = tmp.path().to_path_buf();

        let mut engine = TaskEngine::new("false".to_string(), 1);
        let handle = PlanHandle::anonymous().unwrap();

        let id = engine.push_task(TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: "plan".to_string(),
            args: Vec::new(),
            plan_output: Some(handle.clone()),
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        });

        let drain = async {
            while engine.has_active_tasks() {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");

        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Failed);
        assert!(engine.plan_cache.get(&module_path).is_none());
        // Only the test's clone remains: engine and runner dropped theirs.
        assert_eq!(handle.ref_count(), 1);
    }

    /// A queued apply displaced before it starts drops its plan handle
    /// without spawning anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn displaced_queued_apply_drops_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let module_path = tmp.path().to_path_buf();

        let mut engine = TaskEngine::new("echo".to_string(), 1);
        let handle = PlanHandle::anonymous().unwrap();

        let _a = engine.push_task(TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: "a".to_string(),
            args: Vec::new(),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        });
        // Queued behind a; carries a cached-plan handle.
        let b = engine.push_task(TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: "apply".to_string(),
            args: vec![handle.dev_fd_path()],
            plan_output: None,
            targets: Vec::new(),
            apply_plan: Some(handle.clone()),
            origin: Origin::User,
        });
        // Displaces b before it ever starts.
        let _c = engine.push_task(TaskSpec {
            module_path: module_path.clone(),
            module_name: "m".to_string(),
            command: "c".to_string(),
            args: Vec::new(),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        });

        assert_eq!(engine.task(b).unwrap().status, TaskStatus::Cancelled);
        // b's task row and the displaced queue slot both released their
        // clones; only the test's clone remains.
        assert_eq!(handle.ref_count(), 1);

        let drain = async {
            while engine.has_active_tasks() {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");
    }

    /// A `sh -c <script>` task in `dir`: the engine runs `binary command
    /// args…`, so the binary is `sh` and the command is `-c`.
    #[cfg(unix)]
    fn sh_spec(dir: &std::path::Path, script: &str) -> TaskSpec {
        TaskSpec {
            module_path: dir.to_path_buf(),
            module_name: "m".to_string(),
            command: "-c".to_string(),
            args: vec![script.to_string()],
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        }
    }

    /// Drain updates until task `id` has printed `line`, so a test only
    /// signals a child whose traps are already installed.
    #[cfg(unix)]
    async fn wait_for_line(engine: &mut TaskEngine, id: usize, line: &str) {
        let wait = async {
            while !engine
                .task(id)
                .unwrap()
                .output_lines
                .iter()
                .any(|l| l == line)
            {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("child did not print the expected line within 10s");
    }

    /// Drain updates until nothing is active.
    #[cfg(unix)]
    async fn settle(engine: &mut TaskEngine) {
        let drain = async {
            while engine.has_active_tasks() {
                engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");
    }

    /// Keep draining for `window`; used to show a task is *still* running.
    #[cfg(unix)]
    async fn drain_for(engine: &mut TaskEngine, window: Duration) {
        let _ = tokio::time::timeout(window, async {
            loop {
                engine.next_update().await;
            }
        })
        .await;
    }

    /// The first cancel is an interrupt the child can act on: it runs its
    /// cleanup, its output keeps streaming, and the task ends `Cancelled`
    /// (not `Success`, even though the child exited 0).
    #[cfg(unix)]
    #[tokio::test]
    async fn first_cancel_interrupts_and_lets_the_child_clean_up() {
        let tmp = tempfile::tempdir().unwrap();
        let mut engine = TaskEngine::new("sh".to_string(), 1);
        let id = engine.push_task(sh_spec(
            tmp.path(),
            "trap 'echo released; exit 0' INT; echo ready; while :; do sleep 0.05; done",
        ));
        wait_for_line(&mut engine, id, "ready").await;

        engine.cancel_task(id);
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelling);
        settle(&mut engine).await;

        let task = engine.task(id).unwrap();
        assert_eq!(task.status, TaskStatus::Cancelled);
        assert!(task.output_lines.iter().any(|l| l == "released"));
    }

    /// Cancel escalation: a child that ignores SIGINT survives the first
    /// cancel (so level one really is not a kill) and stays `Cancelling`;
    /// only the second cancel SIGKILLs it.
    #[cfg(unix)]
    #[tokio::test]
    async fn second_cancel_escalates_to_sigkill() {
        let tmp = tempfile::tempdir().unwrap();
        let mut engine = TaskEngine::new("sh".to_string(), 1);
        let id = engine.push_task(sh_spec(tmp.path(), "trap '' INT; echo ready; sleep 30"));
        wait_for_line(&mut engine, id, "ready").await;

        engine.cancel_task(id);
        drain_for(&mut engine, Duration::from_millis(300)).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelling);

        engine.cancel_task(id);
        settle(&mut engine).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelled);
    }

    /// A cancel issued before the engine has read the task's `Started` event
    /// sticks: the task can still be force-killed and ends `Cancelled`.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_before_started_is_read_is_not_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("up");
        let mut engine = TaskEngine::new("sh".to_string(), 1);
        let id = engine.push_task(sh_spec(tmp.path(), "trap '' INT; : > up; sleep 30"));
        // Wait for the child without draining, so `Started` stays unread.
        let up = async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), up)
            .await
            .expect("child did not start within 10s");

        engine.shutdown();
        drain_for(&mut engine, Duration::from_millis(200)).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelling);
        engine.force_shutdown();
        settle(&mut engine).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelled);
    }

    /// A child that exited but left a background process holding its output
    /// pipes does not make the task uncancellable.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_ends_a_task_whose_pipes_are_held_open() {
        let tmp = tempfile::tempdir().unwrap();
        let mut engine = TaskEngine::new("sh".to_string(), 1);
        let id = engine.push_task(sh_spec(tmp.path(), "sleep 30 & echo $!; echo ready"));
        wait_for_line(&mut engine, id, "ready").await;
        drain_for(&mut engine, Duration::from_millis(300)).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Running);

        engine.cancel_task(id);
        settle(&mut engine).await;
        let task = engine.task(id).unwrap();
        assert_eq!(task.status, TaskStatus::Cancelled);

        // Don't leave the sleep behind.
        let pid: libc::pid_t = task.output_lines[0].parse().unwrap();
        // SAFETY: a plain kill of the process this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    /// `shutdown` reaches every kind of active task — running, waiting for a
    /// parallelism slot, and queued behind its module — and afterwards a new
    /// task is recorded as `Cancelled` without ever spawning.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_cancels_every_task_and_refuses_new_ones() {
        let a_dir = tempfile::tempdir().unwrap();
        let b_dir = tempfile::tempdir().unwrap();
        let mut engine = TaskEngine::new("sh".to_string(), 1);

        let running = engine.push_task(sh_spec(a_dir.path(), "echo ready; exec sleep 30"));
        let queued = engine.push_task(sh_spec(a_dir.path(), "echo must-not-run"));
        let waiting = engine.push_task(sh_spec(b_dir.path(), "echo must-not-run"));
        wait_for_line(&mut engine, running, "ready").await;

        assert!(!engine.is_shutting_down());
        engine.shutdown();
        assert!(engine.is_shutting_down());
        // Never spawned, so there is nothing to wait for.
        assert_eq!(engine.task(queued).unwrap().status, TaskStatus::Cancelled);
        settle(&mut engine).await;

        for id in [running, queued, waiting] {
            let task = engine.task(id).unwrap();
            assert_eq!(task.status, TaskStatus::Cancelled);
            assert!(!task.output_lines.iter().any(|l| l == "must-not-run"));
        }

        let handle = PlanHandle::anonymous().unwrap();
        let mut late_spec = sh_spec(b_dir.path(), "echo must-not-run");
        late_spec.plan_output = Some(handle.clone());
        let late = engine.push_task(late_spec);
        assert_eq!(engine.task(late).unwrap().status, TaskStatus::Cancelled);
        assert!(!engine.has_active_tasks());
        // The refused task kept no clone of its plan handle.
        assert_eq!(handle.ref_count(), 1);
    }

    /// Shutdown escalation, and the "never SIGKILL first" commitment:
    /// `force_shutdown` leaves an uninterrupted task alone, a repeated
    /// `shutdown` does not escalate, and `force_shutdown` after `shutdown`
    /// kills a child that ignored the interrupt.
    #[cfg(unix)]
    #[tokio::test]
    async fn force_shutdown_only_kills_what_was_interrupted_first() {
        let tmp = tempfile::tempdir().unwrap();
        let mut engine = TaskEngine::new("sh".to_string(), 1);
        let id = engine.push_task(sh_spec(tmp.path(), "trap '' INT; echo ready; sleep 30"));
        wait_for_line(&mut engine, id, "ready").await;

        engine.force_shutdown();
        drain_for(&mut engine, Duration::from_millis(300)).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Running);

        engine.shutdown();
        engine.shutdown();
        drain_for(&mut engine, Duration::from_millis(300)).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelling);

        engine.force_shutdown();
        settle(&mut engine).await;
        assert_eq!(engine.task(id).unwrap().status, TaskStatus::Cancelled);
    }
}
