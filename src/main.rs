use anyhow::Result;
use std::sync::Arc;
use tracing::{error, info, warn};
use wgpu::util::DeviceExt;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};
use xreal_capture::window_capture::{enumerate_app_windows, WindowCapturer, WindowInfo};
use xreal_config::{AppConfig, PanelConfig};
use xreal_imu::ImuClient;
use xreal_input::mouse::InteractionManager;
use xreal_input::PanelAction;
use xreal_renderer::camera::Camera;
use xreal_renderer::scene::Scene;
use xreal_renderer::stereo::{PanelGpuResources, StereoRenderer};

/// Application state.
struct App {
    config: AppConfig,
    imu_client: ImuClient,
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    interaction: InteractionManager,
    /// Whether to render in SBS stereo mode (true) or mono debug mode (false).
    stereo_mode: bool,
    /// Whether the egui settings overlay is visible.
    settings_visible: bool,
    /// Manual yaw/pitch offsets (arrow keys) for looking around without/with IMU.
    manual_yaw: f32,
    manual_pitch: f32,
    /// Last known cursor position in window pixels.
    cursor_pos: (f32, f32),
    alt_held: bool,
    ctrl_held: bool,
    /// Active 3D panel drag: (panel_index, distance_from_origin).
    dragging_panel: Option<(usize, f32)>,
}

struct GpuState {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    stereo: StereoRenderer,
    scene: Scene,
    panel_resources: Vec<PanelGpuResources>,
    camera: Camera,
    window_capturer: WindowCapturer,
    tracked_windows: Vec<WindowInfo>,
    frame_gens: Vec<u64>,
    /// 0 = 160° Arc, 1 = 270° Wide Wrap, 2 = 360° Full Surround
    workspace_span_mode: u8,
    panel_radius: f32,
    panel_height: f32,
    /// Depth texture for mono rendering (matches window size, not eye size).
    mono_depth: wgpu::TextureView,
    next_upload_idx: usize,
    frame_count: u64,
}

impl GpuState {
    fn span_params(&self) -> (f32, bool, &'static str) {
        match self.workspace_span_mode % 3 {
            0 => (160.0, false, "160° Arc"),
            1 => (270.0, false, "270° Wide"),
            _ => (360.0, true, "360° Surround"),
        }
    }

    fn rebuild_workspace(&mut self, re_enumerate: bool) {
        if re_enumerate {
            self.tracked_windows = enumerate_app_windows(8);
            self.window_capturer.set_windows(self.tracked_windows.clone());
        }

        let (max_arc, full_360, mode_label) = self.span_params();
        let panel_configs = if self.tracked_windows.is_empty() {
            warn!("No open application windows found; open an app and press F2 to refresh");
            PanelConfig::window_ring(
                &[(1920, 1080)],
                self.panel_radius,
                self.panel_height,
                max_arc,
                full_360,
            )
        } else {
            let dims: Vec<(u32, u32)> = self
                .tracked_windows
                .iter()
                .map(|w| (w.width, w.height))
                .collect();
            PanelConfig::window_ring(&dims, self.panel_radius, self.panel_height, max_arc, full_360)
        };

        self.scene = Scene::from_configs(&panel_configs);
        self.panel_resources = panel_configs
            .iter()
            .map(|p| {
                self.stereo.create_panel_resources(
                    &self.device,
                    p.scale,
                    p.curvature,
                    p.curve_segments,
                    p.resolution,
                )
            })
            .collect();
        self.frame_gens = vec![0; self.tracked_windows.len()];

        for (i, w) in self.tracked_windows.iter().enumerate() {
            info!(
                panel = i,
                title = %w.title,
                width = w.width,
                height = w.height,
                "Attached window to 3D panel"
            );
        }
        info!(
            mode = mode_label,
            radius = self.panel_radius,
            height = self.panel_height,
            panels = self.scene.panels.len(),
            "Workspace layout updated"
        );
    }
}

impl App {
    fn new(config: AppConfig, imu_client: ImuClient) -> Self {
        Self {
            config,
            imu_client,
            window: None,
            gpu: None,
            interaction: InteractionManager::new(1920.0, 1080.0),
            stereo_mode: false, // Start in mono for dev; true for glasses output.
            settings_visible: false,
            manual_yaw: 0.0,
            manual_pitch: 0.0,
            cursor_pos: (0.0, 0.0),
            alt_held: false,
            ctrl_held: false,
            dragging_panel: None,
        }
    }
}

/// Find the XREAL One display, preferring 3840x1080 (SBS), then "xreal" name,
/// then any non-primary 1920x1080 display (standard 2D mode).
fn find_xreal_monitor(
    event_loop: &ActiveEventLoop,
) -> Option<(winit::monitor::MonitorHandle, bool)> {
    let primary_name = event_loop.primary_monitor().and_then(|m| m.name());
    let monitors: Vec<_> = event_loop.available_monitors().collect();

    if let Some(m) = monitors.iter().find(|m| {
        let s = m.size();
        s.width == 3840 && s.height == 1080
    }) {
        return Some((m.clone(), true));
    }

    if let Some(m) = monitors.iter().find(|m| {
        m.name()
            .unwrap_or_default()
            .to_lowercase()
            .contains("xreal")
    }) {
        let s = m.size();
        return Some((m.clone(), s.width == 3840 && s.height == 1080));
    }

    if let Some(m) = monitors.iter().find(|m| {
        let s = m.size();
        let is_primary = primary_name.is_some() && m.name() == primary_name;
        !is_primary && s.width == 1920 && s.height == 1080
    }) {
        return Some((m.clone(), false));
    }

    None
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let (attrs, detected_stereo) = if let Some((monitor, is_stereo)) =
            find_xreal_monitor(event_loop)
        {
            let size = monitor.size();
            let name = monitor.name().unwrap_or_default();
            if is_stereo {
                info!(name, width = size.width, height = size.height, "Found XReal display (SBS 3D mode)");
            } else {
                info!(name, width = size.width, height = size.height, "Found XReal display (Standard 2D mode)");
            }
            (
                Window::default_attributes()
                    .with_title("XReal Parallax")
                    .with_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(monitor)))),
                is_stereo,
            )
        } else {
            info!("XReal display not detected yet — running windowed (plug in glasses and press F4 to fullscreen on XReal)");
            (
                Window::default_attributes()
                    .with_title("XReal Parallax")
                    .with_inner_size(PhysicalSize::new(1280u32, 720u32)),
                false,
            )
        };

        self.stereo_mode = detected_stereo;

        let window = Arc::new(event_loop.create_window(attrs).expect("Failed to create window"));
        self.window = Some(window.clone());

        // Initialize wgpu.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12 | wgpu::Backends::VULKAN,
            ..Default::default()
        });

        let surface = instance
            .create_surface(window.clone())
            .expect("Failed to create surface");

        let (device, queue, adapter) = pollster::block_on(async {
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                })
                .await
                .expect("No suitable GPU adapter found");

            info!(name = adapter.get_info().name, "Using GPU");

            let (device, queue) = adapter
                .request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("xreal_device"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default(),
                        memory_hints: Default::default(),
                    },
                    None,
                )
                .await
                .expect("Failed to create device");

            (device, queue, adapter)
        });

        let win_size = window.inner_size();
        let surface_caps = surface.get_capabilities(&adapter);

        // Pick a format that supports COPY_DST (needed for SBS compose).
        let format = surface_caps
            .formats
            .iter()
            .find(|f| f.is_srgb())
            .copied()
            .unwrap_or(surface_caps.formats[0]);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            format,
            width: win_size.width,
            height: win_size.height,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &surface_config);

        // Create stereo renderer.
        let stereo = StereoRenderer::new(&device, format, self.config.ipd_mm);

        // Enumerate open Windows apps and build 3D ring workspace.
        let tracked_windows = enumerate_app_windows(8);
        let window_capturer = WindowCapturer::new(tracked_windows.clone());
        let workspace_span_mode = 0u8; // 160° Arc by default
        let panel_radius = 2.0_f32;
        let panel_height = 0.85_f32;

        let panel_configs = if tracked_windows.is_empty() {
            warn!("No open application windows found; open an app and press F2 to refresh");
            PanelConfig::window_ring(&[(1920, 1080)], panel_radius, panel_height, 160.0, false)
        } else {
            let dims: Vec<(u32, u32)> = tracked_windows.iter().map(|w| (w.width, w.height)).collect();
            PanelConfig::window_ring(&dims, panel_radius, panel_height, 160.0, false)
        };

        for (i, w) in tracked_windows.iter().enumerate() {
            info!(
                panel = i,
                title = %w.title,
                width = w.width,
                height = w.height,
                "Attached window to 3D panel"
            );
        }

        // Create scene from window ring.
        let scene = Scene::from_configs(&panel_configs);

        // Create GPU resources for each panel.
        let panel_resources: Vec<PanelGpuResources> = panel_configs
            .iter()
            .map(|p| {
                stereo.create_panel_resources(
                    &device,
                    p.scale,
                    p.curvature,
                    p.curve_segments,
                    p.resolution,
                )
            })
            .collect();

        let frame_gens = vec![0u64; tracked_windows.len()];
        let camera = Camera::new();

        let mono_depth = create_depth_texture(&device, win_size.width, win_size.height);

        let panel_count = scene.panels.len();
        self.gpu = Some(GpuState {
            device,
            queue,
            surface,
            surface_config,
            stereo,
            scene,
            panel_resources,
            camera,
            window_capturer,
            tracked_windows,
            frame_gens,
            workspace_span_mode,
            panel_radius,
            panel_height,
            mono_depth,
            next_upload_idx: 0,
            frame_count: 0,
        });

        self.interaction
            .set_window_size(win_size.width as f32, win_size.height as f32);

        info!(
            panels = panel_count,
            "Application initialized"
        );
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                // Save config on exit.
                if let Err(e) = xreal_config::save_config(&self.config) {
                    error!(?e, "Failed to save config");
                }
                event_loop.exit();
            }

            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    if let Some(gpu) = &mut self.gpu {
                        gpu.surface_config.width = size.width;
                        gpu.surface_config.height = size.height;
                        gpu.surface.configure(&gpu.device, &gpu.surface_config);
                        gpu.mono_depth =
                            create_depth_texture(&gpu.device, size.width, size.height);
                        self.interaction
                            .set_window_size(size.width as f32, size.height as f32);
                    }
                }
            }

            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == winit::event::ElementState::Pressed {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::F1) => {
                            self.settings_visible = !self.settings_visible;
                            info!(visible = self.settings_visible, "Settings overlay toggled");
                        }
                        PhysicalKey::Code(KeyCode::F2) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.rebuild_workspace(true);
                            }
                        }
                        PhysicalKey::Code(KeyCode::F3) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.workspace_span_mode = (gpu.workspace_span_mode + 1) % 3;
                                gpu.rebuild_workspace(false);
                            }
                        }
                        PhysicalKey::Code(KeyCode::F4) => {
                            if let (Some(window), Some((monitor, is_stereo))) =
                                (&self.window, find_xreal_monitor(event_loop))
                            {
                                let size = monitor.size();
                                window.set_fullscreen(Some(
                                    winit::window::Fullscreen::Borderless(Some(monitor)),
                                ));
                                self.stereo_mode = is_stereo;
                                info!(
                                    width = size.width,
                                    height = size.height,
                                    stereo = is_stereo,
                                    "Switched fullscreen to XReal display"
                                );
                            } else {
                                warn!("XReal display not detected for F4 fullscreen");
                            }
                        }
                        PhysicalKey::Code(KeyCode::F5) => {
                            self.imu_client.set_zero();
                            self.manual_yaw = 0.0;
                            self.manual_pitch = 0.0;
                        }
                        PhysicalKey::Code(KeyCode::ArrowLeft) => {
                            self.manual_yaw += 0.15;
                        }
                        PhysicalKey::Code(KeyCode::ArrowRight) => {
                            self.manual_yaw -= 0.15;
                        }
                        PhysicalKey::Code(KeyCode::ArrowUp) => {
                            self.manual_pitch = (self.manual_pitch + 0.10).clamp(-1.0, 1.0);
                        }
                        PhysicalKey::Code(KeyCode::ArrowDown) => {
                            self.manual_pitch = (self.manual_pitch - 0.10).clamp(-1.0, 1.0);
                        }
                        PhysicalKey::Code(KeyCode::F9) => {
                            self.stereo_mode = !self.stereo_mode;
                            info!(stereo = self.stereo_mode, "Stereo mode toggled");
                        }
                        PhysicalKey::Code(KeyCode::Equal) | PhysicalKey::Code(KeyCode::NumpadAdd) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.panel_height = (gpu.panel_height + 0.10).clamp(0.4, 1.6);
                                gpu.rebuild_workspace(false);
                            }
                        }
                        PhysicalKey::Code(KeyCode::Minus)
                        | PhysicalKey::Code(KeyCode::NumpadSubtract) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.panel_height = (gpu.panel_height - 0.10).clamp(0.4, 1.6);
                                gpu.rebuild_workspace(false);
                            }
                        }
                        PhysicalKey::Code(KeyCode::BracketLeft) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.panel_radius = (gpu.panel_radius - 0.2).clamp(1.0, 4.0);
                                gpu.rebuild_workspace(false);
                            }
                        }
                        PhysicalKey::Code(KeyCode::BracketRight) => {
                            if let Some(gpu) = &mut self.gpu {
                                gpu.panel_radius = (gpu.panel_radius + 0.2).clamp(1.0, 4.0);
                                gpu.rebuild_workspace(false);
                            }
                        }
                        PhysicalKey::Code(KeyCode::Escape) => {
                            event_loop.exit();
                        }
                        _ => {}
                    }
                }
            }

            WindowEvent::ModifiersChanged(modifiers) => {
                self.alt_held = modifiers.state().alt_key();
                self.ctrl_held = modifiers.state().control_key();
                self.interaction.on_modifiers_changed(modifiers.state());
            }

            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x as f32, position.y as f32);
                if let (Some((idx, radius)), Some(gpu)) = (self.dragging_panel, &mut self.gpu) {
                    if let Some((_, ray_dir)) =
                        cursor_ray_dir(gpu, self.stereo_mode, self.cursor_pos.0, self.cursor_pos.1)
                    {
                        if let Some(panel) = gpu.scene.panels.get_mut(idx) {
                            panel.position = ray_dir * radius;
                            panel.rotation = glam::Quat::from_rotation_arc(glam::Vec3::Z, -ray_dir);
                        }
                    }
                } else if let Some(action) = self.interaction.on_cursor_moved(position.x, position.y)
                {
                    apply_panel_action(&mut self.gpu, action);
                }
            }

            WindowEvent::MouseInput { button, state, .. } => {
                if state == winit::event::ElementState::Pressed
                    && ((button == winit::event::MouseButton::Left && self.alt_held)
                        || button == winit::event::MouseButton::Middle)
                {
                    if let Some(gpu) = &self.gpu {
                        if let Some((idx, _, _)) = raycast_panel(
                            gpu,
                            self.stereo_mode,
                            self.cursor_pos.0,
                            self.cursor_pos.1,
                        ) {
                            if let Some(panel) = gpu.scene.panels.get(idx) {
                                self.dragging_panel = Some((idx, panel.position.length()));
                            }
                        }
                    }
                    return;
                }
                if state == winit::event::ElementState::Released
                    && matches!(
                        button,
                        winit::event::MouseButton::Left | winit::event::MouseButton::Middle
                    )
                {
                    self.dragging_panel = None;
                }

                if state == winit::event::ElementState::Pressed
                    && matches!(
                        button,
                        winit::event::MouseButton::Left | winit::event::MouseButton::Right
                    )
                {
                    if let Some(gpu) = &self.gpu {
                        if let Some((idx, u, v)) = raycast_panel(
                            gpu,
                            self.stereo_mode,
                            self.cursor_pos.0,
                            self.cursor_pos.1,
                        ) {
                            if let Some(win) = gpu.tracked_windows.get(idx) {
                                xreal_capture::window_capture::click_window_at_uv(
                                    win.hwnd,
                                    u,
                                    v,
                                    button == winit::event::MouseButton::Right,
                                );
                            }
                        }
                    }
                }
                if let Some(gpu) = &self.gpu {
                    // Get hovered panel state for drag initiation.
                    let panel_state = self.interaction.hovered_panel.and_then(|id| {
                        let panel = gpu.scene.panels.iter().find(|p| p.id == id)?;
                        let depth = panel.position.length();
                        Some((
                            id,
                            panel.position,
                            panel.scale,
                            panel.curvature,
                            panel.rotation,
                            depth,
                        ))
                    });
                    self.interaction.on_mouse_button(button, state, panel_state);
                }
            }

            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y,
                    winit::event::MouseScrollDelta::PixelDelta(p) => (p.y / 30.0) as f32,
                };
                if let Some(gpu) = &mut self.gpu {
                    if let Some((idx, u, v)) = raycast_panel(
                        gpu,
                        self.stereo_mode,
                        self.cursor_pos.0,
                        self.cursor_pos.1,
                    ) {
                        if self.alt_held {
                            if let Some(panel) = gpu.scene.panels.get_mut(idx) {
                                let new_r = (panel.position.length() - lines * 0.15).clamp(0.8, 5.0);
                                panel.position = panel.position.normalize_or_zero() * new_r;
                            }
                            return;
                        } else if self.ctrl_held {
                            if let Some(panel) = gpu.scene.panels.get_mut(idx) {
                                let aspect = panel.scale.x / panel.scale.y.max(0.01);
                                let new_h = (panel.scale.y * (1.0 + lines * 0.08)).clamp(0.3, 2.0);
                                panel.scale = glam::Vec2::new(new_h * aspect, new_h);
                                panel.mesh_dirty = true;
                            }
                            return;
                        } else if let Some(win) = gpu.tracked_windows.get(idx) {
                            let wheel_delta = (lines * 120.0) as i32;
                            if wheel_delta != 0 {
                                xreal_capture::window_capture::scroll_window_at_uv(
                                    win.hwnd,
                                    u,
                                    v,
                                    wheel_delta,
                                );
                            }
                        }
                    }
                }
                if let Some(action) = self.interaction.on_scroll(delta) {
                    apply_panel_action(&mut self.gpu, action);
                }
            }

            WindowEvent::RedrawRequested => {
                if let Some(gpu) = &mut self.gpu {
                    // Update camera from IMU + manual arrow-key offset.
                    let orientation = self.imu_client.orientation();
                    let manual_q = glam::Quat::from_rotation_y(self.manual_yaw)
                        * glam::Quat::from_rotation_x(self.manual_pitch);
                    gpu.camera.orientation = manual_q * orientation.quaternion;

                    // Stagger GPU texture uploads (at most 1 panel per frame) so head tracking stays smooth.
                    let n_win = gpu.tracked_windows.len().min(gpu.panel_resources.len()).min(gpu.frame_gens.len());
                    if n_win > 0 {
                        for offset in 0..n_win {
                            let i = (gpu.next_upload_idx + offset) % n_win;
                            let hwnd = gpu.tracked_windows[i].hwnd;
                            if let Some(frame) =
                                gpu.window_capturer.take_latest_frame(hwnd, &mut gpu.frame_gens[i])
                            {
                                gpu.stereo.update_panel_texture(
                                    &gpu.device,
                                    &gpu.queue,
                                    &mut gpu.panel_resources[i],
                                    &frame.data,
                                    frame.width,
                                    frame.height,
                                );

                                if let Some(panel) = gpu.scene.panels.get_mut(i) {
                                    let aspect = (frame.width.max(1) as f32
                                        / frame.height.max(1) as f32)
                                        .clamp(0.5, 2.5);
                                    let current_aspect = panel.scale.x / panel.scale.y.max(0.01);
                                    if (aspect - current_aspect).abs() > 0.02 {
                                        panel.scale.x = panel.scale.y * aspect;
                                        panel.mesh_dirty = true;
                                    }
                                }
                                gpu.next_upload_idx = (i + 1) % n_win;
                                break;
                            }
                        }
                    }

                    // Rebuild any panel meshes whose size/curvature changed.
                    for (panel, resources) in gpu
                        .scene
                        .panels
                        .iter_mut()
                        .zip(gpu.panel_resources.iter_mut())
                    {
                        if panel.mesh_dirty {
                            gpu.stereo.rebuild_panel_mesh(
                                &gpu.device,
                                resources,
                                panel.scale,
                                panel.curvature,
                                panel.curve_segments,
                            );
                            panel.mesh_dirty = false;
                        }
                    }

                    // Render.
                    let output = match gpu.surface.get_current_texture() {
                        Ok(output) => output,
                        Err(e) => {
                            warn!(?e, "Failed to get surface texture");
                            return;
                        }
                    };

                    if self.stereo_mode
                        && output.texture.width() >= 3840
                        && output.texture.height() >= 1080
                    {
                        gpu.camera.aspect_ratio = 1920.0 / 1080.0;
                        // SBS stereo rendering.
                        let cmd = gpu.stereo.render_frame(
                            &gpu.device,
                            &gpu.queue,
                            &gpu.scene,
                            &gpu.camera,
                            &gpu.panel_resources,
                        );
                        gpu.queue.submit(std::iter::once(cmd));

                        let mut encoder = gpu.device.create_command_encoder(
                            &wgpu::CommandEncoderDescriptor {
                                label: Some("sbs_compose"),
                            },
                        );
                        gpu.stereo.compose_sbs(&mut encoder, &output.texture);
                        gpu.queue.submit(std::iter::once(encoder.finish()));
                    } else {
                        // Mono debug rendering (left eye only, full window).
                        let view = output
                            .texture
                            .create_view(&wgpu::TextureViewDescriptor::default());

                        // Use actual window aspect ratio for mono mode.
                        gpu.camera.aspect_ratio = gpu.surface_config.width as f32
                            / gpu.surface_config.height as f32;
                        let projection = gpu.camera.projection_matrix();
                        let view_matrix = gpu.camera.view_matrix();

                        let mut encoder = gpu.device.create_command_encoder(
                            &wgpu::CommandEncoderDescriptor {
                                label: Some("mono_render"),
                            },
                        );

                        {
                            let mut pass =
                                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                    label: Some("mono_pass"),
                                    color_attachments: &[Some(
                                        wgpu::RenderPassColorAttachment {
                                            view: &view,
                                            resolve_target: None,
                                            ops: wgpu::Operations {
                                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                                    r: 0.0,
                                                    g: 0.0,
                                                    b: 0.0,
                                                    a: 1.0,
                                                }),
                                                store: wgpu::StoreOp::Store,
                                            },
                                        },
                                    )],
                                    depth_stencil_attachment: Some(
                                        wgpu::RenderPassDepthStencilAttachment {
                                            view: &gpu.mono_depth,
                                            depth_ops: Some(wgpu::Operations {
                                                load: wgpu::LoadOp::Clear(1.0),
                                                store: wgpu::StoreOp::Store,
                                            }),
                                            stencil_ops: None,
                                        },
                                    ),
                                    timestamp_writes: None,
                                    occlusion_query_set: None,
                                });

                            pass.set_pipeline(
                                &gpu.stereo.render_pipeline.pipeline,
                            );

                            for (panel, resources) in gpu
                                .scene
                                .panels
                                .iter()
                                .zip(gpu.panel_resources.iter())
                            {
                                let model = panel.model_matrix();
                                let uniforms = xreal_renderer::pipeline::Uniforms::new(
                                    model,
                                    view_matrix,
                                    projection,
                                );

                                let uniform_buffer = gpu.device.create_buffer_init(
                                    &wgpu::util::BufferInitDescriptor {
                                        label: Some("uniform_buffer"),
                                        contents: bytemuck::cast_slice(&[uniforms]),
                                        usage: wgpu::BufferUsages::UNIFORM,
                                    },
                                );

                                let uniform_bind_group = gpu
                                    .stereo
                                    .render_pipeline
                                    .create_uniform_bind_group(
                                        &gpu.device,
                                        &uniform_buffer,
                                    );

                                pass.set_bind_group(0, &uniform_bind_group, &[]);
                                pass.set_bind_group(
                                    1,
                                    &resources.texture_bind_group,
                                    &[],
                                );
                                pass.set_vertex_buffer(
                                    0,
                                    resources.vertex_buffer.slice(..),
                                );
                                pass.set_index_buffer(
                                    resources.index_buffer.slice(..),
                                    wgpu::IndexFormat::Uint32,
                                );
                                pass.draw_indexed(
                                    0..resources.index_count,
                                    0,
                                    0..1,
                                );
                            }
                        }

                        gpu.queue.submit(std::iter::once(encoder.finish()));
                    }

                    output.present();

                    gpu.frame_count += 1;
                    if gpu.frame_count % 300 == 0 {
                        tracing::debug!(frames = gpu.frame_count, "Render heartbeat");
                    }
                }

                // Request next frame.
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }

            _ => {}
        }
    }
}

fn cursor_ray_dir(
    gpu: &GpuState,
    stereo_mode: bool,
    cx: f32,
    cy: f32,
) -> Option<(glam::Vec3, glam::Vec3)> {
    let w = gpu.surface_config.width.max(1) as f32;
    let h = gpu.surface_config.height.max(1) as f32;
    let (eff_w, eff_x) = if stereo_mode && gpu.surface_config.width >= 3840 {
        let half = w * 0.5;
        (half, cx % half)
    } else {
        (w, cx)
    };

    let ndc_x = (eff_x / eff_w) * 2.0 - 1.0;
    let ndc_y = 1.0 - (cy / h) * 2.0;

    let inv_vp = (gpu.camera.projection_matrix() * gpu.camera.view_matrix()).inverse();
    let p_near = inv_vp.project_point3(glam::Vec3::new(ndc_x, ndc_y, 0.0));
    let p_far = inv_vp.project_point3(glam::Vec3::new(ndc_x, ndc_y, 1.0));
    let ray_dir = (p_far - p_near).normalize_or_zero();
    if ray_dir.length_squared() < 0.5 {
        return None;
    }
    Some((p_near, ray_dir))
}

fn raycast_panel(
    gpu: &GpuState,
    stereo_mode: bool,
    cx: f32,
    cy: f32,
) -> Option<(usize, f32, f32)> {
    let (p_near, ray_dir) = cursor_ray_dir(gpu, stereo_mode, cx, cy)?;

    let mut best: Option<(f32, usize, f32, f32)> = None;
    for (idx, panel) in gpu.scene.panels.iter().enumerate() {
        let inv_model = panel.model_matrix().inverse();
        let orig_local = inv_model.transform_point3(p_near);
        let dir_local = inv_model.transform_vector3(ray_dir);
        if dir_local.z.abs() < 1e-5 {
            continue;
        }
        let t = -orig_local.z / dir_local.z;
        if t <= 0.0 {
            continue;
        }
        let hit = orig_local + dir_local * t;
        let hw = panel.scale.x * 0.5;
        let hh = panel.scale.y * 0.5;
        if hit.x >= -hw && hit.x <= hw && hit.y >= -hh && hit.y <= hh {
            let u = (hit.x + hw) / panel.scale.x;
            let v = 1.0 - (hit.y + hh) / panel.scale.y;
            if best.map_or(true, |(bt, _, _, _)| t < bt) {
                best = Some((t, idx, u, v));
            }
        }
    }

    best.map(|(_, idx, u, v)| (idx, u, v))
}

fn apply_panel_action(gpu: &mut Option<GpuState>, (panel_id, action): (u32, PanelAction)) {
    let gpu = match gpu {
        Some(g) => g,
        None => return,
    };

    if let Some(panel) = gpu.scene.panel_mut(panel_id) {
        match action {
            PanelAction::Move(pos) => panel.position = pos,
            PanelAction::Depth(delta) => {
                let forward = panel.position.normalize();
                panel.position += forward * delta;
            }
            PanelAction::Resize(scale) => {
                panel.scale = scale;
                panel.mesh_dirty = true;
            }
            PanelAction::Curvature(c) => {
                panel.curvature = c;
                panel.mesh_dirty = true;
            }
            PanelAction::Rotate(q) => {
                panel.rotation = q;
            }
        }
    }
}

fn create_depth_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("mono_depth_texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "xreal_app=info,xreal_imu=info,xreal_renderer=info".into()),
        )
        .init();

    info!("XReal Multi-Monitor AR Workspace starting");

    // Load config.
    let config = xreal_config::load_config().unwrap_or_else(|e| {
        warn!(?e, "Failed to load config, using defaults");
        AppConfig::default()
    });

    info!(?config.layout.preset, panels = config.layout.panels.len(), "Config loaded");

    // Start auto-reconnecting IMU client (connects whenever XReal One is plugged in).
    let imu_client = ImuClient::connect_with_auto_reconnect(
        config.imu.madgwick_beta,
        config.imu.calibration_samples,
    );

    // Run the application.
    let event_loop = EventLoop::new()?;
    let mut app = App::new(config, imu_client);
    event_loop.run_app(&mut app)?;

    Ok(())
}
