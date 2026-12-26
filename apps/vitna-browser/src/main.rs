use vitna_browser::{cdp, http_server, mcp, sandbox};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use base64::Engine as _;
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::fs;
use url::Url;
use vb_engine::{render_url, CaptureRequest, RenderRequest, Viewport};
use vb_net::NetPolicy;

#[derive(Parser)]
#[command(
    name = "vitna-browser",
    version,
    about = "Vitna Browser: fast, security-hardened, zero-Chromium headless browser in Rust."
)]
struct Cli {
    /// Allow loopback targets (127.0.0.1 / localhost) for local testing and dev servers
    #[arg(long, global = true)]
    allow_loopback: bool,

    /// Allow plain http:// on public hosts (default: HTTPS only)
    #[arg(long, global = true)]
    allow_http: bool,

    /// Optional HTTP CONNECT proxy URL (e.g. http://127.0.0.1:8080)
    #[arg(long, global = true)]
    proxy_server: Option<String>,

    /// Maximum memory budget in MiB for OS containment (default 512)
    #[arg(long, global = true, default_value_t = 512)]
    max_memory_mb: usize,

    /// Speak NUL-delimited CDP over stdin/stdout (Chromium --remote-debugging-pipe compatible)
    #[arg(long)]
    remote_debugging_pipe: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch and render a page, printing final HTML after JavaScript execution
    Html {
        url: String,
        #[arg(long)]
        no_js: bool,
        #[arg(long)]
        wait_for: Option<String>,
    },
    /// Fetch and render a page as clean LLM-ready Markdown
    Markdown {
        url: String,
        #[arg(long)]
        no_js: bool,
    },
    /// Fetch and render readable plain text
    Text { url: String },
    /// Extract public links from a rendered page as JSON
    Links { url: String },
    /// Extract fields via CSS selectors (--selector field=css)
    Extract {
        url: String,
        #[arg(long = "selector")]
        selectors: Vec<String>,
    },
    /// Render a PNG or JPEG screenshot
    Screenshot {
        url: String,
        #[arg(short = 'o', long = "out")]
        out: String,
        #[arg(long, default_value_t = 1440)]
        width: u32,
        #[arg(long, default_value_t = 960)]
        height: u32,
        #[arg(long)]
        full_page: bool,
        #[arg(long, default_value = "png")]
        format: String,
    },
    /// Render a PDF document
    Pdf {
        url: String,
        #[arg(short = 'o', long = "out")]
        out: String,
        #[arg(long, default_value_t = 800)]
        width: u32,
        #[arg(long, default_value_t = 1100)]
        height: u32,
    },
    /// Start the HTTP API + CDP WebSocket + Streamable HTTP MCP server
    Serve {
        #[arg(long, default_value = "127.0.0.1:9222")]
        bind: String,
        #[arg(long)]
        cdp: bool,
        #[arg(long)]
        token: Option<String>,
        #[arg(long, default_value_t = 16)]
        max_concurrent: usize,
    },
    /// Run a Model Context Protocol (MCP) server over stdio
    Mcp,
}

#[tokio::main]
async fn main() {
    // Allow graceful startup even if Chromium-style flags are passed alongside --remote-debugging-pipe.
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.iter().any(|a| a == "--remote-debugging-pipe") {
        let mut policy = NetPolicy::default();
        if let Some(proxy_arg) = raw_args.iter().find(|a| a.starts_with("--proxy-server=")) {
            if let Ok(u) = Url::parse(proxy_arg.trim_start_matches("--proxy-server=")) {
                policy.proxy_url = Some(u);
            }
        }
        if let Some(lang_arg) = raw_args.iter().find(|a| a.starts_with("--lang=")) {
            let lang = lang_arg.trim_start_matches("--lang=");
            if !lang.is_empty() {
                policy.extra_headers.insert("accept-language".into(), lang.to_string());
            }
        }
        if raw_args.iter().any(|a| a == "--allow-loopback") {
            policy.allow_loopback = true;
        }
        let _ = sandbox::apply_process_containment(512);
        if let Err(err) = cdp::run_cdp_pipe(policy).await {
            eprintln!("vitna-browser pipe error: {err}");
            std::process::exit(1);
        }
        return;
    }

    let cli = Cli::parse();
    let _ = sandbox::apply_process_containment(cli.max_memory_mb);

    let mut policy = NetPolicy::default();
    policy.allow_loopback = cli.allow_loopback;
    policy.allow_http = cli.allow_http;
    if let Some(p) = cli.proxy_server.as_deref() {
        match Url::parse(p) {
            Ok(u) => policy.proxy_url = Some(u),
            Err(e) => {
                eprintln!("invalid --proxy-server: {e}");
                std::process::exit(2);
            }
        }
    }

    let Some(cmd) = cli.command else {
        eprintln!("vitna-browser: specify a subcommand (html, markdown, text, links, extract, screenshot, pdf, serve, mcp).");
        std::process::exit(2);
    };

    let res: Result<(), String> = match cmd {
        Command::Html { url, no_js, wait_for } => {
            let req = RenderRequest {
                url,
                render: !no_js,
                wait_for,
                timeout_ms: Some(30_000),
                viewport: None,
                headers: None,
                actions: None,
                capture: None,
                selectors: None,
            };
            render_url(&req, policy)
                .await
                .map(|r| println!("{}", r.snapshot.html))
                .map_err(|e| e.to_string())
        }
        Command::Markdown { url, no_js } => {
            let req = RenderRequest {
                url,
                render: !no_js,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: None,
                headers: None,
                actions: None,
                capture: None,
                selectors: None,
            };
            render_url(&req, policy)
                .await
                .map(|r| println!("{}", r.markdown))
                .map_err(|e| e.to_string())
        }
        Command::Text { url } => {
            let req = RenderRequest {
                url,
                render: true,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: None,
                headers: None,
                actions: None,
                capture: None,
                selectors: None,
            };
            render_url(&req, policy)
                .await
                .map(|r| println!("{}", r.snapshot.text))
                .map_err(|e| e.to_string())
        }
        Command::Links { url } => {
            let req = RenderRequest {
                url,
                render: true,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: None,
                headers: None,
                actions: None,
                capture: None,
                selectors: None,
            };
            render_url(&req, policy)
                .await
                .map(|r| println!("{}", serde_json::to_string_pretty(&r.snapshot.links).unwrap_or_default()))
                .map_err(|e| e.to_string())
        }
        Command::Extract { url, selectors } => {
            let mut map = HashMap::new();
            for item in selectors {
                if let Some((k, v)) = item.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
            let req = RenderRequest {
                url,
                render: true,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: None,
                headers: None,
                actions: None,
                capture: None,
                selectors: Some(map),
            };
            render_url(&req, policy)
                .await
                .map(|r| println!("{}", serde_json::to_string_pretty(&r.extracted).unwrap_or_default()))
                .map_err(|e| e.to_string())
        }
        Command::Screenshot { url, out, width, height, full_page, format } => {
            let req = RenderRequest {
                url,
                render: true,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: Some(Viewport { width, height }),
                headers: None,
                actions: None,
                capture: Some(CaptureRequest {
                    kind: "screenshot".into(),
                    format: Some(format),
                    full_page: Some(full_page),
                    width: Some(width),
                    height: Some(height),
                }),
                selectors: None,
            };
            match render_url(&req, policy).await {
                Ok(r) => {
                    if let Some(art) = r.snapshot.artifact {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(&art.base64)
                            .map_err(|e| e.to_string())
                            .unwrap_or_default();
                        fs::write(&out, &bytes)
                            .map(|_| {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "out": out,
                                        "bytes": bytes.len(),
                                        "contentType": art.content_type,
                                        "artifactSha256": r.artifact_sha256,
                                        "durationMs": r.duration_ms
                                    })
                                );
                            })
                            .map_err(|e| e.to_string())
                    } else {
                        Err("no screenshot artifact produced".into())
                    }
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Command::Pdf { url, out, width, height } => {
            let req = RenderRequest {
                url,
                render: true,
                wait_for: None,
                timeout_ms: Some(30_000),
                viewport: Some(Viewport { width, height }),
                headers: None,
                actions: None,
                capture: Some(CaptureRequest {
                    kind: "pdf".into(),
                    format: None,
                    full_page: None,
                    width: Some(width),
                    height: Some(height),
                }),
                selectors: None,
            };
            match render_url(&req, policy).await {
                Ok(r) => {
                    if let Some(art) = r.snapshot.artifact {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(&art.base64)
                            .unwrap_or_default();
                        fs::write(&out, &bytes)
                            .map(|_| {
                                println!(
                                    "{}",
                                    serde_json::json!({
                                        "out": out,
                                        "bytes": bytes.len(),
                                        "artifactSha256": r.artifact_sha256,
                                        "durationMs": r.duration_ms
                                    })
                                );
                            })
                            .map_err(|e| e.to_string())
                    } else {
                        Err("no PDF artifact produced".into())
                    }
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Command::Serve { bind, cdp: _, token, max_concurrent } => {
            let token = token.or_else(|| std::env::var("VITNA_BROWSER_TOKEN").ok());
            http_server::run_server(&bind, policy, token, max_concurrent).await
        }
        Command::Mcp => mcp::run_mcp_stdio(policy).await,
    };

    if let Err(err) = res {
        eprintln!("vitna-browser error: {err}");
        std::process::exit(1);
    }
}
