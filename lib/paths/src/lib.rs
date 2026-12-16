use std::{
    collections::BTreeMap,
    fs::{OpenOptions, create_dir_all},
    io::{self, ErrorKind, Write},
    ops::Deref,
    path::PathBuf,
    sync::LazyLock,
    time::Duration,
};

use confique::Config;
use fluxemu_environment::{
    Environment, SlotId, audio::AudioSettings, graphics::GraphicsSettings,
    netplay::NetplaySettings, profile::ProfileSettings, simulation::SimulationSettings,
};
use fluxemu_identity::{Avatar, Seed};
use fluxemu_program::RomStoreSpecification;
use indexmap::IndexMap;
use ron::{Options, extensions::Extensions, ser::PrettyConfig};

pub static STORAGE_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
    cfg_select! {
        target_os = "nuttx" => PathBuf::from("/data/fluxemu"),
        target_os = "emscripten" => PathBuf::from("/fluxemu"),
        all(any(target_family = "unix", target_os = "windows"),) => dirs::data_dir()
            .expect("Could not lookup data directory")
            .join("fluxemu"),
    }
});

pub static CACHE_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
    cfg_select! {
        any(target_os = "nuttx", target_os = "emscripten") => STORAGE_DIRECTORY.clone(),
        all(any(target_family = "unix", target_os = "windows"),) => dirs::cache_dir()
            .map(|path| path.join("fluxemu"))
            .unwrap_or(STORAGE_DIRECTORY.clone()),
    }
});

pub static ENVIRONMENT_LOCATION: LazyLock<PathBuf> = LazyLock::new(|| {
    cfg_select! {
        any(target_os = "nuttx", target_os = "emscripten") => {
            STORAGE_DIRECTORY.join("environment.ron")
        }
        all(any(target_family = "unix", target_os = "windows"),) => dirs::config_dir()
            .map(|path| path.join("fluxemu"))
            .unwrap_or(STORAGE_DIRECTORY.clone())
            .join("environment.ron"),
    }
});

pub static IDENTITY_LOCATION: LazyLock<PathBuf> =
    LazyLock::new(|| ENVIRONMENT_LOCATION.parent().unwrap().join("identity"));

pub static AVATAR_LOCATION: LazyLock<PathBuf> =
    LazyLock::new(|| STORAGE_DIRECTORY.join("avatar.webp"));

pub fn load_avatar() -> io::Result<Option<Avatar>> {
    match std::fs::read(AVATAR_LOCATION.deref()) {
        Ok(bytes) => Avatar::from_webp(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn save_avatar(avatar: Option<&Avatar>) -> io::Result<()> {
    let _ = create_dir_all(AVATAR_LOCATION.parent().unwrap());

    match avatar {
        Some(avatar) => {
            let webp = avatar
                .to_webp()
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
            std::fs::write(AVATAR_LOCATION.deref(), webp)
        }
        None => match std::fs::remove_file(AVATAR_LOCATION.deref()) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

pub fn load_identity() -> io::Result<Seed> {
    let _ = create_dir_all(IDENTITY_LOCATION.parent().unwrap());

    loop {
        match std::fs::read_to_string(IDENTITY_LOCATION.deref()) {
            Ok(text) => {
                return Seed::from_hex(&text)
                    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let seed = Seed::generate();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);

        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

        match options.open(IDENTITY_LOCATION.deref()) {
            Ok(mut file) => {
                file.write_all(seed.to_hex().as_bytes())?;
                file.sync_all()?;

                return Ok(seed);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

pub fn load_environment() -> Environment {
    let _ = create_dir_all(STORAGE_DIRECTORY.deref());
    let _ = create_dir_all(ENVIRONMENT_LOCATION.deref().parent().unwrap());

    let default_environment_string = ron::to_string(&Environment {
        gamepads: BTreeMap::default(),
        graphics: GraphicsSettings {
            shader: PathBuf::from("standard"),
            fullscreen: true,
            ..Default::default()
        },
        audio: AudioSettings::default(),
        simulation: SimulationSettings::default(),
        profile: ProfileSettings::default(),
        netplay: NetplaySettings::default(),
        file_browser_home_directory: std::env::home_dir().unwrap_or(STORAGE_DIRECTORY.clone()),
        log_location: STORAGE_DIRECTORY.join("log"),
        database_location: STORAGE_DIRECTORY.join("database.redb"),
        digest_cache_location: CACHE_DIRECTORY.join("digests.redb"),
        save_directory: STORAGE_DIRECTORY.join("saves"),
        snapshot_directory: STORAGE_DIRECTORY.join("snapshots"),
        shader_directory: STORAGE_DIRECTORY.join("shaders"),
        rom_stores: IndexMap::from_iter([(
            "default".to_string(),
            RomStoreSpecification::filesystem(STORAGE_DIRECTORY.join("roms")),
        )]),
        active_snapshot_slot: SlotId::default(),
        check_archive_hashes: true,
        save_flush_interval: Duration::from_secs(30),
        snapshot_screenshots: true,
    })
    .unwrap();

    let config_builder = Environment::builder().env();

    let config_builder = if let Ok(loaded_environment) =
        std::fs::read_to_string(ENVIRONMENT_LOCATION.deref())
        && let Ok(loaded_environment) = Options::default()
            .with_default_extension(Extensions::IMPLICIT_SOME)
            .from_str(&loaded_environment)
    {
        config_builder.layer(loaded_environment)
    } else {
        config_builder
    };

    let environment = config_builder
        .layer(
            Options::default()
                .with_default_extension(Extensions::IMPLICIT_SOME)
                .from_str(&default_environment_string)
                .unwrap(),
        )
        .load()
        .unwrap();

    // Try to create all relevant directories
    let _ = create_dir_all(&environment.file_browser_home_directory);
    let _ = create_dir_all(environment.log_location.parent().unwrap());
    let _ = create_dir_all(environment.database_location.parent().unwrap());
    let _ = create_dir_all(environment.digest_cache_location.parent().unwrap());
    let _ = create_dir_all(&environment.save_directory);
    let _ = create_dir_all(&environment.snapshot_directory);

    for directory in environment
        .rom_stores
        .values()
        .filter_map(RomStoreSpecification::filesystem_root)
    {
        let _ = create_dir_all(directory);
    }

    environment
}

pub fn save_environment(
    environment: &Environment,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let environment = Options::default().to_string_pretty(environment, PrettyConfig::new())?;
    std::fs::write(ENVIRONMENT_LOCATION.deref(), environment)?;

    Ok(())
}
