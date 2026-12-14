use std::sync::Arc;

use egui::{Context, FullOutput, PaintCallback};
use egui_wgpu::{Callback, Renderer, RendererOptions, ScreenDescriptor};
use fluxemu_frontend::graphics::{DisplayContext, GraphicsRuntime, ProducableGraphicsRuntime};
use fluxemu_graphics::{
    api::{
        GraphicsApi,
        webgpu::{self, FramebufferRenderer, Webgpu},
    },
    shader::ShaderSource,
    texture::CowTexture,
};
use fluxemu_math::rectangle::Rectangle;
use fluxemu_runtime::graphics::GraphicsRequirements;
use palette::{Srgb, Srgba};
use pollster::FutureExt;
use wgpu::{
    CommandEncoderDescriptor, CreateSurfaceError, CurrentSurfaceTexture, Instance, LoadOp,
    Operations, RenderPassColorAttachment, RenderPassDescriptor, StoreOp, Surface, TextureFormat,
    TextureViewDescriptor, util::initialize_adapter_from_env_or_default,
};

use crate::rendering::{EguiCapableGraphicsRuntime, webgpu::FramebufferCallback};

pub struct WebgpuGraphicsRuntime<D> {
    configuration_dependent_data: Option<ConfigurationDependentData>,
    display_handle: D,
}

impl<D: WebgpuCompatibleDisplayContext + Clone> ProducableGraphicsRuntime<D>
    for WebgpuGraphicsRuntime<D>
{
    fn new(display_context: &D, graphics_requirements: GraphicsRequirements<Webgpu>) -> Self {
        let configuration_dependent_data =
            ConfigurationDependentData::new(graphics_requirements, display_context);

        WebgpuGraphicsRuntime {
            display_handle: display_context.clone(),
            configuration_dependent_data: Some(configuration_dependent_data),
        }
    }

    fn display_context(&self) -> &D {
        &self.display_handle
    }
}

impl<D: WebgpuCompatibleDisplayContext> GraphicsRuntime for WebgpuGraphicsRuntime<D> {
    type GraphicsApi = Webgpu;

    fn reconfigure(&mut self, graphics_requirements: GraphicsRequirements<Self::GraphicsApi>) {
        // Drop old data
        drop(self.configuration_dependent_data.take().unwrap());

        self.configuration_dependent_data = Some(ConfigurationDependentData::new(
            graphics_requirements,
            &self.display_handle,
        ));
    }

    fn refresh_surface(&mut self) {
        let size = self.display_handle.dimensions();
        let ConfigurationDependentData {
            context: webgpu::Context { device, .. },
            surface,
            ..
        } = self.configuration_dependent_data.as_mut().unwrap();

        let mut surface_config = surface.get_configuration().unwrap();
        surface_config.width = size.x;
        surface_config.height = size.y;

        surface.configure(device, &surface_config);
    }

    fn with_context<T>(&mut self, callback: impl FnOnce(&mut webgpu::Context) -> T) -> T {
        callback(&mut self.configuration_dependent_data.as_mut().unwrap().context)
    }

    fn max_texture_side(&self) -> u32 {
        self.configuration_dependent_data
            .as_ref()
            .unwrap()
            .context
            .device
            .limits()
            .max_texture_dimension_2d
    }

    fn screenshot<'a>(
        &self,
        framebuffer: &'a <Self::GraphicsApi as GraphicsApi>::Framebuffer,
    ) -> Option<CowTexture<'a, Srgba<u8>>> {
        webgpu::read_framebuffer(
            &self.configuration_dependent_data.as_ref().unwrap().context,
            framebuffer,
        )
        .map(Into::into)
    }
}

struct ConfigurationDependentData {
    context: webgpu::Context,
    renderer: Renderer,
    surface: Surface<'static>,
    surface_format: TextureFormat,
    framebuffer_renderer: Option<Arc<FramebufferRenderer>>,
    requested_shader: Option<Arc<ShaderSource>>,
}

impl ConfigurationDependentData {
    fn new(
        graphics_requirements: GraphicsRequirements<Webgpu>,
        display_handle: &impl WebgpuCompatibleDisplayContext,
    ) -> Self {
        let dimensions = display_handle.dimensions();
        let (instance, surface) = display_handle
            .produce_instance_and_surface()
            .expect("Creating instance and surface");

        let adapter = initialize_adapter_from_env_or_default(&instance, Some(&surface))
            .block_on()
            .expect("Creating adapter");

        let (device, queue) = webgpu::request_device(
            &adapter,
            &graphics_requirements.required,
            &graphics_requirements.preferred,
        )
        .block_on()
        .expect("Creating device");

        let mut surface_config = surface
            .get_default_config(&adapter, dimensions.x, dimensions.y)
            .unwrap();

        if let Some(format) =
            webgpu::suggested_surface_format(&surface.get_capabilities(&adapter).formats)
        {
            surface_config.format = format;
        }

        surface.configure(&device, &surface_config);

        let renderer = Renderer::new(
            &device,
            surface_config.format,
            RendererOptions {
                msaa_samples: 0,
                depth_stencil_format: None,
                dithering: true,
                predictable_texture_filtering: false,
            },
        );

        ConfigurationDependentData {
            context: webgpu::Context { device, queue },
            renderer,
            surface,
            surface_format: surface_config.format,
            framebuffer_renderer: None,
            requested_shader: None,
        }
    }
}

pub trait WebgpuCompatibleDisplayContext: DisplayContext {
    fn produce_instance_and_surface(
        &self,
    ) -> Result<(Instance, Surface<'static>), CreateSurfaceError>;
}

impl<D: WebgpuCompatibleDisplayContext> EguiCapableGraphicsRuntime for WebgpuGraphicsRuntime<D> {
    fn present(&mut self, context: &Context, clear_color: Srgb<u8>, mut full_output: FullOutput) {
        let ConfigurationDependentData {
            context: webgpu::Context { device, queue },
            renderer,
            surface,
            ..
        } = self.configuration_dependent_data.as_mut().unwrap();

        let clear_color: Srgb<_> = clear_color.into();

        for (new_texture_id, image_delta) in full_output
            .textures_delta
            .set
            .drain()
            .flat_map(|(id, deltas)| deltas.into_iter().map(move |delta| (id, delta)))
        {
            renderer.update_texture(device, queue, new_texture_id, &image_delta);
        }

        let needs_refresh = match surface.get_current_texture() {
            CurrentSurfaceTexture::Success(surface_texture) => {
                let surface_texture_size = surface_texture.texture.size();

                let mut encoder =
                    device.create_command_encoder(&CommandEncoderDescriptor { label: None });

                let surface_texture_view = surface_texture
                    .texture
                    .create_view(&TextureViewDescriptor::default());

                let render_pass_descriptor = RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &surface_texture_view,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::Clear(wgpu::Color {
                                r: clear_color.red,
                                g: clear_color.green,
                                b: clear_color.blue,
                                a: 1.0,
                            }),
                            store: StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                };

                let primitives =
                    context.tessellate(full_output.shapes, full_output.pixels_per_point);

                let screen_descriptor = ScreenDescriptor {
                    size_in_pixels: [surface_texture_size.width, surface_texture_size.height],
                    pixels_per_point: full_output.pixels_per_point,
                };

                renderer.update_buffers(
                    device,
                    queue,
                    &mut encoder,
                    &primitives,
                    &screen_descriptor,
                );

                let render_pass = encoder.begin_render_pass(&render_pass_descriptor);

                renderer.render(
                    &mut render_pass.forget_lifetime(),
                    &primitives,
                    &screen_descriptor,
                );

                let command_buffer = encoder.finish();

                queue.submit([command_buffer]);

                self.display_handle.pre_present_notify();
                queue.present(surface_texture);

                false
            }
            current_surface_texture => {
                drop(current_surface_texture);

                true
            }
        };

        for remove_texture_id in full_output.textures_delta.free.drain() {
            tracing::trace!("Freeing egui texture {:?}", remove_texture_id);

            renderer.free_texture(&remove_texture_id);
        }

        if needs_refresh {
            self.refresh_surface();
        }
    }

    fn produce_callback_for_framebuffer(
        &mut self,
        rect: egui::Rect,
        framebuffer: &<Self::GraphicsApi as GraphicsApi>::Framebuffer,
        display_rectangle: Rectangle<usize>,
        shader: Option<&Arc<ShaderSource>>,
    ) -> PaintCallback {
        let ConfigurationDependentData {
            context: webgpu::Context { device, queue },
            surface_format,
            framebuffer_renderer,
            requested_shader,
            ..
        } = self.configuration_dependent_data.as_mut().unwrap();

        if let Some(shader) = shader
            && requested_shader
                .as_ref()
                .is_none_or(|requested| !Arc::ptr_eq(requested, shader))
        {
            *requested_shader = Some(shader.clone());

            match FramebufferRenderer::new(device.clone(), queue.clone(), *surface_format, shader)
                .block_on()
            {
                Ok(renderer) => *framebuffer_renderer = Some(Arc::new(renderer)),
                Err(error) => tracing::error!("Could not compile shader: {}", error),
            }
        }

        let framebuffer = framebuffer.clone();

        Callback::new_paint_callback(
            rect,
            FramebufferCallback::new(framebuffer, display_rectangle, framebuffer_renderer.clone()),
        )
    }
}
