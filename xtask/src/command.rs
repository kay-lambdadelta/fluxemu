use std::process::Command;

use crate::error::Error;

pub fn run_command(command: &mut Command) -> Result<(), Error> {
    let program = command.get_program().display().to_string();

    let status = command.status().map_err(|source| Error::Run {
        program: program.clone(),
        source,
    })?;

    if status.success() {
        Ok(())
    } else {
        Err(Error::Failed { program, status })
    }
}
