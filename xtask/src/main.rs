use std::{path::Path, process::ExitCode};

use clap::Parser;

use crate::{
    cli::{Cli, CliAction},
    error::Error,
    serve_weberite::serve_weberite,
    switch::switch,
};

mod cli;
mod error;
mod serve_weberite;
mod switch;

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
