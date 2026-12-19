//! Renders that stayed on the GPU.
//!
//! The engine's GPU renderer can run on the window's wgpu device instead of making a device of
//! its own. When it does, a finished render is a texture on that device, and registering it with
//! the window's egui-wgpu renderer shows it without reading a single pixel back.
//!
//! Without this (the desktop host does it, the Android host did not), every render comes back as
//! pixels and is copied into an egui texture on the UI thread. A zoomed raw is tens of megabytes,
//! so on a tablet that copy is paid on every pan and every slider change, and the engine also
//! carries a second Vulkan device for nothing.

use eframe::egui;
use eframe::egui_wgpu::RenderState;

/// Draws renders that stayed on the GPU by registering their textures with the window.
pub struct WindowTextures {
    device: eframe::wgpu::Device,
    queue: eframe::wgpu::Queue,
    renderer: std::sync::Arc<egui::mutex::RwLock<eframe::egui_wgpu::Renderer>>,
}

/// The window sampler for a GPU-resident view: the filters the renderer chose for the slot
/// (nearest magnification for a native-resolution photo past 100 %), edges clamped as for egui's
/// own textures.
fn view_sampler(options: egui::TextureOptions) -> eframe::wgpu::SamplerDescriptor<'static> {
    let filter = |f: egui::TextureFilter| match f {
        egui::TextureFilter::Nearest => eframe::wgpu::FilterMode::Nearest,
        egui::TextureFilter::Linear => eframe::wgpu::FilterMode::Linear,
    };
    eframe::wgpu::SamplerDescriptor {
        label: Some("lightcraft view"),
        mag_filter: filter(options.magnification),
        min_filter: filter(options.minification),
        ..Default::default()
    }
}

impl lightcraft_ui_egui::render::ScreenTextures for WindowTextures {
    fn show(
        &mut self,
        frame: &lightcraft_engine::media::ScreenFrame,
        id: Option<egui::TextureId>,
        options: egui::TextureOptions,
    ) -> Option<egui::TextureId> {
        let view = frame.texture.create_view(&Default::default());
        let mut r = self.renderer.write();
        let sampler = view_sampler(options);
        Some(match id {
            Some(id) => {
                r.update_egui_texture_from_wgpu_texture_with_sampler_options(&self.device, &view, sampler, id);
                id
            }
            None => r.register_native_texture_with_sampler_options(&self.device, &view, sampler),
        })
    }

    fn free(&mut self, id: egui::TextureId) {
        self.renderer.write().free_texture(&id);
    }

    fn read(&self, frame: &lightcraft_engine::media::ScreenFrame) -> Option<egui::ColorImage> {
        match lightcraft_engine::gpu::read_texture(&self.device, &self.queue, &frame.texture, frame.width, frame.height) {
            Ok(img) => Some(egui::ColorImage::from_rgba_unmultiplied([img.width, img.height], img.data.as_flattened())),
            Err(e) => {
                log::warn!("gpu: a view can't be read back for the screenshot: {e}");
                None
            }
        }
    }
}

/// Render on the window's device (off the UI thread: building the kernels takes a moment), so a
/// finished view is drawn straight from the GPU. When that is refused the renderer keeps making
/// its own device, as before, and every render comes back as pixels.
pub fn adopt_window_device(rs: &RenderState, ctx: &egui::Context) -> Box<dyn lightcraft_ui_egui::render::ScreenTextures> {
    let (device, queue, info) = (rs.device.clone(), rs.queue.clone(), rs.adapter.get_info());
    let repaint = ctx.clone();
    // before the first frame's GPU warm-up can start a device of its own
    lightcraft_engine::gpu::set_window_device_pending(true);
    let spawned = std::thread::Builder::new().name("lc-gpu-window".into()).spawn(move || {
        match lightcraft_engine::gpu::adopt_window_device(device, queue, info) {
            Ok(()) => log::info!("gpu: rendering on the window's device"),
            Err(e) => log::info!("gpu: renders come back as pixels: {e}"),
        }
        repaint.request_repaint();
    });
    if let Err(e) = spawned {
        log::warn!("gpu: {e}");
        lightcraft_engine::gpu::set_window_device_pending(false);
    }
    Box::new(WindowTextures { device: rs.device.clone(), queue: rs.queue.clone(), renderer: rs.renderer.clone() })
}
