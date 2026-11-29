//! HTTP serve: REST `/search`, `/healthz`, and MCP `/mcp` on one listener.

use std::net::TcpListener;
use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use super::auth::bearer_auth;
use super::bind::{bind_listener, merge_allowed_hosts, parse_http_addr};
use super::config::ServeHttpConfig;
use super::reload::IndexHolder;
use super::rest::{get_healthz, post_search, RestState};
use crate::env_paths::index_root;
use crate::mcp::CbetaMcp;

/// Run HTTP server with explicit [`ServeHttpConfig`] until ctrl_c / SIGTERM (or `test_cancel`).
pub(crate) fn run_http_with_config(
    cfg: ServeHttpConfig,
    test_cancel: Option<CancellationToken>,
) -> i32 {
    init_stderr_tracing();

    let addr = match parse_http_addr(&cfg.addr) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };

    let std_listener = match bind_listener(addr) {
        Ok(l) => l,
        Err(code) => return code,
    };
    if let Err(e) = std_listener.set_nonblocking(true) {
        eprintln!("set_nonblocking: {e}");
        return 2;
    }

    let local = match std_listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("local_addr: {e}");
            return 2;
        }
    };

    let holder = IndexHolder::from_root(index_root().ok());
    let allowed_hosts = merge_allowed_hosts(local, &cfg.extra_allowed_hosts);

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("failed to start tokio runtime: {e}");
            return 2;
        }
    };

    let wire_os_signal = test_cancel.is_none();
    let cancel = test_cancel.unwrap_or_default();
    match rt.block_on(async move {
        if wire_os_signal {
            let signal_cancel = cancel.clone();
            tokio::spawn(async move {
                wait_for_shutdown_signal().await;
                signal_cancel.cancel();
            });
        }
        serve_http(std_listener, holder, allowed_hosts, cfg, cancel).await
    }) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("http serve error: {e}");
            2
        }
    }
}

fn init_stderr_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();
}

/// Serve until `cancel` is cancelled (production wires ctrl_c / SIGTERM).
async fn serve_http(
    std_listener: TcpListener,
    holder: IndexHolder,
    allowed_hosts: Option<Vec<String>>,
    cfg: ServeHttpConfig,
    cancel: CancellationToken,
) -> Result<(), String> {
    let listener = tokio::net::TcpListener::from_std(std_listener)
        .map_err(|e| format!("tokio listener: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    // Announce only after the tokio listener owns the socket (tests connect on this line).
    eprintln!("listening on {local}");

    let semaphore = Arc::new(Semaphore::new(cfg.max_concurrency));
    let mcp_holder = holder.clone();
    let mcp_sem = semaphore.clone();
    let base_config = match allowed_hosts {
        Some(hosts) => StreamableHttpServerConfig::default().with_allowed_hosts(hosts),
        None => StreamableHttpServerConfig::default().disable_allowed_hosts(),
    }
    .with_cancellation_token(cancel.clone());

    let rest_state = RestState {
        holder,
        semaphore: Some(semaphore),
        max_concurrency: cfg.max_concurrency,
    };

    let mut protected = Router::new()
        .route("/search", post(post_search))
        .with_state(rest_state.clone());

    if cfg.stateless {
        let mcp_cfg = base_config
            .with_legacy_session_mode(false)
            .with_json_response(true);
        let mcp_service = StreamableHttpService::new(
            move || {
                Ok(CbetaMcp::with_holder(
                    mcp_holder.clone(),
                    Some(mcp_sem.clone()),
                ))
            },
            Arc::new(NeverSessionManager::default()),
            mcp_cfg,
        );
        protected = protected.nest_service("/mcp", mcp_service);
    } else {
        let mut session_mgr = LocalSessionManager::default();
        session_mgr.session_config.keep_alive = cfg.session_ttl;
        let mcp_service = StreamableHttpService::new(
            move || {
                Ok(CbetaMcp::with_holder(
                    mcp_holder.clone(),
                    Some(mcp_sem.clone()),
                ))
            },
            Arc::new(session_mgr),
            base_config,
        );
        protected = protected.nest_service("/mcp", mcp_service);
    }

    if let Some(tok) = cfg.auth_token {
        protected = protected.layer(axum::middleware::from_fn_with_state(
            Some(Arc::new(tok)),
            bearer_auth,
        ));
    }

    let app = protected
        .route("/healthz", get(get_healthz))
        .with_state(rest_state);

    let shutdown = cancel.clone();
    let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown.cancelled().await;
    });

    serve.await.map_err(|e| format!("axum serve: {e}"))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("SIGTERM listener unavailable: {e}");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::cmd_serve::bind::allowed_hosts_for;
    use crate::env_paths::env_lock;
    use cbeta_core::{Action, Command, Filters, Format};
    use cbeta_search::OpenIndex;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    fn mini_corpus() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-http-ut-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn http_post(addr: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /search HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let body = text
            .split("\r\n\r\n")
            .nth(1)
            .unwrap_or("")
            .trim()
            .to_string();
        (status, body)
    }

    #[test]
    fn run_http_rejects_bare_port() {
        assert_eq!(
            run_http_with_config(ServeHttpConfig::from_addr("1873"), None),
            2
        );
    }

    #[test]
    fn run_http_with_cancel_covers_bind_path() {
        let _g = env_lock();
        let empty = temp_dir("run-http");
        std::env::set_var("CBETA_INDEX", &empty);

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let handle = std::thread::spawn(move || {
            run_http_with_config(ServeHttpConfig::from_addr("127.0.0.1:0"), Some(cancel_bg))
        });

        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();
        let code = handle.join().expect("join");
        assert_eq!(code, 0);

        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn serve_http_post_search_paths_with_cancel() {
        let _g = env_lock();
        let empty = temp_dir("empty");
        std::env::set_var("CBETA_INDEX", &empty);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let local = listener.local_addr().unwrap();
        let addr = format!("127.0.0.1:{}", local.port());
        let hosts = allowed_hosts_for(local);
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(serve_http(
                listener,
                IndexHolder::fixed(None),
                Some(hosts),
                ServeHttpConfig::from_addr("127.0.0.1:0"),
                cancel_bg,
            ))
            .unwrap();
        });

        for _ in 0..50 {
            if TcpStream::connect(&addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let (st, body) = http_post(&addr, r#"{"q":"真性有为空"}"#);
        assert_eq!(st, 503, "{body}");
        assert!(body.contains("no index"));

        let (st, body) = http_post(&addr, "not-json");
        assert_eq!(st, 400, "{body}");

        cancel.cancel();
        handle.join().unwrap();
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn serve_http_search_hit_with_mini_index() {
        let _g = env_lock();
        let corpus = mini_corpus();
        let index = temp_dir("idx");
        std::env::set_var("CBETA_CORPUS", &corpus);
        std::env::set_var("CBETA_INDEX", &index);
        let build = Command {
            action: Action::Build,
            q: Some("ci-minimal".into()),
            filters: Filters::default(),
            format: Format::Plain,
            explain: false,
            parsed_query: None,
            context: None,
            copy: false,
        };
        assert_eq!(crate::cmd_build::run(&build, false), 0);

        let open = OpenIndex::open(&index).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let local = listener.local_addr().unwrap();
        let addr = format!("127.0.0.1:{}", local.port());
        let hosts = allowed_hosts_for(local);
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(serve_http(
                listener,
                IndexHolder::fixed(Some(Arc::new(open))),
                Some(hosts),
                ServeHttpConfig::from_addr("127.0.0.1:0"),
                cancel_bg,
            ))
            .unwrap();
        });

        for _ in 0..50 {
            if TcpStream::connect(&addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let (st, body) = http_post(&addr, r#"{"q":"真性有为空"}"#);
        assert_eq!(st, 200, "{body}");
        assert!(body.contains("hits"));
        assert!(body.contains("T30n1578_p0268b21") || body.contains("line_id"));

        let (st, body) = http_post(&addr, r#"{"q":""}"#);
        assert!(st == 400 || st == 500, "{st} {body}");

        // Exercise stateful StreamableHttpService factory closure on /mcp in-process.
        let mut mcp_stream = TcpStream::connect(&addr).unwrap();
        mcp_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mcp_init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"unit","version":"0"},"capabilities":{}}}"#;
        let mcp_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mcp_init}",
            mcp_init.len()
        );
        mcp_stream.write_all(mcp_req.as_bytes()).unwrap();
        let mut mcp_buf = [0u8; 4096];
        let n = mcp_stream.read(&mut mcp_buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&mcp_buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "stateful /mcp init: {head}"
        );
        drop(mcp_stream);

        cancel.cancel();
        handle.join().unwrap();
        std::env::remove_var("CBETA_CORPUS");
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&index);
    }

    #[test]
    fn serve_http_stateless_auth_and_wildcard_host_mode() {
        let _g = env_lock();
        let corpus = mini_corpus();
        let index = temp_dir("stateless");
        std::env::set_var("CBETA_CORPUS", &corpus);
        std::env::set_var("CBETA_INDEX", &index);
        let build = Command {
            action: Action::Build,
            q: Some("ci-minimal".into()),
            filters: Filters::default(),
            format: Format::Plain,
            explain: false,
            parsed_query: None,
            context: None,
            copy: false,
        };
        assert_eq!(crate::cmd_build::run(&build, false), 0);

        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        drop(listener);
        let bind_addr = format!("127.0.0.1:{}", local.port());
        let cfg = ServeHttpConfig {
            addr: bind_addr.clone(),
            stateless: true,
            session_ttl: Some(Duration::from_secs(60)),
            extra_allowed_hosts: vec!["*".into()],
            auth_token: Some("unit-tok".into()),
            max_concurrency: 4,
        };
        let handle = std::thread::spawn(move || {
            let _ = run_http_with_config(cfg, Some(cancel_bg));
        });

        for _ in 0..80 {
            if TcpStream::connect(&bind_addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let (st_unauth, _) = http_post(&bind_addr, r#"{"q":"真性有为空"}"#);
        assert_eq!(st_unauth, 401);

        let mut stream = TcpStream::connect(&bind_addr).unwrap();
        let payload = r#"{"q":"真性有为空"}"#;
        let req = format!(
            "POST /search HTTP/1.1\r\nHost: any.host\r\nAuthorization: Bearer unit-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 200"));
        assert!(raw.contains("T30n1578_p0268b21"));

        // Exercise stateless StreamableHttpService factory closure on /mcp in-process.
        let mut mcp_stream = TcpStream::connect(&bind_addr).unwrap();
        mcp_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mcp_call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"cbeta_index_info","arguments":{}}}"#;
        let mcp_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: any.host\r\nAuthorization: Bearer unit-tok\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mcp_call}",
            mcp_call.len()
        );
        mcp_stream.write_all(mcp_req.as_bytes()).unwrap();
        let mut mcp_raw = String::new();
        let _ = mcp_stream.read_to_string(&mut mcp_raw);
        assert!(
            mcp_raw.starts_with("HTTP/1.1 200"),
            "stateless /mcp tools/call: {mcp_raw}"
        );
        assert!(mcp_raw.contains("2026R2"), "{mcp_raw}");

        cancel.cancel();
        handle.join().unwrap();
        std::env::remove_var("CBETA_CORPUS");
        std::env::remove_var("CBETA_INDEX");
        let _ = std::fs::remove_dir_all(&index);
    }
}
