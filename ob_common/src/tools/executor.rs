use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Один запрос модели на вызов инструмента. `id` — тот же `tool_call.id`,
/// что уходит обратно в `tool_call_id` результата.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl ToolInvocation {
    pub fn new(id: String, name: String, arguments: Value) -> Self {
        ToolInvocation {
            id,
            name,
            arguments,
        }
    }
}

/// Что реально произошло с вызовом — попадает в поле `tools` ответа API.
#[derive(Debug, Clone, Serialize)]
pub struct ToolOutcome {
    pub call_id: String,
    pub name: String,
    #[serde(flatten)]
    pub outcome: ToolStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ToolStatus {
    Success { result: Value },
    Failure { error: String },
}

impl ToolOutcome {
    pub fn result(&self) -> Option<&Value> {
        match &self.outcome {
            ToolStatus::Success { result } => Some(result),
            _ => None,
        }
    }
    pub fn error(&self) -> Option<&str> {
        match &self.outcome {
            ToolStatus::Failure { error } => Some(error),
            _ => None,
        }
    }
    pub fn ok(call_id: String, name: String, result: Value) -> Self {
        ToolOutcome {
            call_id,
            name,
            outcome: ToolStatus::Success { result },
        }
    }

    pub fn failed(call_id: String, name: String, error: String) -> Self {
        ToolOutcome {
            call_id,
            name,
            outcome: ToolStatus::Failure { error },
        }
    }
}
