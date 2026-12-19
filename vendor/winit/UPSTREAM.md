# Winit 0.30.13

Source: the winit 0.30.13 crate published on crates.io by the winit contributors.
The macOS backend now creates the user event channel on the first
`EventLoop::create_proxy` call. Event loops without a proxy need no channel or
sender disconnect lock during shutdown. Event delivery still uses the same
sender, receiver and Core Foundation wakeup when a proxy exists.
