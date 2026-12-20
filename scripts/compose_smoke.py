"""Run after docker compose build ob_core. Uses an isolated project and synthetic data."""

import concurrent.futures
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import urllib.request
import uuid

ROOT = Path(__file__).resolve().parents[1]


def smoke(work):
    project = "obscape-test-" + uuid.uuid4().hex[:12]
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("COMPOSE_", "OBSISTENT_", "OBSCAPE_", "POSTGRES_", "OB_PORT"))}
    shutil.copy(ROOT / "docker-compose.yml", work)
    shutil.copytree(ROOT / "db", work / "db")
    shutil.copy(ROOT / "scripts/mock_provider.py", work)
    config = (ROOT / "config.example.toml").read_text().replace(
        "https://api.openai.com/v1/chat/completions", "http://mock:8080/chat")
    (work / "config.toml").write_text(config)
    (work / "config.toml").chmod(0o644)
    (work / ".env").write_text("""POSTGRES_PASSWORD=bootstrap-only
OBSCAPE_APP_PASSWORD='literal%41/?#@+ &=:xyz'
OBSISTENT_API_TOKEN=test-bearer
OBSISTENT_AGENT_PRIMARY_API_KEY=test-model-key
OB_PORT=0
""")
    (work / "docker-compose.override.yml").write_text("""services:
  ob_core:
    environment:
      NO_PROXY: mock,localhost,127.0.0.1
      no_proxy: mock,localhost,127.0.0.1
  mock:
    image: python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e
    volumes:
      - "./mock_provider.py:/provider.py:ro"
    command: ["python", "/provider.py"]
""")

    def compose(*args, timeout=100):
        return subprocess.check_output(
            ["docker", "compose", "-p", project, *args], cwd=work, env=env,
            text=True, timeout=timeout).strip()

    def sql(statement):
        return compose("exec", "-T", "db", "psql", "-XAt", "-U", "postgres",
                       "-d", "obscape", "-c", statement)

    def await_log(service, text):
        for _ in range(40):
            if text in compose("logs", "--no-color", service):
                return
            time.sleep(0.25)
        raise TimeoutError(text)

    try:
        compose("up", "--no-build", "-d", "--wait", "--wait-timeout", "75")
        base = "http://" + compose("port", "ob_core", "11080")
        with urllib.request.urlopen(base + "/v1/health", timeout=5) as response:
            assert json.load(response)["db"] == "ok"
        assert sql("""SELECT rolsuper, rolcreatedb, rolcreaterole,
            has_schema_privilege(rolname,'public','CREATE'),
            has_table_privilege(rolname,'messages','TRUNCATE')
            FROM pg_roles WHERE rolname='obscape_app'""") == "f|f|f|f|f"
        assert "bootstrap-only" not in compose("exec", "-T", "ob_core", "env")

        def chat():
            request = urllib.request.Request(
                base + "/v1/chat/new", data=b'{"user_id":42,"message":"private-synthetic-prompt"}',
                headers={"Authorization": "Bearer test-bearer", "Content-Type": "application/json"})
            with urllib.request.urlopen(request, timeout=40) as response:
                assert response.headers["X-Request-Id"]
                return json.load(response)

        with concurrent.futures.ThreadPoolExecutor(2) as executor:
            reply = executor.submit(chat)
            await_log("mock", "generation started")
            stopping = executor.submit(compose, "stop", "ob_core", timeout=50)
            await_log("ob_core", "shutdown signal received")
            compose("exec", "-T", "mock", "touch", "/tmp/release")
            assert reply.result()["message"] == "answer-after-shutdown"
            stopping.result()
        assert sql("SELECT count(*) FROM messages WHERE state='pending'") == "0"
        assert sql("SELECT count(*) FROM messages WHERE role='assistant' AND state='completed' AND message='answer-after-shutdown'") == "1"
        logs = compose("logs", "--no-color", "ob_core")
        for field in ("queue_ms", "db_ms", "context_bytes", "llm_ms", "input_tokens", "output_tokens", "turn_id", "request_id"):
            assert field in logs, field
        for secret in ("private-synthetic-prompt", "answer-after-shutdown", "test-bearer", "test-model-key", "literal%41"):
            assert secret not in logs, secret
        print("Compose readiness, permissions, telemetry and graceful shutdown passed")
    except Exception:
        print(compose("logs", "--tail", "20", "migrate", "ob_core"))
        raise
    finally:
        compose("down", "--volumes", "--timeout", "5")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        smoke(Path(directory))
