use std::{io, path::PathBuf, process::ExitStatus};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unknown shell {name}, available shells: {}", available.join(", "))]
    UnknownShell {
        name: String,
        available: Vec<String>,
    },
    #[error("This task needs the {0} shell, run `cargo run -p xtask -- switch {0}` first")]
    WrongShell(String),
    #[error("{} is not a symlink, refusing to replace it", .0.display())]
    NotASymlink(PathBuf),
    #[error("Could not create symlink {}: {source}", link.display())]
    Symlink { link: PathBuf, source: io::Error },
    #[error("Could not copy {}: {source}", path.display())]
    Copy { path: PathBuf, source: io::Error },
    #[error("Could not run {program}: {source}")]
    Run { program: String, source: io::Error },
    #[error("{program} failed: {status}")]
    Failed { program: String, status: ExitStatus },
    #[error(transparent)]
    Io(#[from] io::Error),
}
