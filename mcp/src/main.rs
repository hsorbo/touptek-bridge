use anyhow::{Context, Result};
use rmcp::ServiceExt;
use std::{net::SocketAddr, path::PathBuf};
use tokio_util::sync::CancellationToken;
use touptek_mcp::http::{self, HttpConfig, TOKEN_ENV};
use touptek_mcp::platform::{Native, Platform};
use touptek_mcp::server::{TouptekServer, Worker};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut capture_dir = None;
    let mut transport = "stdio".to_owned();
    let mut listen: SocketAddr = "127.0.0.1:8080".parse()?;
    let mut listen_set = false;
    let mut allowed_hosts = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--capture-dir" => {
                capture_dir = Some(PathBuf::from(
                    args.next().context("--capture-dir requires a path")?,
                ))
            }
            "--transport" => {
                transport = args.next().context("--transport requires stdio or http")?;
                anyhow::ensure!(
                    matches!(transport.as_str(), "stdio" | "http"),
                    "--transport must be stdio or http"
                );
            }
            "--listen" => {
                listen = args
                    .next()
                    .context("--listen requires IP:PORT")?
                    .parse()
                    .context("--listen requires a literal IP:PORT")?;
                listen_set = true;
            }
            "--allow-host" => allowed_hosts.push(
                args.next()
                    .context("--allow-host requires a hostname or IP, optionally :port")?,
            ),
            "--help" | "-h" => {
                eprintln!(
                    "touptek-mcp [--transport stdio|http] [--capture-dir PATH]\n\
                     HTTP: --listen IP:PORT (default 127.0.0.1:8080), --allow-host HOST[:PORT] (repeatable).\n\
                     Endpoint: /mcp (Streamable HTTP). Optional authentication: TOUPTEK_MCP_TOKEN (32+ random characters).\n\
                     Wildcard binding requires --allow-host for the actual LAN hostname/IP.\n\
                     Default transport: stdio. Backend: {}; no external executables.",
                    Native::NAME
                );
                return Ok(());
            }
            _ => anyhow::bail!("Unknown argument {arg}; use --help"),
        }
    }
    anyhow::ensure!(
        transport == "http" || (!listen_set && allowed_hosts.is_empty()),
        "--listen and --allow-host require --transport http"
    );
    let http_config = if transport == "http" {
        let token = match std::env::var(TOKEN_ENV) {
            Ok(token) => Some(token),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error).context("Cannot read TOUPTEK_MCP_TOKEN"),
        };
        let config = HttpConfig {
            listen,
            allowed_hosts,
            token,
        };
        config.validate()?;
        Some(config)
    } else {
        None
    };
    let (worker, thread) = Worker::start(capture_dir)?;
    let result = async {
        if let Some(config) = http_config {
            let cancel = CancellationToken::new();
            let server = http::serve(worker.clone(), config, cancel.clone());
            tokio::pin!(server);
            tokio::select! {
                result = &mut server => result?,
                result = tokio::signal::ctrl_c() => {
                    result?;
                    cancel.cancel();
                    server.await?;
                }
            }
            return Ok(());
        }
        eprintln!("touptek-mcp: {}; stdio transport", Native::NAME);
        let service = TouptekServer::new(worker.clone())
            .serve(rmcp::transport::stdio())
            .await?;
        let cancellation = service.cancellation_token();
        tokio::select! {
            result=service.waiting()=>{result?;}
            result=tokio::signal::ctrl_c()=>{result?;cancellation.cancel();}
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    worker.shutdown().await;
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("Hardware worker panicked during shutdown"))?;
    result
}
