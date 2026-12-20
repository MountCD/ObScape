use crate::Assistant;
use crate::config::{self, Config};
use crate::database::Database;
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use ob_common::database::request_hash;
use ob_common::time::unix_secs;
use ob_common::tools::{executor::ToolOutcome, registry::ToolRegistry};
use ob_common::vision::{self, VisionInput};
use ob_lib::{MediaInput, Reply};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::{
    Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::StreamExt;
use tower_http::timeout::TimeoutLayer;
use tracing::Instrument;

const ACTIVE: usize = 8;
const WAITING: usize = 16;
const PER_USER: usize = 4;

struct Admission {
    total: Arc<Semaphore>,
    active: Arc<Semaphore>,
    users: Mutex<std::collections::HashMap<i64, Weak<Semaphore>>>,
}

struct Lease {
    _total: OwnedSemaphorePermit,
    _active: OwnedSemaphorePermit,
    _user: Option<OwnedSemaphorePermit>,
}

impl Admission {
    fn new() -> Self {
        Self {
            total: Arc::new(Semaphore::new(ACTIVE + WAITING)),
            active: Arc::new(Semaphore::new(ACTIVE)),
            users: Mutex::default(),
        }
    }

    async fn acquire(&self, subject: Subject) -> Result<Lease, StatusCode> {
        let total = self
            .total
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let user = if let Some(id) = subject.0 {
            let mut users = self.users.lock().unwrap_or_else(|e| e.into_inner());
            users.retain(|_, s| s.strong_count() > 0);
            let slots = users.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
                let slots = Arc::new(Semaphore::new(PER_USER));
                users.insert(id, Arc::downgrade(&slots));
                slots
            });
            Some(
                slots
                    .try_acquire_owned()
                    .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?,
            )
        } else {
            None
        };
        let active = self
            .active
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(Lease {
            _total: total,
            _active: active,
            _user: user,
        })
    }
}

tokio::task_local! { static REQUEST_ID: u64; }

#[derive(Clone)]
struct FormattedError;

#[derive(Debug, Serialize)]
struct ErrorBody {
    code: String,
    message: String,
    request_id: u64,
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    db: Option<&'static str>,
}

impl ErrorBody {
    fn new(status: StatusCode, message: impl Into<String>, request_id: u64) -> Self {
        let message = message.into();
        Self {
            code: status
                .canonical_reason()
                .unwrap_or("Error")
                .to_ascii_lowercase()
                .replace(' ', "_"),
            error: message.clone(),
            retryable: None,
            retry_after_secs: None,
            message,
            request_id,
            status: None,
            db: None,
        }
    }
}

fn error_response(
    status: StatusCode,
    message: impl Into<String>,
    db: Option<&'static str>,
) -> Response {
    let mut body = ErrorBody::new(
        status,
        message,
        REQUEST_ID.try_with(|id| *id).unwrap_or_default(),
    );
    body.db = db;
    body.status = db.map(|_| "degraded");
    (status, Extension(FormattedError), Json(body)).into_response()
}

async fn request_trace(req: Request, next: Next) -> Response {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let request_id = NEXT.fetch_add(1, Ordering::Relaxed);
    let span =
        tracing::info_span!("http",request_id,turn_id=tracing::field::Empty,method=%req.method());
    let start = std::time::Instant::now();
    let head = req.method() == axum::http::Method::HEAD;
    let mut response = REQUEST_ID
        .scope(request_id, next.run(req))
        .instrument(span.clone())
        .await;
    let status = response.status();
    if (status.is_client_error() || status.is_server_error())
        && response.extensions().get::<FormattedError>().is_none()
    {
        // Отказы роутера, Path и TimeoutLayer. Не отражаем входные данные.
        let body = ErrorBody::new(
            status,
            status.canonical_reason().unwrap_or("Request failed"),
            request_id,
        );
        *response.body_mut() = Json(body).into_response().into_body();
        response.headers_mut().remove(header::CONTENT_LENGTH);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    tracing::info!(parent: &span, status = response.status().as_u16(),
        headers_ms = start.elapsed().as_millis() as u64, "HTTP response");
    response
        .headers_mut()
        .insert("x-request-id", request_id.into());
    response
}

/// Максимальный размер тела запроса (JSON с сообщением, без картинок).
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Максимальный размер тела, если в запросе есть картинка: base64
/// примерно на треть длиннее исходных байтов плюс текст сообщения.
pub const MAX_IMAGE_BODY_BYTES: usize = vision::MAX_IMAGE_BYTES / 3 * 4 + MAX_BODY_BYTES + 4096;
/// Максимальная длина `message` в символах.
pub use ob_lib::MAX_MESSAGE_CHARS;
/// Сколько ждём `SELECT 1` в `/v1/health`.
const HEALTH_DB_TIMEOUT: Duration = Duration::from_secs(2);
/// Период keep-alive-комментариев в SSE-потоке: прокси и браузеры
/// рвут «тихое» соединение, а комментарий `:` держит его живым.
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
/// Заголовок идемпотентности. Ключ уникален в паре с доверительным `user_id`.
const IDEMPOTENCY_HEADER: &str = "idempotency-key";
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;
// Запас поверх `timeout_secs` агента живёт в `config::request_timeout`:
// `Assistant` уже ограничивает каждый запрос апстрима, а слой ловит только
// по-настоящему зависшие запросы. Таймаут считается на каждый запрос, поэтому
// `set`/`reload` через control-сокет учитывается без рестарта.

/// Состояние, разделяемое между всеми хэндлерами.
#[derive(Clone)]
pub struct AppState {
    admission: Arc<Admission>,
    pub assistant: Arc<Assistant>,
    pub db: Database,
}

impl AppState {
    pub fn new(db: Database, cfg: Config) -> Result<Self, crate::ObScapeError> {
        Ok(AppState {
            admission: Arc::new(Admission::new()),
            db: db.clone(),
            assistant: Arc::new(Assistant::try_new(db, cfg)?),
        })
    }

    /// Как [`AppState::new`], но с реестром инструментов из `mcp.json`.
    pub fn with_tools(
        db: Database,
        cfg: Config,
        tools: ToolRegistry,
    ) -> Result<Self, crate::ObScapeError> {
        Ok(AppState {
            admission: Arc::new(Admission::new()),
            db: db.clone(),
            assistant: Arc::new(Assistant::with_tools(db, cfg, tools)?),
        })
    }
}

/// Корневой роутер. `/v1/health` открыт всегда, остальное — за токеном,
/// если он задан.
pub fn router(state: AppState) -> Router {
    // Лимит тела зависит от того, есть ли картинка, поэтому он внутри
    // хэндлеров, а не `RequestBodyLimitLayer` на всём роутере.
    let chat = Router::new()
        .route("/v1/chats", get(list_chats))
        .route("/v1/chats/{chat_id}", get(export_chat).delete(delete_chat))
        .route("/v1/chat/new", post(create_chat))
        .route("/v1/chat/message", post(post_message))
        .route("/v1/media/{message_id}", get(media))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new()
        .route("/v1/live", get(|| async { StatusCode::OK }))
        .route("/v1/health", get(health))
        .merge(chat)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            config::request_timeout(&state.assistant.config()),
        ))
        .layer(middleware::from_fn(request_trace))
        .with_state(state)
}

/// None означает доверенный backend или локальный режим.
#[derive(Clone, Copy)]
struct Subject(Option<i64>);

impl Subject {
    fn authorize(self, claimed: i64) -> Result<i64, AppError> {
        match self.0 {
            Some(id) if id != claimed => Err(AppError::Forbidden),
            Some(id) => Ok(id),
            None => Ok(claimed),
        }
    }
}

async fn require_token(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let cfg = state.assistant.config();
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(v, _)| v.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
        .filter(|v| !v.is_empty());
    let subject = match (&cfg.user_tokens, cfg.api_token.as_deref(), presented) {
        (Some(users), None, Some(token)) => users
            .iter()
            .find(|user| constant_time_eq(token.as_bytes(), user.token.as_bytes()))
            .map(|user| Subject(Some(user.user_id))),
        (None, Some(expected), Some(token))
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) =>
        {
            Some(Subject(None))
        }
        (None, None, _) => Some(Subject(None)),
        _ => None,
    };
    let Some(subject) = subject else {
        let mut response = error_response(
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token",
            None,
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static("Bearer"),
        );
        return response;
    };
    if req.method() == axum::http::Method::POST {
        let start = std::time::Instant::now();
        let lease = match state.admission.acquire(subject).await {
            Ok(lease) => lease,
            Err(status) => {
                return error_response(status, "generation capacity exceeded", None);
            }
        };
        let active = ACTIVE - state.admission.active.available_permits();
        let queued =
            (ACTIVE + WAITING - state.admission.total.available_permits()).saturating_sub(active);
        tracing::info!(
            active,
            queued,
            queue_ms = start.elapsed().as_millis() as u64,
            "chat admitted"
        );
        req.extensions_mut().insert(Arc::new(lease));
    }
    req.extensions_mut().insert(subject);
    next.run(req).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---- DTO ----------------------------------------------------------------

/// Запрос на новое сообщение в существующем чате.
#[derive(Debug, Deserialize)]
pub struct MessageIn {
    pub user_id: i64,
    pub chat_id: i64,
    pub message: String,
    /// Картинка: data-URL (`data:image/png;base64,...`) или голый base64.
    #[serde(default)]
    pub image: Option<String>,
    /// `true` — сохранить картинку в БД (постоянный чат), иначе она
    /// останется во временном кэше.
    #[serde(default)]
    pub save_media: bool,
    /// `true` — ответ отдаётся потоком SSE.
    #[serde(default)]
    pub stream: bool,
}

/// Запрос на создание нового чата с первым сообщением.
#[derive(Debug, Deserialize)]
pub struct NewChatIn {
    pub user_id: i64,
    pub message: String,
    /// Ключ из `config.agents`; если не указан — агент с `main = true`.
    #[serde(default)]
    pub agent: Option<String>,
    /// Картинка: data-URL или голый base64 (см. [`MessageIn::image`]).
    #[serde(default)]
    pub image: Option<String>,
    /// `true` — сохранить картинку в БД.
    #[serde(default)]
    pub save_media: bool,
    /// `true` — ответ отдаётся потоком SSE.
    #[serde(default)]
    pub stream: bool,
}

/// Ответ ядра: идентификатор чата, метка времени, текст ассистента и
/// всё, что выполнили инструменты за этот ход.
#[derive(Debug, Serialize)]
pub struct AssistantOut {
    pub chat_id: i64,
    /// Unix-time в секундах.
    pub time: i64,
    pub message: String,
    pub tools: Vec<ToolOutcome>,
}

impl AssistantOut {
    fn new(chat_id: i64, reply: Reply) -> Self {
        AssistantOut {
            chat_id,
            time: unix_secs(),
            message: reply.message,
            tools: reply.tools,
        }
    }
}

/// Тело SSE-события стриминга.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum StreamOut {
    /// Очередная порция текста.
    Delta { delta: String },
    /// Финальное событие: та же полезная нагрузка, что у не-стримингового
    /// ответа, плюс флаг `done`.
    Done {
        chat_id: i64,
        time: i64,
        message: String,
        tools: Vec<ToolOutcome>,
        done: bool,
    },
    /// Ошибка на середине потока (или обрыв апстрима).
    Error(ErrorBody),
}

/// Событие SSE: `data: {...}\n\n`. Ошибки сериализации невозможны
/// (структуры без хитрых типов), поэтому `unwrap_or_default`.
fn sse_event(payload: &StreamOut) -> Event {
    let data = serde_json::to_string(payload).unwrap_or_default();
    Event::default().data(data)
}

/// Разобрать необязательную картинку в `(VisionInput, save_media)`.
fn parse_image(image: Option<String>, save_media: bool) -> Result<Option<MediaInput>, AppError> {
    let Some(raw) = image else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let parsed = VisionInput::parse(&raw).map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Some(MediaInput::new(parsed, save_media)))
}

/// Размер тела запроса ограничивается отдельно для картинок: `Json`
/// вычитывает тело целиком, поэтому без проверки большой base64 съел
/// бы память до всякой валидации.
async fn read_limited_body(req: Request, limit: usize) -> Result<bytes::Bytes, AppError> {
    axum::body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| AppError::TooLarge(format!("request body is too large (max {limit} bytes)")))
}

// ---- Ошибки -------------------------------------------------------------

/// Тип ошибки для хэндлеров. `IntoResponse` маппит варианты в HTTP-статусы.
#[derive(Debug)]
pub enum AppError {
    UnsupportedMediaType,
    Forbidden,
    BadRequest(String),
    /// Тело запроса больше разрешённого (413).
    TooLarge(String),
    NotFound(String),
    /// Конфликт идемпотентности: тот же ключ с другим телом или незавершённая
    /// операция (409). Повтор не должен запускать вторую генерацию.
    Conflict(String),
    Core(crate::ObScapeError),
}

impl AppError {
    /// HTTP-статус для варианта ошибки; текст берётся из `Display`.
    fn status(&self) -> StatusCode {
        match self {
            AppError::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            AppError::Forbidden => StatusCode::FORBIDDEN,
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            AppError::Conflict(_) => StatusCode::CONFLICT,
            AppError::Core(e) => match e {
                crate::ObScapeError::BadRequest(_) => StatusCode::BAD_REQUEST,
                crate::ObScapeError::ChatAgentUnavailable => StatusCode::CONFLICT,
                crate::ObScapeError::Llm(ob_common::agent::AgentError::ContextTooLarge) => {
                    StatusCode::PAYLOAD_TOO_LARGE
                }
                crate::ObScapeError::Llm(ob_common::agent::AgentError::Http(e))
                    if e.is_timeout() =>
                {
                    StatusCode::GATEWAY_TIMEOUT
                }
                crate::ObScapeError::Llm(_) => StatusCode::BAD_GATEWAY,
                crate::ObScapeError::Db(_) | crate::ObScapeError::Internal(_) => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            },
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::UnsupportedMediaType => f.write_str("expected application/json"),
            AppError::Forbidden => f.write_str("user_id does not match bearer token"),
            AppError::BadRequest(m)
            | AppError::TooLarge(m)
            | AppError::NotFound(m)
            | AppError::Conflict(m) => write!(f, "{m}"),
            AppError::Core(e) => write!(f, "{e}"),
        }
    }
}

impl From<crate::ObScapeError> for AppError {
    fn from(e: crate::ObScapeError) -> Self {
        AppError::Core(e)
    }
}

// ---- Идемпотентность (R09) ----------------------------------------------

/// Что делать с запросом после проверки `Idempotency-Key`.
enum IdempotencyDecision {
    /// Ключ свободен (или заголовок не задан) — выполняем операцию.
    Proceed,
    /// Операция уже завершилась: отдаём сохранённый ответ без вызова модели.
    Replay(String),
}

/// Прочитать и проверить ключ: только видимые ASCII, 1..255 байт.
fn idempotency_key(req: &Request) -> Result<Option<String>, AppError> {
    let Some(raw) = req.headers().get(IDEMPOTENCY_HEADER) else {
        return Ok(None);
    };
    let key = raw
        .to_str()
        .map_err(|_| AppError::BadRequest("Idempotency-Key must be visible ASCII".into()))?;
    if key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || key.bytes().any(|b| b <= 0x20 || b >= 0x7f)
    {
        return Err(AppError::BadRequest(
            "Idempotency-Key must be 1..255 visible ASCII characters".into(),
        ));
    }
    Ok(Some(key.to_string()))
}

/// Reserve or replay. Три попытки закрывают гонку двух одновременно
/// пришедших запросов с одним ключом: второй увидит запись первого.
async fn idempotency_check(
    db: &Database,
    user_id: i64,
    key: &str,
    operation: &str,
    hash: &str,
) -> Result<IdempotencyDecision, AppError> {
    for _ in 0..3 {
        let record = db
            .idempotency_get(user_id, key)
            .await
            .map_err(crate::ObScapeError::Db)?;
        if let Some(record) = record {
            if record.operation != operation || record.request_hash != hash {
                return Err(AppError::Conflict(
                    "Idempotency-Key was already used with a different request".into(),
                ));
            }
            return match record.response {
                Some(json) => Ok(IdempotencyDecision::Replay(json)),
                None => Err(AppError::Conflict(
                    "an operation with this Idempotency-Key is still in progress".into(),
                )),
            };
        }
        if db
            .idempotency_begin(user_id, key, operation, hash)
            .await
            .map_err(crate::ObScapeError::Db)?
        {
            return Ok(IdempotencyDecision::Proceed);
        }
    }
    Err(AppError::Conflict(
        "could not reserve Idempotency-Key, retry the request".into(),
    ))
}

/// Сохранить успешный ответ. Ошибка записи не отменяет уже выполненную и
/// оплаченную операцию: повтор всё равно получит `409` по занятому ключу.
async fn idempotency_complete(
    db: &Database,
    user_id: i64,
    chat_id: i64,
    key: &str,
    response_json: &str,
) {
    if let Err(e) = db
        .cache_chat_response(user_id, chat_id, key, response_json)
        .await
    {
        tracing::error!(user_id,cause=%ob_lib::database_cause(&e),"failed to store response for idempotency key");
    }
}

/// Явная ошибка операции освобождает ключ: повтор после реального сбоя
/// допустим и не создаёт дублей (успешные ответы не удаляются).
async fn idempotency_abort(db: &Database, user_id: i64, key: &str) {
    if let Err(e) = db.idempotency_release(user_id, key).await {
        tracing::error!(user_id,cause=%ob_lib::database_cause(&e),"failed to release idempotency key");
    }
}

fn replay_response(json: &str) -> Response {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(value) => Json(value).into_response(),
        Err(_) => AppError::Core(crate::ObScapeError::Internal(
            "corrupted idempotency record".into(),
        ))
        .into_response(),
    }
}

/// Выполнить операцию с ключом: либо вернуть сохранённый результат,
/// либо выполнить действие один раз и зафиксировать ответ.
async fn idempotent<F, Fut>(
    state: &AppState,
    user_id: i64,
    key: Option<String>,
    operation: &str,
    hash: &str,
    action: F,
) -> Result<Response, AppError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<AssistantOut, AppError>>,
{
    let Some(key) = key else {
        return Ok(Json(action().await?).into_response());
    };
    match idempotency_check(&state.db, user_id, &key, operation, hash).await? {
        IdempotencyDecision::Replay(json) => Ok(replay_response(&json)),
        IdempotencyDecision::Proceed => match action().await {
            Ok(out) => {
                // `AssistantOut` всегда сериализуем, но на всякий случай не
                // роняем уже выполненный запрос из-за ошибки сериализации.
                match serde_json::to_string(&out) {
                    Ok(json) => {
                        idempotency_complete(&state.db, user_id, out.chat_id, &key, &json).await;
                    }
                    Err(e) => tracing::error!("failed to serialize idempotent response: {e}"),
                }
                Ok(Json(out).into_response())
            }
            Err(e) => {
                idempotency_abort(&state.db, user_id, &key).await;
                Err(e)
            }
        },
    }
}

impl AppError {
    fn public_message(&self) -> String {
        let status = self.status();
        if let Self::Core(e) = self
            && status.is_server_error()
        {
            tracing::error!(status=status.as_u16(),cause=%e.diagnostic(),"chat request failed");
            return if status == StatusCode::GATEWAY_TIMEOUT {
                "upstream request timed out"
            } else if status == StatusCode::BAD_GATEWAY {
                "upstream request failed"
            } else {
                "internal server error"
            }
            .into();
        }
        if matches!(self, Self::Core(crate::ObScapeError::ChatAgentUnavailable)) {
            tracing::warn!(status = 409, "chat agent unavailable");
        }
        self.to_string()
    }
}

impl AppError {
    fn body(&self, id: u64) -> ErrorBody {
        use ob_common::agent::{AgentError, ProviderFailure};
        let mut dto = ErrorBody::new(self.status(), self.public_message(), id);
        if let Self::Core(crate::ObScapeError::Llm(e)) = self {
            dto.retryable = Some(false);
            if let AgentError::Upstream {
                status,
                body,
                retry_after_secs,
            } = e
            {
                let kind = ProviderFailure::classify(*status, body);
                dto.code = match kind {
                    ProviderFailure::RateLimited => "provider_rate_limited",
                    ProviderFailure::Credentials => "provider_credentials",
                    ProviderFailure::Context => "provider_context_limit",
                    ProviderFailure::Temporary => "provider_temporary",
                    ProviderFailure::Rejected => "provider_rejected",
                }
                .into();
                if kind == ProviderFailure::RateLimited {
                    dto.retryable = Some(true);
                    dto.retry_after_secs = *retry_after_secs;
                }
            }
        }
        dto
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        let body = self.body(REQUEST_ID.try_with(|id| *id).unwrap_or_default());
        let retry = body.retry_after_secs;
        let mut response = (self.status(), Extension(FormattedError), Json(body)).into_response();
        if let Some(seconds) = retry {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

// ---- Хэндлеры -----------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    user_id: i64,
    #[serde(default)]
    after: i64,
    limit: Option<u32>,
}

impl PageQuery {
    fn validate(&self, subject: Subject) -> Result<u32, AppError> {
        subject.authorize(self.user_id)?;
        let limit = self.limit.unwrap_or(20);
        if self.after < 0 || !(1..=50).contains(&limit) {
            return Err(AppError::BadRequest(
                "expected after >= 0 and limit between 1 and 50".into(),
            ));
        }
        Ok(limit)
    }
}

#[derive(Serialize)]
struct Page<T> {
    items: Vec<T>,
    next_after: Option<i64>,
}

fn page<T>(mut items: Vec<T>, limit: u32, id: impl Fn(&T) -> i64) -> Json<Page<T>> {
    let more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let next_after = items.last().filter(|_| more).map(id);
    Json(Page { items, next_after })
}

async fn list_chats(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Query(q): Query<PageQuery>,
) -> Result<Json<Page<ob_common::database::ChatSummary>>, AppError> {
    let limit = q.validate(subject)?;
    let items = state
        .db
        .list_chats(q.user_id, q.after, limit + 1)
        .await
        .map_err(crate::ObScapeError::Db)?;
    Ok(page(items, limit, |c| c.chat_id))
}

async fn export_chat(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Path(chat): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Result<Json<Page<ob_common::database::TranscriptEntry>>, AppError> {
    let limit = q.validate(subject)?;
    ob_lib::validate_chat_id(chat)?;
    if state
        .db
        .chat_agent_for_user(chat, q.user_id)
        .await
        .map_err(crate::ObScapeError::Db)?
        .is_none()
    {
        return Err(AppError::NotFound("chat not found".into()));
    }
    let items = state
        .db
        .transcript(q.user_id, chat, q.after, limit + 1)
        .await
        .map_err(crate::ObScapeError::Db)?;
    Ok(page(items, limit, |m| m.id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerQuery {
    user_id: i64,
}

async fn delete_chat(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Path(chat): Path<i64>,
    Query(q): Query<OwnerQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = subject.authorize(q.user_id)?;
    if !state.assistant.delete_chat(user, chat).await? {
        return Err(AppError::NotFound("chat not found".into()));
    }
    Ok(Json(serde_json::json!({"deleted":true})))
}

/// `GET /v1/health` — 200, если БД отвечает на `SELECT 1`, иначе 503.
/// Текст ошибки БД наружу не отдаём.
async fn health(State(state): State<AppState>) -> impl IntoResponse {
    match tokio::time::timeout(HEALTH_DB_TIMEOUT, state.db.ping()).await {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ok", "db": "ok" })),
        )
            .into_response(),
        Ok(Err(e)) => {
            tracing::error!(cause=%ob_lib::database_cause(&e),"health check failed");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "database health check failed",
                Some("timeout"),
            )
        }
        Err(_) => {
            tracing::error!("health: database check timed out");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "database health check failed",
                Some("unavailable"),
            )
        }
    }
}

/// `POST /v1/chat/new` — создать новый чат с первым сообщением пользователя.
///
/// `?stream=true` (или `"stream": true` в теле) → ответ уходит SSE-потоком.
async fn create_chat(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Extension(lease): Extension<Arc<Lease>>,
    req: Request,
) -> Result<Response, AppError> {
    let wants_stream = is_stream_request(&req);
    let key = idempotency_key(&req)?;
    let (req, raw): (NewChatIn, _) = read_json_with_body(req).await?;
    let user_id = subject.authorize(req.user_id)?;
    ob_lib::validate_message_text(&req.message)?;
    let media: Vec<MediaInput> = parse_image(req.image.clone(), req.save_media)?
        .into_iter()
        .collect();

    if wants_stream || req.stream {
        // SSE не воспроизводится из сохранённого ответа: явно отказываем,
        // чтобы ключ молча не проигнорировался.
        if key.is_some() {
            return Err(AppError::BadRequest(
                "Idempotency-Key is not supported for streaming responses".into(),
            ));
        }
        return Ok(stream_response(
            lease,
            state
                .assistant
                .create_chat_stream(user_id, req.message, req.agent, media.into_iter().collect())
                .await?,
        ));
    }

    let hash = request_hash("chat/new", user_id, &raw);
    idempotent(&state, user_id, key, "chat/new", &hash, || async {
        let (chat_id, reply) = state
            .assistant
            .create_chat(
                user_id,
                req.message.clone(),
                req.agent.clone(),
                media.clone(),
            )
            .await?;
        Ok(AssistantOut::new(chat_id, reply))
    })
    .await
}

/// `POST /v1/chat/message` — добавить сообщение в существующий чат.
async fn post_message(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Extension(lease): Extension<Arc<Lease>>,
    req: Request,
) -> Result<Response, AppError> {
    let wants_stream = is_stream_request(&req);
    let key = idempotency_key(&req)?;
    let (req, raw): (MessageIn, _) = read_json_with_body(req).await?;
    let user_id = subject.authorize(req.user_id)?;
    ob_lib::validate_message_text(&req.message)?;
    ob_lib::validate_chat_id(req.chat_id)?;
    let chat_id = req.chat_id;
    let media: Vec<MediaInput> = parse_image(req.image.clone(), req.save_media)?
        .into_iter()
        .collect();

    if wants_stream || req.stream {
        if key.is_some() {
            return Err(AppError::BadRequest(
                "Idempotency-Key is not supported for streaming responses".into(),
            ));
        }
        return Ok(stream_response(
            lease,
            state
                .assistant
                .send_message_stream(user_id, chat_id, req.message, media.into_iter().collect())
                .await?,
        ));
    }

    let hash = request_hash("chat/message", user_id, &raw);
    idempotent(&state, user_id, key, "chat/message", &hash, || async {
        let reply = state
            .assistant
            .send_message(user_id, chat_id, req.message.clone(), media.clone())
            .await?;
        Ok(AssistantOut::new(chat_id, reply))
    })
    .await
}

/// `GET /v1/media/{message_id}` — отдать картинку сообщения.
///
/// Сначала смотрим в БД (`save_media = true`), затем во временном кэше.
/// Так работают и «постоянные», и «временные» чаты.
async fn media(
    State(state): State<AppState>,
    Extension(subject): Extension<Subject>,
    Path(message_id): Path<i64>,
) -> Result<Response, AppError> {
    // 1. Картинка, сохранённая вместе с сообщением.
    if let Some(stored) = state
        .db
        .media_for_user(message_id, subject.0)
        .await
        .map_err(crate::ObScapeError::Db)?
        && let Ok(bytes) = stored.decode()
    {
        return Ok(media_response(stored.mime, bytes));
    }

    // У временного кэша нет информации о владельце.
    if subject.0.is_some() {
        return Err(AppError::NotFound(format!(
            "no media for message {message_id}"
        )));
    }
    // 2. Временный кэш.
    let id = message_id.to_string();
    let bytes = state
        .assistant
        .media_store()
        .load(&id)
        .ok_or_else(|| AppError::NotFound(format!("no media for message {message_id}")))?;
    Ok(media_response("application/octet-stream".into(), bytes))
}

/// Ответ с картинкой. MIME берём из БД, иначе отдаём как поток байтов
/// (браузер всё равно определит формат по сигнатуре).
fn media_response(mime: String, bytes: Vec<u8>) -> Response {
    let content_type = if vision::is_allowed_mime(&mime) {
        mime
    } else {
        "application/octet-stream".into()
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            // Картинки неизменяемы: id — это хэш содержимого.
            (
                header::CACHE_CONTROL,
                "private, max-age=86400, immutable".to_string(),
            ),
        ],
        bytes,
    )
        .into_response()
}

/// Тело запроса читается с лимитом, который зависит от наличия `image` и
/// возвращает точные байты — они нужны для хэша `Idempotency-Key` (R09).
async fn read_json_with_body<T: serde::de::DeserializeOwned>(
    req: Request,
) -> Result<(T, bytes::Bytes), AppError> {
    if !req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            let mime = v.trim().to_ascii_lowercase();
            mime == "application/json"
                || (mime.starts_with("application/") && mime.ends_with("+json"))
        })
    {
        return Err(AppError::UnsupportedMediaType);
    }
    let limit = request_body_limit(&req);
    let bytes = read_limited_body(req, limit).await?;
    let value = serde_json::from_slice(&bytes).map_err(|e| {
        AppError::BadRequest(format!(
            "invalid JSON body at line {}, column {}",
            e.line(),
            e.column()
        ))
    })?;
    Ok((value, bytes))
}

/// Лимит тела: с картинкой он больше, чем для обычного JSON.
fn request_body_limit(req: &Request) -> usize {
    let has_image = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_BODY_BYTES);
    if has_image {
        MAX_IMAGE_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    }
}

/// Стрим запрошен либо заголовком `Accept: text/event-stream`, либо
/// query-параметром `?stream=true`.
fn is_stream_request(req: &Request) -> bool {
    if let Some(accept) = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        && accept.contains("text/event-stream")
    {
        return true;
    }
    req.uri().query().is_some_and(|q| {
        q.split('&')
            .any(|kv| matches!(kv, "stream=true" | "stream=1"))
    })
}

/// Обернуть поток событий [`Assistant`] в SSE-ответ.
///
/// Поток `Assistant` — единый: дельты текста, затем `Done` с id и полным
/// текстом (и уже записанным сообщением), либо ошибка. Здесь он просто
/// превращается в события `data: {...}`.
fn stream_response(lease: Arc<Lease>, mut events: ob_lib::ChatStream) -> Response {
    let span = tracing::Span::current();
    let request_id = REQUEST_ID.try_with(|id| *id).unwrap_or_default();
    let stream = async_stream::stream! {
        let _lease=lease;
        while let Some(event) = events.next().instrument(span.clone()).await {
            let payload = match event {
                ob_lib::StreamEvent::Delta(delta) => StreamOut::Delta{delta},
                ob_lib::StreamEvent::Error(e)=>{
                    let err=AppError::Core(e);
                    StreamOut::Error(span.in_scope(||err.body(request_id)))
                },
                ob_lib::StreamEvent::Done(out) => StreamOut::Done {
                    chat_id: out.chat_id,
                    time: out.time,
                    message: out.message,
                    tools: out.tools,
                    done: true,
                },
            };
            yield Ok::<Event, Infallible>(sse_event(&payload));
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE).text("keep-alive"))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderValue, Request, header};
    use base64::Engine as _;
    use http_body_util::BodyExt;
    use ob_common::config::AgentConfig;
    use ob_common::database::{JsonMessageContent, MessageContent, Roles};
    use ob_common::time::now_iso;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    /// Конфиг с одним агентом, смотрящим на `api_url`.
    fn test_config(api_url: &str) -> Config {
        let mut agents = HashMap::new();
        agents.insert(
            "primary".to_string(),
            AgentConfig {
                enabled: true,
                main: true,
                backend: Default::default(),
                model_id: "test-model".into(),
                api_url: api_url.into(),
                api_key: "k".into(),
                personality_prompt: "p".into(),
                timeout_secs: 5,
                tools: HashMap::new(),
            },
        );
        Config {
            autogenerated: false,
            // Пул ленивый: до БД тесты не доходят.
            database_url: "postgres://u:p@127.0.0.1:1/db".into(),
            http_bind: None,
            verbose: false,
            shared_prompt: "s".into(),
            history_limit: 50,
            api_token: None,
            user_tokens: None,
            control_socket: None,
            mcp_file: "mcp.json".into(),
            agents,
        }
    }

    fn app(api_url: &str) -> Router {
        app_with(test_config(api_url))
    }

    fn app_with(cfg: Config) -> Router {
        let db = Database::connect_lazy(&cfg.database_url).expect("lazy pool");
        router(AppState::new(db, cfg).unwrap())
    }

    #[tokio::test]
    async fn timeout_has_json_body() {
        let app = Router::new()
            .route("/", get(|| async { std::future::pending::<()>().await }))
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                Duration::from_millis(5),
            ))
            .layer(middleware::from_fn(request_trace));
        let (status, json) = call(app, Request::get("/").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(json["code"], "request_timeout");
        assert!(json["request_id"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn error_envelope_matches_header() {
        let app = app("http://127.0.0.1:1");
        for (request, status) in [
            (Request::get("/missing").body(Body::empty()).unwrap(), 404),
            (
                Request::get("/v1/chat/new").body(Body::empty()).unwrap(),
                405,
            ),
            (
                Request::get("/v1/media/not-an-id")
                    .body(Body::empty())
                    .unwrap(),
                400,
            ),
            (
                Request::post("/v1/chat/new").body(Body::empty()).unwrap(),
                415,
            ),
            (post_json("/v1/chat/new", "{".into()), 400),
            (
                post_json("/v1/chat/new", " ".repeat(MAX_BODY_BYTES + 1)),
                413,
            ),
        ] {
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status);
            let id: u64 = response.headers()["x-request-id"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["request_id"], id);
            assert_eq!(json["message"], json["error"]);
            assert!(json["code"].is_string());
        }
    }

    async fn call(app: Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    fn post_json(uri: &str, body: String) -> Request<Body> {
        Request::post(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    /// URL тестового Postgres. Локально тест без него пропускается, но CI
    /// выставляет `OBSCAPE_REQUIRE_TEST_DATABASE=1`, чтобы «пропуск» не
    /// выглядел как успешная проверка.
    fn test_database_url() -> Option<String> {
        match std::env::var("OBSCAPE_TEST_DATABASE_URL") {
            Ok(url) if !url.trim().is_empty() => Some(url),
            _ => {
                if std::env::var_os("OBSCAPE_REQUIRE_TEST_DATABASE").is_some() {
                    panic!(
                        "OBSCAPE_TEST_DATABASE_URL must be set when \
                         OBSCAPE_REQUIRE_TEST_DATABASE is set"
                    );
                }
                eprintln!("OBSCAPE_TEST_DATABASE_URL is not set, skipping");
                None
            }
        }
    }

    #[tokio::test]
    async fn health_reports_unreachable_db() {
        // Ленивый пул на закрытый порт: SELECT 1 не проходит → 503.
        let req = Request::get("/v1/health").body(Body::empty()).unwrap();
        let (status, json) = call(app("http://127.0.0.1:1/"), req).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["status"], "degraded");
    }

    #[tokio::test]
    async fn capacity_is_bounded_and_sse_holds_lease_until_drop() {
        let limits = Admission::new();
        let mut leases = Vec::new();
        for _ in 0..PER_USER {
            leases.push(limits.acquire(Subject(Some(5))).await.unwrap());
        }
        assert!(matches!(
            limits.acquire(Subject(Some(5))).await,
            Err(StatusCode::TOO_MANY_REQUESTS)
        ));
        for _ in PER_USER..ACTIVE {
            leases.push(limits.acquire(Subject(None)).await.unwrap());
        }
        let response = stream_response(
            Arc::new(leases.pop().unwrap()),
            Box::pin(tokio_stream::pending()),
        );
        assert_eq!(limits.active.available_permits(), 0);
        let mut pending = Vec::new();
        for _ in 0..WAITING {
            let mut future = Box::pin(limits.acquire(Subject(None)));
            assert!(
                tokio::time::timeout(Duration::from_millis(1), &mut future)
                    .await
                    .is_err()
            );
            pending.push(future);
        }
        assert!(matches!(
            limits.acquire(Subject(None)).await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
        drop(response);
        assert!(pending.remove(0).await.is_ok());
        drop(pending);
        drop(leases);
        assert_eq!(limits.active.available_permits(), ACTIVE);
        assert_eq!(limits.total.available_permits(), ACTIVE + WAITING);
    }

    #[tokio::test]
    async fn live_and_nul_validation_do_not_need_database() {
        let router = app("http://127.0.0.1:1");
        let response = router
            .clone()
            .oneshot(Request::get("/v1/live").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("x-request-id"));
        for path in ["/v1/chat/new", "/v1/chat/message"] {
            let (status, json) = call(
                router.clone(),
                post_json(
                    path,
                    serde_json::json!({"chat_id":1,"user_id":1,"message":"a\0b"}).to_string(),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(json["error"], "message contains NUL");
        }
    }

    #[tokio::test]
    async fn removed_chat_agent_returns_conflict() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.unwrap();
        let chat = db
            .create_chat(1, "removed", &now_iso(), "system")
            .await
            .unwrap();
        let router = router(AppState::new(db, test_config("http://127.0.0.1:1")).unwrap());
        let body = serde_json::json!({"chat_id":chat,"user_id":1,"message":"test"}).to_string();
        let (status, json) = call(router, post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json["error"], "chat agent is no longer available");
    }

    #[tokio::test]
    async fn protects_errors_in_json_and_streams() {
        let error = crate::ObScapeError::Internal("private database details".into());
        let response = AppError::Core(error).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"],
            "internal server error"
        );
        let lease = Admission::new().acquire(Subject(None)).await.unwrap();
        let err = crate::ObScapeError::Llm(ob_common::agent::AgentError::Upstream {
            retry_after_secs: None,
            status: 500,
            body: "private".into(),
        });
        assert_eq!(err.diagnostic(), "upstream HTTP 500");
        let response = REQUEST_ID.sync_scope(17, || {
            stream_response(
                Arc::new(lease),
                Box::pin(tokio_stream::iter([ob_lib::StreamEvent::Error(err)])),
            )
        });

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("\"request_id\":17"));
        assert!(text.contains("upstream request failed") && !text.contains("private"));
    }

    fn personal_config() -> Config {
        let mut cfg = test_config("http://127.0.0.1:1/");
        cfg.user_tokens = Some(vec![
            config::UserToken {
                user_id: 1,
                token: "first".into(),
            },
            config::UserToken {
                user_id: 2,
                token: "second".into(),
            },
        ]);
        cfg
    }

    #[tokio::test]
    async fn personal_token_checks_subject_before_replay_or_streaming() {
        let app = app_with(personal_config());
        for path in ["/v1/chat/new", "/v1/chat/message"] {
            for (token, status) in [
                ("wrong", StatusCode::UNAUTHORIZED),
                ("second", StatusCode::FORBIDDEN),
                ("first", StatusCode::BAD_REQUEST),
            ] {
                for stream in [true, false] {
                    let mut req = Request::post(path)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"));
                    if !stream {
                        req = req.header(IDEMPOTENCY_HEADER, "retry");
                    }
                    let body =
                        serde_json::json!({"user_id":1,"chat_id":3,"message":" ","stream":stream});
                    let (actual, _) =
                        call(app.clone(), req.body(Body::from(body.to_string())).unwrap()).await;
                    assert_eq!(actual, status);
                }
            }
        }
    }

    #[tokio::test]
    async fn chat_lifecycle_respects_owner_and_cursor() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.unwrap();
        let chat = db
            .create_chat(1, "removed", "2026", "private")
            .await
            .unwrap();
        for msg in ["a", "b"] {
            db.add_message(JsonMessageContent::new(
                Roles::User,
                MessageContent::new("2026".into(), chat, 1, msg.into()),
            ))
            .await
            .unwrap();
        }
        let app = router(AppState::new(db.clone(), personal_config()).unwrap());
        let req = |method: &str, url: String, token: &str| {
            Request::builder()
                .method(method)
                .uri(url)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let path = format!("/v1/chats/{chat}?user_id=1");
        for method in ["GET", "DELETE"] {
            assert_eq!(
                call(app.clone(), req(method, path.clone(), "second"))
                    .await
                    .0,
                403
            );
            assert_eq!(
                call(
                    app.clone(),
                    req(method, format!("/v1/chats/{chat}?user_id=2"), "second")
                )
                .await
                .0,
                404
            );
        }
        let (_, list) = call(
            app.clone(),
            req(
                "GET",
                format!("/v1/chats?user_id=1&after={}", chat - 1),
                "first",
            ),
        )
        .await;
        assert_eq!(list["items"][0]["chat_id"], chat);
        let (_, first) = call(app.clone(), req("GET", format!("{path}&limit=1"), "first")).await;
        assert_eq!(first["items"][0]["message"], "a");
        let (_, last) = call(
            app.clone(),
            req(
                "GET",
                format!("{path}&after={}", first["next_after"]),
                "first",
            ),
        )
        .await;
        assert_eq!(last["items"][0]["message"], "b");
        assert!(last["next_after"].is_null());
        let key = format!("chat-{chat}");
        let json = serde_json::json!({"chat_id":chat,"message":"private"}).to_string();
        db.idempotency_begin(1, &key, "chat/new", "hash")
            .await
            .unwrap();
        db.cache_chat_response(1, chat, &key, &json).await.unwrap();
        assert_eq!(
            call(app.clone(), req("DELETE", path.clone(), "first"))
                .await
                .0,
            200
        );
        db.cache_chat_response(1, chat, &key, &json).await.unwrap();
        assert!(
            db.idempotency_get(1, &key)
                .await
                .unwrap()
                .unwrap()
                .response
                .is_none()
        );
        assert_eq!(call(app, req("GET", path, "first")).await.0, 404);
    }

    #[tokio::test]
    async fn provider_retry_advice_is_conservative() {
        for (status, code, retry) in [
            (429, "provider_rate_limited", true),
            (401, "provider_credentials", false),
            (503, "provider_temporary", false),
            (413, "provider_context_limit", false),
            (400, "provider_rejected", false),
        ] {
            let err = AppError::Core(crate::ObScapeError::Llm(
                ob_common::agent::AgentError::Upstream {
                    status,
                    body: "private".into(),
                    retry_after_secs: Some(12),
                },
            ));
            let response = err.into_response();
            assert_eq!(response.headers().contains_key(header::RETRY_AFTER), retry);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let dto: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(dto["code"], code);
            assert_eq!(dto["retryable"], retry);
            assert!(!dto.to_string().contains("private"));
        }
    }

    #[tokio::test]
    async fn personal_media_requires_chat_owner() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.unwrap();
        let chat = db
            .create_chat(1, "primary", &now_iso(), "system")
            .await
            .unwrap();
        let media = vision::StoredMedia {
            id: "test".into(),
            mime: "image/png".into(),
            data: "YWJj".into(),
        };
        let content =
            MessageContent::new(now_iso(), chat, 1, "photo".into()).with_media(vec![media]);
        let id = db
            .add_message(JsonMessageContent::new(Roles::User, content))
            .await
            .unwrap();
        let app = router(AppState::new(db, personal_config()).unwrap());
        for (token, status) in [("second", StatusCode::NOT_FOUND), ("first", StatusCode::OK)] {
            let req = Request::get(format!("/v1/media/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), status);
        }
    }

    #[tokio::test]
    async fn chat_routes_require_token_when_configured() {
        let mut cfg = test_config("http://127.0.0.1:1/");
        cfg.api_token = Some("s3cret".into());
        let body = r#"{"user_id":1,"message":"hi"}"#;

        // Без токена и с неверным — 401, до валидации тела.
        let (status, json) = call(
            app_with(cfg.clone()),
            post_json("/v1/chat/new", body.into()),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(json["error"].as_str().unwrap().contains("bearer"));

        let req = Request::post("/v1/chat/new")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::from(body))
            .unwrap();
        let (status, _) = call(app_with(cfg.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // С верным токеном проходим до хэндлера (пустое сообщение → 400).
        let req = Request::post("/v1/chat/new")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, "Bearer s3cret")
            .body(Body::from(r#"{"user_id":1,"message":" "}"#))
            .unwrap();
        let (status, json) = call(app_with(cfg.clone()), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "message is empty");

        // Имя схемы Bearer регистронезависимо (RFC 9110), токен — нет.
        let req = Request::post("/v1/chat/new")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, "bEaReR s3cret")
            .body(Body::from(r#"{"user_id":1,"message":" "}"#))
            .unwrap();
        let (status, _) = call(app_with(cfg.clone()), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // /v1/health токена не требует.
        let req = Request::get("/v1/health").body(Body::empty()).unwrap();
        let (status, _) = call(app_with(cfg), req).await;
        assert_ne!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_token_follows_config_reload() {
        // Токен читается из актуального конфига: `set` через control-сокет
        // может включить аутентификацию без рестарта.
        let cfg = test_config("http://127.0.0.1:1/");
        let db = Database::connect_lazy(&cfg.database_url).expect("lazy pool");
        let state = AppState::new(db, cfg).unwrap();
        let app = router(state.clone());
        let body = r#"{"user_id":1,"message":"hi"}"#;

        let (status, _) = call(app.clone(), post_json("/v1/chat/new", body.into())).await;
        assert_ne!(status, StatusCode::UNAUTHORIZED, "token not set yet");

        let mut with_token = state.assistant.config().as_ref().clone();
        with_token.api_token = Some("s3cret".into());
        state.assistant.replace_config(with_token).unwrap();

        let (status, json) = call(app, post_json("/v1/chat/new", body.into())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    }

    #[tokio::test]
    async fn empty_message_is_bad_request() {
        for uri in ["/v1/chat/new", "/v1/chat/message"] {
            let body = r#"{"user_id":1,"chat_id":1,"message":"   ","agent":"primary"}"#;
            let (status, json) =
                call(app("http://127.0.0.1:1/"), post_json(uri, body.into())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(json["error"], "message is empty");
        }
    }

    #[tokio::test]
    async fn too_long_message_is_bad_request() {
        let msg = "a".repeat(MAX_MESSAGE_CHARS + 1);
        let body = serde_json::json!({"user_id": 1, "message": msg, "agent": "primary"});
        let (status, json) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/new", body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["error"].as_str().unwrap().contains("too long"));
    }

    #[tokio::test]
    async fn oversized_body_is_rejected() {
        let body = "x".repeat(MAX_BODY_BYTES + 1);
        let (status, _) = call(app("http://127.0.0.1:1/"), post_json("/v1/chat/new", body)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn non_positive_chat_id_is_bad_request() {
        let body = r#"{"user_id":1,"chat_id":0,"message":"hi"}"#;
        let (status, json) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/message", body.into()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "chat_id must be positive");
    }

    /// Сквозной тест: реальный Postgres (из `OBSCAPE_TEST_DATABASE_URL`)
    /// и замоканный OpenAI-совместимый апстрим на локальном порту.
    /// Без переменной окружения тест пропускается.
    fn with_key(req: Request<Body>, key: &str) -> Request<Body> {
        let mut req = req;
        req.headers_mut()
            .insert(IDEMPOTENCY_HEADER, HeaderValue::from_str(key).unwrap());
        req
    }

    #[tokio::test]
    async fn idempotency_key_is_validated_and_stream_is_rejected() {
        let app = app("http://127.0.0.1:1/");
        for bad in ["", "has space", "has\ttab", &"x".repeat(256)] {
            let req = with_key(
                post_json("/v1/chat/new", r#"{"user_id":1,"message":"hi"}"#.into()),
                bad,
            );
            let (status, json) = call(app.clone(), req).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}: {json}");
        }

        // SSE не умеет воспроизводиться из сохранённого ответа — ключ
        // отклоняем явно, а не игнорируем.
        let req = with_key(
            post_json(
                "/v1/chat/new",
                r#"{"user_id":1,"message":"hi","stream":true}"#.into(),
            ),
            "valid-key",
        );
        let (status, json) = call(app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert!(
            json["error"]
                .as_str()
                .unwrap()
                .contains("not supported for streaming")
        );
    }

    #[tokio::test]
    async fn idempotent_request_replays_result_and_rejects_changed_body() {
        let Some(db_url) = test_database_url() else {
            return;
        };
        let calls: Arc<StdMutex<usize>> = Arc::default();
        let seen_calls = calls.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move || {
                let calls = seen_calls.clone();
                async move {
                    *calls.lock().unwrap() += 1;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "choices": [{ "message": { "content": "pong" } }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let cfg = test_config(&format!("http://{addr}/v1/"));
        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, cfg).unwrap());
        let user = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64;
        let key = format!("idem-{user}");
        let body = format!(r#"{{"user_id":{user},"message":"ping"}}"#);

        let (status, first) = call(
            app.clone(),
            with_key(post_json("/v1/chat/new", body.clone()), &key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["message"], "pong");
        assert_eq!(*calls.lock().unwrap(), 1);

        // Повтор после «потерянного» ответа: тот же JSON, ноль вызовов модели.
        let (status, replay) = call(
            app.clone(),
            with_key(post_json("/v1/chat/new", body.clone()), &key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, first);
        assert_eq!(*calls.lock().unwrap(), 1, "model was called twice");

        // Тот же ключ, но другое тело — 409, а не второй платёж.
        let changed = format!(r#"{{"user_id":{user},"message":"changed"}}"#);
        let (status, json) = call(
            app.clone(),
            with_key(post_json("/v1/chat/new", changed), &key),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(*calls.lock().unwrap(), 1);

        // Ключ изолирован по user_id: другой пользователь может его занять.
        let other = format!(r#"{{"user_id":{},"message":"ping"}}"#, user + 1);
        let (status, json) = call(app, with_key(post_json("/v1/chat/new", other), &key)).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn idempotency_key_is_released_after_upstream_error() {
        let Some(db_url) = test_database_url() else {
            return;
        };
        let fail = Arc::new(StdMutex::new(true));
        let mock_fail = fail.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move || {
                let fail = mock_fail.clone();
                async move {
                    if *fail.lock().unwrap() {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({})),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "choices": [{ "message": { "content": "pong" } }]
                            })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let cfg = test_config(&format!("http://{addr}/v1/"));
        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, cfg).unwrap());
        let user = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64;
        let key = format!("idem-error-{user}");
        let body = format!(r#"{{"user_id":{user},"message":"ping"}}"#);

        let (status, _) = call(
            app.clone(),
            with_key(post_json("/v1/chat/new", body.clone()), &key),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);

        // Явная ошибка освободила ключ: повтор после починки апстрима
        // выполняется, а не получает 409.
        *fail.lock().unwrap() = false;
        let (status, json) = call(app, with_key(post_json("/v1/chat/new", body), &key)).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["message"], "pong");
    }

    #[tokio::test]
    async fn bounded_transport_handles_ollama_and_rejects_bad_streams() {
        let Some(url) = test_database_url() else {
            return;
        };
        let mock = Router::new().route(
            "/api/chat",
            post(|Json(body): Json<serde_json::Value>| async move {
                let last = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                match last {
                    "oversize" => Body::from_stream(tokio_stream::iter(
                        (0..33).map(|_| Ok::<_, Infallible>(vec![b'x'; 65536])),
                    )),
                    "nul" => {
                        Body::from("{\"message\":{\"content\":\"private-fragment\\u0000data\"},\"done\":true}\n")
                    }
                    "cut" => Body::from("{\"message\":{\"content\":\"part\"},\"done\":false}\n"),
                    _ => Body::from("{\"message\":{\"content\":\"привет\"},\"done\":true}\n"),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let mut cfg = test_config(&format!("http://{addr}"));
        cfg.agents.get_mut("primary").unwrap().backend = config::Backend::Ollama;
        let db = Database::open_db(&url).await.unwrap();
        let app = router(AppState::new(db, cfg).unwrap());
        for (msg, stream, expected) in [
            ("ok", false, "привет"),
            ("ok", true, "привет"),
            ("oversize", false, "upstream request failed"),
            ("oversize", true, "upstream request failed"),
            ("nul", true, "upstream request failed"),
            ("cut", true, "upstream request failed"),
        ] {
            let req = post_json(
                "/v1/chat/new",
                serde_json::json!({"user_id":9,"message":msg,"stream":stream}).to_string(),
            );
            let response = app.clone().oneshot(req).await.unwrap();
            let status = if stream || msg == "ok" {
                StatusCode::OK
            } else {
                StatusCode::BAD_GATEWAY
            };
            assert_eq!(response.status(), status, "{msg}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.contains(expected), "{msg}: {text}");
            assert!(!text.contains("private-fragment"));
        }
    }

    #[tokio::test]
    async fn chat_round_trip_with_mocked_upstream() {
        let Some(db_url) = test_database_url() else {
            return;
        };

        // Мок апстрима: отдаёт "pong" и запоминает последний запрос;
        // на реплику "fail" отвечает 500.
        let seen: Arc<std::sync::Mutex<Option<serde_json::Value>>> = Arc::default();
        let seen_in_mock = seen.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move |Json(body): Json<serde_json::Value>| {
                let seen = seen_in_mock.clone();
                async move {
                    let last = body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or_default()
                        .to_string();
                    *seen.lock().unwrap() = Some(body);
                    if last == "fail" {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "choices": [{ "message": { "content": "pong" } }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let cfg = test_config(&format!("http://{addr}/v1/"));
        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, cfg).unwrap());

        // Новый чат без `agent` → main-агент.
        let body = r#"{"user_id":42,"message":"ping"}"#;
        let (status, json) = call(app.clone(), post_json("/v1/chat/new", body.into())).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["message"], "pong");
        let chat_id = json["chat_id"].as_i64().unwrap();

        // Второе сообщение в тот же чат.
        let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"again"}}"#);
        let (status, json) = call(app.clone(), post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["message"], "pong");

        // Апстрим получил: system, user, assistant, user — без дублей.
        let last = seen.lock().unwrap().clone().unwrap();
        let roles: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert_eq!(last["messages"][3]["content"], "again");

        // Чужой user_id не видит чат.
        let body = format!(r#"{{"user_id":7,"chat_id":{chat_id},"message":"steal"}}"#);
        let (status, json) = call(app.clone(), post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["error"].as_str().unwrap().contains("unknown chat_id"));

        // Апстрим упал → 502, и реплика пользователя откатывается:
        // следующий запрос не содержит "fail" и двух `user` подряд.
        let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"fail"}}"#);
        let (status, json) = call(app.clone(), post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
        assert!(
            json["error"]
                .as_str()
                .unwrap()
                .contains("upstream request failed")
        );

        let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"third"}}"#);
        let (status, _) = call(app, post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::OK);
        let last = seen.lock().unwrap().clone().unwrap();
        let contents: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert!(!contents.contains(&"fail"), "{contents:?}");
        let roles: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "user", "assistant", "user"]
        );
    }

    /// Два запроса в один чат не должны читать одну и ту же историю.
    /// Первый upstream отвечает только после сигнала; второй ход обязан
    /// дождаться его и увидеть уже зафиксированный ответ.
    #[tokio::test]
    async fn concurrent_messages_in_one_chat_are_serialized() {
        let Some(db_url) = test_database_url() else {
            return;
        };

        let arrived: Arc<Notify> = Arc::new(Notify::new());
        let release: Arc<Notify> = Arc::new(Notify::new());
        let seen: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let arrived_in_mock = arrived.clone();
        let release_in_mock = release.clone();
        let seen_in_mock = seen.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move |Json(body): Json<serde_json::Value>| {
                let arrived = arrived_in_mock.clone();
                let release = release_in_mock.clone();
                let seen = seen_in_mock.clone();
                async move {
                    let last = body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or_default()
                        .to_string();
                    seen.lock().unwrap().push(body.clone());
                    if last == "A" {
                        arrived.notify_one();
                        release.notified().await;
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "choices": [{ "message": { "content": format!("answer:{last}") } }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, test_config(&format!("http://{addr}/v1/"))).unwrap());

        let (status, json) = call(
            app.clone(),
            post_json("/v1/chat/new", r#"{"user_id":42,"message":"seed"}"#.into()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let chat_id = json["chat_id"].as_i64().unwrap();

        // Сначала доводим A до апстрима, чтобы он гарантированно первым
        // захватил блокировку чата.
        let app_a = app.clone();
        let task_a = tokio::spawn(async move {
            let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"A"}}"#);
            call(app_a, post_json("/v1/chat/message", body)).await
        });
        tokio::time::timeout(Duration::from_secs(5), arrived.notified())
            .await
            .expect("upstream was not called");
        assert_eq!(seen.lock().unwrap().len(), 2, "seed + A expected");

        // B ждёт блокировку и не должен попасть в апстрим.
        let app_b = app.clone();
        let task_b = tokio::spawn(async move {
            let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"B"}}"#);
            call(app_b, post_json("/v1/chat/message", body)).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "second turn started too early"
        );
        release.notify_one();

        let (ra, rb) = tokio::join!(task_a, task_b);
        let (sa, ja) = ra.unwrap();
        let (sb, jb) = rb.unwrap();
        assert_eq!(sa, StatusCode::OK, "{ja}");
        assert_eq!(sb, StatusCode::OK, "{jb}");

        let last_b = seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|body| {
                body["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .and_then(|m| m["content"].as_str())
                    == Some("B")
            })
            .cloned()
            .expect("request for B");
        let contents: Vec<&str> = last_b["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            contents,
            ["s\n\np", "seed", "answer:seed", "A", "answer:A", "B"]
        );
    }

    /// Отменённый запрос оставляет строку `pending`, но она не попадает
    /// в историю следующего хода.
    #[tokio::test]
    async fn cancelled_turn_is_hidden_from_next_history() {
        let Some(db_url) = test_database_url() else {
            return;
        };

        let started: Arc<Notify> = Arc::new(Notify::new());
        let started_in_mock = started.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move |Json(body): Json<serde_json::Value>| {
                let started = started_in_mock.clone();
                async move {
                    let last = body["messages"]
                        .as_array()
                        .and_then(|m| m.last())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or_default()
                        .to_string();
                    if last == "cancel" {
                        started.notify_one();
                        // Клиент отменит запрос; future и эта заглушка будут
                        // брошены без всякого асинхронного отката.
                        std::future::pending::<()>().await;
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "choices": [{ "message": { "content": format!("answer:{last}") } }]
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, test_config(&format!("http://{addr}/v1/"))).unwrap());

        let (status, json) = call(
            app.clone(),
            post_json("/v1/chat/new", r#"{"user_id":42,"message":"seed"}"#.into()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let chat_id = json["chat_id"].as_i64().unwrap();

        let app_cancel = app.clone();
        let cancel = tokio::spawn(async move {
            let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"cancel"}}"#);
            call(app_cancel, post_json("/v1/chat/message", body)).await
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("upstream was not called");
        cancel.abort();
        let _ = cancel.await;

        let body = format!(r#"{{"user_id":42,"chat_id":{chat_id},"message":"after"}}"#);
        let (status, json) = call(app, post_json("/v1/chat/message", body)).await;
        assert_eq!(status, StatusCode::OK, "{json}");

        // История содержит "after", но не отменённый "cancel".
        let db = Database::open_db(&db_url).await.expect("postgres");
        let history = db.export_chat_recent(chat_id, 50, None).await.unwrap();
        let texts: Vec<String> = history
            .iter()
            .map(|m| {
                serde_json::to_value(m).unwrap()["content"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert!(!texts.iter().any(|t| t == "cancel"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "after"), "{texts:?}");
    }

    /// \"pending\"-строки чужого хода не должны попадать в историю даже
    /// до запуска reaper'а.
    #[tokio::test]
    async fn pending_turn_is_hidden_until_completed() {
        let Some(db_url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&db_url).await.expect("postgres");
        let chat_id = db
            .create_chat(99, "primary", &now_iso(), "system")
            .await
            .unwrap();

        let msg = JsonMessageContent::new(
            Roles::User,
            MessageContent::new(now_iso(), chat_id, 99, "orphan".into()),
        );
        let orphan_id = db.begin_turn(msg).await.unwrap();

        let history = db
            .export_chat_recent(chat_id, 50, Some(orphan_id))
            .await
            .unwrap();
        let texts: Vec<String> = history
            .iter()
            .map(|m| {
                serde_json::to_value(m).unwrap()["content"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert!(texts.iter().any(|t| t == "orphan"), "{texts:?}");

        let history = db.export_chat_recent(chat_id, 50, None).await.unwrap();
        let texts: Vec<String> = history
            .iter()
            .map(|m| {
                serde_json::to_value(m).unwrap()["content"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert!(!texts.iter().any(|t| t == "orphan"), "{texts:?}");
    }

    /// Сквозной тест tool-loop: модель просит `echo`, ядро выполняет его и
    /// возвращает результат модели, после чего она отвечает текстом.
    #[tokio::test]
    async fn tool_call_round_trip_with_mocked_upstream() {
        let Some(db_url) = test_database_url() else {
            return;
        };

        let requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
        let seen = requests.clone();
        let mock = Router::new().route(
            "/v1/",
            post(move |Json(body): Json<serde_json::Value>| {
                let seen = seen.clone();
                async move {
                    let has_result = body["messages"]
                        .as_array()
                        .is_some_and(|msgs| msgs.iter().any(|m| m["role"] == "tool"));
                    seen.lock().unwrap().push(body);
                    let reply = if has_result {
                        serde_json::json!({
                            "choices": [{"message": {"content": "done"},
                                         "finish_reason": "stop"}]
                        })
                    } else {
                        serde_json::json!({
                            "choices": [{
                                "message": {
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_1",
                                        "type": "function",
                                        "function": {
                                            "name": "echo",
                                            "arguments": "{\"message\":\"hi\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        })
                    };
                    (StatusCode::OK, Json(reply))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let mut cfg = test_config(&format!("http://{addr}/v1/"));
        cfg.history_limit = 1; // Активный ход с вызовом и ответом сохраняется целиком.
        cfg.agents
            .get_mut("primary")
            .unwrap()
            .tools
            .insert("echo".into(), ob_common::config::ToolRights::Approve);
        let db = Database::open_db(&db_url).await.expect("postgres");
        let state = AppState::with_tools(db, cfg, ToolRegistry::new()).unwrap();
        let app = router(state);

        let (status, json) = call(
            app,
            post_json("/v1/chat/new", r#"{"user_id":43,"message":"ping"}"#.into()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["message"], "done");
        assert_eq!(json["tools"][0]["call_id"], "call_1");
        assert_eq!(json["tools"][0]["name"], "echo");
        assert_eq!(json["tools"][0]["result"], r#"{"echo":"hi"}"#);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "model should be called twice");
        assert_eq!(requests[0]["tools"][0]["function"]["name"], "echo");
        let history = requests[1]["messages"].as_array().unwrap();
        let roles: Vec<&str> = history
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool"]);
        assert_eq!(history[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(history[3]["tool_call_id"], "call_1");
        assert_eq!(history[3]["content"], r#"{"echo":"hi"}"#);
    }

    #[tokio::test]
    async fn streaming_with_tools_is_rejected_before_chat_creation() {
        let mut cfg = test_config("http://127.0.0.1:1/");
        cfg.agents
            .get_mut("primary")
            .unwrap()
            .tools
            .insert("echo".into(), ob_common::config::ToolRights::Approve);
        let body = r#"{"user_id":1,"message":"hi"}"#;

        // Ленивый пул на закрытом порту: если чат был бы создан, тест
        // увидел бы ошибку БД вместо ожидаемого BadRequest.
        for uri in ["/v1/chat/new?stream=true", "/v1/chat/new?stream=1"] {
            let (status, json) =
                call(app_with(cfg.clone()), post_json(uri, body.to_string())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {json}");
            assert!(
                json["error"]
                    .as_str()
                    .unwrap()
                    .contains("not supported in streaming mode"),
                "{json}"
            );
        }

        // `"stream": true` в теле — тот же отказ.
        let body = r#"{"user_id":1,"message":"hi","stream":true}"#;
        let (status, json) = call(app_with(cfg), post_json("/v1/chat/new", body.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    }

    #[test]
    fn request_timeout_follows_agent_config() {
        let cfg = test_config("http://127.0.0.1:1/");
        // 5 c из `test_config` + запас.
        assert_eq!(
            config::request_timeout(&cfg),
            Duration::from_secs(5) + config::REQUEST_TIMEOUT_SLACK
        );

        // Отключённый агент на таймаут не влияет: включённых нет, значит
        // берётся дефолт, а не 900 c и не 5 c отключённого.
        let mut slow = test_config("http://127.0.0.1:1/");
        slow.agents.get_mut("primary").unwrap().timeout_secs = 900;
        slow.agents.get_mut("primary").unwrap().enabled = false;
        assert_eq!(
            config::request_timeout(&slow),
            Duration::from_secs(ob_common::config::DEFAULT_TIMEOUT_SECS)
                + config::REQUEST_TIMEOUT_SLACK
        );

        // Максимум из нескольких включённых.
        let mut two = test_config("http://127.0.0.1:1/");
        let mut other = two.agents["primary"].clone();
        other.timeout_secs = 300;
        two.agents.insert("other".into(), other);
        assert_eq!(
            config::request_timeout(&two),
            Duration::from_secs(300) + config::REQUEST_TIMEOUT_SLACK
        );

        // Без агентов — дефолт.
        let mut empty = test_config("http://127.0.0.1:1/");
        empty.agents.clear();
        assert_eq!(
            config::request_timeout(&empty),
            Duration::from_secs(ob_common::config::DEFAULT_TIMEOUT_SECS)
                + config::REQUEST_TIMEOUT_SLACK
        );
    }

    #[tokio::test]
    async fn unavailable_new_agent_is_bad_request_before_touching_db() {
        let mut cfg = test_config("http://127.0.0.1:1/");
        cfg.agents
            .insert("secondary".into(), cfg.agents["primary"].clone());
        cfg.agents.get_mut("primary").unwrap().enabled = false;
        for agent in ["nope", "primary"] {
            let body = serde_json::json!({"user_id":1,"message":"hi","agent":agent});
            let (status, json) = call(
                app_with(cfg.clone()),
                post_json("/v1/chat/new", body.to_string()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(json["error"], "unknown or disabled agent");
        }
    }

    /// Минимальный валидный PNG (важна только сигнатура) в base64.
    fn tiny_png_base64() -> String {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(b"body");
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[tokio::test]
    async fn invalid_image_is_bad_request() {
        let body = serde_json::json!({
            "user_id": 1,
            "message": "hi",
            "image": "data:image/png;base64,not-base64!!",
        });
        let (status, json) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/new", body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            json["error"].as_str().unwrap().contains("invalid image"),
            "{json}"
        );
    }

    #[tokio::test]
    async fn oversized_image_body_is_rejected() {
        // Строка длиннее лимита для JSON без картинки — но с `image`
        // лимит выше, поэтому проверяем именно превышение image-лимита.
        let huge = "A".repeat(MAX_IMAGE_BODY_BYTES + 1024);
        let body = serde_json::json!({"user_id": 1, "message": "hi", "image": huge});
        let (status, _) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/new", body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn stream_flag_on_dead_upstream_is_bad_gateway_json() {
        // Соединение не устанавливается — хэндлер обязан ответить обычным
        // JSON-ом с 502, а не «начатым» SSE-потоком.
        let body = r#"{"user_id":1,"message":"hi","stream":true}"#;
        let (status, json) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/new", body.into()),
        )
        .await;
        assert_ne!(
            status,
            StatusCode::OK,
            "stream must not start on unreachable upstream: {json}"
        );
        assert!(json["error"].is_string(), "{json}");
    }

    #[tokio::test]
    async fn media_route_requires_token_and_reports_missing() {
        let mut cfg = test_config("http://127.0.0.1:1/");
        cfg.api_token = Some("s3cret".into());
        let req = Request::get("/v1/media/1").body(Body::empty()).unwrap();
        let (status, _) = call(app_with(cfg.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // С токеном и живой БД медиа нет → 404.
        let Some(db_url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&db_url).await.expect("postgres");
        let app = router(AppState::new(db, cfg).unwrap());
        let req = Request::get("/v1/media/999999999")
            .header(header::AUTHORIZATION, "Bearer s3cret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stream_true_body_field_is_accepted() {
        // `stream: true` в теле (без query/заголовка) тоже включает
        // стриминговый путь. Беда на любом шаге до/вместо потока должна
        // возвращаться обычным JSON-ом: тут — ленивый пул на закрытый
        // порт (или мёртвый апстрим), и наружу уходит 5xx с текстом,
        // а не начатый SSE-поток.
        let body = serde_json::json!({"user_id": 1, "message": "hi", "stream": true});
        let (status, json) = call(
            app("http://127.0.0.1:1/"),
            post_json("/v1/chat/new", body.to_string()),
        )
        .await;
        assert!(
            status.is_server_error(),
            "expected JSON 5xx, got {status}: {json}"
        );
        assert!(json["error"].is_string(), "{json}");
    }

    #[test]
    fn stream_detection_from_query_and_accept_header() {
        let req = Request::post("/v1/chat/new?stream=true")
            .body(Body::empty())
            .unwrap();
        assert!(is_stream_request(&req));

        let req = Request::post("/v1/chat/new?stream=1")
            .body(Body::empty())
            .unwrap();
        assert!(is_stream_request(&req));

        let req = Request::post("/v1/chat/new")
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::empty())
            .unwrap();
        assert!(is_stream_request(&req));

        let req = Request::post("/v1/chat/new?foo=bar")
            .body(Body::empty())
            .unwrap();
        assert!(!is_stream_request(&req));
    }

    #[test]
    fn body_limit_grows_for_large_requests() {
        let small = Request::post("/v1/chat/new").body(Body::empty()).unwrap();
        assert_eq!(request_body_limit(&small), MAX_BODY_BYTES);

        let big = Request::post("/v1/chat/new")
            .header(header::CONTENT_LENGTH, (MAX_BODY_BYTES + 1).to_string())
            .body(Body::empty())
            .unwrap();
        assert_eq!(request_body_limit(&big), MAX_IMAGE_BODY_BYTES);
    }

    #[test]
    fn stream_out_serializes_delta_and_done() {
        let delta = serde_json::to_value(StreamOut::Delta { delta: "hi".into() }).unwrap();
        assert_eq!(delta, serde_json::json!({"delta": "hi"}));

        let done = serde_json::to_value(StreamOut::Done {
            chat_id: 3,
            time: 42,
            message: "full".into(),
            tools: Vec::new(),
            done: true,
        })
        .unwrap();
        assert_eq!(
            done,
            serde_json::json!({"chat_id": 3, "time": 42, "message": "full", "tools": [], "done": true})
        );

        let error = serde_json::to_value(StreamOut::Error(ErrorBody::new(
            StatusCode::BAD_GATEWAY,
            "boom",
            42,
        )))
        .unwrap();
        assert_eq!(
            error,
            serde_json::json!({"error":"boom","message":"boom","code":"bad_gateway","request_id":42})
        );
    }

    #[test]
    fn parse_image_accepts_data_url_and_bare_base64() {
        let b64 = tiny_png_base64();
        let alt = parse_image(Some(format!("data:image/png;base64,{b64}")), true).unwrap();
        assert!(alt.unwrap().save);

        let bare = parse_image(Some(b64), false).unwrap().unwrap();
        assert!(!bare.save);
        assert_eq!(bare.image.mime, "image/png");

        assert!(parse_image(None, false).unwrap().is_none());
        assert!(parse_image(Some("  ".into()), false).unwrap().is_none());
        assert!(parse_image(Some("garbage".into()), false).is_err());
    }
}
