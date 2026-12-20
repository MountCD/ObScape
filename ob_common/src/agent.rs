use crate::config::{AgentConfig, Backend, Config};
use crate::database::{JsonMessageContent, JsonRequestMessage, LlmMessage, Roles, ToolCall};
use crate::tools::registry::ToolSpec;
use futures_util::StreamExt;
use reqwest::Client;
use std::pin::Pin;
use tokio_stream::Stream;

/// Ошибки LLM-слоя. Наружу уходят как `ObScapeError::Llm` → HTTP 502.
#[derive(Debug)]
pub enum AgentError {
    ContextTooLarge,
    ResponseTooLarge,
    InvalidText,
    /// Сетевая/HTTP-ошибка при обращении к апстриму.
    Http(reqwest::Error),
    /// Ошибка сериализации/десериализации JSON.
    Json(serde_json::Error),
    /// Апстрим вернул ответ без ожидаемого `choices[0].message.content` или пустую строку.
    EmptyResponse,
    /// Ответ модели был оборван или отфильтрован (finish_reason = length, content_filter и т.д.).
    TruncatedResponse(String),
    /// Апстрим ответил не-2xx. Тело ответа сохраняется: именно там
    /// лежит настоящая причина (`model not found`, `context overflow`).
    Upstream {
        status: u16,
        retry_after_secs: Option<u64>,
        body: String,
    },
    /// Прочие ошибки .
    Other(String),
    /// Не найден агент с таким именем .
    NotFound(String),
    /// Невозможность использования агента, так как он выключен .
    Disabled(String),
    /// Модель запросила инструмент, но ответ нельзя разобрать.
    ToolCall(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderFailure {
    RateLimited,
    Credentials,
    Context,
    Temporary,
    Rejected,
}

impl ProviderFailure {
    pub fn classify(status: u16, body: &str) -> Self {
        match status {
            429 => Self::RateLimited,
            401 | 403 => Self::Credentials,
            413 => Self::Context,
            400 | 422
                if serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .is_some_and(|v| v["error"]["code"] == "context_length_exceeded") =>
            {
                Self::Context
            }
            408 | 500..=599 => Self::Temporary,
            _ => Self::Rejected,
        }
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentError::ContextTooLarge => {
                f.write_str("system instructions and current turn exceed context budget")
            }
            AgentError::ResponseTooLarge => f.write_str("upstream response exceeds byte limit"),
            AgentError::InvalidText => f.write_str("invalid upstream text"),
            AgentError::Http(e) => write!(f, "http: {e}"),
            AgentError::Json(e) => write!(f, "json: {e}"),
            AgentError::EmptyResponse => write!(f, "Empty response from upstream"),
            AgentError::TruncatedResponse(reason) => {
                write!(f, "upstream response incomplete (finish_reason: {reason})")
            }
            AgentError::Upstream { status, body, .. } => {
                write!(f, "upstream returned {status}")?;
                let body = body.trim();
                if !body.is_empty() {
                    // Тело режем: в ответе может быть большой кусок чужого
                    // промпта, а наружу уходит сообщение об ошибке.
                    let short: String = body.chars().take(400).collect();
                    write!(f, ": {short}")?;
                }
                Ok(())
            }
            AgentError::Other(s) => write!(f, "{s}"),
            AgentError::NotFound(s) => write!(f, "No agents with that name: {s}"),
            AgentError::Disabled(s) => write!(f, "Agent '{s}' is disabled."),
            AgentError::ToolCall(s) => write!(f, "invalid tool call: {s}"),
        }
    }
}

impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AgentError::Http(e) => Some(e),
            AgentError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for AgentError {
    fn from(e: reqwest::Error) -> Self {
        AgentError::Http(e)
    }
}
impl From<serde_json::Error> for AgentError {
    fn from(e: serde_json::Error) -> Self {
        AgentError::Json(e)
    }
}

#[derive(Debug)]
pub enum LlmReply {
    Text(String),
    ToolCalls(Vec<ToolCall>),
}

/// Поток дельт ответа модели: каждая `Ok` — очередной кусок текста,
/// `Err` — обрыв (сеть, таймаут, ошибка апстрима).
pub type DeltaStream = Pin<Box<dyn Stream<Item = Result<String, AgentError>> + Send>>;

/// Запрос к модели без стрима: возвращает готовый текст одним куском.
///
/// Общий API для сервера: вызвать LLM, передав уже открытые конфиг,
/// http-клиент и историю диалога. БД и конфиг-файл не читаются.
pub async fn make_request_with(
    http: &Client,
    cfg: &Config,
    agent: &AgentConfig,
    history: &[JsonMessageContent],
) -> Result<String, AgentError> {
    match make_reply_with_tools(http, cfg, agent, history, &[]).await? {
        LlmReply::Text(text) => Ok(text),
        LlmReply::ToolCalls(_) => Err(AgentError::ToolCall(
            "model requested a tool call, but tools were not enabled".into(),
        )),
    }
}

/// Запрос к модели с объявлением инструментов. Возвращает либо текст,
/// либо набор вызовов инструментов — вызывающая сторона решает, что делать.
pub async fn make_reply_with_tools(
    http: &Client,
    cfg: &Config,
    agent: &AgentConfig,
    history: &[JsonMessageContent],
    tools: &[ToolSpec],
) -> Result<LlmReply, AgentError> {
    if !tools.is_empty() && agent.backend != Backend::OpenAI {
        return Err(AgentError::ToolCall(
            "tools are supported only with the openai backend".into(),
        ));
    }
    let mut timer = ModelTimer::new(agent.backend, false);
    let response = send(http, cfg, agent, history, false, tools).await?;
    let bytes = read_bounded(response, MAX_RESPONSE_BYTES).await?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)?;
    record_usage(&json, agent.backend);
    let result = match agent.backend {
        Backend::OpenAI => parse_openai_reply(&json),
        Backend::Ollama => {
            if json["done_reason"] == "length" || json["done"] == false {
                return Err(AgentError::TruncatedResponse(
                    "incomplete Ollama reply".into(),
                ));
            }
            let text = json["message"]["content"]
                .as_str()
                .ok_or(AgentError::EmptyResponse)?;
            validate_text(text)?;
            Ok(LlmReply::Text(text.into()))
        }
    };
    timer.completed = result.is_ok();
    result
}

/// Запрос к модели со стримом: возвращает поток дельт.
///
/// Ошибки подключения и HTTP-статуса возвращаются до начала потока.
pub async fn make_stream_request(
    http: &Client,
    cfg: &Config,
    agent: &AgentConfig,
    history: &[JsonMessageContent],
) -> Result<DeltaStream, AgentError> {
    let timer = ModelTimer::new(agent.backend, true);
    let response = send(http, cfg, agent, history, true, &[]).await?;
    let stream = deltas(response.bytes_stream(), agent.backend);
    Ok(Box::pin(async_stream::stream! {
        let mut timer = timer;
        futures_util::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            let failed = item.is_err();
            yield item;
            if failed { return; }
        }
        timer.completed = true;
    }))
}

/// Сохраняет контекст запроса даже при отмене потока клиентом.
struct ModelTimer {
    span: tracing::Span,
    started: std::time::Instant,
    backend: Backend,
    stream: bool,
    completed: bool,
}
impl ModelTimer {
    fn new(backend: Backend, stream: bool) -> Self {
        Self {
            span: tracing::Span::current(),
            started: std::time::Instant::now(),
            backend,
            stream,
            completed: false,
        }
    }
}
impl Drop for ModelTimer {
    fn drop(&mut self) {
        tracing::info!(parent: &self.span, backend = ?self.backend, stream = self.stream,
            completed = self.completed, llm_ms = self.started.elapsed().as_millis() as u64, "model call ended");
    }
}

fn record_usage(json: &serde_json::Value, backend: Backend) {
    let (input, output) = match backend {
        Backend::OpenAI => (
            &json["usage"]["prompt_tokens"],
            &json["usage"]["completion_tokens"],
        ),
        Backend::Ollama => (&json["prompt_eval_count"], &json["eval_count"]),
    };
    if input.is_u64() || output.is_u64() {
        tracing::info!(
            ?backend,
            input_tokens = input.as_u64(),
            output_tokens = output.as_u64(),
            "model usage"
        );
    }
}

/// Тело OpenAI-совместимого запроса — общее для стрима и не-стрима.
fn openai_body(
    agent: &AgentConfig,
    wire_history: Vec<LlmMessage>,
    stream: bool,
    tools: &[ToolSpec],
) -> serde_json::Value {
    if tools.is_empty() {
        return serde_json::json!(JsonRequestMessage::new(
            agent.model_id.clone(),
            wire_history,
            stream
        ));
    }
    let tools = tools
        .iter()
        .map(|spec| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.parameters,
                }
            })
        })
        .collect();
    serde_json::json!(JsonRequestMessage::with_tools(
        agent.model_id.clone(),
        wire_history,
        stream,
        tools
    ))
}

pub(crate) const MAX_CONTEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 4096;

fn validate_text(text: &str) -> Result<(), AgentError> {
    if text.contains('\0') {
        return Err(AgentError::InvalidText);
    }
    if text.trim().is_empty() {
        return Err(AgentError::EmptyResponse);
    }
    Ok(())
}

// Системные инструкции обязательны. Из обычных сообщений берём
// непрерывный суффикс, начинающийся с пользовательской реплики.
fn budget(body: &mut serde_json::Value, limit: usize) -> Result<(), AgentError> {
    let mut size = serde_json::to_vec(body)?.len();
    let messages = body["messages"]
        .as_array_mut()
        .ok_or(AgentError::ContextTooLarge)?;
    let mut keep_from = 0;
    for (i, msg) in messages.iter().enumerate() {
        if msg["role"] == "system" {
            continue;
        }
        if msg["role"] == "user" && size <= limit {
            keep_from = i;
            break;
        }
        size = size.saturating_sub(serde_json::to_vec(msg)?.len() + 1);
        keep_from = i + 1;
    }
    if keep_from > 0 {
        let mut i = 0;
        messages.retain(|m| {
            i += 1;
            i > keep_from || m["role"] == "system"
        });
        if !messages.iter().any(|m| m["role"] == "user") {
            return Err(AgentError::ContextTooLarge);
        }
    }
    if size > limit {
        return Err(AgentError::ContextTooLarge);
    }
    Ok(())
}

async fn send(
    http: &Client,
    cfg: &Config,
    agent: &AgentConfig,
    history: &[JsonMessageContent],
    stream: bool,
    tools: &[ToolSpec],
) -> Result<reqwest::Response, AgentError> {
    let messages = history.iter().map(LlmMessage::from).collect();
    let (request, mut body) = match agent.backend {
        Backend::OpenAI => (
            http.post(&agent.api_url).bearer_auth(&agent.api_key),
            openai_body(agent, messages, stream, tools),
        ),
        Backend::Ollama => {
            let mut url = reqwest::Url::parse(&agent.api_url)
                .map_err(|_| AgentError::Other("invalid Ollama URL".into()))?;
            url.set_path(&format!("{}/api/chat", url.path().trim_end_matches('/')));
            (
                http.post(url),
                serde_json::json!({"model":agent.model_id,"messages":ollama_messages(messages)?,"stream":stream}),
            )
        }
    };
    budget(&mut body, MAX_CONTEXT_BYTES)?;
    let bytes = serde_json::to_vec(&body)?;
    tracing::info!(backend = ?agent.backend, stream, context_bytes = bytes.len(),
        message_count = body["messages"].as_array().map_or(0, Vec::len), "model request");
    if cfg.verbose {
        let roles: Vec<_> = body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .take(64)
            .filter_map(|m| m["role"].as_str())
            .collect();
        crate::vlog!(cfg, "roles (first 64): {roles:?}");
    }
    dump_context(cfg, &body);
    drop(body);
    let response = request
        .header("content-type", "application/json")
        .body(bytes)
        .timeout(std::time::Duration::from_secs(agent.timeout_secs))
        .send()
        .await?;
    let status = response.status();
    tracing::info!(upstream_status = status.as_u16(), "model response headers");
    if !status.is_success() {
        let retry_after_secs = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let bytes = read_bounded(response, MAX_DIAGNOSTIC_BYTES)
            .await
            .unwrap_or_default();
        return Err(AgentError::Upstream {
            status: status.as_u16(),
            retry_after_secs,
            body: String::from_utf8_lossy(&bytes).chars().take(400).collect(),
        });
    }
    Ok(response)
}

fn dump_context(cfg: &Config, body: &serde_json::Value) {
    if std::env::var("OBSCAPE_DUMP_CONTEXT").as_deref() != Ok("1") {
        return;
    }
    let mut secrets = vec![cfg.database_url.as_str()];
    secrets.extend(cfg.api_token.as_deref());
    secrets.extend(cfg.user_tokens.iter().flatten().map(|u| u.token.as_str()));
    for agent in cfg.agents.values() {
        secrets.extend([agent.api_key.as_str(), agent.api_url.as_str()]);
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut remaining = 2048;
    for message in body["messages"].as_array().into_iter().flatten().rev() {
        if remaining == 0 {
            break;
        }
        let role = message["role"].as_str().unwrap_or_default();
        if !matches!(role, "user" | "assistant") {
            continue;
        }
        let Some(text) = message["content"].as_str() else {
            continue;
        };
        let excerpt = redact_excerpt(text, &secrets, remaining);
        remaining = remaining.saturating_sub(excerpt.chars().count() + 1);
        eprintln!("[context] {role} {excerpt:?}");
    }
}

fn redact_excerpt(text: &str, secrets: &[&str], limit: usize) -> String {
    let mut safe = text.to_owned();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        safe = safe.replace(secret, "***");
    }
    let mut out = String::new();
    for line in safe.lines() {
        let lower = line.to_ascii_lowercase();
        let line = if [
            "bearer",
            "password",
            "secret",
            "token",
            "api_key",
            "api-key",
            "api key",
            "authorization",
            "://",
        ]
        .iter()
        .any(|key| lower.contains(key))
        {
            "[redacted]"
        } else {
            line
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.extend(line.chars().take(limit));
        if out.len() >= limit {
            break;
        }
    }
    out.chars().take(limit).collect()
}

async fn read_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, AgentError> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - data.len() {
            return Err(AgentError::ResponseTooLarge);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Разобрать ответ OpenAI completions: обычный текст или вызов инструментов.
fn parse_openai_reply(response: &serde_json::Value) -> Result<LlmReply, AgentError> {
    let choice = response["choices"]
        .as_array()
        .and_then(|c| c.first())
        .ok_or(AgentError::EmptyResponse)?;

    if let Some(finish_reason) = choice["finish_reason"].as_str() {
        match finish_reason {
            "stop" | "tool_calls" => {}
            "length" | "content_filter" | "null" => {
                return Err(AgentError::TruncatedResponse(finish_reason.to_string()));
            }
            other => {
                return Err(AgentError::TruncatedResponse(other.to_string()));
            }
        }
    }

    let message = &choice["message"];
    if let Some(calls) = message["tool_calls"].as_array()
        && !calls.is_empty()
    {
        let mut parsed = Vec::with_capacity(calls.len());
        for call in calls {
            let tool: ToolCall = serde_json::from_value(call.clone())
                .map_err(|e| AgentError::ToolCall(e.to_string()))?;
            if tool.kind != "function"
                || tool.function.name.trim().is_empty()
                || tool.id.contains('\0')
                || tool.function.name.contains('\0')
                || tool.function.arguments.contains('\0')
            {
                return Err(AgentError::ToolCall(
                    "tool call must be a non-empty `function`".into(),
                ));
            }
            serde_json::from_str::<serde_json::Value>(&tool.function.arguments)
                .map_err(|e| AgentError::ToolCall(format!("invalid tool arguments: {e}")))?;
            parsed.push(tool);
        }
        return Ok(LlmReply::ToolCalls(parsed));
    }

    let content = message["content"]
        .as_str()
        .ok_or(AgentError::EmptyResponse)?;
    validate_text(content)?;
    Ok(LlmReply::Text(content.to_string()))
}

/// Обычный текстовый ответ — обёртка над [`parse_openai_reply`] для тестов.
#[cfg(test)]
fn parse_openai_response(response: &serde_json::Value) -> Result<String, AgentError> {
    match parse_openai_reply(response)? {
        LlmReply::Text(text) => Ok(text),
        LlmReply::ToolCalls(_) => Err(AgentError::ToolCall(
            "model requested tool calls in a text-only path".into(),
        )),
    }
}

// Считаем все байты потока, включая комментарии и незаконченные строки.
// UTF-8 декодируется только после сборки строки из сетевых фрагментов.
fn deltas<B: AsRef<[u8]>>(
    mut stream: impl Stream<Item = Result<B, reqwest::Error>> + Unpin,
    backend: Backend,
) -> impl Stream<Item = Result<String, AgentError>> {
    async_stream::try_stream! {
        let mut remaining = MAX_RESPONSE_BYTES;
        let mut line = Vec::new();
        let mut has_text = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            let bytes = chunk.as_ref();
            remaining = remaining.checked_sub(bytes.len()).ok_or(AgentError::ResponseTooLarge)?;
            for part in bytes.split_inclusive(|b| *b == b'\n') {
                line.extend_from_slice(part);
                if !line.ends_with(b"\n") {
                    continue;
                }
                let (text, done) = parse_stream_line(&line, backend)?;
                line.clear();
                if text.contains('\0') {
                    Err(AgentError::InvalidText)?;
                }
                if !text.is_empty() {
                    has_text |= !text.trim().is_empty();
                    yield text;
                }
                if done {
                    if !has_text {
                        Err(AgentError::EmptyResponse)?;
                    }
                    return;
                }
            }
        }
        Err(AgentError::TruncatedResponse("unexpected EOF".into()))?;
    }
}

fn parse_stream_line(line: &[u8], backend: Backend) -> Result<(String, bool), AgentError> {
    let raw = std::str::from_utf8(line)
        .map_err(|_| AgentError::InvalidText)?
        .trim_end();
    if backend == Backend::Ollama && !raw.is_empty() {
        let v: serde_json::Value = serde_json::from_str(raw)?;
        record_usage(&v, Backend::Ollama);
        if v.get("error").is_some() || v["done_reason"] == "length" {
            return Err(AgentError::InvalidText);
        }
        return Ok((
            v["message"]["content"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            v["done"] == true,
        ));
    }
    match parse_sse_line(raw) {
        SseLine::Delta(t) => Ok((t, false)),
        SseLine::Done => Ok((String::new(), true)),
        SseLine::Invalid => Err(AgentError::InvalidText),
        SseLine::None => Ok((String::new(), false)),
    }
}

/// Одна значимая строка SSE-потока.
enum SseLine {
    Invalid,
    /// Очередная порция текста.
    Delta(String),
    /// `data: [DONE]` — конец ответа.
    Done,
    /// Служебная строка (пустая, `event:`, комментарий) или чанк без текста.
    None,
}

fn parse_sse_line(line: &str) -> SseLine {
    let Some(data) = line.strip_prefix("data:") else {
        return SseLine::None;
    };
    let data = data.trim();
    if data == "[DONE]" {
        return SseLine::Done;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
        return SseLine::Invalid;
    };
    record_usage(&value, Backend::OpenAI);
    if value.get("error").is_some()
        || value["choices"][0]["finish_reason"]
            .as_str()
            .is_some_and(|r| r != "stop")
    {
        return SseLine::Invalid;
    }
    // Основной путь — `delta.content`; `message.content` встречается
    // у серверов, которые отдают один чанк вместо потока.
    let delta = value["choices"][0]["delta"]["content"]
        .as_str()
        .or_else(|| value["choices"][0]["message"]["content"].as_str())
        .unwrap_or_default();
    if delta.is_empty() {
        SseLine::None
    } else {
        SseLine::Delta(delta.to_string())
    }
}

/// История чата → сообщения Ollama. Картинки (`save_media` не влияет)
/// уходят как `Image::from_base64`, текст — как есть.
fn ollama_messages(
    wire_history: Vec<LlmMessage>,
) -> Result<Vec<ollama_rs::generation::chat::ChatMessage>, AgentError> {
    use ollama_rs::generation::chat::ChatMessage;
    use ollama_rs::generation::images::Image;

    wire_history
        .into_iter()
        .map(|m| {
            let text = m
                .content
                .as_ref()
                .and_then(|c| c.as_text())
                .unwrap_or_default()
                .to_string();
            let images: Vec<Image> = m
                .content
                .as_ref()
                .map(|c| {
                    c.data_urls()
                        .iter()
                        .filter_map(|url| base64_payload(url))
                        .map(Image::from_base64)
                        .collect()
                })
                .unwrap_or_default();
            Ok(match (m.role, images.is_empty()) {
                (Roles::System, _) => ChatMessage::system(text),
                (Roles::User, false) => ChatMessage::user(text).with_images(images),
                (Roles::User, true) => ChatMessage::user(text),
                (Roles::Assistant, _) => ChatMessage::assistant(text),
                (Roles::Tool, _) => ChatMessage::tool(text),
            })
        })
        .collect()
}

/// Вытащить base64 из data-URL (`data:image/png;base64,<data>`).
fn base64_payload(url: &str) -> Option<String> {
    let (_, data) = url.split_once(",")?;
    Some(data.to_string())
}

/// Найти агента по ключу из `config.agents` и убедиться, что он включён.
pub fn resolve_agent(cfg: &Config, kind: &str) -> Result<AgentConfig, AgentError> {
    let agent = cfg
        .agents
        .get(kind)
        .ok_or_else(|| AgentError::NotFound(kind.to_string()))?;
    if !agent.enabled {
        return Err(AgentError::Disabled(kind.to_string()));
    }
    Ok(agent.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_preserves_system_and_complete_tool_turns() {
        let mut body = serde_json::json!({"messages":[
            {"role":"system","content":"keep"},
            {"role":"user","content":"old"},
            {"role":"assistant","tool_calls":[{}]},
            {"role":"tool","content":"result"},
            {"role":"user","content":"new"},
            {"role":"assistant","tool_calls":[{}]},
            {"role":"tool","content":"keep"}
        ]});
        let limit = serde_json::to_vec(&body).unwrap().len() - 1;
        budget(&mut body, limit).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 4);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "new");
        let exact = serde_json::to_vec(&body).unwrap().len();
        budget(&mut body, exact).unwrap();
        assert!(matches!(
            budget(&mut body, exact - 1),
            Err(AgentError::ContextTooLarge)
        ));
    }

    #[test]
    fn context_dump_is_bounded_and_masks_secrets() {
        let text = "hello xyz\nAuthorization: Bearer abc\nhttps://private/db\npassword=p";
        let result = redact_excerpt(text, &["xyz"], 100);
        assert_eq!(result, "hello ***\n[redacted]\n[redacted]\n[redacted]");
        assert_eq!(redact_excerpt("привет", &[], 3), "при");
    }

    #[test]
    fn rejects_nul_in_model_text() {
        let body = serde_json::json!({"choices":[{"message":{"content":"hi\0"}}]});
        assert!(matches!(
            parse_openai_reply(&body),
            Err(AgentError::InvalidText)
        ));
    }

    #[tokio::test]
    async fn sse_handles_split_utf8_and_limits_unterminated_lines() {
        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"ёж\"}}]}\n\ndata: [DONE]\n";
        let chunks = tokio_stream::iter(raw.as_bytes().chunks(1).map(Ok));
        let result: Vec<_> = deltas(chunks, Backend::OpenAI).collect().await;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].as_ref().unwrap(), "ёж");

        let chunks = tokio_stream::iter([Ok(vec![b'x'; MAX_RESPONSE_BYTES]), Ok(vec![b'x'])]);
        let result: Vec<_> = deltas(chunks, Backend::OpenAI).collect().await;
        assert!(matches!(
            result.as_slice(),
            [Err(AgentError::ResponseTooLarge)]
        ));
    }

    #[test]
    fn parses_openai_delta_chunks() {
        let chunk = r#"data: {"choices":[{"delta":{"content":"Hel"}}]}"#;
        assert!(matches!(parse_sse_line(chunk), SseLine::Delta(t) if t == "Hel"));

        // Пустая дельта (роль, первый чанк) — не текст.
        let role_only = r#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#;
        assert!(matches!(parse_sse_line(role_only), SseLine::None));

        // Некоторые серверы отдают один чанк с `message`.
        let full = r#"data: {"choices":[{"message":{"content":"ok"}}]}"#;
        assert!(matches!(parse_sse_line(full), SseLine::Delta(t) if t == "ok"));
    }

    #[test]
    fn parses_done_and_ignores_service_lines() {
        assert!(matches!(parse_sse_line("data: [DONE]"), SseLine::Done));
        assert!(matches!(parse_sse_line("data:[DONE]"), SseLine::Done));
        assert!(matches!(parse_sse_line(""), SseLine::None));
        assert!(matches!(parse_sse_line("event: message"), SseLine::None));
        assert!(matches!(parse_sse_line(": keep-alive"), SseLine::None));
        assert!(matches!(parse_sse_line("data: not-json"), SseLine::Invalid));
    }

    #[test]
    fn upstream_error_display_includes_body() {
        let err = AgentError::Upstream {
            retry_after_secs: None,
            status: 400,
            body: r#"{"error":"model not found"}"#.into(),
        };
        let text = err.to_string();
        assert!(text.contains("upstream returned 400"), "{text}");
        assert!(text.contains("model not found"), "{text}");
    }

    #[test]
    fn upstream_error_body_is_truncated() {
        let err = AgentError::Upstream {
            retry_after_secs: None,
            status: 500,
            body: "я".repeat(1000),
        };
        let text = err.to_string();
        assert_eq!(text.chars().filter(|c| *c == 'я').count(), 400);
    }

    #[test]
    fn base64_payload_extracts_data_url_body() {
        assert_eq!(
            base64_payload("data:image/png;base64,AAAA").as_deref(),
            Some("AAAA")
        );
        assert_eq!(base64_payload("not-a-data-url"), None);
    }

    #[test]
    fn parse_openai_response_success() {
        let json = serde_json::json!({
            "choices": [{
                "message": { "content": "Hello world" },
                "finish_reason": "stop"
            }]
        });
        assert_eq!(parse_openai_response(&json).unwrap(), "Hello world");

        // finish_reason can be omitted by some providers
        let json_no_finish = serde_json::json!({
            "choices": [{
                "message": { "content": "Hello world" }
            }]
        });
        assert_eq!(
            parse_openai_response(&json_no_finish).unwrap(),
            "Hello world"
        );
    }

    #[test]
    fn parse_openai_response_rejects_empty_content() {
        let json_empty = serde_json::json!({
            "choices": [{
                "message": { "content": "" },
                "finish_reason": "stop"
            }]
        });
        assert!(matches!(
            parse_openai_response(&json_empty),
            Err(AgentError::EmptyResponse)
        ));

        let json_missing = serde_json::json!({
            "choices": [{
                "message": {},
                "finish_reason": "stop"
            }]
        });
        assert!(matches!(
            parse_openai_response(&json_missing),
            Err(AgentError::EmptyResponse)
        ));

        let json_no_choices = serde_json::json!({
            "choices": []
        });
        assert!(matches!(
            parse_openai_response(&json_no_choices),
            Err(AgentError::EmptyResponse)
        ));
    }

    #[test]
    fn parse_openai_response_rejects_truncated_or_filtered() {
        let json_length = serde_json::json!({
            "choices": [{
                "message": { "content": "Incomplete thought..." },
                "finish_reason": "length"
            }]
        });
        assert!(matches!(
            parse_openai_response(&json_length),
            Err(AgentError::TruncatedResponse(reason)) if reason == "length"
        ));

        let json_filter = serde_json::json!({
            "choices": [{
                "message": { "content": "Blocked..." },
                "finish_reason": "content_filter"
            }]
        });
        assert!(matches!(
            parse_openai_response(&json_filter),
            Err(AgentError::TruncatedResponse(reason)) if reason == "content_filter"
        ));
    }

    #[test]
    fn parses_tool_calls_with_null_content() {
        let json = serde_json::json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "echo", "arguments": "{\"message\":\"hi\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        match parse_openai_reply(&json).unwrap() {
            LlmReply::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "call_1");
                assert_eq!(calls[0].function.name, "echo");
                assert_eq!(calls[0].function.arguments, r#"{"message":"hi"}"#);
            }
            other => panic!("expected tool calls, got {other:?}"),
        }
    }

    #[test]
    fn rejects_malformed_tool_calls() {
        let bad_name = serde_json::json!({
            "choices": [{"message": {"content": null, "tool_calls": [{
                "id": "call_1", "type": "other",
                "function": {"name": "echo", "arguments": "{}"}
            }]}}]
        });
        assert!(matches!(
            parse_openai_reply(&bad_name),
            Err(AgentError::ToolCall(_))
        ));

        let bad_args = serde_json::json!({
            "choices": [{"message": {"content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "echo", "arguments": "not json"}
            }]}}]
        });
        assert!(matches!(
            parse_openai_reply(&bad_args),
            Err(AgentError::ToolCall(_))
        ));
    }

    #[test]
    fn openai_request_includes_tools_only_when_enabled() {
        let history = vec![LlmMessage {
            role: Roles::User,
            content: Some("hi".into()),
            tool_calls: None,
            tool_call_id: None,
        }];
        let plain =
            serde_json::to_value(JsonRequestMessage::new("m".into(), history.clone(), false))
                .unwrap();
        assert!(plain.get("tools").is_none());

        let spec = ToolSpec {
            name: "time".into(),
            description: "clock".into(),
            parameters: serde_json::json!({"type": "object"}),
        };
        let with_tools = serde_json::to_value(JsonRequestMessage::with_tools(
            "m".into(),
            history,
            false,
            vec![serde_json::to_value(&spec).unwrap()],
        ))
        .unwrap();
        assert_eq!(with_tools["tools"][0]["name"], "time");
    }
}
