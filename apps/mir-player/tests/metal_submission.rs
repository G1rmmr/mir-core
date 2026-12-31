//! Metal can elide a barrier-only recording, but its queue submission must still signal.
#![cfg(target_os = "macos")]

#[test]
#[ignore = "requires a physical Metal device"]
fn empty_recordings_preserve_copy_order_and_retired_fences() {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    assert_eq!(adapter.get_info().backend, wgpu::Backend::Metal);
    let (device, queue) =
        pollster::block_on(adapter.request_device(&Default::default(), None)).unwrap();
    let empty = || device.create_command_encoder(&Default::default()).finish();
    let first = queue.submit([empty()]);
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(first.clone()));

    let source = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("copy source"),
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("copy result"),
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let expected = [0x12, 0x34, 0x56, 0x78];
    queue.write_buffer(&source, 0, &expected);
    let mut copy = device.create_command_encoder(&Default::default());
    copy.copy_buffer_to_buffer(&source, 0, &readback, 0, 4);
    let copied = queue.submit([empty(), copy.finish(), empty()]);
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(copied));

    let last = queue.submit([]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(last));
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(first));
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(&*readback.slice(..).get_mapped_range(), &expected);
}

#[test]
#[ignore = "requires a physical Metal device"]
fn shared_upload_preserves_pending_writes_and_initialization() {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            required_features: wgpu::Features::MAPPABLE_PRIMARY_BUFFERS,
            ..Default::default()
        },
        None,
    )).unwrap();
    let source = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 8,
        usage: wgpu::BufferUsages::MAP_WRITE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 8,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    queue.write_buffer(&source, 0, &[1; 4]);
    assert!(!queue.try_write_idle_buffer(&source, &[2; 4]));
    let submitted = queue.submit([]);
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(submitted));

    assert!(queue.try_write_idle_buffer(&source, &[3; 4]));
    let mut copy = device.create_command_encoder(&Default::default());
    copy.copy_buffer_to_buffer(&source, 0, &readback, 0, 8);
    let submitted = queue.submit([copy.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(submitted));
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(&*readback.slice(..).get_mapped_range(), &[3, 3, 3, 3, 0, 0, 0, 0]);
}

#[cfg(feature = "allocation-audit")]
#[test]
#[ignore = "requires a physical Metal 4 device and a drawable"]
fn surface_copies_retire_only_after_metal4_completion() {
    verify_surface_copies(false);
}

#[cfg(all(feature = "allocation-audit", target_arch = "aarch64"))]
#[test]
#[ignore = "requires a physical unified-memory Metal 4 device and a drawable"]
fn shared_caption_copies_preserve_pixels_without_encoders() {
    verify_surface_copies(true);
}

#[cfg(feature = "allocation-audit")]
fn verify_surface_copies(shared: bool) {
    use metal::foreign_types::ForeignType as _;

    const SIZE: u32 = 64;
    const COUNT: u64 = 8;
    let layer = metal::MetalLayer::new();
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    // The standalone layer stays alive until after the surface is dropped.
    let surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(
            layer.as_ptr().cast(),
        ))
    }
    .unwrap();
    unsafe {
        surface.as_hal::<wgpu::hal::api::Metal, _, _>(|surface| {
            surface.unwrap().prefer_metal4_presentation();
        });
    }
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        compatible_surface: Some(&surface),
        ..Default::default()
    }))
    .unwrap();
    let (device, queue) =
        pollster::block_on(adapter.request_device(&Default::default(), None)).unwrap();
    let mut config = surface.get_default_config(&adapter, SIZE, SIZE).unwrap();
    config.usage |= wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC;
    surface.configure(&device, &config);
    let extent = wgpu::Extent3d {
        width: SIZE,
        height: SIZE,
        depth_or_array_layers: 1,
    };
    let source = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(if shared { "MIR prepared caption" } else { "Metal 4 copy source" }),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: config.format,
        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT
            | if shared { wgpu::TextureUsages::COPY_DST } else { wgpu::TextureUsages::empty() },
        view_formats: &[],
    });
    let source_view = source.create_view(&Default::default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Metal 4 fence readback"),
        size: u64::from(SIZE * SIZE * 4),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let copy_activity = || wgpu::hal::resource_audit::activity()[0];
    let before = copy_activity();
    let mut first_copy = None;
    for index in 0..COUNT {
        let frame = surface.get_current_texture().unwrap();
        let mut commands = device.create_command_encoder(&Default::default());
        {
            let _clear = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &source_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(if index % 2 == 0 {
                            wgpu::Color::WHITE
                        } else {
                            wgpu::Color::BLACK
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        // Leave the clear in flight to check the shared copy waits for the producer.
        if shared {
            queue.submit([commands.finish()]);
            commands = device.create_command_encoder(&Default::default());
        }
        let requests = wgpu::hal::resource_audit::snapshot();
        commands.copy_texture_to_texture(source.as_image_copy(), frame.texture.as_image_copy(), extent);
        let copied = queue.submit([commands.finish()]);
        if shared {
            assert_eq!(wgpu::hal::resource_audit::snapshot(), requests);
        }
        first_copy.get_or_insert_with(|| copied.clone());
        device.poll(wgpu::Maintain::WaitForSubmissionIndex(copied));

        let mut commands = device.create_command_encoder(&Default::default());
        commands.copy_texture_to_buffer(
            frame.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SIZE * 4),
                    rows_per_image: None,
                },
            },
            extent,
        );
        let read = queue.submit([commands.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            tx.send(result).unwrap();
        });
        device.poll(wgpu::Maintain::WaitForSubmissionIndex(read));
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        let component = if index % 2 == 0 { 255 } else { 0 };
        assert!(readback.slice(..).get_mapped_range().chunks_exact(4)
            .all(|pixel| pixel == [component, component, component, 255]));
        readback.unmap();
        frame.present();
    }
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(first_copy.unwrap()));
    if !shared { assert_eq!(copy_activity() - before, COUNT as usize); }
}
