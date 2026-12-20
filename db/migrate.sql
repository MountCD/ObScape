-- Run once per upgrade on a dedicated ObScape database.
\set ON_ERROR_STOP on
\getenv app_password OBSCAPE_APP_PASSWORD
BEGIN;
SET LOCAL search_path = public;
SELECT pg_advisory_xact_lock(190597790);

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'obscape_owner') THEN
        CREATE ROLE obscape_owner NOLOGIN;
    END IF;
    IF EXISTS (
        SELECT FROM pg_roles r
        WHERE rolname IN ('obscape_owner','obscape_app')
          AND (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls
               OR (rolname = 'obscape_owner' AND rolcanlogin)
               OR EXISTS (SELECT FROM pg_auth_members WHERE member = r.oid))
    ) THEN
        RAISE EXCEPTION 'Unsafe existing ObScape role privileges';
    END IF;
END $$;

-- Existing passwords are never reset by a restart.
SELECT format('CREATE ROLE obscape_app LOGIN PASSWORD %L', :'app_password')
WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'obscape_app')
\gexec
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO obscape_owner;
GRANT USAGE ON SCHEMA public TO obscape_app;
-- Upgrade tables previously owned by the bootstrap account.
ALTER TABLE IF EXISTS public.messages OWNER TO obscape_owner;
ALTER TABLE IF EXISTS public.chats OWNER TO obscape_owner;
ALTER TABLE IF EXISTS public.idempotency OWNER TO obscape_owner;

SET LOCAL ROLE obscape_owner;
\ir schema.sql
GRANT SELECT, INSERT, UPDATE, DELETE ON messages, idempotency TO obscape_app;
GRANT SELECT, INSERT, DELETE ON chats TO obscape_app;
GRANT USAGE ON SEQUENCE messages_id_seq, chats_chat_id_seq TO obscape_app;
COMMIT;
