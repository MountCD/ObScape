pub use ob_common;
use ob_common::agent::{self, DeltaStream, LlmReply};
use ob_common::config::{Config, ToolRights};
use ob_common::database::{Database, JsonMessageContent, MessageContent, Roles, ToolCall};
use ob_common::time::now_iso;
use ob_common::tools::executor::{ToolInvocation, ToolOutcome};
use ob_common::tools::registry::ToolRegistry;
use ob_common::tools::tool::ToolError;
use ob_common::vision::{StoredMedia, VisionStore};
use ob_common::vlog;
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_stream::Stream;

/// Сколько раз за один запрос можно вернуться к модели после вызовов инструментов.
const MAX_TOOL_ROUNDS: usize = 4;
/// Сколько инструментов можно вызвать за один раунд.
const MAX_TOOL_CALLS_PER_ROUND: usize = 8;
/// Результат инструмента обрезается, чтобы не раздувать историю чата.
const MAX_TOOL_RESULT_CHARS: usize = 16 * 1024;

/// Локальные блокировки по чатам: в одном процессе одновременно идёт
/// не более одного хода на `chat_id`. Карта живёт в `std::sync::Mutex` только
/// на время поиска записи — сам `.await` происходит под tokio-мьютексом.
struct ChatLocks {
    inner: StdMutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
}

impl ChatLocks {
    fn new() -> Self {
        Self {
            inner: StdMutex::new(HashMap::new()),
        }
    }

    fn entry(&self, chat_id: i64) -> Arc<AsyncMutex<()>> {
        self.inner
            .lock()
            .expect("chat lock map poisoned")
            .entry(chat_id)
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn lock(self: &Arc<Self>, chat_id: i64) -> ChatLock {
        let entry = self.entry(chat_id);
        // `OwnedMutexGuard` можно перенести в SSE-генератор: блокировка
        // держится до конца стрима и снимается при отмене потока.
        let guard = entry.clone().lock_owned().await;
        ChatLock {
            chat_id,
            locks: self.clone(),
            entry,
            _guard: guard,
        }
    }

    /// Удалить запись, когда последний её обладатель отпустил блокировку.
    fn release(&self, chat_id: i64, entry: &Arc<AsyncMutex<()>>) {
        let mut map = self.inner.lock().expect("chat lock map poisoned");
        let last_owner = map
            .get(&chat_id)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
            // карта + `ChatLock.entry` + Arc внутри OwnedMutexGuard
            && Arc::strong_count(entry) <= 3;
        if last_owner {
            map.remove(&chat_id);
        }
    }
}

/// Guard одного хода. `Drop` снимает блокировку и подчищает карту.
struct ChatLock {
    chat_id: i64,
    locks: Arc<ChatLocks>,
    entry: Arc<AsyncMutex<()>>,
    _guard: OwnedMutexGuard<()>,
}

impl Drop for ChatLock {
    fn drop(&mut self) {
        self.locks.release(self.chat_id, &self.entry);
    }
}

#[derive(Debug)]
pub enum ObScapeError {
    Db(sqlx::Error),
    Llm(ob_common::agent::AgentError),
    BadRequest(String),
    Internal(String),
    ChatAgentUnavailable,
}

impl std::fmt::Display for ObScapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ObScapeError::ChatAgentUnavailable => f.write_str("chat agent is no longer available"),
            ObScapeError::Db(e) => write!(f, "db error: {e}"),
            ObScapeError::Llm(e) => write!(f, "llm error: {e}"),
            ObScapeError::BadRequest(m) | ObScapeError::Internal(m) => write!(f, "{m}"),
        }
    }
}

/// Только проверенные метаданные: ошибки драйверов могут содержать SQL,
/// URL с ключами и данные пользователя.
pub fn database_cause(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(db) => format!("database SQLSTATE {}", db.code().unwrap_or_default()),
        sqlx::Error::PoolTimedOut => "database pool timeout".into(),
        sqlx::Error::PoolClosed => "database pool closed".into(),
        sqlx::Error::Io(e) => format!("database IO {:?}", e.kind()),
        sqlx::Error::Protocol(_) => "database protocol error".into(),
        sqlx::Error::RowNotFound => "database row not found".into(),
        _ => "database driver error".into(),
    }
}

impl ObScapeError {
    pub fn diagnostic(&self) -> String {
        use agent::AgentError::*;
        match self {
            Self::Db(e) => database_cause(e),
            Self::Llm(e) => match e {
                Upstream { status, .. } => format!("upstream HTTP {status}"),
                Http(e) if e.is_timeout() => "upstream timeout".into(),
                Http(e) if e.is_connect() => "upstream connection failed".into(),
                Http(_) => "upstream transport failure".into(),
                Json(e) => format!(
                    "upstream JSON {:?} at {}:{}",
                    e.classify(),
                    e.line(),
                    e.column()
                ),
                ToolCall(_) => "invalid tool call".into(),
                TruncatedResponse(_) => "incomplete upstream response".into(),
                Other(_) => "upstream failure".into(),
                NotFound(_) | Disabled(_) => "unavailable agent".into(),
                EmptyResponse | ResponseTooLarge | ContextTooLarge | InvalidText => e.to_string(),
            },
            Self::Internal(_) => "internal operation failed".into(),
            Self::BadRequest(_) => "invalid request".into(),
            Self::ChatAgentUnavailable => self.to_string(),
        }
    }
}

pub const MAX_MESSAGE_CHARS: usize = 16 * 1024;

pub fn validate_chat_id(chat_id: i64) -> Result<(), ObScapeError> {
    if chat_id <= 0 {
        return Err(ObScapeError::BadRequest("chat_id must be positive".into()));
    }
    Ok(())
}

pub fn validate_message_text(message: &str) -> Result<(), ObScapeError> {
    if message.trim().is_empty() {
        return Err(ObScapeError::BadRequest("message is empty".into()));
    }
    if message.chars().nth(MAX_MESSAGE_CHARS).is_some() {
        return Err(ObScapeError::BadRequest(format!(
            "message is too long (max {MAX_MESSAGE_CHARS} chars)"
        )));
    }
    if message.contains('\0') {
        return Err(ObScapeError::BadRequest("message contains NUL".into()));
    }
    Ok(())
}

impl std::error::Error for ObScapeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ObScapeError::Db(e) => Some(e),
            ObScapeError::Llm(e) => Some(e),
            _ => None,
        }
    }
}

/// Картинка, приложенная к сообщению пользователя.
#[derive(Debug, Clone)]
pub struct MediaInput {
    /// Разобранная картинка (mime, байты, content-id).
    pub image: ob_common::vision::VisionInput,
    /// `true` — класть картинку в БД, чтобы чат пережил чистку кэша.
    pub save: bool,
}

impl MediaInput {
    pub fn new(image: ob_common::vision::VisionInput, save: bool) -> Self {
        MediaInput { image, save }
    }
}

/// Поток ответа модели для стримингового режима: `Streaming` — дельты,
/// `Done` — финальное состояние (id чата, время, полный текст).
pub enum StreamEvent {
    /// Очередная порция текста.
    Delta(String),
    Error(ObScapeError),
    /// Конец ответа; текст уже записан в БД.
    Done(StreamOut),
}

/// Итог одного запроса к ассистенту: текст модели и всё, что успели
/// выполнить инструменты за этот ход.
#[derive(Debug, Clone)]
pub struct Reply {
    pub message: String,
    pub tools: Vec<ToolOutcome>,
}

/// Итог завершённого стрима — то же, что отдаёт не-стриминговый путь.
/// Инструменты в стриме недоступны, поэтому `tools` всегда пуст.
#[derive(Debug, Clone)]
pub struct StreamOut {
    pub chat_id: i64,
    pub time: i64,
    pub message: String,
    pub tools: Vec<ToolOutcome>,
}

/// Поток событий стриминга, каким его отдаёт [`ob_lib::Assistant`].
pub type ChatStream = Pin<Box<dyn Stream<Item = StreamEvent> + Send>>;

pub struct Assistant {
    db: Arc<Database>,
    /// Актуальный конфиг. Хранится под блокировкой, чтобы control-сокет
    /// мог подгрузить конфиг на лету (`reload` / `set`), а хэндлеры в
    /// каждый момент работали со снимком одного консистентного значения.
    cfg: RwLock<Arc<Config>>,
    http: Arc<reqwest::Client>,
    /// Кэш картинок: временные чаты (`save_media = false`) живут здесь.
    media: VisionStore,
    /// Все доступные инструменты (встроенные + MCP).
    tools: Arc<ToolRegistry>,
    /// Сериализация ходов по чату (один процесс).
    chat_locks: Arc<ChatLocks>,
}

impl Assistant {
    pub fn try_new(db: Database, cfg: Config) -> Result<Self, ObScapeError> {
        Self::with_media_store(db, cfg, VisionStore::default())
    }

    /// Как [`Assistant::try_new`], но с реестром инструментов из `mcp.json`.
    pub fn with_tools(
        db: Database,
        cfg: Config,
        tools: ToolRegistry,
    ) -> Result<Self, ObScapeError> {
        Self::with_media_and_tools(db, cfg, VisionStore::default(), tools)
    }

    /// Как [`Assistant::try_new`], но с явным кэшем медиа (нужно тестам).
    pub fn with_media_store(
        db: Database,
        cfg: Config,
        media: VisionStore,
    ) -> Result<Self, ObScapeError> {
        Self::with_media_and_tools(db, cfg, media, ToolRegistry::new())
    }

    fn with_media_and_tools(
        db: Database,
        cfg: Config,
        media: VisionStore,
        tools: ToolRegistry,
    ) -> Result<Self, ObScapeError> {
        let cfg = Self::validated(cfg)?;
        // Общий таймаут запроса задаётся per-agent в `make_request_with`;
        // здесь — страховочный дефолт и таймаут на установку соединения.
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(
                ob_common::config::DEFAULT_TIMEOUT_SECS,
            ))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| ObScapeError::Internal("failed to build HTTP client".into()))?;
        Ok(Self {
            db: Arc::new(db),
            cfg: RwLock::new(Arc::new(cfg)),
            http: Arc::new(http),
            media,
            tools: Arc::new(tools),
            chat_locks: Arc::new(ChatLocks::new()),
        })
    }

    fn validated(cfg: Config) -> Result<Config, ObScapeError> {
        ob_common::config::ValidatedConfig::try_from(cfg)
            .map(|v| v.into_inner())
            .map_err(|e| ObScapeError::BadRequest(e.to_string()))
    }

    /// Кэш медиа — нужен серверу для отдачи `/v1/media/{id}`.
    pub fn media_store(&self) -> &VisionStore {
        &self.media
    }

    /// Снимок текущего конфига. Возвращается `Arc`, чтобы вызывающий
    /// код мог спокойно работать с ним, пока идёт запрос к апстриму,
    /// даже если в этот момент конфиг перезагрузили.
    pub fn config(&self) -> Arc<Config> {
        self.cfg
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Применить новый конфиг. Пул соединений создаётся один раз при
    /// старте, поэтому смена `database_url` отклоняется — для неё нужен
    /// рестарт.
    pub fn replace_config(&self, cfg: Config) -> Result<(), ObScapeError> {
        let cfg = Self::validated(cfg)?;
        let current = self.config();
        if cfg.http_bind != current.http_bind
            || cfg.control_socket != current.control_socket
            || cfg.mcp_file != current.mcp_file
        {
            return Err(ObScapeError::BadRequest(
                "changing http_bind, control_socket or mcp_file requires restart".into(),
            ));
        }
        if cfg.database_url != current.database_url {
            return Err(ObScapeError::BadRequest(
                "database_url cannot be changed at runtime (restart required)".into(),
            ));
        }
        *self
            .cfg
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(cfg);
        Ok(())
    }

    /// Удаление ждёт завершения активного хода этого чата в данном процессе.
    pub async fn delete_chat(&self, user: i64, chat: i64) -> Result<bool, ObScapeError> {
        validate_chat_id(chat)?;
        let _lock = self.chat_locks.lock(chat).await;
        self.db
            .delete_owned_chat(user, chat)
            .await
            .map_err(ObScapeError::Db)
    }

    /// Создать новый чат: агент указывается только здесь и закрепляется за чатом.
    ///
    /// Порядок: резолвим агента из конфига → заводим строку в `chats` →
    /// пишем системный промпт (shared + personality) → обрабатываем первое
    /// сообщение пользователя обычным путём.
    pub async fn create_chat(
        &self,
        user_id: i64,
        message: String,
        agent: Option<String>,
        media: Vec<MediaInput>,
    ) -> Result<(i64, Reply), ObScapeError> {
        let cfg = self.config();
        validate_message_text(&message)?;
        let a_cfg = self.prepare_agent(&cfg, agent)?;

        // Чат и его системный промпт (shared + personality) создаются
        // одной транзакцией.
        let now = now_iso();
        let sys_prompt = a_cfg.cfg.merge_config(&cfg.shared_prompt);
        let res_chat = self
            .db
            .create_chat(user_id, a_cfg.name(), &now, &sys_prompt)
            .await;
        let chat_id = res_chat.map_err(ObScapeError::Db)?;
        vlog!(&cfg, "chat {chat_id} created for agent `{}`", a_cfg.name());

        // Чат уже имеет уникальный id, поэтому блокировку берём только для
        // первого хода; публичный `send_message` здесь не вызываем, иначе
        // получим повторный захват того же mutex.
        let _lock = self.chat_locks.lock(chat_id).await;
        let reply = match self
            .send_message_inner(user_id, chat_id, message, media)
            .await
        {
            Ok(reply) => reply,
            Err(e) => {
                // Клиент не знает chat_id из-за ошибки: оставлять чат с
                // system prompt и мусорными строками бессмысленно (R08).
                self.cleanup_failed_chat(chat_id, &e).await;
                return Err(self.with_chat_hint(e));
            }
        };
        Ok((chat_id, reply))
    }

    /// Создать чат и ответить стримом. Отличие от [`Assistant::create_chat`]
    /// только в том, что сообщение пользователя обрабатывается потоком.
    pub async fn create_chat_stream(
        &self,
        user_id: i64,
        message: String,
        agent: Option<String>,
        media: Vec<MediaInput>,
    ) -> Result<ChatStream, ObScapeError> {
        let cfg = self.config();
        validate_message_text(&message)?;
        let a_cfg = self.prepare_agent(&cfg, agent)?;
        // Инструменты в SSE пока не поддерживаются — отказываем до того,
        // как в БД останется пустой чат.
        self.reject_stream_tools(&cfg, &a_cfg)?;

        let now = now_iso();
        let sys_prompt = a_cfg.cfg.merge_config(&cfg.shared_prompt);
        let res_chat = self
            .db
            .create_chat(user_id, a_cfg.name(), &now, &sys_prompt)
            .await;
        let chat_id = res_chat.map_err(ObScapeError::Db)?;
        vlog!(&cfg, "chat {chat_id} created for agent `{}`", a_cfg.name());

        let lock = self.chat_locks.lock(chat_id).await;
        match self
            .send_message_stream_inner(user_id, chat_id, message, media, lock, true)
            .await
        {
            Ok(stream) => Ok(stream),
            Err(e) => {
                self.cleanup_failed_chat(chat_id, &e).await;
                Err(self.with_chat_hint(e))
            }
        }
    }

    /// Сообщение в существующий чат. Агент не передаётся — он берётся из БД
    /// по `chat_id`.
    pub async fn send_message(
        &self,
        user_id: i64,
        chat_id: i64,
        message: String,
        media: Vec<MediaInput>,
    ) -> Result<Reply, ObScapeError> {
        validate_chat_id(chat_id)?;
        validate_message_text(&message)?;
        let _lock = self.chat_locks.lock(chat_id).await;
        self.send_message_inner(user_id, chat_id, message, media)
            .await
    }

    /// Ход без захвата блокировки: вызывается только из публичных обёрток.
    async fn send_message_inner(
        &self,
        user_id: i64,
        chat_id: i64,
        message: String,
        media: Vec<MediaInput>,
    ) -> Result<Reply, ObScapeError> {
        let cfg = self.config();
        vlog!(
            &cfg,
            "processing message for user {user_id}, chat {chat_id}"
        );
        self.reap_stale_turns(&cfg).await;
        let a_cfg = self.agent_for_chat(&cfg, chat_id, user_id).await?;

        // Пользовательская реплика и все строки хода живут в состоянии
        // `pending`, пока не зафиксируется ответ модели.
        let turn_id = self
            .save_user_message(&cfg, chat_id, user_id, &message, media)
            .await?;

        match self
            .request_reply(&cfg, chat_id, user_id, turn_id, &a_cfg)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(e) => {
                rollback_turn(&self.db, turn_id, "reply generation").await;
                Err(e)
            }
        }
    }

    /// То же, что [`Assistant::send_message`], но ответ отдаётся потоком.
    pub async fn send_message_stream(
        &self,
        user_id: i64,
        chat_id: i64,
        message: String,
        media: Vec<MediaInput>,
    ) -> Result<ChatStream, ObScapeError> {
        validate_chat_id(chat_id)?;
        validate_message_text(&message)?;
        let lock = self.chat_locks.lock(chat_id).await;
        self.send_message_stream_inner(user_id, chat_id, message, media, lock, false)
            .await
    }

    /// Подготовка SSE с уже захваченной блокировкой чата. Guard уходит в
    /// поток, поэтому следующий ход этого чата начнётся только после `Done`
    /// или обрыва текущего стрима.
    async fn send_message_stream_inner(
        &self,
        user_id: i64,
        chat_id: i64,
        message: String,
        media: Vec<MediaInput>,
        lock: ChatLock,
        new_chat: bool,
    ) -> Result<ChatStream, ObScapeError> {
        let cfg = self.config();
        vlog!(&cfg, "streaming message for user {user_id}, chat {chat_id}");
        self.reap_stale_turns(&cfg).await;
        let a_cfg = self.agent_for_chat(&cfg, chat_id, user_id).await?;
        self.reject_stream_tools(&cfg, &a_cfg)?;
        let turn_id = self
            .save_user_message(&cfg, chat_id, user_id, &message, media)
            .await?;

        let history = match self.export_history(&cfg, chat_id, turn_id).await {
            Ok(history) => history,
            Err(e) => {
                rollback_turn(&self.db, turn_id, "stream history").await;
                return Err(e);
            }
        };

        // Ошибка установления соединения — отдаём сразу, чтобы хэндлер
        // успел ответить корректным HTTP-статусом, а не начатым потоком.
        let deltas = match agent::make_stream_request(&self.http, &cfg, &a_cfg.cfg, &history).await
        {
            Ok(deltas) => deltas,
            Err(e) => {
                rollback_turn(&self.db, turn_id, "stream setup").await;
                return Err(ObScapeError::Llm(e));
            }
        };

        let s = stream_events(
            deltas,
            self.db.clone(),
            chat_id,
            user_id,
            turn_id,
            lock,
            new_chat,
        );
        Ok(Box::pin(s))
    }

    /// Ленивая уборка ходов, прерванных отменой future или рестартом.
    async fn reap_stale_turns(&self, cfg: &Config) {
        let max_age =
            ob_common::config::request_timeout(cfg) + ob_common::config::STALE_TURN_MARGIN;
        if let Err(e) = self.db.fail_stale_turns(max_age).await {
            vlog!(cfg, "failed to reap stale turns: {}", database_cause(&e));
        }
    }

    /// Определить агента для нового чата: либо указанного, либо `main`.
    fn prepare_agent(
        &self,
        cfg: &Config,
        agent: Option<String>,
    ) -> Result<NamedAgent, ObScapeError> {
        let name = match agent {
            Some(a) => a,
            None => cfg.main_agent().map(str::to_string).ok_or_else(|| {
                ObScapeError::BadRequest(
                    "agent is not specified and no main agent is configured".into(),
                )
            })?,
        };
        // Проверяем агента до того, как что-либо записывать в БД.
        let a_cfg = agent::resolve_agent(cfg, &name)
            .map_err(|_| ObScapeError::BadRequest("unknown or disabled agent".into()))?;
        Ok(NamedAgent { name, cfg: a_cfg })
    }

    /// Агент, закреплённый за чатом (с проверкой владельца).
    async fn agent_for_chat(
        &self,
        cfg: &Config,
        chat_id: i64,
        user_id: i64,
    ) -> Result<NamedAgent, ObScapeError> {
        let name = self
            .db
            .chat_agent_for_user(chat_id, user_id)
            .await
            .map_err(ObScapeError::Db)?
            .ok_or_else(|| ObScapeError::BadRequest(format!("unknown chat_id: {chat_id}")))?;
        let a_cfg =
            agent::resolve_agent(cfg, &name).map_err(|_| ObScapeError::ChatAgentUnavailable)?;
        Ok(NamedAgent { name, cfg: a_cfg })
    }

    /// Сохранить реплику пользователя. В БД уходят только те картинки,
    /// для которых выставлен `save_media`; остальные остаются в кэше
    /// `VisionStore` и обслуживаются по `id`.
    async fn save_user_message(
        &self,
        cfg: &Config,
        chat_id: i64,
        user_id: i64,
        message: &str,
        media: Vec<MediaInput>,
    ) -> Result<i64, ObScapeError> {
        let mut stored = Vec::new();
        for m in &media {
            self.media
                .store(&m.image)
                .map_err(|e| ObScapeError::Internal(e.to_string()))?;
            if m.save {
                stored.push(StoredMedia::from_input(&m.image));
            }
        }
        // Ошибка вытеснения кэша не должна ломать запрос.
        if let Err(e) = self.media.evict_expired() {
            vlog!(&cfg, "media eviction failed: {:?}", e.kind());
        }

        let now = now_iso();
        let msg = JsonMessageContent::new(
            Roles::User,
            MessageContent::new(now, chat_id, user_id, message.to_string()).with_media(stored),
        );
        let turn_id = self.db.begin_turn(msg).await.map_err(ObScapeError::Db)?;
        tracing::info!(chat_id, turn_id, "turn started");
        tracing::Span::current().record("turn_id", turn_id);
        Ok(turn_id)
    }

    /// Сохранить ответ ассистента внутри хода, вернуть id строки.
    async fn save_assistant_message(
        &self,
        cfg: &Config,
        chat_id: i64,
        user_id: i64,
        turn_id: i64,
        reply: String,
    ) -> Result<i64, ObScapeError> {
        let reply_time = now_iso();
        let msg = JsonMessageContent::new(
            Roles::Assistant,
            MessageContent::new(reply_time, chat_id, user_id, reply),
        );
        let res = self.db.add_turn_message(msg, turn_id).await;
        vlog!(
            cfg,
            "assistant insert turn={turn_id} success={}",
            res.is_ok()
        );
        res.map_err(ObScapeError::Db)
    }

    /// Зафиксировать успешный ход: его строки становятся частью истории.
    async fn complete_turn(&self, turn_id: i64) -> Result<(), ObScapeError> {
        self.db
            .complete_turn(turn_id)
            .await
            .map_err(ObScapeError::Db)
    }

    /// Инструменты доступны только в не-стриминговом режиме: SSE пока
    /// умеет отдавать лишь дельты текста.
    fn reject_stream_tools(&self, cfg: &Config, a_cfg: &NamedAgent) -> Result<(), ObScapeError> {
        if self.tools.has_allowed(&a_cfg.cfg) {
            vlog!(
                cfg,
                "streaming rejected for agent `{}`: tools are enabled",
                a_cfg.name()
            );
            return Err(ObScapeError::BadRequest(
                "tool calls are not supported in streaming mode; use a non-stream request".into(),
            ));
        }
        Ok(())
    }

    /// Удалить чат, первая реплика которого не была доставлена. Ошибка
    /// cleanup не маскирует исходную, но всегда уходит в error-log (R08).
    async fn cleanup_failed_chat(&self, chat_id: i64, reason: &ObScapeError) {
        if let Err(e) = self.db.delete_chat(chat_id).await {
            tracing::error!(chat_id,reason=%reason.diagnostic(),cause=%database_cause(&e),"failed to delete chat");
        }
    }

    /// Добавить к ошибке подсказку, если чат уже создан, но сообщение
    /// не обработалось: клиенту будет что предъявить.
    fn with_chat_hint(&self, e: ObScapeError) -> ObScapeError {
        e
    }

    /// История чата → модель → инструменты → модель, пока не придёт текст.
    /// Все новые строки помечаются `turn_id` и фиксируются только при успехе.
    async fn request_reply(
        &self,
        cfg: &Config,
        chat_id: i64,
        user_id: i64,
        turn_id: i64,
        a_cfg: &NamedAgent,
    ) -> Result<Reply, ObScapeError> {
        let specs = self.tools.specs_for(&a_cfg.cfg);
        if specs.is_empty() {
            let history = self.export_history(cfg, chat_id, turn_id).await?;
            let text = agent::make_request_with(&self.http, cfg, &a_cfg.cfg, &history)
                .await
                .map_err(ObScapeError::Llm)?;
            if let Err(e) = self
                .save_assistant_message(cfg, chat_id, user_id, turn_id, text.clone())
                .await
            {
                tracing::error!(turn_id,cause=%e.diagnostic(),"failed to save assistant reply");
                return Err(e);
            }
            if let Err(e) = self.complete_turn(turn_id).await {
                tracing::error!(turn_id,cause=%e.diagnostic(),"failed to complete after saving reply");
                return Err(e);
            }
            return Ok(Reply {
                message: text,
                tools: Vec::new(),
            });
        }

        let mut outcomes = Vec::new();
        for _ in 0..MAX_TOOL_ROUNDS {
            let history = self.export_history(cfg, chat_id, turn_id).await?;
            let reply = agent::make_reply_with_tools(&self.http, cfg, &a_cfg.cfg, &history, &specs)
                .await
                .map_err(ObScapeError::Llm)?;
            match reply {
                LlmReply::Text(text) => {
                    if let Err(e) = self
                        .save_assistant_message(cfg, chat_id, user_id, turn_id, text.clone())
                        .await
                    {
                        tracing::error!(turn_id,cause=%e.diagnostic(),"failed to save tool-round reply");
                        return Err(e);
                    }
                    if let Err(e) = self.complete_turn(turn_id).await {
                        tracing::error!(turn_id,cause=%e.diagnostic(),"failed to complete tool round");
                        return Err(e);
                    }
                    return Ok(Reply {
                        message: text,
                        tools: outcomes,
                    });
                }
                LlmReply::ToolCalls(calls) => {
                    let mut turn = ToolTurn {
                        cfg,
                        chat_id,
                        user_id,
                        turn_id,
                        agent_cfg: &a_cfg.cfg,
                        outcomes: &mut outcomes,
                    };
                    self.apply_tool_calls(&mut turn, calls).await?;
                }
            }
        }
        Err(ObScapeError::BadRequest(format!(
            "tool call limit exceeded ({MAX_TOOL_ROUNDS} rounds)"
        )))
    }

    async fn export_history(
        &self,
        cfg: &Config,
        chat_id: i64,
        turn_id: i64,
    ) -> Result<Vec<JsonMessageContent>, ObScapeError> {
        self.db
            .export_chat_recent(chat_id, cfg.history_limit, Some(turn_id))
            .await
            .map_err(ObScapeError::Db)
    }

    /// Сохранить вызовы ассистента, выполнить их (с учётом прав) и
    /// записать результаты в историю — следующий запрос увидит их.
    /// Возвращает ошибку до самого первого вызова, если модель запросила
    /// слишком много инструментов: часть результатов не должна попасть
    /// в историю.
    async fn apply_tool_calls(
        &self,
        turn: &mut ToolTurn<'_>,
        calls: Vec<ToolCall>,
    ) -> Result<(), ObScapeError> {
        if calls.len() > MAX_TOOL_CALLS_PER_ROUND {
            return Err(ObScapeError::BadRequest(format!(
                "too many tool calls in one response (max {MAX_TOOL_CALLS_PER_ROUND})"
            )));
        }
        let calls_msg = JsonMessageContent::new(
            Roles::Assistant,
            MessageContent::assistant_tool_calls(
                now_iso(),
                turn.chat_id,
                turn.user_id,
                calls.clone(),
            ),
        );
        self.db
            .add_turn_message(calls_msg, turn.turn_id)
            .await
            .map_err(ObScapeError::Db)?;

        for call in calls {
            let arguments: Value =
                serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
            let invocation =
                ToolInvocation::new(call.id.clone(), call.function.name.clone(), arguments);
            let (result_text, outcome) = self
                .execute_tool(turn.cfg, turn.agent_cfg, &invocation)
                .await;
            turn.outcomes.push(outcome);
            let result_msg = JsonMessageContent::new(
                Roles::Tool,
                MessageContent::tool_result(
                    now_iso(),
                    turn.chat_id,
                    turn.user_id,
                    call.id,
                    result_text,
                ),
            );
            self.db
                .add_turn_message(result_msg, turn.turn_id)
                .await
                .map_err(ObScapeError::Db)?;
        }
        Ok(())
    }

    /// Права проверяются здесь, а не в реестре: реестр знает только, как
    /// выполнить инструмент, а политика живёт в конфиге агента.
    async fn execute_tool(
        &self,
        cfg: &Config,
        agent_cfg: &ob_common::config::AgentConfig,
        invocation: &ToolInvocation,
    ) -> (String, ToolOutcome) {
        let result = match self.tools.rights_for(agent_cfg, &invocation.name) {
            ToolRights::Approve => {
                self.tools
                    .call(&invocation.name, invocation.arguments.clone())
                    .await
            }
            ToolRights::Ask => Err(ToolError::ApprovalRequired),
            ToolRights::Deny => Err(ToolError::Denied),
        };
        match result {
            // В API и в истории уходит одна и та же урезанная строка:
            // иначе клиент видит результат, о котором модель не знает.
            Ok(value) => {
                let text = truncate_chars(value.to_string());
                (
                    text.clone(),
                    ToolOutcome::ok(
                        invocation.id.clone(),
                        invocation.name.clone(),
                        Value::String(text),
                    ),
                )
            }
            Err(e) => {
                let text = match e {
                    ToolError::Internal(_) => "tool execution failed".to_owned(),
                    _ => e.to_string(),
                };
                vlog!(cfg, "tool: {text}");
                (
                    text.clone(),
                    ToolOutcome::failed(invocation.id.clone(), invocation.name.clone(), text),
                )
            }
        }
    }
}

fn truncate_chars(text: String) -> String {
    if text.chars().count() <= MAX_TOOL_RESULT_CHARS {
        return text;
    }
    let mut truncated: String = text.chars().take(MAX_TOOL_RESULT_CHARS).collect();
    truncated.push_str("... (truncated)");
    truncated
}

/// Контекст одного хода с инструментами: всё, что нужно `apply_tool_calls`,
/// чтобы не тащить семь аргументов через вызов.
struct ToolTurn<'a> {
    cfg: &'a Config,
    chat_id: i64,
    user_id: i64,
    turn_id: i64,
    agent_cfg: &'a ob_common::config::AgentConfig,
    /// Что показать клиенту в поле `tools` ответа.
    outcomes: &'a mut Vec<ToolOutcome>,
}

/// Агент вместе с его именем в конфиге (нужно для записи в `chats`).
struct NamedAgent {
    name: String,
    cfg: ob_common::config::AgentConfig,
}

impl NamedAgent {
    fn name(&self) -> &str {
        &self.name
    }
}

/// Обернуть поток дельт в поток [`StreamEvent`]: текст отдаём наружу
/// как есть, а по завершении (или обрыве) один раз пишем в БД итоговое
/// сообщение ассистента.
///
/// Guard чата живёт внутри генератора, поэтому следующий ход того же чата
/// не начнётся, пока стрим не завершится или не будет отменён. Сохранение
/// сделано прямо в генераторе, а не через `Drop`: факт записи виден по `Done`.
fn stream_events(
    deltas: DeltaStream,
    db: Arc<Database>,
    chat_id: i64,
    user_id: i64,
    turn_id: i64,
    lock: ChatLock,
    new_chat: bool,
) -> impl Stream<Item = StreamEvent> + Send {
    async_stream::stream! {
        use futures_util::StreamExt;
        let _lock = lock; // удерживаем блокировку чата до конца потока
        let mut deltas = deltas;
        let mut full = String::new();
        let mut failed = None;

        while let Some(item) = deltas.next().await {
            match item {
                Ok(delta) => {
                    full.push_str(&delta);
                    yield StreamEvent::Delta(delta);
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }

        if let Some(err) = failed {
            // Модель оборвалась: удаляем весь ход, чтобы повтор не дал
            // двух `user` подряд, и сообщаем об ошибке. Для только что
            // созданного чата id клиенту неизвестен — удаляем и его.
            rollback_stream_failure(&db, chat_id, turn_id, new_chat, "upstream error").await;
            yield StreamEvent::Error(ObScapeError::Llm(err));
            return;
        }

        let time = now_iso();
        let msg = JsonMessageContent::new(
            Roles::Assistant,
            MessageContent::new(time, chat_id, user_id, full.clone()),
        );
        if let Err(e) = db.add_turn_message(msg, turn_id).await {
            tracing::error!(turn_id,cause=%database_cause(&e),"failed to save assistant message");
            rollback_stream_failure(&db, chat_id, turn_id, new_chat, "assistant INSERT").await;
            yield StreamEvent::Error(ObScapeError::Db(e));
            return;
        }
        if let Err(e) = db.complete_turn(turn_id).await {
            tracing::error!(turn_id,cause=%database_cause(&e),"failed to complete");
            rollback_stream_failure(&db, chat_id, turn_id, new_chat, "turn completion").await;
            yield StreamEvent::Error(ObScapeError::Db(e));
            return;
        }

        yield StreamEvent::Done(StreamOut {
            chat_id,
            time: ob_common::time::unix_secs(),
            message: full,
            tools: Vec::new(),
        });
    }
}

/// Откат хода. Неудачная компенсация — операционная ошибка: пишем её в
/// `error`-log независимо от `verbose`, иначе потеря истории останется
/// незамеченной (R07).
async fn rollback_turn(db: &Database, turn_id: i64, stage: &str) {
    if let Err(e) = db.delete_turn(turn_id).await {
        tracing::error!(turn_id,stage,cause=%database_cause(&e),"rollback failed; reaper required");
    }
}

/// Откат потока: чужой чат удаляем целиком, существующий — только ход.
async fn rollback_stream_failure(
    db: &Database,
    chat_id: i64,
    turn_id: i64,
    new_chat: bool,
    stage: &str,
) {
    if new_chat {
        if let Err(e) = db.delete_chat(chat_id).await {
            tracing::error!(chat_id,turn_id,stage,cause=%database_cause(&e),"new chat cleanup failed");
        }
    } else {
        rollback_turn(db, turn_id, stage).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use ob_common::config::{AgentConfig, Backend};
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

    fn config(agent_cfg: AgentConfig) -> Config {
        Config {
            autogenerated: false,
            database_url: "postgres://u:p@127.0.0.1:1/db".into(),
            http_bind: None,
            verbose: false,
            shared_prompt: String::new(),
            history_limit: 50,
            api_token: None,
            user_tokens: None,
            control_socket: None,
            mcp_file: "mcp.json".into(),
            agents: HashMap::from([("primary".to_string(), agent_cfg)]),
        }
    }

    #[tokio::test]
    async fn public_boundaries_reject_invalid_input_before_io() {
        let a = assistant(&agent(&[]));
        let before = a.config();
        let mut bad = (*before).clone();
        bad.history_limit = 0;
        let db = Database::connect_lazy(&bad.database_url).unwrap();
        assert!(Assistant::try_new(db, bad.clone()).is_err());
        assert!(a.replace_config(bad).is_err());
        assert!(Arc::ptr_eq(&before, &a.config()));
        assert!(validate_message_text(&"я".repeat(MAX_MESSAGE_CHARS)).is_ok());
        for (id, text) in [
            (0, "x".into()),
            (-1, "x".into()),
            (1, " ".into()),
            (1, "я".repeat(MAX_MESSAGE_CHARS + 1)),
        ] {
            assert!(matches!(
                a.send_message(1, id, text.clone(), vec![]).await,
                Err(ObScapeError::BadRequest(_))
            ));
            assert!(matches!(
                a.send_message_stream(1, id, text, vec![]).await,
                Err(ObScapeError::BadRequest(_))
            ));
        }
    }

    fn assistant(agent_cfg: &AgentConfig) -> Assistant {
        let db = Database::connect_lazy("postgres://u:p@127.0.0.1:1/db").unwrap();
        Assistant::with_tools(db, config(agent_cfg.clone()), ToolRegistry::new()).unwrap()
    }

    #[tokio::test]
    async fn approved_tool_is_executed() {
        let agent_cfg = agent(&[("echo", ToolRights::Approve)]);
        let assistant = assistant(&agent_cfg);
        let invocation = ToolInvocation::new(
            "call_1".into(),
            "echo".into(),
            serde_json::json!({"message": "hi"}),
        );
        let (text, outcome) = assistant
            .execute_tool(&assistant.config(), &agent_cfg, &invocation)
            .await;
        assert_eq!(text, r#"{"echo":"hi"}"#);
        assert_eq!(outcome.error(), None);
        assert_eq!(outcome.result(), Some(&Value::String(text)));
        assert_eq!(outcome.call_id, "call_1");
    }

    #[tokio::test]
    async fn denied_and_ask_tools_are_not_executed() {
        let agent_cfg = agent(&[("echo", ToolRights::Ask)]);
        let assistant = assistant(&agent_cfg);
        let invocation = ToolInvocation::new(
            "call_2".into(),
            "echo".into(),
            serde_json::json!({"message": "secret"}),
        );
        let (_, outcome) = assistant
            .execute_tool(&assistant.config(), &agent_cfg, &invocation)
            .await;
        assert!(outcome.error().unwrap().contains("approval"));
        assert_eq!(outcome.result(), None);

        let mut denied = agent_cfg.clone();
        denied.tools.insert("echo".into(), ToolRights::Deny);
        let (_, outcome) = assistant
            .execute_tool(&assistant.config(), &denied, &invocation)
            .await;
        assert_eq!(outcome.error(), Some("tool call denied by agent policy"));
    }

    #[tokio::test]
    async fn missing_tool_returns_error() {
        let agent_cfg = agent(&[("missing", ToolRights::Approve)]);
        let assistant = assistant(&agent_cfg);
        let invocation =
            ToolInvocation::new("call_3".into(), "missing".into(), serde_json::json!({}));
        let (_, outcome) = assistant
            .execute_tool(&assistant.config(), &agent_cfg, &invocation)
            .await;
        assert!(outcome.error().unwrap().contains("not found"));
    }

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

    fn unique_id() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64
    }

    /// Отдельная схема: fault-инъекция (CHECK/trigger) не должна ломать
    /// параллельные тесты на общей тестовой БД.
    async fn isolated_db(base: &str) -> (Database, sqlx::PgPool, String) {
        let schema = format!("obscape_turn_{}_{}", std::process::id(), unique_id());
        let admin = sqlx::PgPool::connect(base).await.expect("postgres");
        sqlx::query(sqlx::AssertSqlSafe(format!(r#"CREATE SCHEMA "{schema}""#)))
            .execute(&admin)
            .await
            .expect("create schema");
        let mut url = reqwest::Url::parse(base).expect("database URL");
        url.query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        let pool = sqlx::PgPool::connect(url.as_str())
            .await
            .expect("isolated pool");
        let db = Database::open_db(url.as_str()).await.expect("open_db");
        (db, pool, schema)
    }

    async fn drop_schema(base: &str, schema: &str) {
        let admin = sqlx::PgPool::connect(base).await.expect("postgres");
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        )))
        .execute(&admin)
        .await;
    }

    /// Успешный мок апстрима: один ответ "pong".
    async fn ok_upstream() -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().route(
            "/v1/",
            post(|| async {
                axum::Json(serde_json::json!({
                    "choices": [{ "message": { "content": "pong" } }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1/"), handle)
    }

    #[tokio::test]
    async fn failed_first_turn_deletes_new_chat() {
        let Some(url) = test_database_url() else {
            return;
        };
        let (db, pool, schema) = isolated_db(&url).await;
        let user = unique_id();
        let mut a = agent(&[]);
        a.api_url = "http://127.0.0.1:1/".into(); // connection refused
        let assistant = Assistant::with_tools(db, config(a), ToolRegistry::new()).unwrap();

        let result = assistant
            .create_chat(user, "first".into(), None, vec![])
            .await;
        assert!(result.is_err(), "{result:?}");

        let chats: i64 = sqlx::query_scalar("SELECT count(*) FROM chats WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .expect("count chats");
        let messages: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .expect("count messages");
        assert_eq!(chats, 0, "unreachable chat was left behind");
        assert_eq!(messages, 0, "unreachable chat messages were left behind");

        drop_schema(&url, &schema).await;
    }

    #[tokio::test]
    async fn failed_assistant_insert_rolls_back_turn() {
        let Some(url) = test_database_url() else {
            return;
        };
        let (db, pool, schema) = isolated_db(&url).await;
        let user = unique_id();
        let (api_url, server) = ok_upstream().await;
        let mut a = agent(&[]);
        a.api_url = api_url;
        let assistant = Assistant::with_tools(db, config(a), ToolRegistry::new()).unwrap();

        let (chat_id, _) = assistant
            .create_chat(user, "first".into(), None, vec![])
            .await
            .expect("first turn succeeds before injection");

        // Инъекция: вставка ответа ассистента падает, пользовательская
        // реплика уже записана как `pending`.
        sqlx::query(
            "ALTER TABLE messages ADD CONSTRAINT test_no_assistant CHECK (role <> 'assistant') NOT VALID",
        )
        .execute(&pool)
        .await
        .expect("inject INSERT failure");

        let err = assistant
            .send_message(user, chat_id, "second".into(), vec![])
            .await
            .expect_err("assistant INSERT must fail");
        assert!(matches!(err, ObScapeError::Db(_)), "{err:?}");

        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM messages WHERE chat_id = $1 AND state = 'pending'",
        )
        .bind(chat_id)
        .fetch_one(&pool)
        .await
        .expect("count pending");
        assert_eq!(pending, 0, "failed turn was not rolled back");

        server.abort();
        drop_schema(&url, &schema).await;
    }

    #[tokio::test]
    async fn failed_delete_leaves_pending_rows_for_reaper() {
        let Some(url) = test_database_url() else {
            return;
        };
        let (db, pool, schema) = isolated_db(&url).await;
        let user = unique_id();
        let (api_url, server) = ok_upstream().await;
        let mut a = agent(&[]);
        a.api_url = api_url;
        let assistant = Assistant::with_tools(db, config(a.clone()), ToolRegistry::new()).unwrap();
        let (chat_id, _) = assistant
            .create_chat(user, "first".into(), None, vec![])
            .await
            .expect("first turn succeeds before injection");

        // Инъекция: компенсация (DELETE) падает. Ошибка обязана уйти в
        // error-log, а строка остаться `pending` — репер пометит её failed.
        sqlx::query(
            "CREATE FUNCTION test_fail_delete() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'injected delete failure'; END; $$",
        )
        .execute(&pool)
        .await
        .expect("inject DELETE failure function");
        sqlx::query(
            "CREATE TRIGGER test_fail_delete BEFORE DELETE ON messages \
             FOR EACH ROW EXECUTE FUNCTION test_fail_delete()",
        )
        .execute(&pool)
        .await
        .expect("inject DELETE failure trigger");

        a.api_url = "http://127.0.0.1:1/".into();
        assistant.replace_config(config(a)).expect("config swap");
        let err = assistant
            .send_message(user, chat_id, "second".into(), vec![])
            .await
            .expect_err("upstream must fail");
        assert!(matches!(err, ObScapeError::Llm(_)), "{err:?}");

        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM messages WHERE chat_id = $1 AND state = 'pending'",
        )
        .bind(chat_id)
        .fetch_one(&pool)
        .await
        .expect("count pending");
        assert_eq!(pending, 1, "failed compensation must leave a visible trace");

        server.abort();
        drop_schema(&url, &schema).await;
    }

    #[test]
    fn long_tool_result_is_truncated() {
        let text = truncate_chars("я".repeat(20_000));
        assert_eq!(
            text.chars().count(),
            MAX_TOOL_RESULT_CHARS + "... (truncated)".chars().count()
        );
        assert!(text.ends_with("... (truncated)"));
    }
}
