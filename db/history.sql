SELECT "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
FROM (
    SELECT id, "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
    FROM messages
    WHERE chat_id = $1 AND role = 'system'
    UNION ALL
    SELECT id, "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
    FROM messages WHERE chat_id = $1 AND turn_id = $3 AND role <> 'system'
    UNION ALL
    SELECT id, "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
    FROM (
        SELECT sized.*, bool_or(role = 'user' AND (turn_id IS NULL OR turn_id = id))
            OVER (ORDER BY id ASC) AS started
        FROM (
            SELECT recent.*,
                sum(coalesce(octet_length(message),0)::bigint
                + coalesce(octet_length(media),0) + coalesce(octet_length(tool_calls),0))
                OVER (ORDER BY id DESC) AS bytes
            FROM (
                SELECT id, turn_id, "time", chat_id, user_id, role, message, tool_calls, tool_call_id, media
                FROM messages
                WHERE chat_id = $1 AND role <> 'system' AND state = 'completed'
                    AND ($3 IS NULL OR turn_id IS DISTINCT FROM $3)
                ORDER BY id DESC
                LIMIT greatest(0, $2::bigint - (SELECT count(*) FROM messages
                    WHERE chat_id = $1 AND turn_id = $3))
            ) AS recent
        ) AS sized WHERE bytes <= $4
    ) AS bounded WHERE started
) AS selected
ORDER BY id ASC
