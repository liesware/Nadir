use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "nadir", version = env!("CARGO_PKG_VERSION"), about = "Nadir — regression testing for local HTTP workflows")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    #[command(about = "Validate an experiment YAML file (check schema and static rules)")]
    Validate {
        #[arg(help = "Path to the experiment YAML file")]
        experiment: PathBuf,
        #[arg(long, help = "Check runtime inputs without starting the target")]
        runtime: bool,
    },

    #[command(about = "Run an experiment: enumerated cases, plus random cases with strategy: fuzz")]
    Run {
        #[arg(help = "Path to the experiment YAML file")]
        experiment: PathBuf,
        #[arg(long, hide = true, help = "Corpus import is currently unavailable")]
        corpus: Option<PathBuf>,
    },

    #[command(about = "Repeat a saved regression case against the local service")]
    Replay {
        #[arg(help = "Path to the experiment YAML file")]
        experiment: PathBuf,
        #[arg(long, help = "Path to the saved case JSON file")]
        case: PathBuf,
    },
}
