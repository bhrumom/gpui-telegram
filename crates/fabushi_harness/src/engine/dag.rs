//! Acyclic DAG task dependency graph, typed [`AgentMailbox`], and `consumer_generation` fencing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// Errors raised by DAG validation, generation fencing, and mailbox routing.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DagError {
    #[error("DAG task ID cannot be empty")]
    EmptyTaskId,
    #[error("duplicate DAG task ID `{task_id}`")]
    DuplicateTaskId { task_id: String },
    #[error("DAG task `{task_id}` depends on unknown task `{missing_dep}`")]
    MissingDependency {
        task_id: String,
        missing_dep: String,
    },
    #[error("DAG contains a dependency cycle involving: {cycle_nodes:?}")]
    CycleDetected { cycle_nodes: Vec<String> },
    #[error("DAG task `{task_id}` not found")]
    TaskNotFound { task_id: String },
    #[error("stale consumer_generation fence: got {received}, current is {current}")]
    StaleGeneration { received: u64, current: u64 },
    #[error("invalid task state transition for `{task_id}` from {from:?}")]
    InvalidStateTransition {
        task_id: String,
        from: DagTaskStatus,
    },
}

/// Lifecycle state of a single node in a [`DagExecutionPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagTaskStatus {
    Pending,
    Running,
    Completed,
    Skipped,
    Failed,
    Cancelled,
}

/// Input specification for adding a task node to a [`DagExecutionPlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DagTaskSpec {
    pub task_id: String,
    pub title: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// `false` -> `WorkspaceLeaseKind::ReadOnlyInherit`; `true` -> `GitWorktree` (or `TempSandbox`).
    pub requires_write: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_branch: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

/// Runtime state of a DAG task node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DagTaskNode {
    pub task_id: String,
    pub title: String,
    pub dependencies: Vec<String>,
    pub requires_write: bool,
    pub preferred_branch: Option<String>,
    pub payload: Value,
    pub status: DagTaskStatus,
    pub assigned_generation: Option<u64>,
    pub output: Option<Value>,
    pub error: Option<String>,
}

/// Validated acyclic DAG plan with monotonic `consumer_generation` fencing.
#[derive(Debug, Clone)]
pub struct DagExecutionPlan {
    run_id: String,
    consumer_generation: u64,
    nodes: BTreeMap<String, DagTaskNode>,
    topo_order: Vec<String>,
}

impl DagExecutionPlan {
    /// Builds and topologically validates an acyclic execution plan (rejecting missing deps & cycles).
    pub fn build(run_id: impl Into<String>, specs: Vec<DagTaskSpec>) -> Result<Self, DagError> {
        let mut nodes = BTreeMap::new();
        for spec in specs {
            let id = spec.task_id.trim().to_string();
            if id.is_empty() {
                return Err(DagError::EmptyTaskId);
            }
            if nodes.contains_key(&id) {
                return Err(DagError::DuplicateTaskId { task_id: id });
            }
            let deps: Vec<String> = spec
                .dependencies
                .into_iter()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty())
                .collect();
            nodes.insert(
                id.clone(),
                DagTaskNode {
                    task_id: id,
                    title: spec.title,
                    dependencies: deps,
                    requires_write: spec.requires_write,
                    preferred_branch: spec.preferred_branch,
                    payload: spec.payload,
                    status: DagTaskStatus::Pending,
                    assigned_generation: None,
                    output: None,
                    error: None,
                },
            );
        }

        // Verify all dependencies exist and compute Kahn topological order to catch cycles.
        let mut indegree: HashMap<String, usize> = HashMap::with_capacity(nodes.len());
        let mut dependents: HashMap<String, Vec<String>> = HashMap::with_capacity(nodes.len());
        for (id, node) in &nodes {
            let unique_deps: HashSet<&String> = node.dependencies.iter().collect();
            for dep in &unique_deps {
                if !nodes.contains_key(*dep) {
                    return Err(DagError::MissingDependency {
                        task_id: id.clone(),
                        missing_dep: (*dep).clone(),
                    });
                }
                dependents
                    .entry((*dep).clone())
                    .or_default()
                    .push(id.clone());
            }
            indegree.insert(id.clone(), unique_deps.len());
        }

        let mut queue: VecDeque<String> = indegree
            .iter()
            .filter_map(|(id, &deg)| if deg == 0 { Some(id.clone()) } else { None })
            .collect();
        let mut topo_order = Vec::with_capacity(nodes.len());

        while let Some(curr) = queue.pop_front() {
            topo_order.push(curr.clone());
            if let Some(children) = dependents.get(&curr) {
                for child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push_back(child.clone());
                        }
                    }
                }
            }
        }

        if topo_order.len() != nodes.len() {
            let cycle_nodes: Vec<String> = indegree
                .into_iter()
                .filter_map(|(id, deg)| if deg > 0 { Some(id) } else { None })
                .collect();
            return Err(DagError::CycleDetected { cycle_nodes });
        }

        Ok(Self {
            run_id: run_id.into(),
            consumer_generation: 1,
            nodes,
            topo_order,
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn consumer_generation(&self) -> u64 {
        self.consumer_generation
    }

    pub fn topo_order(&self) -> &[String] {
        &self.topo_order
    }

    pub fn nodes(&self) -> &BTreeMap<String, DagTaskNode> {
        &self.nodes
    }

    pub fn get_node(&self, task_id: &str) -> Option<&DagTaskNode> {
        self.nodes.get(task_id)
    }

    /// Advances `consumer_generation`, invalidating any in-flight zombie workers from older generations.
    pub fn bump_generation(&mut self) -> u64 {
        self.consumer_generation = self.consumer_generation.saturating_add(1);
        self.consumer_generation
    }

    /// Returns all `Pending` task IDs whose dependencies are 100% `Completed`.
    pub fn ready_task_ids(&self) -> Vec<String> {
        self.topo_order
            .iter()
            .filter(|id| {
                self.nodes.get(*id).is_some_and(|node| {
                    node.status == DagTaskStatus::Pending
                        && node.dependencies.iter().all(|dep| {
                            self.nodes
                                .get(dep)
                                .is_some_and(|d| d.status == DagTaskStatus::Completed)
                        })
                })
            })
            .cloned()
            .collect()
    }

    /// Transitions a ready `Pending` task into `Running` stamped with the current `consumer_generation`.
    pub fn mark_running(&mut self, task_id: &str) -> Result<u64, DagError> {
        let generation = self.consumer_generation;
        let node = self
            .nodes
            .get_mut(task_id)
            .ok_or_else(|| DagError::TaskNotFound {
                task_id: task_id.to_string(),
            })?;
        if node.status != DagTaskStatus::Pending {
            return Err(DagError::InvalidStateTransition {
                task_id: task_id.to_string(),
                from: node.status,
            });
        }
        node.status = DagTaskStatus::Running;
        node.assigned_generation = Some(generation);
        Ok(generation)
    }

    /// Records task completion strictly enforcing the `consumer_generation` fence.
    pub fn complete_task(
        &mut self,
        task_id: &str,
        generation: u64,
        output: Value,
    ) -> Result<(), DagError> {
        self.check_generation(generation)?;
        let node = self
            .nodes
            .get_mut(task_id)
            .ok_or_else(|| DagError::TaskNotFound {
                task_id: task_id.to_string(),
            })?;
        if node.status != DagTaskStatus::Running {
            return Err(DagError::InvalidStateTransition {
                task_id: task_id.to_string(),
                from: node.status,
            });
        }
        node.status = DagTaskStatus::Completed;
        node.output = Some(output);
        node.error = None;
        Ok(())
    }

    /// Records task failure strictly enforcing the `consumer_generation` fence.
    pub fn fail_task(
        &mut self,
        task_id: &str,
        generation: u64,
        error: impl Into<String>,
    ) -> Result<(), DagError> {
        self.check_generation(generation)?;
        let node = self
            .nodes
            .get_mut(task_id)
            .ok_or_else(|| DagError::TaskNotFound {
                task_id: task_id.to_string(),
            })?;
        if node.status != DagTaskStatus::Running {
            return Err(DagError::InvalidStateTransition {
                task_id: task_id.to_string(),
                from: node.status,
            });
        }
        node.status = DagTaskStatus::Failed;
        node.error = Some(error.into());
        Ok(())
    }

    /// Marks a `Pending` task as `Skipped` (e.g., an untaken conditional branch) and
    /// optionally cascades to downstream `Pending` tasks whose dependencies include it.
    pub fn skip_task(&mut self, task_id: &str, cascade: bool) -> Result<Vec<String>, DagError> {
        let node = self
            .nodes
            .get_mut(task_id)
            .ok_or_else(|| DagError::TaskNotFound {
                task_id: task_id.to_string(),
            })?;
        if node.status != DagTaskStatus::Pending {
            return Err(DagError::InvalidStateTransition {
                task_id: task_id.to_string(),
                from: node.status,
            });
        }
        node.status = DagTaskStatus::Skipped;
        let mut skipped = vec![task_id.to_string()];
        if cascade {
            let mut skipped_set: HashSet<String> = skipped.iter().cloned().collect();
            for id in &self.topo_order {
                if let Some(n) = self.nodes.get_mut(id) {
                    if n.status == DagTaskStatus::Pending
                        && n.dependencies.iter().any(|d| skipped_set.contains(d))
                    {
                        n.status = DagTaskStatus::Skipped;
                        skipped_set.insert(id.clone());
                        skipped.push(id.clone());
                    }
                }
            }
        }
        Ok(skipped)
    }

    /// Cancels all remaining `Pending` or `Running` nodes.
    pub fn cancel_remaining(&mut self) {
        for node in self.nodes.values_mut() {
            if matches!(node.status, DagTaskStatus::Pending | DagTaskStatus::Running) {
                node.status = DagTaskStatus::Cancelled;
            }
        }
    }

    pub fn is_all_terminal(&self) -> bool {
        self.nodes.values().all(|n| {
            matches!(
                n.status,
                DagTaskStatus::Completed
                    | DagTaskStatus::Skipped
                    | DagTaskStatus::Failed
                    | DagTaskStatus::Cancelled
            )
        })
    }

    pub fn has_failures(&self) -> bool {
        self.nodes
            .values()
            .any(|n| n.status == DagTaskStatus::Failed)
    }

    fn check_generation(&self, received: u64) -> Result<(), DagError> {
        if received != self.consumer_generation {
            return Err(DagError::StaleGeneration {
                received,
                current: self.consumer_generation,
            });
        }
        Ok(())
    }
}

/// Structured message category routed through [`AgentMailbox`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxMessageKind {
    TaskAssigned,
    Progress,
    ArtifactReady,
    Completed,
    Failed,
    Question,
}

/// Generation-fenced message exchanged between coordinator and DAG workers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailboxMessage {
    pub message_id: String,
    pub run_id: String,
    pub from: String,
    pub to: String,
    pub consumer_generation: u64,
    pub kind: MailboxMessageKind,
    pub payload: Value,
    pub created_at_ms: i64,
}

/// Thread-safe generation-fenced mailbox for coordinator <-> worker communication.
#[derive(Debug, Default)]
pub struct AgentMailbox {
    min_generation: Mutex<HashMap<String, u64>>,
    inboxes: Mutex<HashMap<(String, String), VecDeque<MailboxMessage>>>,
}

impl AgentMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances the minimum accepted `consumer_generation` for `run_id`.
    pub fn set_run_generation(&self, run_id: &str, generation: u64) {
        let mut guard = self.min_generation.lock();
        let entry = guard.entry(run_id.to_string()).or_insert(generation);
        if generation > *entry {
            *entry = generation;
        }
    }

    /// Posts a message after validating its `consumer_generation` against the run's fence.
    pub fn send(
        &self,
        run_id: &str,
        from: impl Into<String>,
        to: impl Into<String>,
        consumer_generation: u64,
        kind: MailboxMessageKind,
        payload: Value,
    ) -> Result<MailboxMessage, DagError> {
        let current = *self.min_generation.lock().get(run_id).unwrap_or(&1);
        if consumer_generation < current {
            return Err(DagError::StaleGeneration {
                received: consumer_generation,
                current,
            });
        }
        let recipient = to.into();
        let msg = MailboxMessage {
            message_id: format!("mbx_{}", Uuid::new_v4().simple()),
            run_id: run_id.to_string(),
            from: from.into(),
            to: recipient.clone(),
            consumer_generation,
            kind,
            payload,
            created_at_ms: Utc::now().timestamp_millis(),
        };
        self.inboxes
            .lock()
            .entry((run_id.to_string(), recipient))
            .or_default()
            .push_back(msg.clone());
        Ok(msg)
    }

    /// Drains all unread messages delivered to `recipient` for `run_id`.
    pub fn drain_inbox(&self, run_id: &str, recipient: &str) -> Vec<MailboxMessage> {
        let mut guard = self.inboxes.lock();
        guard
            .get_mut(&(run_id.to_string(), recipient.to_string()))
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dag_rejects_cycles_and_enforces_consumer_generation_fencing() {
        let cyclic = DagExecutionPlan::build(
            "run-cycle",
            vec![
                DagTaskSpec {
                    task_id: "a".into(),
                    title: "A".into(),
                    dependencies: vec!["b".into()],
                    requires_write: false,
                    preferred_branch: None,
                    payload: Value::Null,
                },
                DagTaskSpec {
                    task_id: "b".into(),
                    title: "B".into(),
                    dependencies: vec!["a".into()],
                    requires_write: false,
                    preferred_branch: None,
                    payload: Value::Null,
                },
            ],
        );
        assert!(matches!(cyclic, Err(DagError::CycleDetected { .. })));

        let mut plan = DagExecutionPlan::build(
            "run-1",
            vec![
                DagTaskSpec {
                    task_id: "read".into(),
                    title: "Inspect".into(),
                    dependencies: vec![],
                    requires_write: false,
                    preferred_branch: None,
                    payload: Value::Null,
                },
                DagTaskSpec {
                    task_id: "edit".into(),
                    title: "Patch".into(),
                    dependencies: vec!["read".into()],
                    requires_write: true,
                    preferred_branch: None,
                    payload: Value::Null,
                },
            ],
        )
        .expect("valid dag");

        assert_eq!(plan.ready_task_ids(), vec!["read".to_string()]);
        let gen1 = plan.mark_running("read").expect("mark running");
        assert_eq!(gen1, 1);

        // Bumping generation fences out any late completion from generation 1.
        let gen2 = plan.bump_generation();
        assert_eq!(gen2, 2);
        assert_eq!(
            plan.complete_task("read", gen1, json!({"ok": true}))
                .unwrap_err(),
            DagError::StaleGeneration {
                received: 1,
                current: 2
            }
        );

        // Current generation succeeds and unlocks dependent node `edit`.
        plan.complete_task("read", gen2, json!({"ok": true}))
            .expect("complete gen2");
        assert_eq!(plan.ready_task_ids(), vec!["edit".to_string()]);
    }

    #[test]
    fn mailbox_fences_stale_generation_messages() {
        let mailbox = AgentMailbox::new();
        mailbox.set_run_generation("run-m", 3);
        let stale = mailbox.send(
            "run-m",
            "worker-old",
            "coordinator",
            2,
            MailboxMessageKind::Completed,
            json!({}),
        );
        assert!(matches!(stale, Err(DagError::StaleGeneration { .. })));

        mailbox
            .send(
                "run-m",
                "worker-new",
                "coordinator",
                3,
                MailboxMessageKind::Completed,
                json!({"summary": "done"}),
            )
            .expect("gen 3 accepted");
        let msgs = mailbox.drain_inbox("run-m", "coordinator");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload["summary"], "done");
    }
}
