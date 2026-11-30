use super::builtin::{EchoTool, TimeTool};
use super::tool::{Tool, ToolError, ToolResult};
use crate::config::{AgentConfig, ToolRights};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Сколько ждём один вызов инструмента. Отдельно от таймаута модели:
/// MCP-сервер может зависнуть, и это не должно съедать весь запрос.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// Объявление инструмента в формате OpenAI `tools[]`.
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Реестр всех известных инструментов: встроенных и пришедших от MCP.
/// Разделяется между запросами через `Arc`, поэтому хранит `Arc<dyn Tool>`.
#[derive(Clone)]
pub struct ToolRegistry {
    tools: Arc<HashMap<String, Arc<dyn Tool>>>,
    timeout: Duration,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    /// Реестр со встроенными инструментами (`time`, `echo`).
    pub fn new() -> Self {
        let mut registry = Self::empty();
        registry
            .register(Arc::new(TimeTool))
            .expect("built-in tool must register");
        registry
            .register(Arc::new(EchoTool))
            .expect("built-in tool must register");
        registry
    }

    /// Пустой реестр — удобно для тестов и для ручной сборки.
    pub fn empty() -> Self {
        ToolRegistry {
            tools: Arc::new(HashMap::new()),
            timeout: DEFAULT_TOOL_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Зарегистрировать инструмент. Дубликаты имён запрещены: модель
    /// различает инструменты только по имени.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), String> {
        let name = tool.name().to_string();
        if name.is_empty() {
            return Err("tool name must not be empty".into());
        }
        let tools = Arc::make_mut(&mut self.tools);
        if tools.contains_key(&name) {
            return Err(format!("duplicate tool name: {name}"));
        }
        tools.insert(name, tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    ///Все инструменты — для диагностики и отладки.
    pub fn list(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<_> = self
            .tools
            .values()
            .map(|tool| ToolSpec {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.input_schema(),
            })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Инструменты, которые можно объявить этому агенту: только те,
    /// у которых в конфиге явно стоит `Approve` (opt-in).
    pub fn specs_for(&self, agent: &AgentConfig) -> Vec<ToolSpec> {
        self.list()
            .into_iter()
            .filter(|spec| self.rights_for(agent, &spec.name) == ToolRights::Approve)
            .collect()
    }

    pub fn rights_for(&self, agent: &AgentConfig, name: &str) -> ToolRights {
        agent.tools.get(name).copied().unwrap_or_default()
    }

    pub fn has_allowed(&self, agent: &AgentConfig) -> bool {
        !self.specs_for(agent).is_empty()
    }

    /// Выполнить вызов с таймаутом. Права проверятся вызывающей стороной:
    /// `Deny`/`Ask` превращаются в tool-результат без executions.
    pub async fn call(&self, name: &str, args: Value) -> ToolResult {
        let Some(tool) = self.get(name) else {
            return Err(ToolError::NotFound);
        };
        match tokio::time::timeout(self.timeout, tool.call(args)).await {
            Ok(result) => result,
            Err(_) => Err(ToolError::Internal(format!(
                "tool `{name}` timed out after {}s",
                self.timeout.as_secs()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Backend;
    use async_trait::async_trait;
    use std::collections::HashMap;

    fn agent(rights: &[(&str, ToolRights)]) -> AgentConfig {
        AgentConfig {
            enabled: true,
            main: true,
            backend: Backend::OpenAI,
            model_id: "m".into(),
            api_url: "http://127.0.0.1:1/".into(),
            api_key: "k".into(),
            personality_prompt: "p".into(),
            timeout_secs: 5,
            tools: rights
                .iter()
                .map(|(n, r)| ((*n).to_string(), *r))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn builtin_tools_are_registered() {
        let registry = ToolRegistry::new();
        let names: Vec<_> = registry.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["echo", "time"]);
    }

    #[test]
    fn specs_for_approve_only() {
        let registry = ToolRegistry::new();
        let cfg = agent(&[("time", ToolRights::Approve), ("echo", ToolRights::Deny)]);
        let names: Vec<_> = registry
            .specs_for(&cfg)
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["time"]);
        assert!(!registry.has_allowed(&agent(&[])));
    }

    #[test]
    fn duplicate_name_is_rejected() {
        let mut registry = ToolRegistry::empty();
        registry.register(Arc::new(TimeTool)).unwrap();
        assert!(registry.register(Arc::new(TimeTool)).is_err());
    }

    struct Failing;

    #[async_trait]
    impl Tool for Failing {
        fn name(&self) -> &str {
            "failing"
        }
        fn description(&self) -> &str {
            "fails"
        }
        fn input_schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        async fn call(&self, _args: Value) -> ToolResult {
            Err(ToolError::Internal("boom".into()))
        }
    }

    #[tokio::test]
    async fn call_returns_tool_error() {
        let mut registry = ToolRegistry::empty();
        registry.register(Arc::new(Failing)).unwrap();
        assert!(matches!(
            registry.call("failing", serde_json::json!({})).await,
            Err(ToolError::Internal(e)) if e.contains("boom")
        ));
        assert!(matches!(
            registry.call("missing", serde_json::json!({})).await,
            Err(ToolError::NotFound)
        ));
    }
}
