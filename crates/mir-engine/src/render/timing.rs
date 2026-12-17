pub(super) struct ViewportTimer {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: wgpu::Buffer,
}

impl ViewportTimer {
    const BYTES: u64 = 16;

    pub(super) fn new(device: &wgpu::Device) -> Self {
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: Self::BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("Viewport GPU timing"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolved: buffer(
                "Resolved GPU timestamps",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            readback: buffer(
                "GPU timestamp readback",
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            ),
        }
    }

    pub(super) fn writes(&self) -> wgpu::RenderPassTimestampWrites<'_> {
        wgpu::RenderPassTimestampWrites {
            query_set: &self.queries,
            beginning_of_pass_write_index: Some(0),
            end_of_pass_write_index: Some(1),
        }
    }

    pub(super) fn resolve(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.resolve_query_set(&self.queries, 0..2, &self.resolved, 0);
        encoder.copy_buffer_to_buffer(&self.resolved, 0, &self.readback, 0, Self::BYTES);
    }

    pub(super) fn milliseconds(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<Option<f64>, String> {
        let slice = self.readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        let _ = device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let (start, end) = {
            let bytes = slice.get_mapped_range();
            (
                u64::from_ne_bytes(bytes[..8].try_into().unwrap()),
                u64::from_ne_bytes(bytes[8..].try_into().unwrap()),
            )
        };
        self.readback.unmap();
        Ok(elapsed_ms(start, end, queue.get_timestamp_period()))
    }
}

fn elapsed_ms(start: u64, end: u64, period: f32) -> Option<f64> {
    // An adapter can return an unusable sample even when it advertises timestamp queries.
    let ticks = end.checked_sub(start).filter(|&ticks| ticks != 0)?;
    Some(ticks as f64 * f64::from(period) / 1_000_000.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_reversed_gpu_timestamps_have_no_duration() {
        assert_eq!(elapsed_ms(640, 0, 1.), None);
        assert_eq!(elapsed_ms(640, 640, 1.), None);
        assert_eq!(elapsed_ms(640, 1_000_640, 1.), Some(1.));
    }
}
