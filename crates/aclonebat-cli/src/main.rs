//! `aclonebat` command line: inspection, rendering and the stdio MCP server.

mod mcp;

use std::path::PathBuf;
use std::sync::Arc;

use aclonebat_core::{Renderer, Session, View, encode_png};
use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "aclonebat", about = "100% local, LLM-native PDF dissector and editor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Json,
    Markdown,
}

#[derive(Subcommand)]
enum Command {
    /// Print document metadata as JSON
    Info { path: PathBuf },
    /// Dissect a page into its Semantic DOM with stable node ids
    Inspect {
        path: PathBuf,
        #[arg(short, long, default_value_t = 1)]
        page: u32,
        #[arg(short, long, value_enum, default_value_t = Format::Json)]
        format: Format,
    },
    /// Search text across all pages
    Search { path: PathBuf, query: String },
    /// Render a page to PNG with local PDFium
    Render {
        path: PathBuf,
        #[arg(short, long, default_value_t = 1)]
        page: u32,
        #[arg(short, long, default_value_t = 150.0)]
        dpi: f32,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Serve the local stdio MCP server
    Mcp,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Info { path } => println!("{}", serde_json::to_string_pretty(&Session::open(path)?.info())?),
        Command::Inspect { path, page, format } => {
            let mut session = Session::open(path)?;
            let dom = session.page(page)?;
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(dom)?),
                Format::Markdown => print!("{}", dom.to_markdown()),
            }
        }
        Command::Search { path, query } => {
            println!("{}", serde_json::to_string_pretty(&Session::open(path)?.search(&query)?)?);
        }
        Command::Render { path, page, dpi, output } => {
            let bytes = Arc::new(std::fs::read(&path)?);
            let frame = Renderer::new()?.render(&bytes, View { page, dpi, region: None }, None)?;
            std::fs::write(&output, encode_png(&frame)?)?;
            println!("rendered page {page} -> {}", output.display());
        }
        Command::Mcp => mcp::serve()?,
    }
    Ok(())
}
