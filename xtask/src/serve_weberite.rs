use std::{path::Path, process::Command};

use crate::{error::Error, switch::require_shell};

const SHELL: &str = "weberite";
const TARGET: &str = "wasm32-unknown-emscripten";
const OAT_DIRECTORY: &str = "external/oat";
const SITE_DIRECTORY: &str = "target/weberite-site";
const SITE_FILES: [(&str, &str); 7] = [
    ("shell/weberite/web/index.html", "index.html"),
    ("shell/weberite/web/style.css", "style.css"),
    ("external/oat/dist/oat.min.css", "oat.min.css"),
    ("external/oat/LICENSE", "licenses/oat"),
    (
        "external/coi-serviceworker/coi-serviceworker.js",
        "coi-serviceworker.js",
    ),
    (
        "target/wasm32-unknown-emscripten/release/fluxemu-shell-weberite.js",
        "fluxemu-shell-weberite.js",
    ),
    (
        "target/wasm32-unknown-emscripten/release/fluxemu_shell_weberite.wasm",
        "fluxemu_shell_weberite.wasm",
    ),
];
const PORT: &str = "3434";

pub fn serve_weberite(workspace_root: &Path) -> Result<(), Error> {
    require_shell(workspace_root, SHELL)?;

    run_command(
        Command::new("make")
            .arg("css")
            .current_dir(workspace_root.join(OAT_DIRECTORY)),
    )?;

    run_command(
        Command::new("cargo")
            .args(["build", "--release", "--package", "fluxemu-shell-weberite"])
            .args(["--target", TARGET])
            .current_dir(workspace_root),
    )?;

    let site_directory = workspace_root.join(SITE_DIRECTORY);
    std::fs::create_dir_all(site_directory.join("licenses"))?;

    for (file, name) in SITE_FILES {
        let path = workspace_root.join(file);
        let destination = site_directory.join(name);

        std::fs::copy(&path, destination).map_err(|source| Error::Copy { path, source })?;
    }

    run_command(
        Command::new("emrun")
            .args(["--no-emrun-detect", "--hostname", "localhost"])
            .args(["--port", PORT])
            .arg(site_directory.join("index.html")),
    )
}

fn run_command(command: &mut Command) -> Result<(), Error> {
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
