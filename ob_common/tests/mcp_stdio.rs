//! Интеграционный тест MCP поверх stdio с минимальным сервером на Python.
//! Проверяет полный цикл: initialize → tools/list → tools/call → shutdown.
use ob_common::mcp::{McpManager, McpManifest};
use ob_common::tools::registry::ToolRegistry;
use serde_json::{Value, json};
use std::time::Duration;

/// Дочерний сервер: построчно читает JSON-RPC, отвечает на три метода.
const MOCK_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    try:
        req = json.loads(line)
    except ValueError:
        continue
    if "id" not in req:
        continue
    method = req.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {},
                  "serverInfo": {"name": "mock", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "ping", "description": "Reply with pong.",
                              "inputSchema": {"type": "object", "properties": {
                                  "value": {"type": "string"}}}}]}
    elif method == "tools/call":
        value = req["params"].get("arguments", {}).get("value", "")
        result = {"content": [{"type": "text", "text": "pong:" + value}]}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"],
            "error": {"code": -32601, "message": "unknown method"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn manifest() -> McpManifest {
    let raw = json!({
        "servers": {
            "mock": {"command": "python3", "args": ["-c", MOCK_SERVER]}
        }
    })
    .to_string();
    serde_json::from_str(&raw).expect("manifest")
}

#[tokio::test]
async fn mcp_stdio_round_trip() {
    let manifest = manifest();
    let mut registry = ToolRegistry::new();
    let manager = McpManager::connect(&manifest, &mut registry, false)
        .await
        .expect("connect");

    // tools/list → инструмент зарегистрирован под составным именем.
    let names: Vec<_> = registry.list().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["echo", "mock__ping", "time"]);

    // tools/call → один вызов доходит до дочернего процесса и возвращается.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        registry.call("mock__ping", json!({"value": "hi"})),
    )
    .await
    .expect("call did not time out")
    .expect("tool call");
    assert_eq!(result, Value::String("pong:hi".into()));

    manager.shutdown().await;
}
