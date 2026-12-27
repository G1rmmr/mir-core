use super::geometry::Geometry;
use glam::Vec2;
use mir_engine::vector_path::{FillRule, PathCommand as Cmd, PreparedPath, VectorPath};
use std::time::Instant;
use wgpu::{util::DeviceExt, *};

const SIZE: u32 = 128;
const SIDE: u32 = 384;
const BYTES: u64 = (SIZE * SIZE * 4) as u64;
const FIELD: u64 = (SIDE * SIDE * 4) as u64;
const FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
const REPEATS: usize = 5;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    origin: [f32; 2],
    dx: [f32; 2],
    dy: [f32; 2],
    parity: u32,
    side: u32,
}

impl Params {
    fn new(parity: bool, angle: f32, scale: Vec2) -> Self {
        let rotation = Vec2::from_angle(angle);
        let inverse = |axis: Vec2| rotation.rotate(axis) * (2. / SIZE as f32) / scale;
        let dx = inverse(Vec2::X);
        let dy = inverse(Vec2::Y);
        Self {
            // Keep the crossed diagonals off exact sample ties at unit scale.
            origin: (dx * 0.09375 + dy * 0.15625 - (dx + dy) * (SIZE as f32 / 2.)).to_array(),
            dx: dx.to_array(),
            dy: dy.to_array(),
            parity: u32::from(parity),
            side: SIDE,
        }
    }

    fn reference(self, g: &Geometry, path: &PreparedPath) -> Vec<f32> {
        let [origin, dx, dy] = [self.origin, self.dx, self.dy].map(|v| Vec2::from(v).as_dvec2());
        let mut mask = Vec::with_capacity((SIZE * SIZE) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let mut coverage = 0.;
                for oy in [0.25, 0.75] {
                    for ox in [0.25, 0.75] {
                        let p = origin + dx * (x as f64 + ox) + dy * (y as f64 + oy);
                        if g.contains(path, p) {
                            coverage += 0.25;
                        }
                    }
                }
                mask.push(coverage);
            }
        }
        mask
    }
}

struct Probe {
    device: Device,
    queue: Queue,
    generate: ComputePipeline,
    render: [RenderPipeline; 2],
    target: Texture,
    view: TextureView,
    field: Buffer,
    uniform: Buffer,
    readback: Buffer,
    timing: Option<(QuerySet, Buffer)>,
}

impl Probe {
    fn new() -> Self {
        let instance = Instance::new(&InstanceDescriptor {
            backends: Backends::all().with_env(),
            ..Default::default()
        });
        let adapter =
            pollster::block_on(instance.request_adapter(&RequestAdapterOptions::default()))
                .expect("offscreen comparison requires a compute-capable adapter");
        let info = adapter.get_info();
        let features = adapter.features() & Features::TIMESTAMP_QUERY;
        println!(
            "adapter={} type={:?} backend={:?} driver={} features={features:?}",
            info.name, info.device_type, info.backend, info.driver
        );
        let (device, queue) = pollster::block_on(adapter.request_device(
            &DeviceDescriptor {
                required_features: features,
                ..Default::default()
            },
            None,
        ))
        .unwrap();
        let start = Instant::now();
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("Bézier comparison"),
            source: ShaderSource::Wgsl(super::SHADER.into()),
        });
        let generate = device.create_compute_pipeline(&ComputePipelineDescriptor {
            label: Some("vector distance field"),
            layout: None,
            module: &shader,
            entry_point: Some("generate"),
            compilation_options: Default::default(),
            cache: None,
        });
        let render = ["draw_direct", "draw_cached"].map(|entry| {
            device.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some(entry),
                layout: None,
                vertex: VertexState {
                    module: &shader,
                    entry_point: Some("fullscreen"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    targets: &[Some(FORMAT.into())],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview: None,
                cache: None,
            })
        });
        let target = device.create_texture(&TextureDescriptor {
            label: Some("vector coverage"),
            size: Extent3d {
                width: SIZE,
                height: SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: FORMAT,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let buffer = |size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: None,
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let uniform = buffer(
            size_of::<Params>() as u64,
            BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        );
        let field = buffer(FIELD, BufferUsages::STORAGE);
        let readback = buffer(
            BYTES * 2 + 48,
            BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        );
        let timing = features.contains(Features::TIMESTAMP_QUERY).then(|| {
            let queries = device.create_query_set(&QuerySetDescriptor {
                label: None,
                ty: QueryType::Timestamp,
                count: 6,
            });
            let resolve = buffer(48, BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC);
            (queries, resolve)
        });
        println!(
            "cpu_pipeline_resources_us={} mask={SIZE}x{SIZE} tile={SIDE}x{SIDE} tile_bytes={FIELD}",
            start.elapsed().as_micros()
        );
        Self {
            device,
            queue,
            generate,
            render,
            target,
            view,
            field,
            uniform,
            readback,
            timing,
        }
    }

    fn bind(&self, g: &Geometry) -> [BindGroup; 3] {
        let storage = |contents| {
            self.device.create_buffer_init(&util::BufferInitDescriptor {
                label: None,
                contents,
                usage: BufferUsages::STORAGE,
            })
        };
        let curves = storage(bytemuck::cast_slice(&g.curves));
        let edges = storage(bytemuck::cast_slice(&g.edges));
        let bind = |layout: BindGroupLayout, entries: &[BindGroupEntry]| {
            self.device.create_bind_group(&BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries,
            })
        };
        fn entry(binding: u32, buffer: &Buffer) -> BindGroupEntry<'_> {
            BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            }
        }
        let params = entry(0, &self.uniform);
        [
            bind(
                self.generate.get_bind_group_layout(0),
                &[params.clone(), entry(2, &edges), entry(3, &self.field)],
            ),
            bind(
                self.render[0].get_bind_group_layout(0),
                &[params.clone(), entry(1, &curves)],
            ),
            bind(
                self.render[1].get_bind_group_layout(0),
                &[params, entry(4, &self.field)],
            ),
        ]
    }

    fn submit_and_wait(&self, encoder: CommandEncoder) {
        // A render timestamp spans vertex start through fragment completion.
        // If two passes overlap, the cached interval can include the direct
        // pass's fragment work. Keep the wait outside the timed GPU commands.
        let submitted = self.queue.submit([encoder.finish()]);
        let _ = self
            .device
            .poll(Maintain::WaitForSubmissionIndex(submitted));
    }

    fn measure(&self, groups: &[BindGroup; 3], params: Params, rebuild: bool, expected: &[f32]) {
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&params));
        let mut times = [[None; REPEATS]; 3];
        let skip = usize::from(!rebuild);
        let queries_used = 2 * (3 - skip) as u32;
        // One warmup, then one timestamp pair per pass and repetition.
        for iteration in 0..=REPEATS {
            if rebuild {
                let mut encoder = self.device.create_command_encoder(&Default::default());
                let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
                    label: Some("build tile"),
                    timestamp_writes: self.timing.as_ref().map(|(query_set, _)| {
                        ComputePassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(0),
                            end_of_pass_write_index: Some(1),
                        }
                    }),
                });
                pass.set_pipeline(&self.generate);
                pass.set_bind_group(0, &groups[0], &[]);
                pass.dispatch_workgroups(SIDE.div_ceil(8), SIDE.div_ceil(8), 1);
                drop(pass);
                self.submit_and_wait(encoder);
            }
            // Alternate submission order while keeping both image offsets and
            // query indices stable. One tile is shared by all three poses.
            let order = if iteration % 2 == 0 { [0, 1] } else { [1, 0] };
            for i in order {
                let mut encoder = self.device.create_command_encoder(&Default::default());
                let start = 2 * (1 + i - skip) as u32;
                let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                    color_attachments: &[Some(RenderPassColorAttachment {
                        view: &self.view,
                        resolve_target: None,
                        ops: Operations {
                            load: LoadOp::Clear(Color::TRANSPARENT),
                            store: StoreOp::Store,
                        },
                    })],
                    timestamp_writes: self.timing.as_ref().map(|(query_set, _)| {
                        RenderPassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(start),
                            end_of_pass_write_index: Some(start + 1),
                        }
                    }),
                    ..Default::default()
                });
                pass.set_pipeline(&self.render[i]);
                pass.set_bind_group(0, &groups[i + 1], &[]);
                pass.draw(0..3, 0..1);
                drop(pass);
                encoder.copy_texture_to_buffer(
                    self.target.as_image_copy(),
                    TexelCopyBufferInfo {
                        buffer: &self.readback,
                        layout: TexelCopyBufferLayout {
                            offset: i as u64 * BYTES,
                            bytes_per_row: Some(SIZE * 4),
                            rows_per_image: Some(SIZE),
                        },
                    },
                    self.target.size(),
                );
                self.submit_and_wait(encoder);
            }
            if let Some((queries, resolve)) = &self.timing {
                // Metal may resolve stale counters before sampling finishes
                // (wgpu #9414). All sampling submissions have completed here.
                let mut copy = self.device.create_command_encoder(&Default::default());
                copy.resolve_query_set(queries, 0..queries_used, resolve, 0);
                copy.copy_buffer_to_buffer(
                    resolve,
                    0,
                    &self.readback,
                    BYTES * 2,
                    u64::from(queries_used) * 8,
                );
                self.queue.submit([copy.finish()]);
            }
            let (tx, rx) = std::sync::mpsc::channel();
            self.readback
                .slice(..)
                .map_async(MapMode::Read, move |result| tx.send(result).unwrap());
            let _ = self.device.poll(Maintain::Wait);
            rx.recv().unwrap().unwrap();
            let data = self.readback.slice(..).get_mapped_range();
            if iteration == REPEATS {
                for (label, image) in ["direct", "cached"]
                    .into_iter()
                    .zip(data.as_chunks::<{ BYTES as usize }>().0)
                {
                    check_mask(label, image, expected);
                }
            }
            if iteration > 0 && self.timing.is_some() {
                let counters: &[u64] = bytemuck::cast_slice(&data[(BYTES * 2) as usize..]);
                for (samples, pair) in times.iter_mut().skip(skip).zip(counters.as_chunks::<2>().0)
                {
                    samples[iteration - 1] = elapsed_us(*pair, self.queue.get_timestamp_period());
                }
            }
            drop(data);
            self.readback.unmap();
        }
        for (name, mut values) in ["generate", "direct", "cached"]
            .into_iter()
            .zip(times)
            .skip(skip)
        {
            values.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap());
            let count = values.iter().flatten().count();
            print!(" {name}_samples={count}");
            if let Some(median) = values[REPEATS / 2].filter(|&v| count == REPEATS && v > 0.) {
                print!(" {name}_gpu_us={median:.3}");
            } else {
                print!(" {name}_gpu_us=unknown");
            }
        }
        println!();
    }
}

fn elapsed_us([start, end]: [u64; 2], period: f32) -> Option<f64> {
    // Unwritten counters and MTLCounterErrorValue must not become durations.
    if start == 0 || end == u64::MAX || !period.is_finite() || period <= 0. {
        return None;
    }
    Some(end.checked_sub(start)? as f64 * f64::from(period) / 1000.)
}

#[test]
fn timestamps_reject_missing_reversed_and_error_counters() {
    for pair in [[0, 1], [7, 0], [9, 8], [3, u64::MAX], [u64::MAX, u64::MAX]] {
        assert_eq!(elapsed_us(pair, 1.), None);
    }
    assert_eq!(elapsed_us([3, 4], f32::NAN), None);
    assert_eq!(elapsed_us([4, 4], 1.), Some(0.));
    assert_eq!(elapsed_us([4, 504], 2.), Some(1.));
}

fn check_mask(label: &str, rgba: &[u8], expected: &[f32]) {
    assert_eq!(rgba.len(), expected.len() * 4);
    let mut error = 0.;
    let mut changed = 0;
    let mut max_error = 0f32;
    let mut interior_errors = 0;
    let side = SIZE as usize;
    for (index, (pixel, &reference)) in rgba.as_chunks::<4>().0.iter().zip(expected).enumerate() {
        assert!(pixel.iter().all(|&c| c == pixel[0]));
        assert!(matches!(pixel[0], 0 | 64 | 127 | 128 | 191 | 255));
        // Undo only the UNORM conversion of our five possible coverage levels.
        let coverage = (pixel[0] as f32 / 255. * 4.).round() * 0.25;
        let delta = (coverage - reference).abs();
        error += delta;
        changed += usize::from(delta != 0.);
        max_error = max_error.max(delta);
        // Whole-mask averages alone can hide a lost hole or stray fragments.
        let (x, y) = (index % side, index / side);
        if delta > 0.
            && (reference == 0. || reference == 1.)
            && (1..side - 1).contains(&x)
            && (1..side - 1).contains(&y)
            && [index - side, index, index + side]
                .into_iter()
                .all(|i| expected[i - 1..=i + 1].iter().all(|&v| v == reference))
        {
            interior_errors += 1;
        }
    }
    let mae = error / expected.len() as f32;
    print!(" {label}_mae={mae:.7} {label}_changed={changed} {label}_max={max_error}");
    assert_eq!(
        interior_errors, 0,
        "{label} changed uniform interior/exterior pixels"
    );
    let limit = if label == "direct" { 0.001 } else { 0.005 };
    assert!(
        mae <= limit,
        "{label} mean coverage error {mae} exceeds {limit}"
    );
}

fn fixtures() -> Vec<(&'static str, VectorPath)> {
    use Cmd::*;
    use FillRule::*;
    let path = |commands, rule| VectorPath::new(commands, Some(rule), None).unwrap();
    let boxes = vec![
        MoveTo([-1., -1.]),
        LineTo([1., -1.]),
        LineTo([1., 1.]),
        LineTo([-1., 1.]),
        Close,
        MoveTo([-0.4, -0.4]),
        LineTo([0.4, -0.4]),
        LineTo([0.4, 0.4]),
        LineTo([-0.4, 0.4]),
        Close,
    ];
    let mut star = Vec::new();
    for i in 0..120 {
        let radius = if i % 2 == 0 { 1. } else { 0.57 };
        let point = (Vec2::from_angle(std::f32::consts::TAU * i as f32 / 120.) * radius).to_array();
        star.push(if i == 0 { MoveTo(point) } else { LineTo(point) });
    }
    star.push(Close);
    vec![
        ("hole", path(boxes.clone(), EvenOdd)),
        ("overlap", path(boxes, NonZero)),
        (
            "arch",
            path(
                vec![
                    MoveTo([-1., 0.]),
                    QuadraticTo {
                        control: [0., 2.],
                        to: [1., 0.],
                    },
                    Close,
                ],
                NonZero,
            ),
        ),
        (
            "crossing",
            path(
                vec![
                    MoveTo([-1., -1.]),
                    LineTo([1., 1.]),
                    LineTo([-1., 1.]),
                    LineTo([1., -1.]),
                    Close,
                ],
                EvenOdd,
            ),
        ),
        (
            "cubic",
            path(
                vec![
                    MoveTo([-1., 0.]),
                    CubicTo {
                        control1: [-0.5, 2.],
                        control2: [0.5, -2.],
                        to: [1., 0.],
                    },
                    Close,
                ],
                NonZero,
            ),
        ),
        (
            "offset-loop",
            path(
                vec![
                    MoveTo([9000., 9000.]),
                    CubicTo {
                        control1: [9000.5, 9001.],
                        control2: [8999.5, 9001.],
                        to: [9000., 9000.],
                    },
                    Close,
                ],
                NonZero,
            ),
        ),
        ("star", path(star, EvenOdd)),
    ]
}

fn poses(parity: bool) -> [(&'static str, Params); 3] {
    [
        ("base", Params::new(parity, 0., Vec2::ONE)),
        ("rotate", Params::new(parity, 0.47, Vec2::splat(0.75))),
        (
            "zoom-mirror",
            Params::new(parity, -0.36, Vec2::new(-1.6, 0.82)),
        ),
    ]
}

pub fn run() {
    let probe = Probe::new();
    for (name, path) in fixtures() {
        let start = Instant::now();
        let g = Geometry::new(&path).unwrap();
        let prepare = start.elapsed();
        let start = Instant::now();
        let groups = probe.bind(&g);
        println!(
            "{name} commands={} pieces={} edges={} curve_bytes={} edge_bytes={} cpu_prepare_us={} cpu_bind_us={}",
            path.commands().len(),
            g.curves.len(),
            g.edges.len(),
            size_of_val(g.curves.as_slice()),
            size_of_val(g.edges.as_slice()),
            prepare.as_micros(),
            start.elapsed().as_micros()
        );
        let reference = path.prepare(0.0001).unwrap();
        for (index, (pose, params)) in poses(g.parity).into_iter().enumerate() {
            let mask = params.reference(&g, &reference);
            let coverage = mask.iter().sum::<f32>();
            assert!(coverage > 0. && coverage < mask.len() as f32);
            print!("{name}/{pose} coverage_px={coverage}");
            probe.measure(&groups, params, index == 0, &mask);
        }
    }
}

#[test]
fn packing_preserves_winding_away_from_boundaries() {
    use super::geometry::Curve;
    // Independently solve each packed piece with f64 coordinates. This tests
    // splitting and packing, not shader execution.
    fn crossing(curve: &Curve, x: f64, y: f64) -> i32 {
        let [a, b, c, d] = curve.map(|p| Vec2::from_array(p).as_dvec2());
        if y < a.y.min(d.y) || y >= a.y.max(d.y) {
            return 0;
        }
        let up = a.y < d.y;
        let (mut lo, mut hi) = (0f64, 1f64);
        for _ in 0..32 {
            let t = (lo + hi) * 0.5;
            let s = 1. - t;
            let p = a * (s * s * s) + b * (3. * s * s * t) + c * (3. * s * t * t) + d * (t * t * t);
            if (p.y < y) == up {
                lo = t;
            } else {
                hi = t;
            }
        }
        let px = a.x * (1. - lo).powi(3)
            + 3. * b.x * (1. - lo).powi(2) * lo
            + 3. * c.x * (1. - lo) * lo * lo
            + d.x * lo.powi(3);
        if x >= px {
            0
        } else if up {
            1
        } else {
            -1
        }
    }
    for (name, path) in fixtures() {
        let g = Geometry::new(&path).unwrap();
        let reference = path.prepare(0.0001).unwrap();
        assert!(g.curves.len() <= 3 * path.commands().len());
        if name == "cubic" {
            assert_eq!(g.curves.len(), 4);
        }
        for y in 0..35 {
            for x in 0..35 {
                let p = (glam::DVec2::new(x as f64 + 0.37, y as f64 + 0.64) / 35.) * 2. - 1.;
                let w: i32 = g.curves.iter().map(|c| crossing(c, p.x, p.y)).sum();
                let inside = if g.parity { w % 2 != 0 } else { w != 0 };
                assert_eq!(inside, g.contains(&reference, p), "{name} at {p}");
            }
        }
    }
}

#[test]
fn refuses_to_drop_strokes() {
    use mir_engine::vector_path::{PathStroke, StrokeCap, StrokeJoin};
    let path = VectorPath::new(
        vec![
            Cmd::MoveTo([0., 0.]),
            Cmd::LineTo([1., 0.]),
            Cmd::LineTo([0., 1.]),
            Cmd::Close,
        ],
        Some(FillRule::NonZero),
        Some(PathStroke {
            width: 0.5,
            cap: StrokeCap::Round,
            join: StrokeJoin::Bevel,
        }),
    )
    .unwrap();
    assert!(Geometry::new(&path).is_err());
}
