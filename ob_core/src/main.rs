use ob_common::{
    config, database,
    mcp::{McpManager, McpManifest},
    tools::registry::ToolRegistry,
};
use ob_lib::{Assistant, ObScapeError};
pub mod control;
pub mod server;

#[tokio::main]
async fn main() {
    // `.env` из текущей директории или ближайшего родительского каталога.
    // Отсутствие файла допустимо; ошибка доступа/разбора должна остановить
    // запуск, иначе часть секретов молча не применится.
    if let Err(e) = config::load_dotenv() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }

    // 0. Разбираем аргументы и ENV один раз.
    let overrides = match config::parse_cli() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    // `--help` / `--init` обрабатываем до того, как трогаем конфиг:
    // справка не должна ничего создавать на диске.
    if overrides.help() {
        config::print_help();
        return;
    }
    if overrides.init() {
        if let Err(e) = config::init_config(&overrides) {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
        return;
    }

    // Авто-инициализация, если конфиг не найден.
    let path = match config::resolve_config_path(&overrides) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let conf_path = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    if !path.exists() {
        if config::is_containerized() {
            eprintln!(
                "Config file not found at {}. Mount a valid config.toml into the container.",
                path.display()
            );
            std::process::exit(2);
        }
        eprintln!("Config file is not found. Creating new...");
        match config::init_config(&overrides) {
            Ok(()) => eprintln!("Config template created. Edit it and start again."),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(2);
            }
        }
    }

    // 1. Проверяем итоговый конфиг на ошибки.
    let cfg = match config::dispatch_cli(&overrides) {
        Ok(c) => c,
        Err(code) => std::process::exit(code),
    };
    if overrides.print_config() {
        config::print_config(&cfg);
        return;
    }

    // Логи в stderr всегда: ошибки и 5xx — на info, в verbose — каждый
    // запрос (tower_http=debug). RUST_LOG переопределяет фильтр целиком.
    let default_filter = if cfg.verbose {
        "info,ob_core::server=debug"
    } else {
        "info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_filter.into()),
        )
        .with_writer(std::io::stderr)
        .init();

    // Не даём случайно поднять открытый API на внешнем интерфейсе: без
    // токена это допускается только на loopback или по явному флагу.
    let bind_addr = config::effective_bind(&cfg);
    if let Err(e) = config::check_bind_security(&cfg, overrides.allow_insecure_bind()) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    if !config::is_loopback_bind(&bind_addr) && cfg.user_tokens.is_none() {
        if cfg.api_token.is_some() {
            tracing::warn!(
                "server listens on non-loopback {bind_addr}; the shared bearer token does not \
                 isolate users: user_id is trusted from the request body, so put this API \
                 behind a trusted backend"
            );
        } else {
            tracing::warn!(
                "server listens on {bind_addr} without {} because --allow-insecure-bind was \
                 used: /v1/chat/* is open to anyone who can reach it",
                config::ENV_API_TOKEN
            );
        }
    }

    // MCP-серверы запускаются до HTTP: конфиг с нерабочим сервером
    // считается ошибкой запуска, а не «тихо работаем без инструментов».
    let mcp_path = cfg.mcp_path(conf_path);
    let manifest = match McpManifest::load(&mcp_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("failed to load MCP file: {e}");
            std::process::exit(2);
        }
    };
    let mut registry = ToolRegistry::new();
    let mcp_manager = match McpManager::connect(&manifest, &mut registry, cfg.verbose).await {
        Ok(m) => m,
        Err(e) => {
            eprintln!("failed to start MCP servers: {e}");
            std::process::exit(4);
        }
    };
    ob_common::vlog!(
        &cfg,
        "MCP: {} servers, {} tools registered",
        manifest.servers.len(),
        registry.list().len()
    );

    // 2. Открываем БД (создаём таблицу при первом запуске).
    ob_common::vlog!(
        &cfg,
        "connecting to database: {}",
        config::mask_db_password(&cfg.database_url)
    );
    let connection = if std::env::var("OBSCAPE_EXTERNAL_MIGRATIONS").as_deref() == Ok("1") {
        database::Database::connect_runtime(&cfg.database_url).await
    } else {
        database::Database::open_db(&cfg.database_url).await
    };
    let db = match connection {
        Ok(d) => d,
        Err(e) => {
            eprintln!("failed to connect to Postgres: {e}");
            std::process::exit(3);
        }
    };

    // Ходы, прерванные прошлым процессом (или отменённые клиентом), не должны
    // оставаться pending навсегда. Запас поверх бюджета запроса защищает ещё
    // живой ход в другом экземпляре сервера.
    let stale_budget = config::request_timeout(&cfg) + config::STALE_TURN_MARGIN;
    match db.fail_stale_turns(stale_budget).await {
        Ok(0) => {}
        Ok(n) => ob_common::vlog!(&cfg, "marked {n} stale turns as failed"),
        Err(e) => ob_common::vlog!(&cfg, "failed to reap stale turns: {e}"),
    }

    // 3-4. Запускаем ядро на порту и слушаем запросы.

    // Путь к Unix-сокету управления: явный `control_socket` из конфига
    // или `<каталог конфига>/control.sock` по умолчанию.
    let control_path = cfg
        .control_socket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| conf_path.join("control.sock"));

    let state = match server::AppState::with_tools(db, cfg, registry) {
        Ok(state) => state,
        Err(e) => {
            eprintln!("assistant startup failed: {e}");
            mcp_manager.shutdown().await;
            std::process::exit(5);
        }
    };
    let control_state = control::ControlState {
        assistant: state.assistant.clone(),
        overrides: overrides.clone(),
        config_path: path,
        socket_path: control_path.clone(),
        http_bind: bind_addr.clone(),
        allow_insecure_bind: overrides.allow_insecure_bind(),
    };
    // Сокет биндим до старта HTTP: ошибку вида «занято» нужно увидеть сразу.
    let control_listener = match control::bind(&control_state) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "failed to bind control socket {}: {e}",
                control_path.display()
            );
            mcp_manager.shutdown().await;
            std::process::exit(6);
        }
    };
    tokio::spawn(control::serve(control_listener, control_state));

    println!("obscape: listening on http://{bind_addr}");
    println!("  POST /v1/chat/new      - new chat with the first message");
    println!("  POST /v1/chat/message  - message in an existing chat");
    println!("  GET  /v1/health        - health check");
    println!(
        "  control socket         - get / reload / set ({})",
        control_path.display()
    );

    let app = server::router(state);
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {bind_addr}: {e}");
            mcp_manager.shutdown().await;
            std::process::exit(4);
        }
    };

    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    // Дочерние MCP-серверы не должны остаться после остановки ядра.
    mcp_manager.shutdown().await;

    // Убираем за собой сокет, чтобы следующий запуск не спотыкался
    // о файл от остановленного процесса.
    let _ = std::fs::remove_file(&control_path);

    if let Err(e) = server_result {
        eprintln!("server exited with an error: {e}");
        std::process::exit(5);
    }
}

/// Ждёт SIGINT (Ctrl+C) или SIGTERM (docker stop) для мягкой остановки.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install SIGINT handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    eprintln!("shutdown signal received, draining connections...");
}
