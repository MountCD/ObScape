-- Called inside a transaction by both SQLx and the Compose migration job.
SELECT pg_advisory_xact_lock(190597790);

CREATE TABLE IF NOT EXISTS messages (
    id           BIGSERIAL PRIMARY KEY,
    "time"       TEXT     NOT NULL,
    chat_id      BIGINT   NOT NULL,
    user_id      BIGINT   NOT NULL,
    role         TEXT     NOT NULL,
    message      TEXT    ,
    tool_calls   TEXT    ,
    tool_call_id TEXT
);

CREATE TABLE IF NOT EXISTS chats (
    chat_id    BIGSERIAL PRIMARY KEY,
    user_id    BIGINT  NOT NULL,
    agent      TEXT    NOT NULL,
    created_at TEXT    NOT NULL
);

-- Match the lock order of chat creation and cascading deletion.
CREATE INDEX IF NOT EXISTS chats_user_idx ON chats(user_id, chat_id);

CREATE INDEX IF NOT EXISTS messages_chat_id_idx
    ON messages (chat_id, id);

CREATE INDEX IF NOT EXISTS messages_chat_time_idx
    ON messages (chat_id, "time");

ALTER TABLE messages ADD COLUMN IF NOT EXISTS media TEXT;

ALTER TABLE messages ADD COLUMN IF NOT EXISTS tool_calls TEXT;

ALTER TABLE messages ADD COLUMN IF NOT EXISTS tool_call_id TEXT;

ALTER TABLE messages ALTER COLUMN message DROP NOT NULL;

ALTER TABLE messages ADD COLUMN IF NOT EXISTS turn_id BIGINT;

ALTER TABLE messages ADD COLUMN IF NOT EXISTS state TEXT NOT NULL DEFAULT 'completed';

CREATE INDEX IF NOT EXISTS messages_turn_idx ON messages (turn_id);

CREATE INDEX IF NOT EXISTS messages_state_time_idx ON messages (state, "time");

CREATE TABLE IF NOT EXISTS idempotency (
    user_id      BIGINT  NOT NULL,
    key          TEXT    NOT NULL,
    operation    TEXT    NOT NULL,
    request_hash TEXT    NOT NULL,
    response     TEXT,
    created_at   TEXT    NOT NULL,
    PRIMARY KEY (user_id, key)
);

-- Legacy installations could contain messages without a chats table.
-- Recover only unambiguous ownership. An empty agent marks read-only history.
DO $$
DECLARE
    high_id bigint;
BEGIN
    IF NOT EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'messages'::regclass
                   AND conname = 'messages_owner_fk') THEN
        IF EXISTS (SELECT FROM messages m LEFT JOIN chats c USING (chat_id)
                   GROUP BY m.chat_id HAVING min(m.user_id) <> max(m.user_id)
                   OR bool_or(c.user_id <> m.user_id)) THEN
            RAISE EXCEPTION 'Conflicting message owners. Resolve ownership before migration';
        END IF;
        INSERT INTO chats(chat_id, user_id, agent, created_at)
            SELECT m.chat_id, min(m.user_id), '', min(m."time")
            FROM messages m LEFT JOIN chats c USING (chat_id)
            WHERE c.chat_id IS NULL GROUP BY m.chat_id;
        SELECT max(chat_id) INTO high_id FROM chats;
        IF high_id >= (SELECT last_value FROM chats_chat_id_seq) THEN
            EXECUTE format('ALTER SEQUENCE chats_chat_id_seq RESTART WITH %s', high_id + 1);
        END IF;
        ALTER TABLE chats ADD CONSTRAINT chats_owner_unique UNIQUE(chat_id, user_id);
        ALTER TABLE messages ADD CONSTRAINT messages_owner_fk
            FOREIGN KEY (chat_id, user_id) REFERENCES chats(chat_id, user_id) ON DELETE CASCADE;
        ALTER TABLE messages ADD CONSTRAINT messages_shape CHECK (
            state IN ('pending','completed','failed')
            AND role IN ('system','user','assistant','tool')
            AND (role = 'tool') = (tool_call_id IS NOT NULL)
            AND (tool_call_id IS NULL OR btrim(tool_call_id) <> '')
            AND (tool_calls IS NULL OR (role = 'assistant' AND jsonb_typeof(tool_calls::jsonb) = 'array'))
            AND (media IS NULL OR (role = 'user' AND jsonb_typeof(media::jsonb) = 'array'))
        );
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS messages_system_idx ON messages(chat_id, id) WHERE role = 'system';
CREATE INDEX IF NOT EXISTS messages_completed_idx ON messages(chat_id, id)
    WHERE role <> 'system' AND state = 'completed';
