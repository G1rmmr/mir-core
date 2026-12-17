#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(not(target_arch = "wasm32"))]
#[path = "mir-fluid-demo/verify.rs"]
mod verify;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use mir_engine::render::{
        Renderer,
        fluid::{SmokeDoor, SmokeRoom, TICKS_PER_SECOND},
    };
    use std::{
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };
    use winit::{
        application::ApplicationHandler,
        dpi::{LogicalSize, PhysicalSize},
        event::{ElementState, MouseButton, WindowEvent},
        event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
        keyboard::{KeyCode, PhysicalKey},
        window::{CursorIcon, Window, WindowId},
    };

    const TICK: Duration = Duration::from_nanos(1_000_000_000 / TICKS_PER_SECOND as u64);
    const TITLE: &str = "MIR Smoke Room  |  Drag the door handle  ·  R reset";
    const SIZE: [u32; 2] = [1152, 648];

    pub fn instance() -> wgpu::Instance {
        wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY.with_env(),
            ..Default::default()
        })
    }

    struct Demo {
        window: Arc<Window>,
        renderer: Renderer,
        room: SmokeRoom,
        door: SmokeDoor,
        size: PhysicalSize<u32>,
        next_tick: Instant,
    }

    impl Demo {
        fn new(event_loop: &ActiveEventLoop) -> Result<Self, String> {
            let window = Arc::new(
                event_loop
                    .create_window(
                        Window::default_attributes()
                            .with_title(TITLE)
                            .with_min_inner_size(LogicalSize::new(400, 225))
                            .with_inner_size(LogicalSize::new(SIZE[0], SIZE[1])),
                    )
                    .map_err(|e| e.to_string())?,
            );
            let instance = instance();
            let surface = instance
                .create_surface(window.clone())
                .map_err(|e| e.to_string())?;
            let size = window.inner_size();
            let renderer = pollster::block_on(SmokeRoom::renderer(
                &instance,
                Some(surface),
                size.width,
                size.height,
            ))?;
            let mut room = SmokeRoom::new(&renderer);
            room.reset(&renderer);
            eprintln!("{} ({:?})", renderer.adapter_name, renderer.adapter_backend);
            Ok(Self {
                window,
                renderer,
                room,
                door: SmokeDoor::default(),
                size,
                next_tick: Instant::now(),
            })
        }

        fn restore(&mut self) {
            self.door = SmokeDoor::default();
            self.room.reset(&self.renderer);
            self.next_tick = Instant::now();
            self.window.set_cursor(CursorIcon::Default);
        }

        fn pointer_icon(&self) {
            let icon = if self.door.dragging() {
                CursorIcon::Grabbing
            } else if self.door.hovered() {
                CursorIcon::Grab
            } else {
                CursorIcon::Default
            };
            self.window.set_cursor(icon);
        }

        fn draw(&mut self) -> Result<(), String> {
            if self.size.width == 0 || self.size.height == 0 {
                return Ok(());
            }
            let now = Instant::now();
            // A resize or a stalled frame can cost several ticks. Drop idle
            // time beyond this small catch-up window so dragging stays prompt.
            if now.saturating_duration_since(self.next_tick) > 2 * TICK {
                self.next_tick = now - TICK;
            }
            while now >= self.next_tick {
                self.room.step(&self.renderer, &mut self.door);
                self.next_tick += TICK;
            }
            self.room.draw(&mut self.renderer, &self.door)
        }
    }

    #[derive(Default)]
    struct App {
        demo: Option<Demo>,
        failure: Option<String>,
    }

    impl ApplicationHandler for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.demo.is_none() {
                match Demo::new(event_loop) {
                    Ok(demo) => self.demo = Some(demo),
                    Err(error) => {
                        self.failure = Some(error);
                        event_loop.exit();
                    }
                }
            }
        }

        fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
            let Some(demo) = &mut self.demo else { return };
            if id != demo.window.id() {
                return;
            }
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::Resized(size) => {
                    demo.size = size;
                    demo.renderer.resize(size.width, size.height);
                    demo.window.request_redraw();
                }
                WindowEvent::Focused(false) => {
                    demo.door.leave();
                    demo.pointer_icon();
                }
                WindowEvent::CursorLeft { .. } if !demo.door.dragging() => {
                    demo.door.leave();
                    demo.pointer_icon();
                }
                WindowEvent::CursorMoved { position, .. } => {
                    demo.door.cursor(
                        [position.x as f32, position.y as f32],
                        [demo.size.width, demo.size.height],
                    );
                    demo.pointer_icon();
                }
                WindowEvent::MouseInput {
                    button: MouseButton::Left,
                    state,
                    ..
                } => {
                    match state {
                        ElementState::Pressed => demo.door.press(),
                        ElementState::Released => demo.door.release(),
                    }
                    demo.pointer_icon();
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed && !event.repeat =>
                {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::Escape) => event_loop.exit(),
                        PhysicalKey::Code(KeyCode::KeyR) => demo.restore(),
                        _ => {}
                    }
                }
                WindowEvent::RedrawRequested => {
                    if let Err(error) = demo.draw() {
                        self.failure = Some(error);
                        event_loop.exit();
                    }
                }
                _ => {}
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            if let Some(demo) = &self.demo
                && demo.size.width > 0
                && demo.size.height > 0
            {
                if Instant::now() >= demo.next_tick {
                    demo.window.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::WaitUntil(demo.next_tick));
            } else {
                event_loop.set_control_flow(ControlFlow::Wait);
            }
        }
    }

    pub fn run() -> Result<(), String> {
        let mut args = std::env::args_os().skip(1);
        match args.next() {
            None => {
                let event_loop = EventLoop::new().map_err(|e| e.to_string())?;
                let mut app = App::default();
                event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
                app.failure.map_or(Ok(()), Err)
            }
            Some(arg) if arg == "--verify" => {
                let output = args.next();
                if args.next().is_some() {
                    return Err("Usage: mir-fluid-demo --verify [capture-dir]".into());
                }
                super::verify::run(SIZE, output.as_deref().map(Path::new))
            }
            _ => Err("Usage: mir-fluid-demo [--verify [capture-dir]]".into()),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    if let Err(error) = native::run() {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
