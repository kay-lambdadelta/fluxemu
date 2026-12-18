use std::{error::Error, io, marker::PhantomData, path::Path};

use fluxemu_environment::Environment;
use fluxemu_frontend::graphics::GraphicsRuntime;
use fluxemu_identity::{Avatar, Seed};
use fluxemu_platform::Platform;
use zeroize::Zeroizing;

use crate::audio::CpalAudioRuntime;

const IDENTITY_VARIABLE: &str = "FLUXEMU_IDENTITY";
const KEYRING_SERVICE: &str = "fluxemu";
const KEYRING_USER: &str = "identity";
#[cfg(target_os = "linux")]
const KEYRING_LABEL: &str = "FluxEMU player identity";
#[cfg(target_os = "linux")]
const KEYRING_ATTRIBUTES: [(&str, &str); 2] =
    [("service", KEYRING_SERVICE), ("username", KEYRING_USER)];

pub struct DesktopPlatform<R: GraphicsRuntime, const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool> {
    _phantom: PhantomData<fn() -> R>,
}

impl<R: GraphicsRuntime, const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool> Clone
    for DesktopPlatform<R, EXTERNAL_FILE_DIALOGS_SUPPORTED>
{
    fn clone(&self) -> Self {
        Self {
            _phantom: PhantomData,
        }
    }
}

impl<R: GraphicsRuntime, const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool> Platform
    for DesktopPlatform<R, EXTERNAL_FILE_DIALOGS_SUPPORTED>
{
    type GraphicsApi = R::GraphicsApi;
}

impl<R: GraphicsRuntime, const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool> fluxemu_frontend::Platform
    for DesktopPlatform<R, EXTERNAL_FILE_DIALOGS_SUPPORTED>
{
    type AudioRuntime = CpalAudioRuntime;
    type GraphicsRuntime = R;

    const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool = EXTERNAL_FILE_DIALOGS_SUPPORTED;

    fn save_environment(
        environment: &Environment,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        fluxemu_paths::save_environment(environment)
    }

    fn load_avatar() -> Result<Option<Avatar>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(fluxemu_paths::load_avatar()?)
    }

    fn save_avatar(
        avatar: Option<&Avatar>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(fluxemu_paths::save_avatar(avatar)?)
    }

    async fn load_identity() -> Result<Seed, Box<dyn Error + Send + Sync>> {
        if let Some(hex) = std::env::var_os(IDENTITY_VARIABLE) {
            let hex = Zeroizing::new(hex.into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{IDENTITY_VARIABLE} is not valid UTF-8"),
                )
            })?);

            tracing::warn!(
                "Using the player identity from {}, this should be used for debugging only",
                IDENTITY_VARIABLE
            );

            return Ok(Seed::from_hex(&hex)?);
        }

        let store = match SecretStore::open().await {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(
                    "Could not initialize system secret store ({error}), falling back to identity \
                     file"
                );

                return load_identity_from_file().await;
            }
        };

        match store.get().await {
            Ok(Some(hex)) => Ok(Seed::from_hex(&hex)?),
            Ok(None) => load_identity_into_store(&store).await,
            Err(error) => {
                tracing::warn!(
                    "Could not access system secret store ({error}), falling back to identity file"
                );

                load_identity_from_file().await
            }
        }
    }
}

async fn load_identity_into_store(
    store: &SecretStore,
) -> Result<Seed, Box<dyn Error + Send + Sync>> {
    let identity_path = &*fluxemu_paths::IDENTITY_LOCATION;

    match tokio::fs::read_to_string(identity_path).await {
        Ok(text) => {
            let text = Zeroizing::new(text);
            let seed = Seed::from_hex(&text)?;

            migrate_identity_file(store, &seed, identity_path).await;

            Ok(seed)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_identity_in_store(store).await
        }
        Err(error) => Err(error.into()),
    }
}

async fn migrate_identity_file(store: &SecretStore, seed: &Seed, identity_path: &Path) {
    if let Err(error) = store.set(&seed.to_hex()).await {
        tracing::warn!(
            "Could not migrate identity to system secret store ({error}), keeping identity file"
        );

        return;
    }

    if let Err(error) = tokio::fs::remove_file(identity_path).await {
        tracing::warn!(
            "Migrated identity to system secret store, but could not remove {}: {}",
            identity_path.display(),
            error
        );
    } else {
        tracing::info!(
            "Migrated player identity from {} to system secret store",
            identity_path.display()
        );
    }
}

async fn create_identity_in_store(
    store: &SecretStore,
) -> Result<Seed, Box<dyn Error + Send + Sync>> {
    let seed = Seed::generate();

    if let Err(error) = store.set(&seed.to_hex()).await {
        tracing::warn!(
            "Could not store identity in system secret store ({error}), falling back to identity \
             file"
        );

        return load_identity_from_file().await;
    }

    Ok(seed)
}

async fn load_identity_from_file() -> Result<Seed, Box<dyn Error + Send + Sync>> {
    tokio::task::spawn_blocking(|| Ok(fluxemu_paths::load_identity()?))
        .await
        .unwrap()
}

#[cfg(target_os = "linux")]
struct SecretStore(oo7::Keyring);

#[cfg(target_os = "linux")]
impl SecretStore {
    async fn open() -> Result<Self, oo7::Error> {
        let keyring = oo7::Keyring::new().await?;
        if keyring.is_locked().await? {
            keyring.unlock().await?;
        }

        Ok(Self(keyring))
    }

    async fn get(&self) -> Result<Option<Zeroizing<String>>, Box<dyn Error + Send + Sync>> {
        let items = self.0.search_items(&KEYRING_ATTRIBUTES).await?;
        let Some(item) = items.into_iter().next() else {
            return Ok(None);
        };

        let secret = item.secret().await?;
        let hex = secret.as_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Stored identity is not valid UTF-8",
            )
        })?;

        Ok(Some(Zeroizing::new(hex.to_owned())))
    }

    async fn set(&self, secret: &str) -> Result<(), oo7::Error> {
        self.0
            .create_item(
                KEYRING_LABEL,
                &KEYRING_ATTRIBUTES,
                oo7::Secret::text(secret),
                true,
            )
            .await
    }
}

#[cfg(not(target_os = "linux"))]
struct SecretStore(std::sync::Arc<keyring::Entry>);

#[cfg(not(target_os = "linux"))]
impl SecretStore {
    async fn open() -> Result<Self, keyring::Error> {
        let entry =
            tokio::task::spawn_blocking(|| keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER))
                .await
                .unwrap()?;

        Ok(Self(std::sync::Arc::new(entry)))
    }

    async fn get(&self) -> Result<Option<Zeroizing<String>>, Box<dyn Error + Send + Sync>> {
        let entry = self.0.clone();

        match tokio::task::spawn_blocking(move || entry.get_password())
            .await
            .unwrap()
        {
            Ok(hex) => Ok(Some(Zeroizing::new(hex))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn set(&self, secret: &str) -> Result<(), keyring::Error> {
        let entry = self.0.clone();
        let secret = Zeroizing::new(secret.to_owned());

        tokio::task::spawn_blocking(move || entry.set_password(&secret))
            .await
            .unwrap()
    }
}
