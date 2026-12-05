//! Pure-Rust workflow graph contracts.

use super::limits::{INPUT_LIMITS, is_bounded_string, is_identifier, non_null_option};
use super::routines::RoutineSchedule;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const WORKFLOW_MAX_COORDINATE: f64 = 1_000_000.0;
pub const WORKFLOW_MAX_SIZE: f64 = 100_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowNodeKind {
    Text,
    Prompt,
    Asset,
    Llm,
    Agent,
    Image,
    Trigger,
    Run,
    Condition,
    Approval,
    Output,
    Note,
    Shape,
}

impl WorkflowNodeKind {
    pub const ALL: [Self; 13] = [
        Self::Text,
        Self::Prompt,
        Self::Asset,
        Self::Llm,
        Self::Agent,
        Self::Image,
        Self::Trigger,
        Self::Run,
        Self::Condition,
        Self::Approval,
        Self::Output,
        Self::Note,
        Self::Shape,
    ];

    pub const ANNOTATIONS: [Self; 3] = [Self::Text, Self::Note, Self::Shape];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Prompt => "prompt",
            Self::Asset => "asset",
            Self::Llm => "llm",
            Self::Agent => "agent",
            Self::Image => "image",
            Self::Trigger => "trigger",
            Self::Run => "run",
            Self::Condition => "condition",
            Self::Approval => "approval",
            Self::Output => "output",
            Self::Note => "note",
            Self::Shape => "shape",
        }
    }

    pub const fn is_step(self) -> bool {
        !matches!(self, Self::Text | Self::Note | Self::Shape)
    }

    /// Returns `true` when this node executes deterministically with zero LLM tokens.
    pub const fn is_zero_token(self) -> bool {
        !matches!(self, Self::Llm | Self::Agent | Self::Image)
    }

    pub const fn ports(self) -> WorkflowNodePorts {
        workflow_ports(self)
    }
}

pub const fn is_workflow_step_kind(kind: WorkflowNodeKind) -> bool {
    kind.is_step()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowPortType {
    Text,
    Json,
    Image,
    File,
}

impl WorkflowPortType {
    pub const ALL: [Self; 4] = [Self::Text, Self::Json, Self::Image, Self::File];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Image => "image",
            Self::File => "file",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowBranch {
    Yes,
    No,
}

impl WorkflowBranch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkflowNodePorts {
    pub inputs: &'static [WorkflowPortType],
    pub outputs: &'static [WorkflowPortType],
}

const ALL_PORTS: [WorkflowPortType; 4] = WorkflowPortType::ALL;
const TEXT_JSON_PORTS: [WorkflowPortType; 2] = [WorkflowPortType::Text, WorkflowPortType::Json];
const TEXT_PORTS: [WorkflowPortType; 1] = [WorkflowPortType::Text];
const IMAGE_OUT_PORTS: [WorkflowPortType; 2] = [WorkflowPortType::Image, WorkflowPortType::File];
const EMPTY_PORTS: [WorkflowPortType; 0] = [];

pub const fn workflow_ports(kind: WorkflowNodeKind) -> WorkflowNodePorts {
    match kind {
        WorkflowNodeKind::Trigger => WorkflowNodePorts {
            inputs: &EMPTY_PORTS,
            outputs: &TEXT_JSON_PORTS,
        },
        WorkflowNodeKind::Prompt => WorkflowNodePorts {
            inputs: &EMPTY_PORTS,
            outputs: &TEXT_PORTS,
        },
        WorkflowNodeKind::Asset => WorkflowNodePorts {
            inputs: &EMPTY_PORTS,
            outputs: &ALL_PORTS,
        },
        WorkflowNodeKind::Run => WorkflowNodePorts {
            inputs: &ALL_PORTS,
            outputs: &ALL_PORTS,
        },
        WorkflowNodeKind::Llm | WorkflowNodeKind::Agent => WorkflowNodePorts {
            inputs: &ALL_PORTS,
            outputs: &TEXT_JSON_PORTS,
        },
        WorkflowNodeKind::Image => WorkflowNodePorts {
            inputs: &ALL_PORTS,
            outputs: &IMAGE_OUT_PORTS,
        },
        WorkflowNodeKind::Condition | WorkflowNodeKind::Approval => WorkflowNodePorts {
            inputs: &TEXT_JSON_PORTS,
            outputs: &TEXT_JSON_PORTS,
        },
        WorkflowNodeKind::Output => WorkflowNodePorts {
            inputs: &ALL_PORTS,
            outputs: &EMPTY_PORTS,
        },
        WorkflowNodeKind::Text | WorkflowNodeKind::Note | WorkflowNodeKind::Shape => {
            WorkflowNodePorts {
                inputs: &EMPTY_PORTS,
                outputs: &EMPTY_PORTS,
            }
        }
    }
}

pub const WORKFLOW_PORTS: [(WorkflowNodeKind, WorkflowNodePorts); 13] = [
    (
        WorkflowNodeKind::Trigger,
        workflow_ports(WorkflowNodeKind::Trigger),
    ),
    (WorkflowNodeKind::Run, workflow_ports(WorkflowNodeKind::Run)),
    (
        WorkflowNodeKind::Prompt,
        workflow_ports(WorkflowNodeKind::Prompt),
    ),
    (
        WorkflowNodeKind::Asset,
        workflow_ports(WorkflowNodeKind::Asset),
    ),
    (WorkflowNodeKind::Llm, workflow_ports(WorkflowNodeKind::Llm)),
    (
        WorkflowNodeKind::Agent,
        workflow_ports(WorkflowNodeKind::Agent),
    ),
    (
        WorkflowNodeKind::Image,
        workflow_ports(WorkflowNodeKind::Image),
    ),
    (
        WorkflowNodeKind::Condition,
        workflow_ports(WorkflowNodeKind::Condition),
    ),
    (
        WorkflowNodeKind::Approval,
        workflow_ports(WorkflowNodeKind::Approval),
    ),
    (
        WorkflowNodeKind::Output,
        workflow_ports(WorkflowNodeKind::Output),
    ),
    (
        WorkflowNodeKind::Text,
        workflow_ports(WorkflowNodeKind::Text),
    ),
    (
        WorkflowNodeKind::Note,
        workflow_ports(WorkflowNodeKind::Note),
    ),
    (
        WorkflowNodeKind::Shape,
        workflow_ports(WorkflowNodeKind::Shape),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkflowTriggerType {
    Manual,
    Schedule,
    Webhook,
    Message,
    #[serde(rename = "github")]
    GitHub,
    Discord,
    Telegram,
    Slack,
}

pub const WORKFLOW_TRIGGER_TYPES: [&str; 8] = [
    "manual", "schedule", "webhook", "message", "github", "discord", "telegram", "slack",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowOutputTarget {
    Notify,
    Channel,
    File,
    #[serde(rename = "github")]
    GitHub,
    Discord,
    Telegram,
    Slack,
    ChatChannel,
}

pub const WORKFLOW_OUTPUT_TARGETS: [&str; 8] = [
    "notify",
    "channel",
    "file",
    "github",
    "discord",
    "telegram",
    "slack",
    "chat-channel",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkflowFieldValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

pub type WorkflowFields = BTreeMap<String, WorkflowFieldValue>;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WorkflowPoint {
    pub x: f64,
    pub y: f64,
}

impl WorkflowPoint {
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.x.abs() <= WORKFLOW_MAX_COORDINATE
            && self.y.abs() <= WORKFLOW_MAX_COORDINATE
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WorkflowNodeSize {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub width: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub height: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub font: Option<f64>,
}

impl WorkflowNodeSize {
    pub fn is_valid(self) -> bool {
        let dim_ok =
            |v: Option<f64>| v.is_none_or(|n| n.is_finite() && n > 0.0 && n <= WORKFLOW_MAX_SIZE);
        dim_ok(self.width) && dim_ok(self.height) && dim_ok(self.font)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowNode {
    pub id: String,
    pub kind: WorkflowNodeKind,
    pub at: WorkflowPoint,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub size: Option<WorkflowNodeSize>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub locked: Option<bool>,
    pub fields: WorkflowFields,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub schedule: Option<RoutineSchedule>,
}

impl WorkflowNode {
    pub fn is_valid(&self) -> bool {
        is_identifier(&self.id)
            && self.at.is_valid()
            && self.size.is_none_or(WorkflowNodeSize::is_valid)
            && self.fields.len() <= INPUT_LIMITS.workflow_node_fields
            && self.fields.iter().all(|(k, v)| {
                !k.is_empty()
                    && is_bounded_string(k, 64)
                    && match v {
                        WorkflowFieldValue::Bool(_) => true,
                        WorkflowFieldValue::Number(n) => n.is_finite(),
                        WorkflowFieldValue::Text(s) => {
                            is_bounded_string(s, INPUT_LIMITS.workflow_node_text)
                        }
                    }
            })
            && self
                .schedule
                .as_ref()
                .is_none_or(|s| self.kind == WorkflowNodeKind::Trigger && s.is_valid())
    }

    pub fn agent_id(&self) -> Option<&str> {
        if self.kind != WorkflowNodeKind::Agent {
            return None;
        }
        match self.fields.get("agentId")? {
            WorkflowFieldValue::Text(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub port_type: WorkflowPortType,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_null_option"
    )]
    pub branch: Option<WorkflowBranch>,
}

impl WorkflowEdge {
    pub fn is_valid(&self) -> bool {
        is_identifier(&self.id)
            && is_identifier(&self.from)
            && is_identifier(&self.to)
            && self.from != self.to
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowStroke {
    pub id: String,
    pub brush: String,
    pub color: String,
    pub width: f64,
    pub points: Vec<WorkflowPoint>,
}

impl WorkflowStroke {
    pub fn is_valid(&self) -> bool {
        is_identifier(&self.id)
            && is_identifier(&self.brush)
            && is_identifier(&self.color)
            && self.width.is_finite()
            && self.width > 0.0
            && self.width <= WORKFLOW_MAX_SIZE
            && self.points.len() <= INPUT_LIMITS.workflow_stroke_points
            && self.points.iter().copied().all(WorkflowPoint::is_valid)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WorkflowGraph {
    pub nodes: Vec<WorkflowNode>,
    pub edges: Vec<WorkflowEdge>,
    pub strokes: Vec<WorkflowStroke>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowGraphProblem {
    Annotation,
    Port,
    Branch,
    ConditionBranch,
    Duplicate,
}

impl WorkflowGraph {
    pub fn validate(&self) -> Result<(), String> {
        let mut ids = std::collections::HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if node.id.trim().is_empty() || !ids.insert(node.id.as_str()) {
                return Err(format!("invalid or duplicate node id: {}", node.id));
            }
        }
        for edge in &self.edges {
            if !ids.contains(edge.from.as_str()) || !ids.contains(edge.to.as_str()) {
                return Err(format!(
                    "edge references missing node: {} -> {}",
                    edge.from, edge.to
                ));
            }
        }
        Ok(())
    }
}

/// Target execution surface for cross-device (desktop, server, mobile) durable workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowExecutionTarget {
    #[default]
    Auto,
    Desktop,
    RemoteDaemon,
    MobileWebView,
    HttpOnly,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_node_and_json_port_are_zero_token_and_serializable() {
        assert!(WorkflowNodeKind::Run.is_step());
        assert!(WorkflowNodeKind::Run.is_zero_token());
        assert!(WorkflowNodeKind::Trigger.is_zero_token());
        assert!(!WorkflowNodeKind::Llm.is_zero_token());
        assert!(!WorkflowNodeKind::Agent.is_zero_token());
        assert_eq!(WorkflowNodeKind::Run.as_str(), "run");
        assert_eq!(WorkflowPortType::Json.as_str(), "json");
        assert!(WorkflowNodeKind::Run.ports().inputs.contains(&WorkflowPortType::Json));
        assert!(WorkflowNodeKind::Run.ports().outputs.contains(&WorkflowPortType::Json));

        let target: WorkflowExecutionTarget =
            serde_json::from_str(r#""mobile-web-view""#).expect("deserialize target");
        assert_eq!(target, WorkflowExecutionTarget::MobileWebView);
    }
}
