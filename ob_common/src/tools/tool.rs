use async_trait::async_trait;
use serde_json::Value;
use std::fmt;

/// Ошибки вызова инструмента. Текст ошибки уходит модели как результат
/// вызова (`role = "tool"`), чтобы она могла объяснить отказ пользователю.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// Право `Deny` в конфиге агента.
    Denied,
    /// Инструмента нет в реестре.
    NotFound,
    /// Право `Ask`: интерактивное подтверждение пока не реализовано.
    ApprovalRequired,
    /// Сбой самого инструмента (сеть, таймаут, неверные аргументы).
    Internal(String),
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::Denied => write!(f, "tool call denied by agent policy"),
            ToolError::NotFound => write!(f, "tool not found"),
            ToolError::ApprovalRequired => {
                write!(f, "tool call requires approval (not supported yet)")
            }
            ToolError::Internal(e) => write!(f, "tool error: {e}"),
        }
    }
}

impl std::error::Error for ToolError {}

/// Результат вызова: JSON-значение, которое превращается в строку
/// `role = "tool"` сообщения для модели.
pub type ToolResult = Result<Value, ToolError>;

/// Один инструмент, доступный моделям. `Send + Sync` обязателен: реестр
/// живёт внутри `Assistant`, который разделён между HTTP-запросами.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Имя, под которым инструмент объявляется модели и вызывается ею.
    fn name(&self) -> &str;

    /// Описание для `tools[].function.description`.
    fn description(&self) -> &str;

    /// JSON Schema аргументов для `tools[].function.parameters`.
    fn input_schema(&self) -> Value;

    /// Выполнить вызов. Ошибки возвращаются как `Err`, а не как поле
    /// структуры — так нельзя получить противоречивый ответ.
    async fn call(&self, args: Value) -> ToolResult;
}
