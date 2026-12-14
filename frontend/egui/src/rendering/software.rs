use std::sync::Arc;

use egui::PaintCallback;
pub use fluxemu_egui_software_renderer::RendererConfig;
use fluxemu_egui_software_renderer::{
    Channel, Renderer,
    callback::{Callback, CallbackInfo, CallbackTrait},
};
use fluxemu_frontend::graphics::{DisplayContext, GraphicsRuntime};
use fluxemu_graphics::{
    Pixel,
    api::{GraphicsApi, software::Software},
    shader::ShaderSource,
    texture::{
        AsViewTexture, AsViewTextureMut, CowTexture, Dynamic, Nearest, OwnedTexture, RefMutTexture,
    },
};
use fluxemu_math::rectangle::Rectangle;
use fluxemu_runtime::graphics::GraphicsRequirements;
use palette::{Srgb, Srgba, blend::PreAlpha, named::BLACK};

use crate::rendering::EguiCapableGraphicsRuntime;

pub struct FramebufferCallback<P> {
    framebuffer: OwnedTexture<P>,
}

impl<P> FramebufferCallback<P> {
    pub fn new(framebuffer: OwnedTexture<P>) -> Self {
        Self { framebuffer }
    }
}

impl<P: Clone + Send + Sync + 'static> CallbackTrait<P> for FramebufferCallback<P> {
    fn paint(&self, _callback_info: CallbackInfo, mut texture: RefMutTexture<'_, P>) {
        texture.copy_from::<Nearest>(&self.framebuffer);
    }
}

pub trait SoftwareCompatibleDisplayContext: DisplayContext {
    type Pixel: Pixel<Channel<f32>, Sample = PreAlpha<Srgb<Channel<f32>>>>
        + From<Srgba<u8>>
        + 'static;
    type Surface;
    type ResizeError: std::error::Error;
    type MappingError: std::error::Error;
    type PresentError: std::error::Error;

    fn resize_surface(&self, surface: &mut Self::Surface) -> Result<(), Self::ResizeError>;

    fn map_surface_buffer<'a>(
        &'a self,
        surface: &'a mut Self::Surface,
    ) -> Result<impl AsViewTextureMut<Self::Pixel> + 'a, Self::MappingError>;

    fn present(&self, surface: &mut Self::Surface) -> Result<(), Self::PresentError>;
}

pub struct SoftwareGraphicsRuntime<D: SoftwareCompatibleDisplayContext> {
    renderer: Renderer,
    surface: D::Surface,
    display_context: D,
}

impl<D: SoftwareCompatibleDisplayContext> SoftwareGraphicsRuntime<D> {
    pub fn new(display_context: D, surface: D::Surface, renderer_config: RendererConfig) -> Self {
        Self {
            renderer: Renderer::new(renderer_config),
            surface,
            display_context,
        }
    }

    pub fn display_context(&self) -> &D {
        &self.display_context
    }
}

impl<D: SoftwareCompatibleDisplayContext> GraphicsRuntime for SoftwareGraphicsRuntime<D> {
    type GraphicsApi = Software;

    fn reconfigure(&mut self, _graphics_requirements: GraphicsRequirements<Self::GraphicsApi>) {
        // Nothing. Software backend is completely static
    }

    fn refresh_surface(&mut self) {
        self.display_context
            .resize_surface(&mut self.surface)
            .unwrap();
    }

    fn with_context<T>(&mut self, callback: impl FnOnce(&mut ()) -> T) -> T {
        callback(&mut ())
    }

    fn max_texture_side(&self) -> u32 {
        self.renderer.max_texture_size()
    }

    fn screenshot<'a>(
        &self,
        framebuffer: &'a <Self::GraphicsApi as GraphicsApi>::Framebuffer,
    ) -> Option<CowTexture<'a, Srgba<u8>>> {
        Some(framebuffer.as_view().into())
    }
}

impl<D: SoftwareCompatibleDisplayContext> EguiCapableGraphicsRuntime
    for SoftwareGraphicsRuntime<D>
{
    fn present(
        &mut self,
        context: &egui::Context,
        clear_color: Srgb<u8>,
        full_output: egui::FullOutput,
    ) {
        let mut surface_buffer_guard = self
            .display_context
            .map_surface_buffer(&mut self.surface)
            .unwrap();

        let mut surface_buffer = surface_buffer_guard.as_view_mut();

        surface_buffer.fill(Srgba::from(clear_color).into());

        self.renderer
            .render(context, full_output, &mut surface_buffer);

        drop(surface_buffer_guard);

        self.display_context.pre_present_notify();
        self.display_context.present(&mut self.surface).unwrap();
    }

    fn produce_callback_for_framebuffer(
        &mut self,
        rect: egui::Rect,
        framebuffer: &<Self::GraphicsApi as GraphicsApi>::Framebuffer,
        display_rectangle: Rectangle<usize>,
        _shader: Option<&Arc<ShaderSource>>,
    ) -> PaintCallback {
        let framebuffer =
            framebuffer.view::<Dynamic>(display_rectangle.x_range(), display_rectangle.y_range());

        let mut converted_framebuffer = OwnedTexture::<D::Pixel>::from_value(
            framebuffer.width(),
            framebuffer.height(),
            Srgba::from(BLACK).into(),
        );
        converted_framebuffer.map_from::<Nearest, _>(framebuffer, From::from);

        let callback = FramebufferCallback::new(converted_framebuffer);

        Callback::new_paint_callback(rect, callback)
    }
}
