//! Ejecutable del segmentador: `serve` arranca el servicio HTTP; `segment` es el
//! subcomando interno del proceso hijo de cada petición.
use anyhow::Result;
use clap::{Parser, Subcommand};
use okf_segmenter::{config::Vars, server};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "okf-segmenter",
    version,
    about = "Segmentador para RAG de bundles OKF"
)]
struct Cli {
    /// Archivo de variables; por defecto, `.env` del directorio actual si existe.
    #[arg(long, global = true)]
    env_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Arranca el servicio HTTP.
    Serve,
    /// Uso interno: segmenta INPUT en OUTPUT y escribe el resultado en JSON.
    #[command(hide = true)]
    Segment { input: PathBuf, output: PathBuf },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Segment { input, output } => {
            let outcome = server::child(&input, &output);
            println!("{}", serde_json::to_string(&outcome)?);
            Ok(())
        }
        Command::Serve => {
            tracing_subscriber::fmt()
                .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .init();
            // Los topes y límites se comprueban antes de admitir tráfico.
            let settings = server::Settings::from_vars(&Vars::load(cli.env_file.as_deref())?)?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(server::serve(settings))
        }
    }
}
