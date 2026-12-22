//! Authenticated HTTP CLI for the `ecomrust` commerce kernel.

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Command-line interface for `ecomrust`.
#[derive(Debug, Parser)]
#[command(
    name = "ecomrust",
    version,
    about = "Authenticated CLI for the ecomrust commerce kernel"
)]
pub struct Cli {
    /// Kernel API host:port (for example `127.0.0.1:8080`).
    #[arg(long, env = "ECOMRUST_API_ADDR", default_value = "127.0.0.1:8080")]
    pub addr: String,

    /// Optional session cookie value (`ecomrust_session=...`).
    #[arg(long, env = "ECOMRUST_SESSION_COOKIE")]
    pub cookie: Option<String>,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Check kernel liveness (`/health/live`).
    Health,
    /// Fetch OpenAPI 3.1.0 specification (`/v1/openapi.json`).
    Openapi,
    /// Authenticate with email and password (`/v1/auth/login`).
    Login {
        /// Operator email address.
        #[arg(long)]
        email: String,
        /// Operator password.
        #[arg(long)]
        password: String,
    },
    /// List catalog products (`/v1/products`).
    Products,
    /// List orders (`/v1/orders`).
    Orders,
    /// List installed plugins (`/v1/plugins`).
    Plugins,
}

/// HTTP response returned by [`send_request`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Optional `Set-Cookie` header value.
    pub set_cookie: Option<String>,
    /// Response body text.
    pub body: String,
}

/// Executes a parsed [`Cli`] command and returns the formatted response body.
pub async fn run(cli: Cli) -> Result<String> {
    match cli.command {
        Commands::Health => {
            let res = send_request(&cli.addr, "GET", "/health/live", None, None).await?;
            ensure_ok(&res)?;
            Ok(res.body)
        }
        Commands::Openapi => {
            let res = send_request(&cli.addr, "GET", "/v1/openapi.json", None, None).await?;
            ensure_ok(&res)?;
            Ok(res.body)
        }
        Commands::Login { email, password } => {
            let payload = json!({ "email": email, "password": password }).to_string();
            let res =
                send_request(&cli.addr, "POST", "/v1/auth/login", None, Some(&payload)).await?;
            ensure_ok(&res)?;
            let mut out = res.body;
            if let Some(cookie) = res.set_cookie {
                out.push('\n');
                out.push_str("set-cookie: ");
                out.push_str(&cookie);
            }
            Ok(out)
        }
        Commands::Products => {
            let res = send_request(
                &cli.addr,
                "GET",
                "/v1/products",
                cli.cookie.as_deref(),
                None,
            )
            .await?;
            ensure_ok(&res)?;
            Ok(res.body)
        }
        Commands::Orders => {
            let res =
                send_request(&cli.addr, "GET", "/v1/orders", cli.cookie.as_deref(), None).await?;
            ensure_ok(&res)?;
            Ok(res.body)
        }
        Commands::Plugins => {
            let res =
                send_request(&cli.addr, "GET", "/v1/plugins", cli.cookie.as_deref(), None).await?;
            ensure_ok(&res)?;
            Ok(res.body)
        }
    }
}

fn ensure_ok(res: &HttpResponse) -> Result<()> {
    if (200..300).contains(&res.status) {
        Ok(())
    } else {
        bail!("kernel API returned HTTP {}: {}", res.status, res.body)
    }
}

/// Sends a minimal HTTP/1.1 request to `addr` (`host:port`) and parses the response.
pub async fn send_request(
    addr: &str,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<&str>,
) -> Result<HttpResponse> {
    let mut stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("failed to connect to kernel API at {addr}"))?;

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(c) = cookie {
        req.push_str(&format!("Cookie: {c}\r\n"));
    }
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        req.push_str("\r\n");
        req.push_str(b);
    } else {
        req.push_str("\r\n");
    }

    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let Some((head, body_part)) = text.split_once("\r\n\r\n") else {
        bail!("malformed HTTP response from {addr}");
    };
    let mut lines = head.lines();
    let status_line = lines.next().context("missing HTTP status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("missing HTTP status code")?
        .parse()
        .context("invalid HTTP status code")?;

    let mut set_cookie = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("set-cookie")
        {
            set_cookie = Some(v.trim().to_string());
        }
    }

    // Pretty-format JSON responses when possible.
    let body = serde_json::from_str::<Value>(body_part)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|_| body_part.to_string());

    Ok(HttpResponse {
        status,
        set_cookie,
        body,
    })
}
