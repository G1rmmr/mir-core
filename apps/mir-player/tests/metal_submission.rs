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
