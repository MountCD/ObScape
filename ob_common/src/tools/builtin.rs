use super::tool::{Tool, ToolResult};
use crate::time::now_iso;
use async_trait::async_trait;
use serde_json::{Value, json};

/// Текущее время в том же формате, что и метки сообщений.
pub struct TimeTool;

#[async_trait]
impl Tool for TimeTool {
    fn name(&self) -> &str {
        "time"
    }

    fn description(&self) -> &str {
        "Return the current UTC time in ISO-8601 format."
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    async fn call(&self, _args: Value) -> ToolResult {
        Ok(json!({"time": now_iso()}))
    }
}

/// Эхо-инструмент: детерминированная проверка всего цикла tool calling.
pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Return the `message` argument unchanged."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"message": {"type": "string"}},
            "required": ["message"],
            "additionalProperties": false
        })
    }

    async fn call(&self, args: Value) -> ToolResult {
        match args.get("message") {
            Some(value) => Ok(json!({"echo": value})),
            None => Err(super::tool::ToolError::Internal(
                "missing required argument `message`".into(),
            )),
        }
    }
}
