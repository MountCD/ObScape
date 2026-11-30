//! Минимальный клиент MCP поверх stdio: JSON-RPC 2.0, построчно.
use super::manifest::{McpManifest, McpServerConfig};
use crate::tools::registry::ToolRegistry;
use crate::tools::tool::{Tool, ToolError, ToolResult};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};

/// Защита от бесконечной строки от неисправного сервера.
const MAX_LINE_BYTES: usize = 1024 * 1024;
const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug)]
pub enum McpError {
    Io(std::io::Error),
    Json(serde_json::Error),
    /// Сервер ответил ошибкой JSON-RPC.
    Rpc {
        code: i64,
        message: String,
    },
    /// Ответ не похож на ожидаемый протокол.
    Protocol(String),
    Timeout,
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpError::Io(e) => write!(f, "mcp io: {e}"),
            McpError::Json(e) => write!(f, "mcp json: {e}"),
            McpError::Rpc { code, message } => write!(f, "mcp rpc {code}: {message}"),
            McpError::Protocol(e) => write!(f, "mcp protocol: {e}"),
            McpError::Timeout => write!(f, "mcp request timed out"),
        }
    }
}

impl std::error::Error for McpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            McpError::Io(e) => Some(e),
            McpError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for McpError {
    fn from(e: std::io::Error) -> Self {
        McpError::Io(e)
    }
}
impl From<serde_json::Error> for McpError {
    fn from(e: serde_json::Error) -> Self {
        McpError::Json(e)
    }
}

type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Один подключённый MCP-сервер. Все запросы идут через его stdin,
/// ответы разбираются фоновой задачей и раскладываются по `id`.
pub struct McpClient {
    server: String,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Option<Child>>,
    pending: Pending,
    next_id: AtomicU64,
    timeout: Duration,
}

fn fail_pending(pending: &Pending, message: &str) {
    for (_, tx) in pending.lock().expect("mcp pending lock poisoned").drain() {
        let _ = tx.send(Err(message.to_string()));
    }
}

impl McpClient {
    /// Запустить сервер и выполнить handshake `initialize`.
    pub async fn connect(
        server: String,
        cfg: &McpServerConfig,
        verbose: bool,
    ) -> Result<Arc<Self>, McpError> {
        let mut command = Command::new(&cfg.command);
        command.args(&cfg.args);
        if let Some(cwd) = &cfg.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &cfg.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Если ядро упадёт раньше явного shutdown, сервер не останется
            // сиротой.
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|e| {
            McpError::Protocol(format!("failed to start MCP server `{server}`: {e}"))
        })?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let reader_pending = pending.clone();
        let reader_server = server.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) => break,
                    Ok(_) if line.len() > MAX_LINE_BYTES => break,
                    Ok(_) => {}
                    Err(e) => {
                        if verbose {
                            eprintln!("[mcp:{reader_server}] stdout read failed: {e}");
                        }
                        break;
                    }
                }
                let Ok(text) = std::str::from_utf8(&line) else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
                    continue;
                };
                let Some(id) = value.get("id").and_then(Value::as_u64) else {
                    // Уведомления (`notifications/...`) ответа не ждут.
                    continue;
                };
                let tx = reader_pending
                    .lock()
                    .expect("mcp pending lock poisoned")
                    .remove(&id);
                if let Some(tx) = tx {
                    let result = match value.get("error") {
                        Some(err) => Err(format!(
                            "{}: {}",
                            err.get("code").and_then(Value::as_i64).unwrap_or(0),
                            err.get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown error")
                        )),
                        None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(result);
                }
            }
            fail_pending(&reader_pending, "mcp server closed the connection");
        });
        // stderr обязательно drained: иначе сервер может заблокироваться
        // на записи в полный pipe и перестать отвечать на запросы.
        let stderr_server = server.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.len() > MAX_LINE_BYTES => continue,
                    Ok(_) => {}
                }
                if verbose {
                    eprint!("[mcp:{stderr_server}] {}", String::from_utf8_lossy(&line));
                }
            }
        });

        let client = Arc::new(McpClient {
            server,
            stdin: Mutex::new(stdin),
            child: Mutex::new(Some(child)),
            pending,
            next_id: AtomicU64::new(1),
            timeout: Duration::from_secs(30),
        });
        client.initialize().await?;
        Ok(client)
    }

    async fn write_line(&self, value: &Value) -> Result<(), McpError> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("mcp pending lock poisoned")
            .insert(id, tx);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write_line(&request).await {
            self.pending
                .lock()
                .expect("mcp pending lock poisoned")
                .remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(message))) => Err(McpError::Rpc { code: 0, message }),
            Ok(Err(_)) => Err(McpError::Protocol(format!(
                "MCP server `{}` dropped the response for `{method}`",
                self.server
            ))),
            Err(_) => {
                self.pending
                    .lock()
                    .expect("mcp pending lock poisoned")
                    .remove(&id);
                Err(McpError::Timeout)
            }
        }
    }

    async fn notify(&self, method: &str) -> Result<(), McpError> {
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": {}
        }))
        .await
    }

    async fn initialize(&self) -> Result<(), McpError> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "obscape", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "initialize returned a non-object result".into(),
            ));
        }
        self.notify("notifications/initialized").await
    }

    async fn list_tools(&self) -> Result<Vec<McpToolInfo>, McpError> {
        let result = self.request("tools/list", json!({})).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| McpError::Protocol("tools/list returned no `tools` array".into()))?;
        tools
            .iter()
            .map(|tool| {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpError::Protocol("tool has no name".into()))?;
                Ok(McpToolInfo {
                    name: name.to_string(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    input_schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                })
            })
            .collect()
    }

    async fn call_tool(&self, name: &str, args: Value) -> Result<Value, McpError> {
        let result = self
            .request("tools/call", json!({"name": name, "arguments": args}))
            .await?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let text = result
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| text_from_parts(parts))
                .unwrap_or_default();
            return Err(McpError::Protocol(format!("tool `{name}` failed: {text}")));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| text_from_parts(parts))
            .unwrap_or_default();
        Ok(Value::String(text))
    }

    /// Завершить дочерний процесс. Идемпотентно.
    pub async fn shutdown(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            fail_pending(&self.pending, "mcp server is shutting down");
        }
    }
}

fn text_from_parts(parts: &[Value]) -> String {
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

struct McpToolInfo {
    name: String,
    description: String,
    input_schema: Value,
}

/// Инструмент MCP в реестре: наружу отдаёт именованное имя `<server>__<tool>`,
/// внутрь серверу уходит исходное имя из `tools/list`.
struct McpTool {
    exposed_name: String,
    original_name: String,
    client: Arc<McpClient>,
    description: String,
    input_schema: Value,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.input_schema.clone()
    }

    async fn call(&self, args: Value) -> ToolResult {
        self.client
            .call_tool(&self.original_name, args)
            .await
            .map_err(|e| ToolError::Internal(e.to_string()))
    }
}

/// Все подключённые серверы; держим их, чтобы корректно завершить при
/// остановке ядра.
pub struct McpManager {
    clients: Vec<Arc<McpClient>>,
}

impl McpManager {
    /// Подключить все серверы из манифеста и зарегистрировать их инструменты.
    /// При отказе любого сервера уже запущенные процессы завершаются.
    pub async fn connect(
        manifest: &McpManifest,
        registry: &mut ToolRegistry,
        verbose: bool,
    ) -> Result<Self, McpError> {
        let mut manager = McpManager {
            clients: Vec::new(),
        };
        // Фиксированный порядок подключения: одинаковые имена от разных
        // серверов должны разрешаться одинаково при каждом запуске.
        let mut servers: Vec<_> = manifest.servers.iter().collect();
        servers.sort_by(|a, b| a.0.cmp(b.0));
        for (name, cfg) in servers {
            match Self::connect_server(name, cfg, registry, verbose).await {
                Ok(client) => manager.clients.push(client),
                Err(e) => {
                    manager.shutdown().await;
                    return Err(e);
                }
            }
        }
        Ok(manager)
    }

    async fn connect_server(
        name: &str,
        cfg: &McpServerConfig,
        registry: &mut ToolRegistry,
        verbose: bool,
    ) -> Result<Arc<McpClient>, McpError> {
        let client = McpClient::connect(name.to_string(), cfg, verbose).await?;
        for info in client.list_tools().await? {
            let exposed_name = sanitize_tool_name(&format!("{name}__{}", info.name));
            if registry.get(&exposed_name).is_some() {
                return Err(McpError::Protocol(format!(
                    "duplicate tool name: {exposed_name}"
                )));
            }
            let tool = Arc::new(McpTool {
                exposed_name,
                original_name: info.name,
                client: client.clone(),
                description: info.description,
                input_schema: info.input_schema,
            });
            registry.register(tool).map_err(McpError::Protocol)?;
        }
        Ok(client)
    }

    pub async fn shutdown(&self) {
        for client in &self.clients {
            client.shutdown().await;
        }
    }
}

/// OpenAI ограничивает имена функциями `[a-zA-Z0-9_-]{1,64}`.
fn sanitize_tool_name(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if name.is_empty() {
        name.push_str("tool");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_names_for_openai() {
        assert_eq!(sanitize_tool_name("fs/read.file"), "fs_read_file");
        assert_eq!(sanitize_tool_name("a".repeat(100).as_str()).len(), 64);
    }

    #[test]
    fn text_parts_are_joined() {
        let parts = [
            json!({"type": "text", "text": "a"}),
            json!({"type": "text", "text": "b"}),
        ];
        assert_eq!(text_from_parts(&parts), "a\nb");
    }
}
