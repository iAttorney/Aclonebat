use std::path::PathBuf;

use aclonebat_core::DocumentSession;
use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "aclonebat", about = "100% local, LLM-native PDF dissector and editor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Json,
    Markdown,
}

#[derive(Subcommand)]
enum Command {
    /// Print document metadata and structure summary as JSON
    Info { path: PathBuf },
    /// Dissect a page into its Semantic DOM with stable node IDs
    Inspect {
        path: PathBuf,
        #[arg(short, long, default_value_t = 1)]
        page: u32,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Json)]
        format: OutputFormat,
    },
    /// Search text across all pages and print matching node IDs + bounding boxes
    Search { path: PathBuf, query: String },
    /// Render a page to PNG using local PDFium
    Render {
        path: PathBuf,
        #[arg(short, long, default_value_t = 1)]
        page: u32,
        #[arg(short, long, default_value_t = 150.0)]
        dpi: f32,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Start the local stdio MCP server for LLM / agent integration
    Mcp,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Info { path } => {
            let session = DocumentSession::open(&path)?;
            println!("{}", serde_json::to_string_pretty(&session.info())?);
        }
        Command::Inspect { path, page, format } => {
            let mut session = DocumentSession::open(&path)?;
            let dom = session.inspect_page(page)?;
            match format {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(dom)?),
                OutputFormat::Markdown => print!("{}", dom.to_annotated_markdown()),
            }
        }
        Command::Search { path, query } => {
            let mut session = DocumentSession::open(&path)?;
            let hits = session.search(&query)?;
            println!("{}", serde_json::to_string_pretty(&hits)?);
        }
        Command::Render {
            path,
            page,
            dpi,
            output,
        } => {
            let mut session = DocumentSession::open(&path)?;
            let png = session.render_page_png(page, dpi, None)?;
            std::fs::write(&output, png)?;
            println!("rendered page {page} -> {}", output.display());
        }
        Command::Mcp => {
            aclonebat_mcp::run_stdio_server()?;
        }
    }

    Ok(())
}
