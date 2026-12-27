//! Optional `kadro-mcp` stdio binary for connecting external AI agents to Kadro.
//!
//! Writes logs strictly to `stderr` so `stdout` remains exclusively valid MCP JSON-RPC frames.

use kadro_mcp::server::KadroMcpServer;
use rmcp::ServiceExt;
use rmcp::transport::stdio;

fn main() {
    let mut args = std::env::args().skip(1);
    if let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("kadro-mcp {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!(
                    "kadro-mcp {}\nOptional stdio Model Context Protocol (MCP) server for Kadro.\n\nUsage:\n  kadro-mcp            Run MCP server over stdio\n  kadro-mcp --version  Print version\n  kadro-mcp --help     Print this help message",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            other => {
                eprintln!("[kadro-mcp] unknown argument '{other}'. Run with --help for usage.");
                std::process::exit(2);
            }
        }
    }

    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[kadro-mcp] failed to initialize Tokio runtime: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = runtime.block_on(run_stdio()) {
        eprintln!("[kadro-mcp] server error: {err}");
        std::process::exit(1);
    }
}

async fn run_stdio() -> Result<(), Box<dyn std::error::Error>> {
    let server = KadroMcpServer::new();
    let running = server.serve(stdio()).await?;
    running.waiting().await?;
    Ok(())
}
