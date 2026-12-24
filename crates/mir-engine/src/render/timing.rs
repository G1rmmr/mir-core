pub(super) struct ViewportTimer {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: wgpu::Buffer,
    defer_resolve: bool,
    #[cfg(test)]
    last_sample: (u64, u64),
}

impl ViewportTimer {
    const BYTES: u64 = 16;

    pub(super) fn new(device: &wgpu::Device, backend: wgpu::Backend) -> Self {
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: Self::BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            defer_resolve: backend == wgpu::Backend::Metal,
            #[cfg(test)]
            last_sample: (0, 0),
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
        self.writes_span(true, true)
    }

    // A sequence of adjacent passes shares the two timing points. This needs the ordinary
    // render pass timestamp capability, not encoder-level timestamp features.
    pub(super) fn writes_span(
        &self,
        first: bool,
        last: bool,
    ) -> wgpu::RenderPassTimestampWrites<'_> {
        wgpu::RenderPassTimestampWrites {
            query_set: &self.queries,
            beginning_of_pass_write_index: first.then_some(0),
            end_of_pass_write_index: last.then_some(1),
        }
    }

    pub(super) fn resolve_inline(&self, encoder: &mut wgpu::CommandEncoder) {
        if !self.defer_resolve {
            self.resolve(encoder);
        }
    }

    fn resolve(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.resolve_query_set(&self.queries, 0..2, &self.resolved, 0);
        encoder.copy_buffer_to_buffer(&self.resolved, 0, &self.readback, 0, Self::BYTES);
    }

    pub(super) fn milliseconds(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<Option<f64>, String> {
        if self.defer_resolve {
            // This API already synchronously reads the last frame. Unlike
            // rendering, it may wait for samples before encoding their resolve.
            let _ = device.poll(wgpu::Maintain::Wait);
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("MIR completed viewport timestamp resolve"),
            });
            self.resolve(&mut encoder);
            queue.submit([encoder.finish()]);
        }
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
        #[cfg(test)]
        {
            self.last_sample = (start, end);
        }
        Ok(elapsed_ms(start, end, queue.get_timestamp_period()))
    }

    #[cfg(test)]
    pub(in crate::render) fn last_sample(&self) -> (u64, u64) {
        self.last_sample
    }
}

fn elapsed_ms(start: u64, end: u64, period: f32) -> Option<f64> {
    // An adapter can return an unusable sample even when it advertises timestamp queries.
    if start == 0
        || end == 0
        || start == u64::MAX
        || end == u64::MAX
        || !period.is_finite()
        || period <= 0.
    {
        return None;
    }
    let ticks = end.checked_sub(start)?;
    Some(ticks as f64 * f64::from(period) / 1_000_000.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_reversed_gpu_timestamps_have_no_duration() {
        assert_eq!(elapsed_ms(640, 0, 1.), None);
        assert_eq!(elapsed_ms(0, 640, 1.), None);
        assert_eq!(elapsed_ms(640, u64::MAX, 1.), None);
        assert_eq!(elapsed_ms(640, 1_000_640, f32::NAN), None);
        assert_eq!(elapsed_ms(640, 640, 1.), Some(0.));
        assert_eq!(elapsed_ms(640, 1_000_640, 1.), Some(1.));
    }
}
