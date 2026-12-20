use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Описание MCP-серверов, запускаемых как дочерние процессы.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpManifest {
    #[serde(default)]
    pub servers: HashMap<String, McpServerConfig>,
}

/// Как запустить один MCP-сервер. Команда вызывается напрямую (без shell):
/// `mcp.json` — доверенный конфиг администратора, но произвольные строки
/// всё равно не должны интерпретироваться оболочкой.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

impl McpManifest {
    /// Прочитать и проверить манифест. Отсутствующий файл, пустой файл и
    /// отсутствие `servers` означают «нет MCP-серверов» — работают только
    /// встроенные инструменты. Все остальные ошибки чтения — ошибка запуска.
    pub fn load(path: &Path) -> Result<Self, String> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!("failed to read MCP file {}: {e}", path.display()));
            }
        };
        let manifest: McpManifest = serde_json::from_str(&contents)
            .map_err(|e| format!("invalid MCP file {}: {e}", path.display()))?;
        for (name, server) in &manifest.servers {
            if name.trim().is_empty() {
                return Err("MCP server name must not be empty".into());
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(format!(
                    "MCP server name `{name}` must contain only letters, digits, `_` and `-`"
                ));
            }
            if server.command.trim().is_empty() {
                return Err(format!("MCP server `{name}` has an empty command"));
            }
        }
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_servers() {
        let raw = r#"{"servers":{"fs":{"command":"npx","args":["-y","srv"],"env":{"TOKEN":"x"}}}}"#;
        let m: McpManifest = serde_json::from_str(raw).unwrap();
        let fs = &m.servers["fs"];
        assert_eq!(fs.command, "npx");
        assert_eq!(fs.args, ["-y", "srv"]);
        assert_eq!(fs.env["TOKEN"], "x");
    }

    #[test]
    fn missing_servers_is_ok() {
        let m: McpManifest = serde_json::from_str("{}").unwrap();
        assert!(m.servers.is_empty());
    }

    #[test]
    fn missing_file_means_no_servers() {
        let path = std::env::temp_dir().join(format!(
            "obscape-missing-mcp-{}-{}.json",
            std::process::id(),
            "missing_file_means_no_servers"
        ));
        let _ = std::fs::remove_file(&path);
        let m = McpManifest::load(&path).expect("missing file is not an error");
        assert!(m.servers.is_empty());
    }
}
