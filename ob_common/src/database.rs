// PostgreSQL-backed message store.
use crate::time::{iso_from_millis, now_iso};
use crate::vision::StoredMedia;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Сообщение, хранимое в БД и используемое при формировании LLM-запроса.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Roles {
    System,
    User,
    Assistant,
    Tool,
}

impl Roles {
    /// Строковое представление роли для записи в Postgres (`system` / `user` / `assistant`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Roles::System => "system",
            Roles::User => "user",
            Roles::Assistant => "assistant",
            Roles::Tool => "tool",
        }
    }

    /// Обратное преобразование `as_str` -> `Roles`.
    fn role_from_str(s: &str) -> Result<Self, String> {
        match s {
            "system" => Ok(Roles::System),
            "user" => Ok(Roles::User),
            "assistant" => Ok(Roles::Assistant),
            "tool" => Ok(Roles::Tool),
            other => Err(format!("unknown role: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String, // всегда "function"
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String, // JSON внутри строки, как отдаёт API
}

/// Сообщение в формате апстрима.
///
/// `content` — либо простая строка (обычный текст), либо массив частей
/// `[{type: "text"}, {type: "image_url"}]`: второй вариант нужен для
/// vision, и именно его ждут OpenAI-совместимые серверы. Сериализация
/// ветвится по [`LlmContent`] (`#[serde(untagged)]`), наружу формат
/// остаётся прежним для текстовых сообщений.
#[derive(Debug, Serialize, Clone)]
pub struct LlmMessage {
    pub role: Roles,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<LlmContentBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Содержимое сообщения: строка или массив частей (text/image_url).
#[derive(Debug, Serialize, Clone)]
#[serde(untagged)]
pub enum LlmContentBody {
    /// Обычное текстовое сообщение — уходит строкой, как раньше.
    Text(String),
    /// Мультимодальное сообщение — уходит массивом частей.
    Parts(Vec<crate::vision::LlmContent>),
}

impl LlmContentBody {
    /// Только текст (для Ollama-ветки и для проверок).
    pub fn as_text(&self) -> Option<&str> {
        match self {
            LlmContentBody::Text(s) => Some(s),
            LlmContentBody::Parts(parts) => parts.iter().find_map(|part| match part {
                crate::vision::LlmContent::Text { text } => Some(text.as_str()),
                _ => None,
            }),
        }
    }

    /// Картинки в виде data-URL; пустой вектор — сообщение текстовое.
    pub fn data_urls(&self) -> Vec<String> {
        match self {
            LlmContentBody::Text(_) => Vec::new(),
            LlmContentBody::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    crate::vision::LlmContent::ImageUrl { image_url } => {
                        Some(image_url.url.clone())
                    }
                    crate::vision::LlmContent::Text { .. } => None,
                })
                .collect(),
        }
    }
}

impl From<&str> for LlmContentBody {
    fn from(s: &str) -> Self {
        LlmContentBody::Text(s.to_string())
    }
}

impl From<String> for LlmContentBody {
    fn from(s: String) -> Self {
        LlmContentBody::Text(s)
    }
}

/// Собрать содержимое сообщения из текста и картинок.
///
/// Без картинок получается обычная строка (обратная совместимость),
/// с картинками — массив частей: сначала текст, потом `image_url`.
pub fn message_content(text: &str, images: &[StoredMedia]) -> Option<LlmContentBody> {
    if images.is_empty() {
        return (!text.is_empty()).then(|| LlmContentBody::Text(text.to_string()));
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        parts.push(crate::vision::LlmContent::text(text));
    }
    parts.extend(
        images
            .iter()
            .map(|m| crate::vision::LlmContent::image_data_url(m.to_data_url())),
    );
    Some(LlmContentBody::Parts(parts))
}

impl From<&JsonMessageContent> for LlmMessage {
    fn from(m: &JsonMessageContent) -> Self {
        let c = &m.content;
        match &m.role {
            // ответ модели с запросом инструментов
            Roles::Assistant if c.tool_calls.is_some() => LlmMessage {
                role: Roles::Assistant,
                content: (!c.message.is_empty()).then(|| c.message.clone().into()),
                tool_calls: c.tool_calls.clone(),
                tool_call_id: None,
            },
            // результат работы инструмента
            Roles::Tool => LlmMessage {
                role: Roles::Tool,
                content: Some(c.message.clone().into()),
                tool_calls: None,
                tool_call_id: c.tool_call_id.clone(),
            },
            // обычные system / user / assistant
            role => LlmMessage {
                role: role.clone(),
                content: message_content(&c.message, &c.media),
                tool_calls: None,
                tool_call_id: None,
            },
        }
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct JsonRequestMessage {
    model: String,
    messages: Vec<LlmMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    /// Объявления инструментов в формате OpenAI `tools[]`. Пустой массив
    /// не сериализуется, чтобы обычные запросы не менялись.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<serde_json::Value>,
}

/// Опции стрима. Включаем `include_usage`, чтобы провайдеры, которые
/// его требуют для совместимости, не отдавали ошибку на `stream: true`.
#[derive(Debug, Serialize, Clone)]
pub struct StreamOptions {
    pub include_usage: bool,
}

impl JsonRequestMessage {
    pub fn new(model: String, messages: Vec<LlmMessage>, stream: bool) -> Self {
        Self::with_tools(model, messages, stream, Vec::new())
    }

    pub fn with_tools(
        model: String,
        messages: Vec<LlmMessage>,
        stream: bool,
        tools: Vec<serde_json::Value>,
    ) -> Self {
        JsonRequestMessage {
            model,
            messages,
            stream,
            stream_options: stream.then_some(StreamOptions {
                include_usage: false,
            }),
            tools,
        }
    }
}

#[derive(Debug, Serialize, Clone, Deserialize)]
pub struct MessageContent {
    time: String,
    chat_id: i64,
    user_id: i64,
    message: String,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>, // только у assistant
    #[serde(default)]
    tool_call_id: Option<String>, // только у tool
    /// Картинки пользователя (`save_media = true`). Пусто — сообщение
    /// только текстовое. `skip_serializing_if` держит JSON-представление
    /// прежним, пока медиа нет.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media: Vec<StoredMedia>,
}

/// Старое имя для совместимости с клиентами библиотеки.
pub type ContentStruc = MessageContent;

impl MessageContent {
    pub fn new(time: String, chat_id: i64, user_id: i64, message: String) -> Self {
        MessageContent {
            time,
            chat_id,
            user_id,
            message,
            tool_calls: None,
            tool_call_id: None,
            media: Vec::new(),
        }
    }

    /// Реплика ассистента, состоящая из вызовов инструментов (`content`
    /// у таких сообщений часто `null`).
    pub fn assistant_tool_calls(
        time: String,
        chat_id: i64,
        user_id: i64,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        let mut content = Self::new(time, chat_id, user_id, String::new());
        content.tool_calls = Some(tool_calls);
        content
    }

    /// Результат работы инструмента, привязанный к `tool_call.id`.
    pub fn tool_result(
        time: String,
        chat_id: i64,
        user_id: i64,
        call_id: String,
        result: String,
    ) -> Self {
        let mut content = Self::new(time, chat_id, user_id, result);
        content.tool_call_id = Some(call_id);
        content
    }

    /// То же сообщение, но с прикреплёнными картинками.
    pub fn with_media(mut self, media: Vec<StoredMedia>) -> Self {
        self.media = media;
        self
    }

    /// Картинки сообщения.
    pub fn media(&self) -> &[StoredMedia] {
        &self.media
    }
}

#[derive(Debug, Serialize, Clone, Deserialize)]
pub struct JsonMessageContent {
    role: Roles,
    content: MessageContent,
}

impl JsonMessageContent {
    pub fn new(role: Roles, content: MessageContent) -> Self {
        JsonMessageContent { role, content }
    }
}

/// Состояние операции с `Idempotency-Key`.
#[derive(Debug, Clone)]
pub struct IdempotencyRecord {
    pub request_hash: String,
    pub operation: String,
    /// Уже сохранённый ответ; `None` — операция ещё не завершилась.
    pub response: Option<String>,
}

/// Хэш запроса для идемпотентности: операция, доверенный `user_id` и точные
/// байты тела. Повтор с тем же телом даёт тот же хэш, любое изменение — новый
/// (и должен привести к `409`, а не к повторной генерации).
pub fn request_hash(operation: &str, user_id: i64, body: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(operation.as_bytes());
    digest.update([0]);
    digest.update(user_id.to_string().as_bytes());
    digest.update([0]);
    digest.update(body);
    let bytes = digest.finalize();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ChatSummary {
    pub chat_id: i64,
    pub agent: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct TranscriptEntry {
    pub id: i64,
    pub role: String,
    pub time: String,
    pub message: String,
    pub has_media: bool,
}

/// Доверенный низкоуровневый доступ к PostgreSQL.
/// Методы export_chat, add_message, delete_message и media_by_id не проверяют
/// владельца. Для внешних запросов используйте Assistant или проверяйте права
/// до обращения к этим методам. Для медиа используйте media_for_user.
///
/// Хранит `PgPool` (он `Clone`/`Send`/`Sync`), методы — асинхронные.
#[derive(Debug, Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    /// Открыть пул без подключения и без создания таблиц — соединение
    /// устанавливается при первом запросе. Нужно для тестов хэндлеров,
    /// которые не доходят до БД; для сервера используйте `open_db`.
    pub fn connect_lazy(url: &str) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new().max_connections(1).connect_lazy(url)?;
        Ok(Database { pool })
    }

    /// Подключение после отдельной миграции. Не требует прав на DDL.
    pub async fn connect_runtime(url: &str) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new().max_connections(8).connect(url).await?;
        sqlx::query("SELECT m.turn_id, m.state, c.chat_id, i.response FROM messages m, chats c, idempotency i LIMIT 0")
            .execute(&pool).await?;
        Ok(Self { pool })
    }

    /// Открыть (создать) базу сообщений по строке подключения.
    ///
    /// `url` — обычный Postgres URL, например:
    /// `postgres://user:pass@localhost:5432/obscape`.
    /// Таблицы `messages` и `chats` создаются автоматически, если их ещё нет.
    pub async fn open_db(url: &str) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new().max_connections(8).connect(url).await?;

        // Схему создаём одной транзакцией под advisory-блокировкой: два
        // процесса (или параллельные тесты) не должны одновременно выполнять
        // `CREATE TABLE IF NOT EXISTS` — PostgreSQL в этом случае всё равно
        // может выдать конфликт в системном каталоге. Транзакция заодно не
        // оставляет частично применённую миграцию при ошибке.
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(include_str!("../../db/schema.sql"))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Database { pool })
    }

    pub async fn list_chats(
        &self,
        user: i64,
        after: i64,
        limit: u32,
    ) -> Result<Vec<ChatSummary>, sqlx::Error> {
        sqlx::query_as("SELECT chat_id,agent,created_at FROM chats WHERE user_id=$1 AND chat_id>$2 ORDER BY chat_id LIMIT $3")
            .bind(user).bind(after).bind(i64::from(limit)).fetch_all(&self.pool).await
    }

    /// Только видимые пользователю реплики. Системные инструкции, результаты
    /// инструментов и байты изображений не входят в экспорт.
    pub async fn transcript(
        &self,
        user: i64,
        chat: i64,
        after: i64,
        limit: u32,
    ) -> Result<Vec<TranscriptEntry>, sqlx::Error> {
        sqlx::query_as("SELECT m.id,m.role,m.time,coalesce(m.message,'') AS message,m.media IS NOT NULL AS has_media
            FROM messages m JOIN chats c USING(chat_id,user_id)
            WHERE c.user_id=$1 AND c.chat_id=$2 AND m.id>$3 AND m.state='completed'
            AND (m.role='user' OR (m.role='assistant' AND m.tool_calls IS NULL))
            ORDER BY m.id LIMIT $4")
            .bind(user).bind(chat).bind(after).bind(i64::from(limit)).fetch_all(&self.pool).await
    }

    /// Удаление и сохранение ответа для повторной доставки сериализуются
    /// даже между разными процессами. Ключ остаётся занят после удаления.
    pub async fn delete_owned_chat(&self, user: i64, chat: i64) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM chats WHERE user_id=$1 AND chat_id=$2")
            .bind(user)
            .bind(chat)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        if deleted {
            sqlx::query("UPDATE idempotency SET response=NULL WHERE user_id=$1 AND response::jsonb->>'chat_id'=$2")
                .bind(user).bind(chat.to_string()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(deleted)
    }

    /// Прочитать сообщения конкретного чата.
    ///
    /// Порядок — по `id` (порядок вставки), а не по `time`: системные часы
    /// могут идти назад, и тогда wall-clock переставил бы реплики местами.
    pub async fn export_chat(&self, chat_id: i64) -> Result<Vec<JsonMessageContent>, sqlx::Error> {
        let rows = sqlx::query_as::<_, MessageRow>(
            r#"
            SELECT "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
            FROM messages
            WHERE chat_id = $1
            ORDER BY id ASC
            "#,
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(MessageRow::into_message).collect()
    }

    /// Прочитать системные сообщения и весь текущий ход плюс последние `limit` обычных —
    /// то, что реально уходит модели. Порядок — порядок вставки (`id`),
    /// timestamp остаётся только для отображения.
    ///
    /// В историю попадают только зафиксированные (`completed`) ходы и строки
    /// текущего хода `current_turn_id` (независимо от его состояния — reaper
    /// мог пометить длинный активный ход как `failed`). Отменённые запросы
    /// поэтому не отравляют контекст, даже если их строки ещё не убраны.
    pub async fn export_chat_recent(
        &self,
        chat_id: i64,
        limit: u32,
        current_turn_id: Option<i64>,
    ) -> Result<Vec<JsonMessageContent>, sqlx::Error> {
        let start = std::time::Instant::now();
        let mut connection = self.pool.acquire().await?;
        let pool_wait_ms = start.elapsed().as_millis() as u64;
        let query_start = std::time::Instant::now();
        let rows = sqlx::query_as::<_, MessageRow>(include_str!("../../db/history.sql"))
            .bind(chat_id)
            .bind(i64::from(limit))
            .bind(current_turn_id)
            .bind(crate::agent::MAX_CONTEXT_BYTES as i64)
            .fetch_all(&mut *connection)
            .await;
        tracing::info!(
            pool_wait_ms,
            db_ms = query_start.elapsed().as_millis() as u64,
            success = rows.is_ok(),
            operation = "history",
            "database query"
        );
        let rows = rows?;

        rows.into_iter().map(MessageRow::into_message).collect()
    }

    /// Внутренняя вставка строки с заданным состоянием хода.
    async fn insert_message(
        &self,
        message: JsonMessageContent,
        turn_id: Option<i64>,
        state: &str,
    ) -> Result<i64, sqlx::Error> {
        let calls = message
            .content
            .tool_calls
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        let media = (!message.content.media.is_empty())
            .then(|| serde_json::to_string(&message.content.media))
            .transpose()
            .map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        let text =
            (!message.content.message.is_empty()).then_some(message.content.message.as_str());

        let row: (i64,) = sqlx::query_as(
            r#"
            INSERT INTO messages ("time", chat_id, user_id, role, message, tool_calls, tool_call_id, media, turn_id, state)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            RETURNING id
            "#,
        )
        .bind(message.content.time.as_str())
        .bind(message.content.chat_id)
        .bind(message.content.user_id)
        .bind(message.role.as_str())
        .bind(text)
        .bind(calls)
        .bind(message.content.tool_call_id.as_deref())
        .bind(media)
        .bind(turn_id)
        .bind(state)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Добавить уже завершённое сообщение (системный промпт, тесты).
    pub async fn add_message(&self, message: JsonMessageContent) -> Result<i64, sqlx::Error> {
        self.insert_message(message, None, "completed").await
    }

    /// Начать ход: пользовательская реплика пишется как `pending`, а её id
    /// становится `turn_id` для всех остальных строк этого хода.
    pub async fn begin_turn(&self, message: JsonMessageContent) -> Result<i64, sqlx::Error> {
        let id = self.insert_message(message, None, "pending").await?;
        sqlx::query(r#"UPDATE messages SET turn_id = $1 WHERE id = $1"#)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(id)
    }

    /// Добавить строку незавершённого хода (assistant / tool).
    pub async fn add_turn_message(
        &self,
        message: JsonMessageContent,
        turn_id: i64,
    ) -> Result<i64, sqlx::Error> {
        self.insert_message(message, Some(turn_id), "pending").await
    }

    /// Зафиксировать ход: все его строки становятся видимыми в истории.
    pub async fn complete_turn(&self, turn_id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(r#"UPDATE messages SET state = 'completed' WHERE turn_id = $1"#)
            .bind(turn_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Удалить все строки хода (компенсация при фатальной ошибке).
    pub async fn delete_turn(&self, turn_id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(r#"DELETE FROM messages WHERE turn_id = $1"#)
            .bind(turn_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Пометить старые `pending`-ходы как `failed`. Вызывается на старте и
    /// лениво перед новым ходом, чтобы отменённые future не оставляли
    /// реплики в активной истории вечно.
    pub async fn fail_stale_turns(&self, max_age: Duration) -> Result<u64, sqlx::Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let cutoff = iso_from_millis(now.saturating_sub(max_age).as_millis() as i64);
        let result = sqlx::query(
            r#"UPDATE messages SET state = 'failed' WHERE state = 'pending' AND "time" < $1"#,
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Картинки конкретного сообщения по его `id` (роут `/v1/media/{id}`):
    /// сначала из БД (`save_media = true`), иначе — из кэша [`VisionStore`].
    pub async fn media_by_id(&self, message_id: i64) -> Result<Option<StoredMedia>, sqlx::Error> {
        self.media_for_user(message_id, None).await
    }

    /// Проверка владельца и чтение в одном запросе. None — доверенный backend.
    pub async fn media_for_user(
        &self,
        message_id: i64,
        owner: Option<i64>,
    ) -> Result<Option<StoredMedia>, sqlx::Error> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT media FROM messages m WHERE m.id = $1 AND
                ($2::bigint IS NULL OR (m.state = 'completed' AND EXISTS (
                    SELECT 1 FROM chats c WHERE c.chat_id = m.chat_id AND c.user_id = $2)))",
        )
        .bind(message_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?;
        let Some((Some(raw),)) = row else {
            return Ok(None);
        };
        let stored: Vec<StoredMedia> = serde_json::from_str(&raw)
            .map_err(|e| sqlx::Error::Protocol(format!("invalid media in DB row: {e}")))?;
        Ok(stored.into_iter().next())
    }

    /// Удалить сообщение по `id`. Используется как компенсация: если
    /// апстрим не ответил, реплика пользователя не должна оставаться в
    /// истории (иначе в контексте появятся два `user` подряд).
    pub async fn delete_message(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(r#"DELETE FROM messages WHERE id = $1"#)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Создать новый чат, закрепить за ним агента и записать системный
    /// промпт — одной транзакцией, чтобы не оставалось чатов без промпта.
    ///
    /// Возвращает выданный `chat_id`. Имя агента после этого меняться не может —
    /// все последующие сообщения чата обслуживает именно он.
    pub async fn create_chat(
        &self,
        user_id: i64,
        agent: &str,
        created_at: &str,
        system_prompt: &str,
    ) -> Result<i64, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row: (i64,) = sqlx::query_as(
            r#"
            INSERT INTO chats (user_id, agent, created_at)
            VALUES ($1, $2, $3)
            RETURNING chat_id
            "#,
        )
        .bind(user_id)
        .bind(agent)
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await?;
        let chat_id = row.0;
        sqlx::query(
            r#"
            INSERT INTO messages ("time", chat_id, user_id, role, message)
            VALUES ($1, $2, $3, $4, $5)
            "#,
        )
        .bind(created_at)
        .bind(chat_id)
        .bind(user_id)
        .bind(Roles::System.as_str())
        .bind(system_prompt)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(chat_id)
    }

    /// Имя агента, закреплённого за чатом. `None` — чата не существует
    /// или он принадлежит другому пользователю (наружу это не различается).
    pub async fn chat_agent_for_user(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> Result<Option<String>, sqlx::Error> {
        let row: Option<(String,)> =
            sqlx::query_as(r#"SELECT agent FROM chats WHERE chat_id = $1 AND user_id = $2"#)
                .bind(chat_id)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.0))
    }

    /// Удалить полностью неуспешный чат вместе со всеми его строками.
    /// Внешний ключ удаляет связанные сообщения в той же транзакции.
    pub async fn delete_chat(&self, chat_id: i64) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Зарезервировать ключ идемпотентности. `false` — ключ уже занят
    /// (другой запрос успел первым); вызывающий должен перечитать запись.
    pub async fn idempotency_begin(
        &self,
        user_id: i64,
        key: &str,
        operation: &str,
        request_hash: &str,
    ) -> Result<bool, sqlx::Error> {
        let inserted: Option<(i64,)> = sqlx::query_as(
            r#"
            INSERT INTO idempotency (user_id, key, operation, request_hash, response, created_at)
            VALUES ($1, $2, $3, $4, NULL, $5)
            ON CONFLICT (user_id, key) DO NOTHING
            RETURNING user_id
            "#,
        )
        .bind(user_id)
        .bind(key)
        .bind(operation)
        .bind(request_hash)
        .bind(now_iso())
        .fetch_optional(&self.pool)
        .await?;
        Ok(inserted.is_some())
    }

    /// Прочитать состояние операции по ключу. `response = None` означает,
    /// что операция ещё в работе (или упала и ещё не освободила ключ).
    pub async fn idempotency_get(
        &self,
        user_id: i64,
        key: &str,
    ) -> Result<Option<IdempotencyRecord>, sqlx::Error> {
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(
            r#"
            SELECT request_hash, operation, response
            FROM idempotency WHERE user_id = $1 AND key = $2
            "#,
        )
        .bind(user_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(
            row.map(|(request_hash, operation, response)| IdempotencyRecord {
                request_hash,
                operation,
                response,
            }),
        )
    }

    /// Не восстанавливаем содержимое удалённого чата при позднем завершении запроса.
    pub async fn cache_chat_response(
        &self,
        user: i64,
        chat: i64,
        key: &str,
        json: &str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(chat)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE idempotency SET response=$3 WHERE user_id=$1 AND key=$2 AND response IS NULL AND EXISTS (SELECT FROM chats WHERE user_id=$1 AND chat_id=$4)")
            .bind(user).bind(key).bind(json).bind(chat).execute(&mut *tx).await?;
        tx.commit().await
    }

    /// Сохранить готовый HTTP-ответ для повторной доставки.
    pub async fn idempotency_complete(
        &self,
        user_id: i64,
        key: &str,
        response_json: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            UPDATE idempotency SET response = $3
            WHERE user_id = $1 AND key = $2 AND response IS NULL
            "#,
        )
        .bind(user_id)
        .bind(key)
        .bind(response_json)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Освободить ключ после явной ошибки: клиент сможет повторить операцию.
    /// Успешно завершённые операции не удаляются — их ответ нужен для replay.
    pub async fn idempotency_release(&self, user_id: i64, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"DELETE FROM idempotency WHERE user_id = $1 AND key = $2 AND response IS NULL"#,
        )
        .bind(user_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Проверка живости БД для `/v1/health`.
    pub async fn ping(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }
}

/// Внутренняя строка результата `SELECT ... FROM messages`.
#[derive(sqlx::FromRow)]
struct MessageRow {
    time: String,
    chat_id: i64,
    user_id: i64,
    role: String,
    message: Option<String>,
    tool_calls: Option<String>,
    tool_call_id: Option<String>,
    media: Option<String>,
}

impl MessageRow {
    fn into_message(self) -> Result<JsonMessageContent, sqlx::Error> {
        let role = Roles::role_from_str(&self.role)
            .map_err(|e| sqlx::Error::Protocol(format!("invalid role in DB row: {e}")))?;
        let tool_calls = self
            .tool_calls
            .as_deref()
            .map(serde_json::from_str::<Vec<ToolCall>>)
            .transpose()
            .map_err(|e| sqlx::Error::Protocol(format!("invalid tool_calls in DB row: {e}")))?;
        let media = self
            .media
            .as_deref()
            .map(serde_json::from_str::<Vec<StoredMedia>>)
            .transpose()
            .map_err(|e| sqlx::Error::Protocol(format!("invalid media in DB row: {e}")))?
            .unwrap_or_default();
        Ok(JsonMessageContent {
            role,
            content: MessageContent {
                time: self.time,
                chat_id: self.chat_id,
                user_id: self.user_id,
                message: self.message.unwrap_or_default(),
                tool_calls,
                tool_call_id: self.tool_call_id,
                media,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Database, JsonMessageContent, MessageContent, Roles, request_hash};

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

    async fn legacy_schema_case(
        admin: &sqlx::PgPool,
        base_url: &str,
        schema: &str,
    ) -> Result<(), String> {
        // Схема старого релиза: без tool-полей, `message` — NOT NULL.
        // `schema` сгенерирован здесь из pid/времени, без пользовательского
        // ввода; AssertSqlSafe нужен только потому, что SQLx 0.9 не принимает
        // динамические строки по умолчанию.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"CREATE TABLE "{schema}".messages (
                id       BIGSERIAL PRIMARY KEY,
                "time"   TEXT   NOT NULL,
                chat_id  BIGINT NOT NULL,
                user_id  BIGINT NOT NULL,
                role     TEXT   NOT NULL,
                message  TEXT   NOT NULL
            )"#
        )))
        .execute(admin)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"INSERT INTO "{schema}".messages ("time", chat_id, user_id, role, message)
               VALUES ('2026-01-01T00:00:00.000Z', 1, 1, 'user', 'legacy')"#
        )))
        .execute(admin)
        .await
        .map_err(|e| e.to_string())?;

        // `open_db` должен привести схему к текущей, не удаляя старые строки.
        let mut url = reqwest::Url::parse(base_url).map_err(|e| e.to_string())?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        let db = Database::open_db(url.as_str())
            .await
            .map_err(|e| e.to_string())?;

        let columns: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT column_name, is_nullable
               FROM information_schema.columns
               WHERE table_schema = $1 AND table_name = 'messages'"#,
        )
        .bind(schema)
        .fetch_all(&db.pool)
        .await
        .map_err(|e| e.to_string())?;

        for name in ["media", "tool_calls", "tool_call_id", "turn_id", "state"] {
            assert!(
                columns.iter().any(|(column, _)| column == name),
                "missing migrated column `{name}`: {columns:?}"
            );
        }
        let message_nullable = columns
            .iter()
            .find(|(column, _)| column == "message")
            .map(|(_, nullable)| nullable == "YES");
        assert_eq!(message_nullable, Some(true), "message must be nullable");

        let (message, state): (Option<String>, String) =
            sqlx::query_as(r#"SELECT message, state FROM messages WHERE message = 'legacy'"#)
                .fetch_one(&db.pool)
                .await
                .map_err(|e| e.to_string())?;
        assert_eq!(message.as_deref(), Some("legacy"));
        assert_eq!(state, "completed");

        // Новый формат должен записываться: assistant-строка без текста.
        sqlx::query(
            r#"INSERT INTO messages ("time", chat_id, user_id, role, message, tool_calls)
               VALUES ('2026-01-01T00:00:01.000Z', 1, 1, 'assistant', NULL, '[]')"#,
        )
        .execute(&db.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn open_db_migrates_legacy_schema_without_data_loss() {
        let Some(url) = test_database_url() else {
            return;
        };
        let schema = format!(
            "obscape_migration_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let admin = sqlx::PgPool::connect(&url).await.expect("postgres");
        sqlx::query(sqlx::AssertSqlSafe(format!(r#"CREATE SCHEMA "{schema}""#)))
            .execute(&admin)
            .await
            .expect("create schema");

        let result = legacy_schema_case(&admin, &url, &schema).await;

        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        )))
        .execute(&admin)
        .await;
        result.unwrap();
    }

    /// Уникальный id для параллельных тестов на одной тестовой БД.
    fn unique_id() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64
    }

    #[tokio::test]
    async fn history_boundaries_and_database_constraints() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.unwrap();
        let chat = db.create_chat(42, "agent", "2026", "sys").await.unwrap();
        let msg = |role, user| {
            JsonMessageContent::new(
                role,
                MessageContent::new("2026".into(), chat, user, "text".into()),
            )
        };
        assert!(db.add_message(msg(Roles::User, 43)).await.is_err());
        assert!(db.add_message(msg(Roles::Tool, 42)).await.is_err());
        let turn = db.begin_turn(msg(Roles::User, 42)).await.unwrap();
        db.add_turn_message(msg(Roles::Assistant, 42), turn)
            .await
            .unwrap();
        db.complete_turn(turn).await.unwrap();
        assert_eq!(db.export_chat_recent(chat, 1, None).await.unwrap().len(), 1);
        assert_eq!(db.export_chat_recent(chat, 2, None).await.unwrap().len(), 3);
        assert!(db.delete_owned_chat(42, chat).await.unwrap());
        assert!(db.export_chat(chat).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "manual history benchmark on isolated temporary tables"]
    async fn history_plan() {
        let db = Database::open_db(&test_database_url().unwrap())
            .await
            .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::raw_sql("CREATE TEMP TABLE messages (LIKE public.messages) ON COMMIT DROP;
            INSERT INTO messages(id,time,chat_id,user_id,role,message,state)
            SELECT n,'2026',1,1,CASE WHEN n=1 THEN 'system' WHEN n%2=0 THEN 'user' ELSE 'assistant' END,repeat('x',100),'completed'
            FROM generate_series(1,100001) n;
            CREATE INDEX base_history ON messages(chat_id,id);
            CREATE INDEX base_turn ON messages(turn_id);
            ANALYZE messages;").execute(&mut *tx).await.unwrap();
        for indexed in [false, true] {
            if indexed {
                sqlx::raw_sql("CREATE INDEX system_history ON messages(chat_id,id) WHERE role='system';
                    CREATE INDEX completed_history ON messages(chat_id,id) WHERE role<>'system' AND state='completed';
                    ANALYZE messages;").execute(&mut *tx).await.unwrap();
            }
            let plan: Vec<String> = sqlx::query_scalar(concat!(
                "EXPLAIN (ANALYZE, BUFFERS) ",
                include_str!("../../db/history.sql")
            ))
            .bind(1_i64)
            .bind(50_i64)
            .bind(100002_i64)
            .bind(8388608_i64)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
            println!("indexed={indexed}\n{}", plan.join("\n"));
        }
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn history_order_uses_insertion_order_not_wall_clock() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.expect("postgres");
        let chat_id = db.create_chat(42, "primary", "2026", "sys").await.unwrap();
        // Время убывает: сортировка по `time` переставила бы реплики.
        let times = [
            "2026-01-01T00:00:05.000Z",
            "2026-01-01T00:00:04.000Z",
            "2026-01-01T00:00:03.000Z",
            "2026-01-01T00:00:02.000Z",
        ];
        for (i, time) in times.iter().enumerate() {
            let msg = JsonMessageContent::new(
                Roles::User,
                MessageContent::new(time.to_string(), chat_id, 42, format!("m{i}")),
            );
            db.add_message(msg).await.expect("insert message");
        }

        let all = db.export_chat(chat_id).await.expect("export chat");
        let texts: Vec<&str> = all.iter().map(|m| m.content.message.as_str()).collect();
        assert_eq!(texts, ["sys", "m0", "m1", "m2", "m3"], "{texts:?}");

        let recent = db
            .export_chat_recent(chat_id, 2, None)
            .await
            .expect("export recent");
        let texts: Vec<&str> = recent.iter().map(|m| m.content.message.as_str()).collect();
        // Последние по порядку вставки, но выведены в порядке вставки.
        assert_eq!(texts, ["sys", "m2", "m3"], "{texts:?}");
    }

    #[test]
    fn request_hash_is_stable_and_scoped() {
        let body = br#"{"message":"ping"}"#;
        let hash = request_hash("chat/new", 42, body);
        assert_eq!(hash, request_hash("chat/new", 42, body));
        assert_ne!(hash, request_hash("chat/message", 42, body));
        assert_ne!(hash, request_hash("chat/new", 43, body));
        assert_ne!(hash, request_hash("chat/new", 42, b"{}"));
        assert_eq!(hash.len(), 64);
    }

    #[tokio::test]
    async fn idempotency_reserve_replay_and_release() {
        let Some(url) = test_database_url() else {
            return;
        };
        let db = Database::open_db(&url).await.expect("postgres");
        let user = unique_id();
        let key = format!("key-{user}");
        let hash = request_hash("chat/new", user, br#"{"message":"ping"}"#);

        assert!(
            db.idempotency_begin(user, &key, "chat/new", &hash)
                .await
                .expect("reserve")
        );
        assert!(
            !db.idempotency_begin(user, &key, "chat/new", &hash)
                .await
                .expect("duplicate reserve")
        );
        let record = db
            .idempotency_get(user, &key)
            .await
            .expect("read")
            .expect("record exists");
        assert_eq!(record.operation, "chat/new");
        assert_eq!(record.request_hash, hash);
        assert!(record.response.is_none());

        let saved = r#"{"chat_id":1,"time":1,"message":"pong","tools":[]}"#;
        db.idempotency_complete(user, &key, saved)
            .await
            .expect("complete");
        let record = db
            .idempotency_get(user, &key)
            .await
            .expect("read")
            .expect("record exists");
        assert_eq!(record.response.as_deref(), Some(saved));

        // Завершённый ответ не удаляется при освобождении/ошибке.
        db.idempotency_release(user, &key).await.expect("release");
        assert!(
            db.idempotency_get(user, &key)
                .await
                .expect("read")
                .is_some()
        );

        // Незавершённая операция освобождается для повтора.
        let pending_key = format!("pending-{user}");
        db.idempotency_begin(user, &pending_key, "chat/message", &hash)
            .await
            .expect("reserve");
        db.idempotency_release(user, &pending_key)
            .await
            .expect("release");
        assert!(
            db.idempotency_get(user, &pending_key)
                .await
                .expect("read")
                .is_none()
        );
    }

    #[test]
    fn role_round_trip() {
        for role in [Roles::System, Roles::User, Roles::Assistant, Roles::Tool] {
            let back = Roles::role_from_str(role.as_str()).unwrap();
            assert_eq!(back.as_str(), role.as_str());
        }
    }

    #[test]
    fn unknown_role_is_rejected() {
        assert!(Roles::role_from_str("abcd123").is_err());
    }

    #[test]
    fn role_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&Roles::Assistant).unwrap(),
            "\"assistant\""
        );
    }
}
