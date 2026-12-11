//! GPU-accelerated NV12 -> RGB renderer, `egui` HUD overlay, and client input capture (`wgpu` + `winit`).

use crate::scancode::keycode_to_scancode;
use crate::theme;
use crate::ui::{render_hud_overlay, HudAction, HudState};
use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use oxideplay_capture::FrameMailbox;
use oxideplay_codec::Nv12Frame;
use oxideplay_proto::{InputEvent, InputPermissions, MouseButton, StatsSnapshot};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use wgpu::util::DeviceExt;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    DeviceEvent, DeviceId, ElementState, KeyEvent, MouseButton as WinitMouseButton,
    MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

/// Actions triggered from the in-stream HUD back to the client network session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamAction {
    ForceKeyframe,
}

/// Live telemetry shown in the window title bar and in-stream `egui` HUD overlay.
#[derive(Debug, Clone, Default)]
pub struct WindowTelemetry {
    pub mode_label: String,
    pub codec_label: String,
    pub stats: StatsSnapshot,
    pub rtt_ms: Option<f32>,
    pub pli_requests: u64,
    pub permissions: InputPermissions,
    pub video_width: u32,
    pub video_height: u32,
    pub audio_enabled: bool,
    pub audio_bitrate_kbps: f32,
    pub audio_underruns: u64,
    pub audio_plc: u64,
    pub abr_target_bps: Option<u32>,
    pub abr_decreases: u32,
    pub abr_increases: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    pub low_power: bool,
    pub hide_hints: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    scale: [f32; 2],
    _pad: [f32; 2],
}

pub(crate) struct EguiRenderInput<'a> {
    pub paint_jobs: &'a [egui::ClippedPrimitive],
    pub textures_delta: &'a egui::TexturesDelta,
    pub pixels_per_point: f32,
}

pub(crate) struct EguiOverlayState {
    pub ctx: egui::Context,
    winit_state: egui_winit::State,
}

impl EguiOverlayState {
    pub fn new(window: &Window, max_texture_side: usize) -> Self {
        let ctx = egui::Context::default();
        theme::apply_oxideplay_theme(&ctx);
        let winit_state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            None,
            Some(max_texture_side),
        );
        Self { ctx, winit_state }
    }

    pub fn on_window_event(
        &mut self,
        window: &Window,
        event: &WindowEvent,
    ) -> egui_winit::EventResponse {
        self.winit_state.on_window_event(window, event)
    }

    pub fn run(
        &mut self,
        window: &Window,
        mut build_ui: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let raw_input = self.winit_state.take_egui_input(window);
        let full_output = self.ctx.run(raw_input, |ctx| build_ui(ctx));
        self.winit_state
            .handle_platform_output(window, full_output.platform_output.clone());
        full_output
    }
}

pub(crate) struct GpuState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pub config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    y_texture: wgpu::Texture,
    uv_texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    pub video_width: u32,
    pub video_height: u32,
    egui_renderer: egui_wgpu::Renderer,
    last_reconfigure: Instant,
}

impl GpuState {
    pub fn new(
        window: Arc<Window>,
        video_width: u32,
        video_height: u32,
        opts: RenderOptions,
    ) -> Result<Self> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });

        let surface = instance
            .create_surface(window.clone())
            .context("create wgpu surface")?;

        let primary_pref = if opts.low_power {
            wgpu::PowerPreference::LowPower
        } else {
            wgpu::PowerPreference::HighPerformance
        };
        let fallback_pref = if opts.low_power {
            wgpu::PowerPreference::HighPerformance
        } else {
            wgpu::PowerPreference::LowPower
        };

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: primary_pref,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: fallback_pref,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            }))
        })
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: true,
            }))
        })
        .context("request wgpu adapter (all tiers failed)")?;

        info!(
            adapter = ?adapter.get_info(),
            low_power = opts.low_power,
            "Selected wgpu adapter"
        );

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("oxideplay-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .context("request wgpu device")?;

        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let present_mode = if opts.low_power && caps.present_modes.contains(&wgpu::PresentMode::Fifo)
        {
            wgpu::PresentMode::Fifo
        } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let uniforms = compute_aspect_uniforms(width, height, video_width, video_height);
        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("aspect-uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (y_texture, uv_texture, sampler, bind_group_layout, bind_group) =
            create_nv12_resources(&device, &uniform_buf, video_width, video_height);

        let pipeline = create_nv12_pipeline(&device, format, &bind_group_layout);
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, true);

        drop(sampler);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            uniform_buf,
            y_texture,
            uv_texture,
            bind_group,
            video_width: video_width.max(2),
            video_height: video_height.max(2),
            egui_renderer,
            last_reconfigure: Instant::now(),
        })
    }

    pub fn max_texture_side(&self) -> usize {
        self.device.limits().max_texture_dimension_2d as usize
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.update_uniforms();
    }

    pub fn set_video_dimensions(&mut self, width: u32, height: u32) {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        if w == self.video_width && h == self.video_height {
            return;
        }
        self.video_width = w;
        self.video_height = h;
        let (y_tex, uv_tex, _sampler, _layout, bg) =
            create_nv12_resources(&self.device, &self.uniform_buf, w, h);
        self.y_texture = y_tex;
        self.uv_texture = uv_tex;
        self.bind_group = bg;
        self.update_uniforms();
    }

    fn update_uniforms(&self) {
        let uniforms = compute_aspect_uniforms(
            self.config.width,
            self.config.height,
            self.video_width,
            self.video_height,
        );
        self.queue
            .write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));
    }

    pub fn upload_nv12(&mut self, frame: &Nv12Frame) -> Result<()> {
        if frame.width != self.video_width || frame.height != self.video_height {
            self.set_video_dimensions(frame.width, frame.height);
        }

        let (y_plane, uv_plane) = frame.planes()?;
        let w = frame.width;
        let h = frame.height;

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.y_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            y_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.uv_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            uv_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h / 2),
            },
            wgpu::Extent3d {
                width: w / 2,
                height: h / 2,
                depth_or_array_layers: 1,
            },
        );

        Ok(())
    }

    pub fn render_frame(
        &mut self,
        draw_video: bool,
        egui_input: Option<EguiRenderInput<'_>>,
    ) -> Result<()> {
        if self.config.width == 0 || self.config.height == 0 {
            return Ok(());
        }
        let output = match self.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return Ok(());
            }
            Err(wgpu::SurfaceError::Timeout) => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let suboptimal = output.suboptimal;

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("oxideplay-frame-encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nv12-base-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.051,
                            g: 0.063,
                            b: 0.090,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            if draw_video {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        let mut extra_cmds = Vec::new();
        if let Some(egui_in) = egui_input {
            for (id, delta) in &egui_in.textures_delta.set {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }

            let screen_desc = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [self.config.width.max(1), self.config.height.max(1)],
                pixels_per_point: egui_in.pixels_per_point.max(0.5),
            };
            extra_cmds = self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                egui_in.paint_jobs,
                &screen_desc,
            );

            {
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui-hud-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                });
                let mut static_pass = pass.forget_lifetime();
                self.egui_renderer
                    .render(&mut static_pass, egui_in.paint_jobs, &screen_desc);
            }

            self.queue
                .submit(extra_cmds.into_iter().chain(std::iter::once(encoder.finish())));
            output.present();

            for id in &egui_in.textures_delta.free {
                self.egui_renderer.free_texture(id);
            }
        } else {
            let _ = extra_cmds;
            self.queue.submit(std::iter::once(encoder.finish()));
            output.present();
        }

        if suboptimal && self.last_reconfigure.elapsed() >= Duration::from_millis(500) {
            self.last_reconfigure = Instant::now();
            self.surface.configure(&self.device, &self.config);
        }

        Ok(())
    }
}

fn create_nv12_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nv12-shader"),
        source: wgpu::ShaderSource::Wgsl(include_str!("nv12.wgsl").into()),
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nv12-pipeline-layout"),
        bind_group_layouts: &[bind_group_layout],
        push_constant_ranges: &[],
    });

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nv12-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

fn create_nv12_resources(
    device: &wgpu::Device,
    uniform_buf: &wgpu::Buffer,
    width: u32,
    height: u32,
) -> (
    wgpu::Texture,
    wgpu::Texture,
    wgpu::Sampler,
    wgpu::BindGroupLayout,
    wgpu::BindGroup,
) {
    let w = width.max(2);
    let h = height.max(2);

    let y_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nv12-y-texture"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });

    let uv_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nv12-uv-texture"),
        size: wgpu::Extent3d {
            width: w / 2,
            height: h / 2,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rg8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });

    let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let uv_view = uv_texture.create_view(&wgpu::TextureViewDescriptor::default());

    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("nv12-sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nv12-bind-group-layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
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
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });

    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("nv12-bind-group"),
        layout: &bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&y_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&uv_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });

    (y_texture, uv_texture, sampler, bind_group_layout, bind_group)
}

fn compute_aspect_uniforms(win_w: u32, win_h: u32, vid_w: u32, vid_h: u32) -> Uniforms {
    let wa = (win_w.max(1) as f32) / (win_h.max(1) as f32);
    let va = (vid_w.max(1) as f32) / (vid_h.max(1) as f32);
    let scale = if wa > va {
        [va / wa, 1.0]
    } else {
        [1.0, wa / va]
    };
    Uniforms {
        scale,
        _pad: [0.0, 0.0],
    }
}

/// Maps window client coordinates `(x, y)` through the letterboxed video rect into `0..=65535`.
pub fn map_cursor_to_video_norm(
    x: f64,
    y: f64,
    win_w: u32,
    win_h: u32,
    vid_w: u32,
    vid_h: u32,
) -> Option<(u16, u16)> {
    if win_w == 0 || win_h == 0 || vid_w == 0 || vid_h == 0 {
        return None;
    }
    let ww = f64::from(win_w);
    let wh = f64::from(win_h);
    let wa = ww / wh;
    let va = f64::from(vid_w) / f64::from(vid_h);
    let (sx, sy) = if wa > va { (va / wa, 1.0) } else { (1.0, wa / va) };

    let rect_w = ww * sx;
    let rect_h = wh * sy;
    let left = (ww - rect_w) * 0.5;
    let top = (wh - rect_h) * 0.5;

    let nx = (x - left) / rect_w;
    let ny = (y - top) / rect_h;
    const EPS: f64 = 1e-6;
    if !(-EPS..=1.0 + EPS).contains(&nx) || !(-EPS..=1.0 + EPS).contains(&ny) {
        return None;
    }
    let x_norm = (nx.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let y_norm = (ny.clamp(0.0, 1.0) * 65535.0).round() as u16;
    Some((x_norm, y_norm))
}

fn map_winit_mouse_button(btn: WinitMouseButton) -> Option<MouseButton> {
    match btn {
        WinitMouseButton::Left => Some(MouseButton::Left),
        WinitMouseButton::Right => Some(MouseButton::Right),
        WinitMouseButton::Middle => Some(MouseButton::Middle),
        WinitMouseButton::Back => Some(MouseButton::Back),
        WinitMouseButton::Forward => Some(MouseButton::Forward),
        WinitMouseButton::Other(_) => None,
    }
}

pub(crate) struct StreamInteraction {
    pub hud: HudState,
    pub window_focused: bool,
    pub mouse_locked: bool,
    pub fullscreen: bool,
    pub hide_hints: bool,
    ctrl_left: bool,
    ctrl_right: bool,
    alt_left: bool,
    alt_right: bool,
    shift_left: bool,
    shift_right: bool,
    last_abs_sent: Option<(u16, u16, Instant)>,
    latest_cursor_norm: Option<(u16, u16)>,
}

impl StreamInteraction {
    pub fn new(hud_visible: bool, hide_hints: bool) -> Self {
        Self {
            hud: HudState {
                visible: hud_visible,
                expanded: false,
            },
            window_focused: true,
            mouse_locked: false,
            fullscreen: false,
            hide_hints,
            ctrl_left: false,
            ctrl_right: false,
            alt_left: false,
            alt_right: false,
            shift_left: false,
            shift_right: false,
            last_abs_sent: None,
            latest_cursor_norm: None,
        }
    }

    pub fn toggle_fullscreen(&mut self, window: Option<&Window>) {
        let Some(win) = window else {
            return;
        };
        let next = !self.fullscreen;
        win.set_fullscreen(if next {
            Some(Fullscreen::Borderless(None))
        } else {
            None
        });
        self.fullscreen = next;
    }

    pub fn ctrl_held(&self) -> bool {
        self.ctrl_left || self.ctrl_right
    }

    pub fn alt_held(&self) -> bool {
        self.alt_left || self.alt_right
    }

    pub fn shift_held(&self) -> bool {
        self.shift_left || self.shift_right
    }

    pub fn clear_modifiers(&mut self) {
        self.ctrl_left = false;
        self.ctrl_right = false;
        self.alt_left = false;
        self.alt_right = false;
        self.shift_left = false;
        self.shift_right = false;
    }

    pub fn set_mouse_lock(
        &mut self,
        window: Option<&Window>,
        telemetry: &Arc<Mutex<WindowTelemetry>>,
        input_tx: Option<&mpsc::Sender<InputEvent>>,
        lock: bool,
    ) {
        let Some(win) = window else {
            self.mouse_locked = false;
            return;
        };

        if lock {
            let allow_mouse = telemetry
                .lock()
                .map(|t| t.permissions.allow_mouse)
                .unwrap_or(false);
            if input_tx.is_none() || !allow_mouse {
                return;
            }
            let grabbed = win
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined));
            if let Err(err) = grabbed {
                warn!(error = %err, "Failed to lock cursor");
                return;
            }
            win.set_cursor_visible(false);
            self.mouse_locked = true;
            info!("3D Relative Mouse Lock ENABLED (press Ctrl+Alt+G to unlock)");
        } else if self.mouse_locked {
            let _ = win.set_cursor_grab(CursorGrabMode::None);
            win.set_cursor_visible(true);
            self.mouse_locked = false;
            if let Some(tx) = input_tx {
                let _ = tx.try_send(InputEvent::ReleaseAll);
            }
            info!("3D Relative Mouse Lock DISABLED");
        }
    }

    /// Processes keyboard/mouse events intended for the remote host; returns `true` if the user
    /// requested to disconnect/close the active stream window (`Esc` while cursor unlocked).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_stream_input(
        &mut self,
        window: Option<&Window>,
        gpu: &GpuState,
        telemetry: &Arc<Mutex<WindowTelemetry>>,
        input_tx: Option<&mpsc::Sender<InputEvent>>,
        event: &WindowEvent,
        egui_consumed: bool,
        egui_wants_kb: bool,
        egui_wants_ptr: bool,
    ) -> bool {
        match event {
            WindowEvent::Focused(focused) => {
                self.window_focused = *focused;
                if !focused {
                    self.clear_modifiers();
                    self.set_mouse_lock(window, telemetry, input_tx, false);
                    if let Some(tx) = input_tx {
                        let _ = tx.try_send(InputEvent::ReleaseAll);
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(code),
                        state,
                        repeat,
                        ..
                    },
                ..
            } => {
                let pressed = *state == ElementState::Pressed;
                match code {
                    KeyCode::ControlLeft => self.ctrl_left = pressed,
                    KeyCode::ControlRight => self.ctrl_right = pressed,
                    KeyCode::AltLeft => self.alt_left = pressed,
                    KeyCode::AltRight => self.alt_right = pressed,
                    KeyCode::ShiftLeft => self.shift_left = pressed,
                    KeyCode::ShiftRight => self.shift_right = pressed,
                    _ => {}
                }

                // Toggle 3D Relative Mouse Lock on Ctrl+Alt+G.
                if pressed
                    && !repeat
                    && *code == KeyCode::KeyG
                    && self.ctrl_held()
                    && self.alt_held()
                {
                    if let Some(tx) = input_tx {
                        let _ = tx.try_send(InputEvent::ReleaseAll);
                    }
                    let next = !self.mouse_locked;
                    self.set_mouse_lock(window, telemetry, input_tx, next);
                    return false;
                }

                // Borderless fullscreen toggle on F11 or Alt+Enter.
                if pressed
                    && !repeat
                    && ((*code == KeyCode::F11 && !self.ctrl_held() && !self.alt_held())
                        || (*code == KeyCode::Enter && self.alt_held() && !self.ctrl_held()))
                {
                    if let Some(tx) = input_tx {
                        let _ = tx.try_send(InputEvent::ReleaseAll);
                    }
                    self.toggle_fullscreen(window);
                    return false;
                }

                // HUD hotkeys: F3 or Ctrl+Alt+O expands/collapses; Shift+F3 toggles visibility.
                if pressed
                    && !repeat
                    && ((*code == KeyCode::F3 && !self.ctrl_held() && !self.alt_held())
                        || (*code == KeyCode::KeyO && self.ctrl_held() && self.alt_held()))
                {
                    if *code == KeyCode::F3 && self.shift_held() {
                        self.hud.visible = !self.hud.visible;
                    } else {
                        self.hud.visible = true;
                        self.hud.expanded = !self.hud.expanded;
                    }
                    return false;
                }

                // When not in 3D lock and egui isn't focused on a widget, Escape disconnects/closes.
                if pressed && !self.mouse_locked && !egui_wants_kb && *code == KeyCode::Escape {
                    return true;
                }

                if self.window_focused && (!egui_wants_kb || self.mouse_locked) {
                    if let Some((scancode, extended)) = keycode_to_scancode(*code) {
                        if let Some(tx) = input_tx {
                            let _ = tx.try_send(InputEvent::Key {
                                scancode,
                                extended,
                                pressed,
                            });
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if !self.mouse_locked && self.window_focused && !egui_consumed && !egui_wants_ptr {
                    if let Some((x_norm, y_norm)) = map_cursor_to_video_norm(
                        position.x,
                        position.y,
                        gpu.config.width,
                        gpu.config.height,
                        gpu.video_width,
                        gpu.video_height,
                    ) {
                        self.latest_cursor_norm = Some((x_norm, y_norm));
                        let now = Instant::now();
                        let should_send = match self.last_abs_sent {
                            None => true,
                            Some((px, py, at)) => {
                                (x_norm, y_norm) != (px, py)
                                    && now.saturating_duration_since(at) >= Duration::from_millis(8)
                            }
                        };
                        if should_send {
                            if let Some(tx) = input_tx {
                                let _ = tx.try_send(InputEvent::MouseMoveAbsolute { x_norm, y_norm });
                                self.last_abs_sent = Some((x_norm, y_norm, now));
                            }
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.window_focused && (!egui_wants_ptr && !egui_consumed || self.mouse_locked) {
                    if let Some(btn) = map_winit_mouse_button(*button) {
                        if let Some(tx) = input_tx {
                            if !self.mouse_locked {
                                if let Some((cx, cy)) = self.latest_cursor_norm {
                                    let needs_flush = self
                                        .last_abs_sent
                                        .map(|(px, py, _)| (px, py) != (cx, cy))
                                        .unwrap_or(true);
                                    if needs_flush {
                                        let _ = tx.try_send(InputEvent::MouseMoveAbsolute {
                                            x_norm: cx,
                                            y_norm: cy,
                                        });
                                        self.last_abs_sent = Some((cx, cy, Instant::now()));
                                    }
                                }
                            }
                            let _ = tx.try_send(InputEvent::MouseButton {
                                button: btn,
                                pressed: *state == ElementState::Pressed,
                            });
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. }
                if self.window_focused
                    && (!egui_wants_ptr && !egui_consumed || self.mouse_locked) =>
            {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => ((x * 120.0).round(), (y * 120.0).round()),
                    MouseScrollDelta::PixelDelta(pos) => {
                        (pos.x.round() as f32, pos.y.round() as f32)
                    }
                };
                let delta_x = dx.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                let delta_y = dy.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                if delta_x != 0 || delta_y != 0 {
                    if let Some(tx) = input_tx {
                        let _ = tx.try_send(InputEvent::MouseWheel { delta_x, delta_y });
                    }
                }
            }
            _ => {}
        }
        false
    }

    pub fn handle_device_event(&self, event: &DeviceEvent, input_tx: Option<&mpsc::Sender<InputEvent>>) {
        if !self.mouse_locked || !self.window_focused {
            return;
        }
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            let rx = dx.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            let ry = dy.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            if rx != 0 || ry != 0 {
                if let Some(tx) = input_tx {
                    let _ = tx.try_send(InputEvent::MouseMoveRelative { dx: rx, dy: ry });
                }
            }
        }
    }
}

pub(crate) fn format_stream_window_title(
    tel: &WindowTelemetry,
    mouse_locked: bool,
    hide_hints: bool,
) -> String {
    let mbps = tel.stats.bitrate_kbps / 1000.0;
    let lock_tag = if hide_hints {
        if mouse_locked {
            " | 3D ЗАХВАТ"
        } else {
            ""
        }
    } else if mouse_locked {
        " | 3D ЗАХВАТ (Ctrl+Alt+G)"
    } else if tel.permissions.allow_mouse {
        " | Ctrl+Alt+G: 3D | F3: HUD | F11: Экран"
    } else {
        " | F3: HUD | F11: Экран"
    };
    if let Some(rtt) = tel.rtt_ms {
        format!(
            "OxidePlay [{}] [{}]{} | {:.1} FPS | Пинг {:.1} мс | Декод {:.1} мс | {:.2} Мбит/с | PLI {} | {}",
            tel.mode_label,
            crate::ui::permissions_label_ru(tel.permissions),
            lock_tag,
            tel.stats.fps,
            rtt,
            tel.stats.decode.avg,
            mbps,
            tel.pli_requests,
            tel.codec_label
        )
    } else {
        format!(
            "OxidePlay [{}]{} | {:.1} FPS | Захват {:.1} мс Цвет {:.1} мс Кодек {:.1} мс Декод {:.1} мс | {:.2} Мбит/с | {}",
            tel.mode_label,
            lock_tag,
            tel.stats.fps,
            tel.stats.capture.avg,
            tel.stats.color.avg,
            tel.stats.encode.avg,
            tel.stats.decode.avg,
            mbps,
            tel.codec_label
        )
    }
}

struct Nv12WindowApp {
    initial_width: u32,
    initial_height: u32,
    render_opts: RenderOptions,
    render_mailbox: FrameMailbox<Nv12Frame>,
    telemetry: Arc<Mutex<WindowTelemetry>>,
    running: Arc<AtomicBool>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    action_tx: Option<mpsc::Sender<StreamAction>>,
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    egui_state: Option<EguiOverlayState>,
    interaction: StreamInteraction,
    last_redraw: Instant,
    last_title_update: Instant,
}

impl ApplicationHandler for Nv12WindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = Window::default_attributes()
            .with_title("OxidePlay | Инициализация...")
            .with_inner_size(LogicalSize::new(1280.0, 720.0));

        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                match GpuState::new(
                    win.clone(),
                    self.initial_width,
                    self.initial_height,
                    self.render_opts,
                ) {
                    Ok(gpu) => {
                        let egui_state = EguiOverlayState::new(&win, gpu.max_texture_side());
                        self.gpu = Some(gpu);
                        self.egui_state = Some(egui_state);
                        self.window = Some(win);
                    }
                    Err(err) => {
                        error!(error = %err, "Failed to initialize wgpu state");
                        self.running.store(false, Ordering::Release);
                        event_loop.exit();
                    }
                }
            }
            Err(err) => {
                error!(error = %err, "Failed to create winit window");
                self.running.store(false, Ordering::Release);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(win) = self.window.clone() else {
            return;
        };

        if let WindowEvent::CloseRequested = &event {
            self.interaction.set_mouse_lock(
                Some(&win),
                &self.telemetry,
                self.input_tx.as_ref(),
                false,
            );
            if let Some(tx) = &self.input_tx {
                let _ = tx.try_send(InputEvent::ReleaseAll);
            }
            self.running.store(false, Ordering::Release);
            self.render_mailbox.close();
            event_loop.exit();
            return;
        }

        if let WindowEvent::Resized(new_size) = &event {
            if let Some(gpu) = &mut self.gpu {
                gpu.resize(new_size.width, new_size.height);
            }
        }

        if let WindowEvent::RedrawRequested = &event {
            let mut hud_action = HudAction::None;
            self.last_redraw = Instant::now();
            if let (Some(gpu), Some(egui_st)) = (&mut self.gpu, &mut self.egui_state) {
                if let Some(frame) = self.render_mailbox.try_recv() {
                    if let Err(err) = gpu.upload_nv12(&frame) {
                        error!(error = %err, "Failed to upload NV12 frame");
                    }
                }
                let tel_snapshot = self.telemetry.lock().map(|g| g.clone()).unwrap_or_default();
                let locked = self.interaction.mouse_locked;
                let fs = self.interaction.fullscreen;
                let hide_hints = self.interaction.hide_hints;
                let hud = &mut self.interaction.hud;
                let full_out = egui_st.run(&win, |ctx| {
                    hud_action = render_hud_overlay(ctx, &tel_snapshot, locked, fs, hide_hints, hud);
                });
                let ppp = full_out.pixels_per_point;
                let paint_jobs = egui_st.ctx.tessellate(full_out.shapes, ppp);
                let egui_in = EguiRenderInput {
                    paint_jobs: &paint_jobs,
                    textures_delta: &full_out.textures_delta,
                    pixels_per_point: ppp,
                };
                if let Err(err) = gpu.render_frame(true, Some(egui_in)) {
                    error!(error = %err, "Render error");
                }
            }

            match hud_action {
                HudAction::None => {}
                HudAction::ToggleMouseLock => {
                    let next = !self.interaction.mouse_locked;
                    self.interaction.set_mouse_lock(
                        Some(&win),
                        &self.telemetry,
                        self.input_tx.as_ref(),
                        next,
                    );
                }
                HudAction::ToggleFullscreen => {
                    self.interaction.toggle_fullscreen(Some(&win));
                }
                HudAction::ForceKeyframe => {
                    if let Some(tx) = &self.action_tx {
                        let _ = tx.try_send(StreamAction::ForceKeyframe);
                    }
                }
                HudAction::Disconnect => {
                    self.interaction.set_mouse_lock(
                        Some(&win),
                        &self.telemetry,
                        self.input_tx.as_ref(),
                        false,
                    );
                    if let Some(tx) = &self.input_tx {
                        let _ = tx.try_send(InputEvent::ReleaseAll);
                    }
                    self.running.store(false, Ordering::Release);
                    self.render_mailbox.close();
                    event_loop.exit();
                    return;
                }
            }

            if self.last_title_update.elapsed() >= Duration::from_millis(250) {
                self.last_title_update = Instant::now();
                if let Ok(tel) = self.telemetry.lock() {
                    win.set_title(&format_stream_window_title(
                        &tel,
                        self.interaction.mouse_locked,
                        self.interaction.hide_hints,
                    ));
                }
            }
            return;
        }

        let (egui_consumed, egui_wants_kb, egui_wants_ptr) = if !self.interaction.mouse_locked {
            if let Some(egui_st) = &mut self.egui_state {
                let resp = egui_st.on_window_event(&win, &event);
                (
                    resp.consumed,
                    egui_st.ctx.wants_keyboard_input(),
                    egui_st.ctx.wants_pointer_input(),
                )
            } else {
                (false, false, false)
            }
        } else {
            (false, false, false)
        };

        if let Some(gpu) = &self.gpu {
            if self.interaction.handle_stream_input(
                Some(&win),
                gpu,
                &self.telemetry,
                self.input_tx.as_ref(),
                &event,
                egui_consumed,
                egui_wants_kb,
                egui_wants_ptr,
            ) {
                if let Some(tx) = &self.input_tx {
                    let _ = tx.try_send(InputEvent::ReleaseAll);
                }
                self.running.store(false, Ordering::Release);
                self.render_mailbox.close();
                event_loop.exit();
            }
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        self.interaction
            .handle_device_event(&event, self.input_tx.as_ref());
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.running.load(Ordering::Acquire) {
            self.interaction.set_mouse_lock(
                self.window.as_deref(),
                &self.telemetry,
                self.input_tx.as_ref(),
                false,
            );
            event_loop.exit();
            return;
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(8),
        ));
        if self.render_mailbox.has_pending()
            || self.last_redraw.elapsed() >= Duration::from_millis(33)
        {
            if let Some(win) = &self.window {
                win.request_redraw();
            }
        }
    }
}

/// Runs the native `winit` + `wgpu` NV12 display window with HUD overlay until closed or `Esc` is pressed.
#[allow(clippy::too_many_arguments)]
pub fn run_window(
    initial_width: u32,
    initial_height: u32,
    render_opts: RenderOptions,
    render_mailbox: FrameMailbox<Nv12Frame>,
    telemetry: Arc<Mutex<WindowTelemetry>>,
    running: Arc<AtomicBool>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    action_tx: Option<mpsc::Sender<StreamAction>>,
) -> Result<()> {
    let event_loop = EventLoop::new().context("create winit EventLoop")?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(8),
    ));

    let mut app = Nv12WindowApp {
        initial_width,
        initial_height,
        render_opts,
        render_mailbox,
        telemetry,
        running,
        input_tx,
        action_tx,
        window: None,
        gpu: None,
        egui_state: None,
        interaction: StreamInteraction::new(true, render_opts.hide_hints),
        last_redraw: Instant::now(),
        last_title_update: Instant::now(),
    };

    event_loop.run_app(&mut app).context("run winit EventLoop")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_cursor_mapping_ignores_bars_and_normalizes_video_rect() {
        // 16:9 video (1280x720) inside a tall 1280x1000 window -> vertical letterbox bars.
        // Expected video height = 720, top bar = 140px, bottom bar starts at 860px.
        assert_eq!(map_cursor_to_video_norm(640.0, 50.0, 1280, 1000, 1280, 720), None);
        assert_eq!(map_cursor_to_video_norm(640.0, 950.0, 1280, 1000, 1280, 720), None);
        assert_eq!(
            map_cursor_to_video_norm(0.0, 140.0, 1280, 1000, 1280, 720),
            Some((0, 0))
        );
        let center = map_cursor_to_video_norm(640.0, 500.0, 1280, 1000, 1280, 720).unwrap();
        assert!((center.0 as i32 - 32768).abs() <= 1);
        assert!((center.1 as i32 - 32768).abs() <= 1);
    }

    #[test]
    fn nv12_wgsl_shader_and_pipeline_validate() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .expect("headlessly request wgpu adapter");

        let (device, _queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("oxideplay-test-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .expect("create wgpu test device");

        device.push_error_scope(wgpu::ErrorFilter::Validation);

        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("test-uniforms"),
            contents: bytemuck::bytes_of(&Uniforms {
                scale: [1.0, 1.0],
                _pad: [0.0, 0.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (_y, _uv, _sampler, layout, _bg) =
            create_nv12_resources(&device, &uniform_buf, 1280, 720);
        let _pipeline = create_nv12_pipeline(&device, wgpu::TextureFormat::Bgra8Unorm, &layout);
        device.poll(wgpu::Maintain::Wait);

        let err = pollster::block_on(device.pop_error_scope());
        assert!(err.is_none(), "wgpu validation error: {err:?}");
    }
}
