//! Streamable HTTP transport. All clients share the existing hardware worker.
use crate::server::{TouptekServer, Worker};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::{net::SocketAddr, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub const TOKEN_ENV: &str = "TOUPTEK_MCP_TOKEN";

// Do not derive Debug: the token must never enter diagnostics.
pub struct HttpConfig {
    pub listen: SocketAddr,
    pub allowed_hosts: Vec<String>,
    pub token: Option<String>,
}

impl HttpConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(token) = &self.token {
            ensure!(
                (32..=512).contains(&token.len())
                    && token
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte)),
                "{TOKEN_ENV} must contain 32..512 bearer-token characters; use a cryptographically random secret"
            );
        }
        ensure!(
            !self.listen.ip().is_unspecified() || !self.allowed_hosts.is_empty(),
            "Wildcard binding requires --allow-host with the actual LAN hostname/IP clients will use (not 0.0.0.0)"
        );
        for host in &self.allowed_hosts {
            let authority = host
                .parse::<Authority>()
                .context("Invalid --allow-host; use hostname or IP, optionally :port")?;
            ensure!(
                !host.contains(['*', '@', '/', '?', '#']) && !authority.host().is_empty(),
                "--allow-host must name an explicit hostname/IP, not a wildcard or URL"
            );
            ensure!(
                authority.port().is_none() || authority.port_u16().is_some(),
                "--allow-host has an invalid port"
            );
            ensure!(
                !authority
                    .host()
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_unspecified()),
                "--allow-host must use the actual reachable hostname/IP, not an unspecified address"
            );
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Security {
    token: Option<Arc<[u8]>>,
}

async fn authorize(State(security): State<Security>, request: Request, next: Next) -> Response {
    if let Some(expected) = &security.token {
        let mut headers = request.headers().get_all(header::AUTHORIZATION).iter();
        let authorized = headers.next().is_some_and(|actual| {
            let bytes = actual.as_bytes();
            bytes.len() >= 7
                && bytes[..7].eq_ignore_ascii_case(b"Bearer ")
                && bool::from(bytes[7..].ct_eq(expected.as_ref()))
        }) && headers.next().is_none();
        if !authorized {
            return (
                StatusCode::UNAUTHORIZED,
                [
                    (header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                "Bearer authentication required",
            )
                .into_response();
        }
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Public for transport integration tests; bind and validate before constructing.
pub fn router(
    worker: Worker,
    config: HttpConfig,
    bound: SocketAddr,
    cancel: CancellationToken,
) -> Result<Router> {
    config.validate()?;
    ensure!(
        bound.ip() == config.listen.ip(),
        "HTTP listener does not match validated bind address"
    );
    let mut hosts = config.allowed_hosts;
    // Never trust arbitrary Host headers. Specific bind addresses are usable
    // automatically; wildcard binds require explicit reachable hostnames/IPs.
    if !bound.ip().is_unspecified() {
        hosts.push(bound.to_string());
    }
    if bound.ip().is_loopback() {
        hosts.push(format!("localhost:{}", bound.port()));
    }
    ensure!(
        !hosts.is_empty(),
        "An explicit HTTP Host allowlist is required"
    );
    let http_config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(hosts)
        .enforce_origin_validation() // Native clients omit Origin; all browser origins are refused.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(1024 * 1024)
        .with_cancellation_token(cancel);
    let service: StreamableHttpService<TouptekServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(TouptekServer::new(worker.clone())),
            Default::default(),
            http_config,
        );
    let security = Security {
        token: config.token.map(|token| Arc::from(token.into_bytes())),
    };
    Ok(Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(security, authorize)))
}

pub async fn serve(worker: Worker, config: HttpConfig, cancel: CancellationToken) -> Result<()> {
    config.validate()?;
    let listener = TcpListener::bind(config.listen)
        .await
        .context("Bind HTTP listener")?;
    let bound = listener.local_addr()?;
    let authenticated = config.token.is_some();
    let app = router(worker, config, bound, cancel.child_token())?;
    eprintln!(
        "touptek-mcp: Streamable HTTP on {bound}, endpoint /mcp; bearer authentication {}",
        if authenticated { "enabled" } else { "disabled" }
    );
    if authenticated {
        eprintln!(
            "touptek-mcp: plain HTTP does not encrypt tokens or camera images; use only on a trusted LAN, or put HTTPS/VPN in front"
        );
    } else {
        eprintln!(
            "touptek-mcp: WARNING: no authentication; anyone who can reach this listener using an allowed Host can control the microscope. Use a trusted LAN/firewall or set TOUPTEK_MCP_TOKEN."
        );
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(cancel.cancelled_owned())
        .await
        .context("Serve Streamable HTTP")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(address: &str, token: Option<&str>, hosts: &[&str]) -> HttpConfig {
        HttpConfig {
            listen: address.parse().unwrap(),
            token: token.map(str::to_owned),
            allowed_hosts: hosts.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
    #[test]
    fn token_is_optional_and_wildcard_requires_actual_hosts() {
        assert!(config("127.0.0.1:8080", None, &[]).validate().is_ok());
        assert!(config("192.168.1.50:8080", None, &[]).validate().is_ok());
        assert!(
            config("[::]:8080", None, &["microscope.local"])
                .validate()
                .is_ok()
        );
        assert!(
            config(
                "0.0.0.0:8080",
                Some("12345678901234567890123456789012"),
                &[]
            )
            .validate()
            .is_err()
        );
        assert!(
            config(
                "0.0.0.0:8080",
                Some("12345678901234567890123456789012"),
                &["microscope.local"]
            )
            .validate()
            .is_ok()
        );
        assert!(
            config("192.168.1.50:8080", Some("short"), &[])
                .validate()
                .is_err()
        );
        assert!(
            config(
                "127.0.0.1:8080",
                Some("12345678901234567890123456789012"),
                &["*"]
            )
            .validate()
            .is_err()
        );
    }
}
