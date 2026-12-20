//! Dedicated `wgpu` render thread with partial dirty-scanline uploads and
//! built-in HUD compositing.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(not(windows))]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(windows)]
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use winit::window::Window;

use crate::hud::{HUD_HEIGHT, HUD_WIDTH, HudSnapshot, render_hud};
use crate::viewport::{ViewportRect, compute_viewport};
use crate::{DisplaySource, FrameMode, FrameUpdate, FrontendError, InputSink, PixelFormat, StatsProvider};

const SHADER_WGSL: &str = r#"
struct Uniforms {
    bounds: vec4<f32>, // [x_min_ndc, y_min_ndc, x_max_ndc, y_max_ndc]
    force_opaque: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let c = corners[idx];
    let x = mix(u.bounds.x, u.bounds.z, c.x);
    let y = mix(u.bounds.w, u.bounds.y, c.y);
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = c;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let color = textureSample(tex, samp, in.uv);
    if (u.force_opaque != 0u) {
        return vec4<f32>(color.rgb, 1.0);
    }
    return color;
}
"#;

/// Rolling input-to-photon latency tracker (last 64 samples).
#[derive(Default)]
pub struct LatencyTracker {
    last_recorded_input: Option<Instant>,
    samples_ms: VecDeque<f64>,
}

impl LatencyTracker {
    const MAX_SAMPLES: usize = 64;

    /// Record a frame presentation completed at `presented_at`, measuring
    /// latency against `latest_input_at` if a new input occurred before this
    /// frame changed.
    pub fn record_present(&mut self, latest_input_at: Option<Instant>, presented_at: Instant) {
        let Some(input_at) = latest_input_at else {
            return;
        };
        if self.last_recorded_input == Some(input_at) {
            return;
        }
        self.last_recorded_input = Some(input_at);
        let ms = presented_at.saturating_duration_since(input_at).as_secs_f64() * 1_000.0;
        if self.samples_ms.len() == Self::MAX_SAMPLES {
            self.samples_ms.pop_front();
        }
        self.samples_ms.push_back(ms);
    }

    pub fn last_ms(&self) -> Option<f64> {
        self.samples_ms.back().copied()
    }

    pub fn p95_ms(&self) -> Option<f64> {
        if self.samples_ms.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = self.samples_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let idx = ((sorted.len() * 95).div_ceil(100)).saturating_sub(1);
        sorted.get(idx).copied()
    }
}

/// Shared synchronization between the `winit` event thread and the dedicated
/// `wgpu` render thread.
pub struct RenderShared {
    stop: AtomicBool,
    surface_w: AtomicU32,
    surface_h: AtomicU32,
    surface_dirty: AtomicBool,
    guest_w: AtomicU32,
    guest_h: AtomicU32,
    show_hud: AtomicBool,
    grabbed: AtomicBool,
    #[cfg(not(windows))]
    wake_mu: Mutex<u64>,
    #[cfg(not(windows))]
    wake_cv: Condvar,
    #[cfg(windows)]
    wake_event: os_wait::WakeEvent,
}

impl RenderShared {
    pub fn new(win_w: u32, win_h: u32, show_hud: bool, grabbed: bool) -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            surface_w: AtomicU32::new(win_w.max(1)),
            surface_h: AtomicU32::new(win_h.max(1)),
            surface_dirty: AtomicBool::new(false),
            guest_w: AtomicU32::new(0),
            guest_h: AtomicU32::new(0),
            show_hud: AtomicBool::new(show_hud),
            grabbed: AtomicBool::new(grabbed),
            #[cfg(not(windows))]
            wake_mu: Mutex::new(0),
            #[cfg(not(windows))]
            wake_cv: Condvar::new(),
            #[cfg(windows)]
            wake_event: os_wait::WakeEvent::new().expect("create render wake event"),
        })
    }

    pub fn notify(&self) {
        #[cfg(windows)]
        self.wake_event.set();
        #[cfg(not(windows))]
        {
            let mut seq = self.wake_mu.lock().unwrap();
            *seq = seq.wrapping_add(1);
            self.wake_cv.notify_one();
        }
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.surface_w.store(width.max(1), Ordering::Release);
        self.surface_h.store(height.max(1), Ordering::Release);
        self.surface_dirty.store(true, Ordering::Release);
        self.notify();
    }

    pub fn toggle_hud(&self) -> bool {
        let next = !self.show_hud.load(Ordering::Acquire);
        self.show_hud.store(next, Ordering::Release);
        self.notify();
        next
    }

    pub fn set_grabbed(&self, grabbed: bool) {
        self.grabbed.store(grabbed, Ordering::Release);
        self.notify();
    }

    pub fn guest_size(&self) -> (u32, u32) {
        (
            self.guest_w.load(Ordering::Acquire),
            self.guest_h.load(Ordering::Acquire),
        )
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.notify();
    }
}

/// Handle to the dedicated GPU presentation thread.
pub struct RenderThread {
    shared: Arc<RenderShared>,
    join: Option<JoinHandle<()>>,
}

impl RenderThread {
    pub fn spawn(
        window: Arc<Window>,
        shared: Arc<RenderShared>,
        display: Arc<dyn DisplaySource>,
        input: Arc<dyn InputSink>,
        stats: Arc<dyn StatsProvider>,
    ) -> Result<Self, FrontendError> {
        let gpu = pollster::block_on(GpuState::new(window, &shared))?;
        let thread_shared = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name("myvm-renderer".into())
            .spawn(move || {
                render_loop(gpu, thread_shared, display, input, stats);
            })
            .map_err(|e| FrontendError::RenderThread(e.to_string()))?;

        Ok(Self {
            shared,
            join: Some(join),
        })
    }

    pub fn shared(&self) -> &Arc<RenderShared> {
        &self.shared
    }
}

impl Drop for RenderThread {
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct GuestTexture {
    mode: FrameMode,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct GpuState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline_opaque: wgpu::RenderPipeline,
    pipeline_alpha: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    guest_uniform_buf: wgpu::Buffer,
    hud_uniform_buf: wgpu::Buffer,
    hud_texture: wgpu::Texture,
    hud_bind_group: wgpu::BindGroup,
    hud_pixels: Vec<u8>,
    guest: Option<GuestTexture>,
}

impl GpuState {
    async fn new(window: Arc<Window>, shared: &RenderShared) -> Result<Self, FrontendError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .map_err(|e| FrontendError::GpuInit(format!("create_surface: {e}")))?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .ok_or_else(|| FrontendError::GpuInit("no compatible GPU adapter found".into()))?;

        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("myvm-device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                        .using_resolution(adapter.limits()),
                    memory_hints: wgpu::MemoryHints::Performance,
                },
                None,
            )
            .await
            .map_err(|e| FrontendError::GpuInit(format!("request_device: {e}")))?;

        let caps = surface.get_capabilities(&adapter);
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8UnormSrgb
                        | wgpu::TextureFormat::Rgba8UnormSrgb
                        | wgpu::TextureFormat::Bgra8Unorm
                        | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| FrontendError::GpuInit("surface reports no texture formats".into()))?;

        let present_mode = choose_present_mode(&caps.present_modes);
        log::info!(
            "frontend wgpu ready: adapter={} format={:?} present_mode={:?}",
            adapter.get_info().name,
            surface_format,
            present_mode
        );

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: shared.surface_w.load(Ordering::Acquire),
            height: shared.surface_h.load(Ordering::Acquire),
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("myvm-blit-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("myvm-blit-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("myvm-blit-pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline_opaque = create_blit_pipeline(
            &device,
            &pipeline_layout,
            &shader,
            surface_format,
            wgpu::BlendState::REPLACE,
            "myvm-blit-opaque",
        );
        let pipeline_alpha = create_blit_pipeline(
            &device,
            &pipeline_layout,
            &shader,
            surface_format,
            wgpu::BlendState::ALPHA_BLENDING,
            "myvm-blit-alpha",
        );

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("myvm-linear-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let guest_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("myvm-guest-uniforms"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hud_uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("myvm-hud-uniforms"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let hud_format = if surface_format.is_srgb() {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };
        let hud_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("myvm-hud-tex"),
            size: wgpu::Extent3d {
                width: HUD_WIDTH,
                height: HUD_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: hud_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let hud_view = hud_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let hud_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("myvm-hud-bg"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: hud_uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&hud_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline_opaque,
            pipeline_alpha,
            bind_group_layout,
            sampler,
            guest_uniform_buf,
            hud_uniform_buf,
            hud_texture,
            hud_bind_group,
            hud_pixels: vec![0u8; (HUD_WIDTH * HUD_HEIGHT * 4) as usize],
            guest: None,
        })
    }

    fn ensure_guest_texture(&mut self, mode: FrameMode) {
        if let Some(existing) = &self.guest
            && existing.mode == mode
        {
            return;
        }
        let srgb = self.config.format.is_srgb();
        let format = match (mode.format, srgb) {
            (PixelFormat::Bgrx8888, true) => wgpu::TextureFormat::Bgra8UnormSrgb,
            (PixelFormat::Bgrx8888, false) => wgpu::TextureFormat::Bgra8Unorm,
            (PixelFormat::Rgbx8888, true) => wgpu::TextureFormat::Rgba8UnormSrgb,
            (PixelFormat::Rgbx8888, false) => wgpu::TextureFormat::Rgba8Unorm,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("myvm-guest-fb"),
            size: wgpu::Extent3d {
                width: mode.width.max(1),
                height: mode.height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("myvm-guest-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.guest_uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        self.guest = Some(GuestTexture {
            mode,
            texture,
            bind_group,
        });
    }

    fn upload_rows(&mut self, mode: FrameMode, rows: &[Range<u32>], pixels: &[u8]) {
        self.ensure_guest_texture(mode);
        let Some(guest) = &self.guest else {
            return;
        };
        let stride = mode.stride_bytes as usize;
        for band in rows {
            let start = band.start.min(mode.height);
            let end = band.end.min(mode.height);
            if start >= end {
                continue;
            }
            let row_count = end - start;
            let byte_start = (start as usize).saturating_mul(stride);
            let byte_end = (end as usize).saturating_mul(stride);
            if byte_end > pixels.len() {
                continue;
            }
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &guest.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y: start, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &pixels[byte_start..byte_end],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(mode.stride_bytes),
                    rows_per_image: Some(row_count),
                },
                wgpu::Extent3d {
                    width: mode.width,
                    height: row_count,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    fn reconfigure(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
    }

    fn render_frame(&mut self, show_hud: bool, hud_snapshot: Option<&HudSnapshot>) -> Result<(), wgpu::SurfaceError> {
        let win_w = self.config.width;
        let win_h = self.config.height;

        if let Some(guest) = &self.guest {
            let vp = compute_viewport(win_w, win_h, guest.mode.width, guest.mode.height);
            let bounds = vp.to_ndc_bounds(win_w, win_h);
            self.queue.write_buffer(&self.guest_uniform_buf, 0, &pack_uniforms(bounds, 1));
        }

        if show_hud && let Some(snap) = hud_snapshot {
            render_hud(snap, &mut self.hud_pixels);
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.hud_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.hud_pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(HUD_WIDTH * 4),
                    rows_per_image: Some(HUD_HEIGHT),
                },
                wgpu::Extent3d {
                    width: HUD_WIDTH,
                    height: HUD_HEIGHT,
                    depth_or_array_layers: 1,
                },
            );
            let hud_rect = ViewportRect {
                x: 12.0,
                y: 12.0,
                width: (HUD_WIDTH as f32).min(win_w as f32),
                height: (HUD_HEIGHT as f32).min(win_h as f32),
            };
            let bounds = hud_rect.to_ndc_bounds(win_w, win_h);
            self.queue.write_buffer(&self.hud_uniform_buf, 0, &pack_uniforms(bounds, 0));
        }

        let frame = self.surface.get_current_texture()?;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("myvm-frame-encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("myvm-main-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.02,
                            g: 0.02,
                            b: 0.03,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            if let Some(guest) = &self.guest {
                pass.set_pipeline(&self.pipeline_opaque);
                pass.set_bind_group(0, &guest.bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
            if show_hud {
                pass.set_pipeline(&self.pipeline_alpha);
                pass.set_bind_group(0, &self.hud_bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        frame.present();
        Ok(())
    }
}

fn create_blit_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
    label: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

/// Prefer low-latency `Mailbox`, then `Immediate`, then `Fifo`.
pub fn choose_present_mode(available: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    for &preferred in &[
        wgpu::PresentMode::Mailbox,
        wgpu::PresentMode::Immediate,
        wgpu::PresentMode::Fifo,
    ] {
        if available.contains(&preferred) {
            return preferred;
        }
    }
    available.first().copied().unwrap_or(wgpu::PresentMode::Fifo)
}

fn pack_uniforms(bounds: [f32; 4], force_opaque: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, v) in bounds.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out[16..20].copy_from_slice(&force_opaque.to_le_bytes());
    out
}

fn render_loop(
    mut gpu: GpuState,
    shared: Arc<RenderShared>,
    display: Arc<dyn DisplaySource>,
    input: Arc<dyn InputSink>,
    stats: Arc<dyn StatsProvider>,
) {
    let mut latency = LatencyTracker::default();
    let mut last_present = Instant::now();
    let mut last_hud_refresh = Instant::now() - Duration::from_secs(1);
    let mut cached_hud = HudSnapshot::default();
    let mut fps_window_start = Instant::now();
    let mut fps_frames = 0u32;
    let mut fps_ema = 0.0f64;
    let mut last_frame_ms = 0.0f64;
    let mut need_present = true;
    #[cfg(windows)]
    let hires_timer = os_wait::HiResTimer::new().ok();

    while !shared.stop.load(Ordering::Acquire) {
        if shared.surface_dirty.swap(false, Ordering::AcqRel) {
            let w = shared.surface_w.load(Ordering::Acquire);
            let h = shared.surface_h.load(Ordering::Acquire);
            gpu.reconfigure(w, h);
            need_present = true;
        }

        let mut guest_changed = false;
        display.poll_frame(&mut |update| match update {
            FrameUpdate::Unchanged => {}
            FrameUpdate::Disabled => {
                if gpu.guest.take().is_some() {
                    shared.guest_w.store(0, Ordering::Release);
                    shared.guest_h.store(0, Ordering::Release);
                    need_present = true;
                }
            }
            FrameUpdate::Full { mode, pixels } => {
                shared.guest_w.store(mode.width, Ordering::Release);
                shared.guest_h.store(mode.height, Ordering::Release);
                let full_range = 0..mode.height;
                gpu.upload_rows(mode, std::slice::from_ref(&full_range), pixels);
                guest_changed = true;
                need_present = true;
            }
            FrameUpdate::DirtyRows { mode, rows, pixels } => {
                shared.guest_w.store(mode.width, Ordering::Release);
                shared.guest_h.store(mode.height, Ordering::Release);
                gpu.upload_rows(mode, rows, pixels);
                guest_changed = true;
                need_present = true;
            }
        });

        let show_hud = shared.show_hud.load(Ordering::Acquire);
        let now = Instant::now();
        let hud_due = show_hud && now.duration_since(last_hud_refresh) >= Duration::from_millis(250);
        if hud_due {
            let (gw, gh) = shared.guest_size();
            cached_hud = HudSnapshot {
                fps: fps_ema,
                frame_ms: last_frame_ms,
                input_latency_ms: latency.last_ms(),
                input_latency_p95_ms: latency.p95_ms(),
                guest_width: gw,
                guest_height: gh,
                grabbed: shared.grabbed.load(Ordering::Acquire),
                vm: stats.snapshot(),
            };
            last_hud_refresh = now;
            need_present = true;
        }

        if need_present {
            let frame_start = Instant::now();
            match gpu.render_frame(show_hud, if hud_due { Some(&cached_hud) } else { None }) {
                Ok(()) => {
                    let done = Instant::now();
                    last_frame_ms = done.duration_since(frame_start).as_secs_f64() * 1_000.0;
                    if guest_changed {
                        latency.record_present(input.last_input_at(), done);
                    }
                    fps_frames += 1;
                    let win_elapsed = done.duration_since(fps_window_start);
                    if win_elapsed >= Duration::from_millis(500) {
                        fps_ema = f64::from(fps_frames) / win_elapsed.as_secs_f64();
                        fps_frames = 0;
                        fps_window_start = done;
                    }
                    last_present = done;
                    need_present = false;
                }
                Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                    let w = shared.surface_w.load(Ordering::Acquire);
                    let h = shared.surface_h.load(Ordering::Acquire);
                    gpu.reconfigure(w, h);
                }
                Err(wgpu::SurfaceError::OutOfMemory) => {
                    log::error!("wgpu surface out of memory; stopping render thread");
                    break;
                }
                Err(wgpu::SurfaceError::Timeout | wgpu::SurfaceError::Other) => {}
            }
        } else {
            // Pace polling at ~2 ms while input or frames are active (~8 ms
            // when quiet, ~50 ms after 2 s idle) using a high-resolution waitable timer on
            // Windows so sleeps do not quantize to the 15.6 ms OS system tick.
            let since_present = now.duration_since(last_present);
            let recent_input = input
                .last_input_at()
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(250));
            let wait = if recent_input || since_present < Duration::from_millis(200) {
                Duration::from_millis(2)
            } else if since_present < Duration::from_secs(2) {
                Duration::from_millis(8)
            } else {
                // Nothing has been drawn for 2 s. Input wakes the loop at once (`notify`), so only a frame
                // the guest starts by itself (a notification, a video) waits for the next tick. Every tick
                // asks the hypervisor for the dirty-page bitmap, about 150 us each: 16 ms ticks were 1 % of a
                // core on an idle desktop.
                Duration::from_millis(50)
            };
            #[cfg(windows)]
            {
                if let Some(timer) = &hires_timer {
                    timer.wait_or_event(&shared.wake_event, wait);
                } else {
                    shared.wake_event.wait_timeout(wait);
                }
            }
            #[cfg(not(windows))]
            {
                let guard = shared.wake_mu.lock().unwrap();
                let _ = shared.wake_cv.wait_timeout(guard, wait).unwrap();
            }
        }
    }
}

#[cfg(windows)]
mod os_wait {
    use std::io;
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
        SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows::core::PCWSTR;

    struct Handle(HANDLE);

    // SAFETY: Win32 event and waitable timer handles are thread-safe kernel objects
    // closed exactly once on drop.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: We uniquely own this handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// Auto-reset wakeup event for lock-free renderer notifications.
    pub(super) struct WakeEvent(Handle);

    impl WakeEvent {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: Unnamed auto-reset event, initially unsignaled.
            let h = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(io::Error::other)?;
            Ok(Self(Handle(h)))
        }

        pub(super) fn set(&self) {
            // SAFETY: Handle stays valid for `&self`'s lifetime.
            let _ = unsafe { SetEvent(self.0.0) };
        }

        pub(super) fn wait_timeout(&self, dur: Duration) {
            let ms = dur.as_millis().min(u32::MAX as u128) as u32;
            // SAFETY: Handle stays valid for `&self`'s lifetime.
            let _ = unsafe { WaitForSingleObject(self.0.0, ms) };
        }
    }

    /// High-resolution waitable timer (~0.5 ms granularity on Windows 10/11).
    pub(super) struct HiResTimer(Handle);

    impl HiResTimer {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: Request high-resolution timer; fall back to standard timer if unsupported.
            let h = unsafe {
                CreateWaitableTimerExW(
                    None,
                    PCWSTR::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .or_else(|_| unsafe {
                CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0)
            })
            .map_err(io::Error::other)?;
            Ok(Self(Handle(h)))
        }

        pub(super) fn wait_or_event(&self, wake: &WakeEvent, dur: Duration) {
            let units = dur.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
            let due = -units; // negative = relative to now
            let handles = [self.0.0, wake.0.0];
            // SAFETY: Both handles and `due` live for the duration of the calls.
            unsafe {
                let _ = SetWaitableTimer(self.0.0, &due, 0, None, None, false);
                let _ = WaitForMultipleObjects(&handles, false, INFINITE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_present_mode_prefers_mailbox_then_immediate_then_fifo() {
        assert_eq!(
            choose_present_mode(&[wgpu::PresentMode::Fifo, wgpu::PresentMode::Mailbox]),
            wgpu::PresentMode::Mailbox
        );
        assert_eq!(
            choose_present_mode(&[wgpu::PresentMode::Fifo, wgpu::PresentMode::Immediate]),
            wgpu::PresentMode::Immediate
        );
        assert_eq!(
            choose_present_mode(&[wgpu::PresentMode::Fifo]),
            wgpu::PresentMode::Fifo
        );
    }

    #[test]
    fn latency_tracker_records_unique_inputs_and_computes_p95() {
        let mut tracker = LatencyTracker::default();
        let base = Instant::now();
        for i in 1..=20u64 {
            let input_at = base + Duration::from_millis(i * 100);
            let present_at = input_at + Duration::from_millis(i);
            tracker.record_present(Some(input_at), present_at);
            // Duplicate present for same input is ignored.
            tracker.record_present(Some(input_at), present_at + Duration::from_millis(50));
        }
        assert_eq!(tracker.last_ms(), Some(20.0));
        assert_eq!(tracker.p95_ms(), Some(19.0));
    }

    #[cfg(windows)]
    #[test]
    fn hires_timer_wakes_promptly_on_timeout_and_event() {
        let timer = os_wait::HiResTimer::new().expect("hires timer");
        let wake = os_wait::WakeEvent::new().expect("wake event");

        // Pre-signaled event wakes immediately instead of waiting 500 ms.
        wake.set();
        let t0 = Instant::now();
        timer.wait_or_event(&wake, Duration::from_millis(500));
        assert!(t0.elapsed() < Duration::from_millis(50));

        // 2 ms timeout should not quantize to the 15.6 ms OS system tick.
        let t1 = Instant::now();
        timer.wait_or_event(&wake, Duration::from_millis(2));
        assert!(t1.elapsed() < Duration::from_millis(12));
    }
}
