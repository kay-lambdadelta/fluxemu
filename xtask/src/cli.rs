use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
pub struct Cli {
    #[command(subcommand)]
    pub action: CliAction,
}

#[derive(Subcommand, Debug)]
pub enum CliAction {
    Switch { shell: String },
    ServeWeberite,
}
