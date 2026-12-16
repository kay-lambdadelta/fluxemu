use std::marker::PhantomData;

use fluxemu_environment::Environment;
use fluxemu_frontend::graphics::GraphicsRuntime;
use fluxemu_graphics::api::software::Software;
use fluxemu_identity::{Avatar, Seed};

use crate::runtime::AudioRuntime;

#[derive(Debug)]
pub struct Platform<R: GraphicsRuntime<GraphicsApi = Software>> {
    _phantom: PhantomData<fn() -> R>,
}

impl<R: GraphicsRuntime<GraphicsApi = Software>> Clone for Platform<R> {
    fn clone(&self) -> Self {
        Self {
            _phantom: PhantomData,
        }
    }
}

impl<R: GraphicsRuntime<GraphicsApi = Software>> fluxemu_platform::Platform for Platform<R> {
    type GraphicsApi = Software;
}

impl<R: GraphicsRuntime<GraphicsApi = Software>> fluxemu_frontend::Platform for Platform<R> {
    type AudioRuntime = AudioRuntime;
    type GraphicsRuntime = R;

    const EXTERNAL_FILE_DIALOGS_SUPPORTED: bool = false;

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

    async fn load_identity() -> Result<Seed, Box<dyn std::error::Error + Send + Sync>> {
        tokio::task::spawn_blocking(|| Ok(fluxemu_paths::load_identity()?))
            .await
            .unwrap()
    }
}
