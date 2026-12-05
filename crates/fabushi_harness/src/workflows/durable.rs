//! SQLite-backed durable workflow KV & run checkpoint persistence over [`FabushiStateDb`].

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::storage::{FabushiStateDb, StorageError};
use crate::workflows::model::WorkflowRunState;

const KV_PREFIX: &str = "wf:kv:";
const RUN_PREFIX: &str = "wf:run:";

/// Durable persistence layer for workflow-scoped KV state (cross-run deduplication, cursors)
/// and per-run execution checkpoints (crash recovery + pause/resume for Sleep/Approval/Takeover).
#[derive(Clone)]
pub struct WorkflowStateStore {
    db: Arc<FabushiStateDb>,
}

impl WorkflowStateStore {
    pub fn new(db: Arc<FabushiStateDb>) -> Self {
        Self { db }
    }

    /// Reads a single JSON value from the workflow's isolated KV namespace.
    pub fn kv_get(&self, workflow_id: &str, key: &str) -> Result<Option<Value>, StorageError> {
        let full_key = format!("{KV_PREFIX}{workflow_id}:{key}");
        match self.db.kv_get(&full_key)? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    /// Writes a JSON value into the workflow's isolated KV namespace.
    pub fn kv_set(&self, workflow_id: &str, key: &str, value: &Value) -> Result<(), StorageError> {
        let full_key = format!("{KV_PREFIX}{workflow_id}:{key}");
        let encoded = serde_json::to_string(value)?;
        self.db.kv_set(&full_key, &encoded)
    }

    /// Loads all KV entries belonging to `workflow_id` for `$kv.<key>` expression evaluation.
    pub fn kv_snapshot(&self, workflow_id: &str) -> Result<BTreeMap<String, Value>, StorageError> {
        let prefix = format!("{KV_PREFIX}{workflow_id}:");
        let rows = self.db.kv_list_prefix(&prefix)?;
        let mut out = BTreeMap::new();
        for (full_key, raw) in rows {
            if let Some(short_key) = full_key.strip_prefix(&prefix) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    out.insert(short_key.to_string(), val);
                }
            }
        }
        Ok(out)
    }

    /// Persists a durable run checkpoint atomically into `FabushiStateDb`.
    pub fn save_run(&self, state: &WorkflowRunState) -> Result<(), StorageError> {
        let key = format!("{RUN_PREFIX}{}", state.run_id);
        let encoded = serde_json::to_string(state)?;
        self.db.kv_set(&key, &encoded)
    }

    /// Loads a previously checkpointed run by `run_id`.
    pub fn load_run(&self, run_id: &str) -> Result<Option<WorkflowRunState>, StorageError> {
        let key = format!("{RUN_PREFIX}{run_id}");
        match self.db.kv_get(&key)? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }
}
