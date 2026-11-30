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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ToolOutcome {
    pub fn ok(call_id: String, name: String, result: Value) -> Self {
        ToolOutcome {
            call_id,
            name,
            result: Some(result),
            error: None,
        }
    }

    pub fn failed(call_id: String, name: String, error: String) -> Self {
        ToolOutcome {
            call_id,
            name,
            result: None,
            error: Some(error),
        }
    }
}
