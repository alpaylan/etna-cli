pub mod error;
pub mod handlers;
pub mod routes;
pub mod state;

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::Request,
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::manager::Manager;
use crate::service::job::JobManager;

pub use error::ServerError;
pub use state::AppState;

/// Server configuration
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3000,
        }
    }
}

/// Start the etna HTTP server
pub async fn run_server(config: ServerConfig) -> anyhow::Result<()> {
    // Initialize the manager
    let manager = Manager::load()?;

    // Create the job manager
    let job_manager = JobManager::new();

    // Create the application state
    let state = AppState::new(manager, job_manager);

    // Parse the address
    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;

    let app = build_app(routes::api_routes().with_state(state), addr.ip());

    tracing::info!("Starting etna server on http://{}", addr);

    // Start the server
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

/// Wrap the API router with CORS, Host checking and request tracing.
///
/// The API can create, overwrite and delete directories and run workload
/// commands, so it must not be reachable from arbitrary web pages the user
/// happens to visit:
/// - CORS only admits loopback origins (the webview dev server) and VS Code
///   webviews. The extension itself calls from Node and needs no CORS.
/// - When bound to a loopback address, requests whose `Host` is not a
///   loopback name are refused, which defeats DNS rebinding.
pub fn build_app(api: Router, bind_ip: IpAddr) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            origin.to_str().map(is_allowed_origin).unwrap_or(false)
        }))
        .allow_methods(Any)
        .allow_headers(Any);

    let mut app = api.layer(cors);
    if bind_ip.is_loopback() {
        app = app.layer(middleware::from_fn(require_loopback_host));
    }
    app.layer(TraceLayer::new_for_http())
}

fn is_allowed_origin(origin: &str) -> bool {
    if origin.starts_with("vscode-webview://") {
        return true;
    }
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    is_loopback_host(rest)
}

/// `host[:port]` (or `[v6]:port`) names a loopback address.
fn is_loopback_host(host_port: &str) -> bool {
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, rest)) if rest.is_empty() || rest.starts_with(':') => h,
            _ => return false,
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
            Some(_) => return false,
            None => host_port,
        }
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

async fn require_loopback_host(req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(is_loopback_host);
    if !ok {
        return (
            StatusCode::FORBIDDEN,
            "etna-server only accepts requests addressed to localhost",
        )
            .into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        for ok in [
            "http://localhost:5173",
            "http://127.0.0.1:3000",
            "http://[::1]:8080",
            "http://localhost",
            "vscode-webview://abc123",
        ] {
            assert!(is_allowed_origin(ok), "rejected {ok}");
        }
        for bad in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example:80",
            "http://evil.example:3000",
            "null",
            "file://",
        ] {
            assert!(!is_allowed_origin(bad), "accepted {bad}");
        }
    }

    #[test]
    fn hosts() {
        for ok in [
            "localhost:3000",
            "127.0.0.1:3000",
            "[::1]:3000",
            "LOCALHOST",
        ] {
            assert!(is_loopback_host(ok), "rejected {ok}");
        }
        for bad in [
            "evil.example:3000",
            "10.0.0.1:3000",
            "localhost:abc",
            "[::1]x",
        ] {
            assert!(!is_loopback_host(bad), "accepted {bad}");
        }
    }
}
