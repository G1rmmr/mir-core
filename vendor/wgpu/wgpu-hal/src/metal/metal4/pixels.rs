use super::{Solid, MAX_SOLID_RECTS};

// Same bound as the renderer's SolidFrame coverage check. A single BGRA
// scratch image therefore occupies at most 16 MiB, regardless of queue depth.
pub(super) const MAX_EXTENT: u32 = 2048;

const IDENTITY: [[f32; 4]; 4] = [
    [1., 0., 0., 0.],
    [0., 1., 0., 0.],
    [0., 0., 1., 0.],
    [0., 0., 0., 1.],
];

fn edge(pixel: f64, extent: usize) -> Option<usize> {
    // The renderer converted integer edges to clip space using f32. Allow
    // only round-trip error, well below the half-pixel coverage threshold.
    let rounded = pixel.round();
    ((pixel - rounded).abs() <= 0.001 && (0.0..=extent as f64).contains(&rounded))
        .then_some(rounded as usize)
}

fn encode_channel(linear: f64, srgb: bool) -> Option<u8> {
    if !(0.0..=1.0).contains(&linear) {
        return None;
    }
    let encoded = if !srgb {
        linear
    } else if linear <= 0.0031308 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1. / 2.4) - 0.055
    };
    // Leave clears near a quantization boundary to Metal. The GPU's sRGB
    // conversion can round differently from the software transfer function.
    let byte = encoded * 255.;
    ((byte - byte.round()).abs() <= 0.25).then_some(byte.round() as u8)
}

/// Paints the pixel-aligned subset of solid Metal draws in a tightly packed BGRA buffer.
pub(super) fn compose(draw: &Solid, output: &mut [u32]) -> bool {
    if output.is_empty()
        || draw.uniforms.projection != IDENTITY
        || draw.clear.a != 1.
        || draw.target.framebuffer_only()
        || !matches!(
            draw.target.storage_mode(),
            metal::MTLStorageMode::Shared | metal::MTLStorageMode::Managed
        )
    {
        return false;
    }
    let width = draw.target.width() as usize;
    let height = draw.target.height() as usize;
    if !(1..=MAX_EXTENT as usize).contains(&width)
        || !(1..=MAX_EXTENT as usize).contains(&height)
        || output.len() < width * height
    {
        return false;
    }

    let srgb = match draw.target.pixel_format() {
        metal::MTLPixelFormat::BGRA8Unorm => false,
        metal::MTLPixelFormat::BGRA8Unorm_sRGB => true,
        _ => return false,
    };
    let background = [draw.clear.b, draw.clear.g, draw.clear.r];
    let [Some(b), Some(g), Some(r)] = background.map(|channel| encode_channel(channel, srgb)) else {
        return false;
    };
    let clear = u32::from_ne_bytes([b, g, r, 255]);

    let Some(rectangles) = draw.uniforms.rectangles.get(..draw.rect_count) else {
        return false;
    };
    // Validate the whole draw before writing the destination.
    let mut spans = [([0; 4], 0); MAX_SOLID_RECTS];
    for (rect, span) in rectangles.iter().zip(&mut spans) {
        if rect.depth != 0.5
            || rect.color[3] != 1.
            || !rect.color[..3]
                .iter()
                .all(|&value| value == 0. || value == 1.)
        {
            return false;
        }
        let [left, top, right, bottom] = rect.bounds.map(f64::from);
        if left > right || top < bottom {
            return false;
        }
        let x = |ndc: f64| edge((ndc + 1.) * width as f64 * 0.5, width);
        let y = |ndc: f64| edge((1. - ndc) * height as f64 * 0.5, height);
        let (Some(left), Some(top), Some(right), Some(bottom)) =
            (x(left), y(top), x(right), y(bottom))
        else {
            return false;
        };
        let [r, g, b, _] = rect.color.map(|channel| (channel * 255.) as u8);
        *span = (
            [left, top, right, bottom],
            u32::from_ne_bytes([b, g, r, 255]),
        );
    }

    output[..width * height].fill(clear);
    for &([left, top, right, bottom], color) in &spans[..rectangles.len()] {
        for row in top..bottom {
            output[row * width + left..row * width + right].fill(color);
        }
    }
    true
}
