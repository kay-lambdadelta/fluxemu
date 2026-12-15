use std::{path::Path, process::ExitCode};

use clap::Parser;

use crate::{
    cli::{Cli, CliAction},
    error::Error,
    switch::switch,
    weberite::serve_weberite,
};

mod cli;
mod command;
mod error;
mod switch;
mod weberite;

fn main() -> ExitCode {
    match run() {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", err);
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Error> {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();

    match Cli::parse().action {
        CliAction::Switch { shell } => switch(workspace_root, &shell),
        CliAction::ServeWeberite => serve_weberite(workspace_root),
    }
}
