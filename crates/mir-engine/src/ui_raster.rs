//! Shape captions once per caption/color change, using packaged fonts when supplied.
use crate::{UiControl, UiKind, texture::DecodedTexture};
use cosmic_text::{Align, Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache, Wrap, fontdb};
#[cfg(not(target_arch = "wasm32"))]
use std::cell::RefCell;

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static FONTS: RefCell<(FontSystem, SwashCache)> = RefCell::new((FontSystem::new(), SwashCache::new()));
}

/// Index system fonts on the rendering thread while a game with captions loads.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prepare_fonts() {
    FONTS.with(|_| {});
}

pub(crate) struct GameFonts(FontSystem, SwashCache);

impl GameFonts {
    pub(crate) fn new(fonts: Vec<Vec<u8>>) -> Result<Option<Self>, String> {
        if fonts.is_empty() {
            return Ok(None);
        }
        let mut combined = fontdb::Database::new();
        for (index, bytes) in fonts.into_iter().enumerate() {
            let mut file = fontdb::Database::new();
            file.load_font_data(bytes);
            let mut face = file.faces().next().cloned().ok_or_else(|| {
                format!("UI font {} has no usable font face", index + 1)
            })?;
            // Do not match platform-specific names from the shaper's fallback lists.
            // Use the same family identifiers and locale on native and web.
            face.families.truncate(1);
            face.families[0].0 = format!("MIR packaged UI font {index}");
            combined.push_face_info(face);
        }
        combined.set_sans_serif_family("MIR packaged UI font 0");
        Ok(Some(Self(
            FontSystem::new_with_locale_and_db("en-US".into(), combined),
            SwashCache::new(),
        )))
    }
}

/// Choose a stable glyph resolution while preserving the projected control aspect ratio.
pub fn dimensions(width: f32, height: f32) -> [u32; 2] {
    if !width.is_finite() || !height.is_finite() || width <= 0. || height <= 0. {
        return [1, 1];
    }
    let tier = [24., 32., 48., 64., 96., 128., 192., 256.]
        .into_iter()
        .find(|h| *h >= height)
        .unwrap_or(256.);
    let ratio = (width / height).clamp(1. / 128., 128.);
    let h = tier.min(2048. / ratio);
    [(h * ratio).round().max(1.) as u32, h.round().max(1.) as u32]
}

/// Only the shape and displayed caption can change a control's raster content.
pub(crate) fn same_control_raster(a: &UiControl, b: &UiControl) -> bool {
    match (a.is_settings_gear(), b.is_settings_gear()) {
        (true, true) => true,
        (false, false) => a.kind == b.kind && (a.kind == UiKind::Panel || a.caption == b.caption),
        _ => false,
    }
}

#[cfg(test)]
pub fn rasterize(ui: &UiControl, tint: [f32; 4]) -> DecodedTexture {
    rasterize_at(ui, tint, [256, 64])
}

#[cfg(test)]
pub fn rasterize_at(ui: &UiControl, tint: [f32; 4], size: [u32; 2]) -> DecodedTexture {
    rasterize_control(ui, tint, size, false, None)
}
pub(crate) fn rasterize_entity(
    id: uuid::Uuid,
    ui: &UiControl,
    tint: [f32; 4],
    size: [u32; 2],
    fonts: Option<&mut GameFonts>,
) -> DecodedTexture {
    rasterize_control(
        ui,
        tint,
        size,
        ui.kind == UiKind::TextField || crate::runtime::debug::is_overlay(id) && ui.kind == UiKind::Label,
        fonts,
    )
}
fn rasterize_control(
    ui: &UiControl,
    tint: [f32; 4],
    size: [u32; 2],
    left_align: bool,
    fonts: Option<&mut GameFonts>,
) -> DecodedTexture {
    if ui.is_settings_gear() {
        // Rasterize an eight-tooth silhouette directly, including its central bore.
        // Supersampling keeps the icon identical across native and web font stacks.
        let [w, h] = size.map(|v| v.clamp(1, 256));
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let mut alpha: f32 = 0.;
                let mut light = 0.;
                for sy in [0.25, 0.75] {
                    for sx in [0.25, 0.75] {
                        let px = (x as f32 + sx) / w as f32 * 2. - 1.;
                        let py = (y as f32 + sy) / h as f32 * 2. - 1.;
                        let r = px.hypot(py);
                        if r > 0.97 {
                            continue;
                        }
                        let phase = (py.atan2(px) * 8.).cos();
                        let tooth = 0.55 + 0.16 * ((phase + 0.22) * 2.8).clamp(0., 1.);
                        let gear = r > 0.245 && r < tooth;
                        let a = if gear { 1. } else { 0.60 };
                        alpha += a;
                        light += a * if gear { 242. } else { 26. };
                    }
                }
                let color = (light / alpha.max(0.001)).round() as u8;
                rgba.extend([color, color, color, (alpha * 63.75).round() as u8]);
            }
        }
        return DecodedTexture {
            width: w,
            height: h,
            rgba,
        };
    }
    if ui.kind == UiKind::Panel {
        let [r, g, b, _] = tint.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
        return DecodedTexture {
            width: 1,
            height: 1,
            rgba: vec![r, g, b, 255],
        };
    }
    let size = size.map(|v| v.clamp(1, 2048));
    match fonts {
        Some(GameFonts(fonts, cache)) => draw_shaped_caption(ui, tint, size, left_align, fonts, cache),
        None => draw_caption(ui, tint, size, left_align),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn draw_caption(
    ui: &UiControl,
    tint: [f32; 4],
    size: [u32; 2],
    left_align: bool,
) -> DecodedTexture {
    FONTS.with_borrow_mut(|(fonts, cache)| draw_shaped_caption(ui, tint, size, left_align, fonts, cache))
}

fn draw_shaped_caption(
    ui: &UiControl,
    tint: [f32; 4],
    [width, height]: [u32; 2],
    left_align: bool,
    fonts: &mut FontSystem,
    cache: &mut SwashCache,
) -> DecodedTexture {
    let (w, h) = (width as usize, height as usize);
    let rgb = tint.map(|v| (255. * v.clamp(0., 1.)).round() as u8);
    let button = ui.kind.focusable();
    let background = if button {
        [rgb[0], rgb[1], rgb[2], 255]
    } else {
        [rgb[0], rgb[1], rgb[2], 0]
    };
    let mut rgba = background.repeat(w * h);
    let ink = if !button {
        [rgb[0], rgb[1], rgb[2]]
    } else if tint[0] * 0.299 + tint[1] * 0.587 + tint[2] * 0.114 > 0.6 {
        [24; 3]
    } else {
        [255; 3]
    };
    {
        let font_size = height as f32 * 0.62;
        let line_height = height as f32 * 0.83;
        let mut buffer = Buffer::new(fonts, Metrics::new(font_size, line_height));
        buffer.set_wrap(fonts, Wrap::None);
        buffer.set_text(fonts, &ui.caption, &Attrs::new(), Shaping::Advanced, None);
        buffer.shape_until_scroll(fonts, false);
        let available = width as f32 * 0.94;
        let (lines, text_width) = buffer
            .layout_runs()
            .fold((0, 0_f32), |(lines, width), run| {
                (lines + 1, width.max(run.line_w))
            });
        let left = if !left_align && (lines > 1 || text_width > available * 1.33) {
            let base = Metrics::new(height as f32 * 0.36, height as f32 * 0.44);
            for line in &mut buffer.lines {
                line.set_align(Some(Align::Center));
            }
            buffer.set_wrap(fonts, Wrap::WordOrGlyph);
            buffer.set_metrics_and_size(fonts, base, Some(available), None);
            let wrapped_lines = buffer.layout_runs().count();
            if wrapped_lines > 2 {
                let scale = 2. / wrapped_lines as f32;
                buffer.set_metrics(
                    fonts,
                    Metrics::new(base.font_size * scale, base.line_height * scale),
                );
            }
            ((width as f32 - available) * 0.5).round() as i32
        } else {
            let scale = (available / text_width.max(1.)).min(1.);
            if scale < 1. {
                buffer.set_metrics(fonts, Metrics::new(font_size * scale, line_height * scale));
            }
            if left_align {
                if ui.kind == UiKind::TextField { (width as f32 * 0.03).round() as i32 } else { 0 }
            } else {
                ((width as f32 - text_width * scale) * 0.5).round() as i32
            }
        };
        let text_height = buffer
            .layout_runs()
            .last()
            .map_or(0., |run| run.line_top + run.line_height);
        let top = ((height as f32 - text_height) * 0.5).round() as i32;
        buffer.draw(
            fonts,
            cache,
            Color::rgb(ink[0], ink[1], ink[2]),
            |x, y, w, h, color| {
                for dy in 0..h as i32 {
                    for dx in 0..w as i32 {
                        let (x, y) = (left + x + dx, top + y + dy);
                        if !(0..width as i32).contains(&x) || !(0..height as i32).contains(&y) {
                            continue;
                        }
                        let i = (y as usize * width as usize + x as usize) * 4;
                        let alpha = u16::from(color.a());
                        for (channel, value) in
                            [color.r(), color.g(), color.b()].into_iter().enumerate()
                        {
                            rgba[i + channel] = if button {
                                ((u16::from(value) * alpha
                                    + u16::from(background[channel]) * (255 - alpha))
                                    / 255) as u8
                            } else {
                                value
                            };
                        }
                        rgba[i + 3] = if button { 255 } else { color.a() };
                    }
                }
            },
        );
    }
    DecodedTexture {
        width,
        height,
        rgba,
    }
}

/// Browser players use the browser font fallback, including system CJK fonts.
#[cfg(target_arch = "wasm32")]
fn draw_caption(
    ui: &UiControl,
    tint: [f32; 4],
    [width, height]: [u32; 2],
    left_align: bool,
) -> DecodedTexture {
    use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, wasm_bindgen::JsCast};
    let pixels = (|| {
        let canvas = web_sys::window()?
            .document()?
            .create_element("canvas")
            .ok()?
            .dyn_into::<HtmlCanvasElement>()
            .ok()?;
        canvas.set_width(width);
        canvas.set_height(height);
        let context = canvas
            .get_context("2d")
            .ok()??
            .dyn_into::<CanvasRenderingContext2d>()
            .ok()?;
        let [r, g, b, _] = tint.map(|v| (v.clamp(0., 1.) * 255.).round() as u8);
        let color = format!("rgb({r},{g},{b})");
        context.set_fill_style_str(&color);
        if ui.kind.focusable() {
            context.fill_rect(0., 0., width as f64, height as f64);
            context.set_fill_style_str(
                if tint[0] * 0.299 + tint[1] * 0.587 + tint[2] * 0.114 > 0.6 {
                    "#181818"
                } else {
                    "white"
                },
            );
        }
        let font = height as f64 * 0.62;
        context.set_font(&format!("{font}px system-ui, sans-serif"));
        let measured = context.measure_text(&ui.caption).ok()?.width();
        let font = font * (width as f64 * 0.94 / measured.max(1.)).min(1.);
        context.set_font(&format!("{font}px system-ui, sans-serif"));
        context.set_text_align(if left_align { "left" } else { "center" });
        context.set_text_baseline("middle");
        context
            .fill_text(
                &ui.caption,
                if ui.kind == UiKind::TextField { width as f64 * 0.03 } else if left_align { 0. } else { width as f64 * 0.5 },
                height as f64 * 0.5,
            )
            .ok()?;
        Some(
            context
                .get_image_data(0., 0., width as f64, height as f64)
                .ok()?
                .data()
                .0,
        )
    })();
    DecodedTexture {
        width,
        height,
        rgba: pixels.unwrap_or_else(|| vec![0; width as usize * height as usize * 4]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_latin_and_hangul_have_the_reference_glyph_raster() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use sha2::{Digest, Sha256};

        let primary = include_bytes!("../tests/fixtures/ui-fonts/latin.ttf");
        let fallback = include_bytes!("../tests/fixtures/ui-fonts/hangul.ttf");
        let mut project = crate::Project::new("Font raster".into(), "empty").unwrap();
        project.settings.ui_fonts = vec!["assets/latin.ttf".into(), "assets/hangul.ttf".into()];
        let mut package = crate::package::GamePackage::new(project);
        package.ui_fonts = [
            ("assets/latin.ttf".into(), STANDARD.encode(primary)),
            ("assets/hangul.ttf".into(), STANDARD.encode(fallback)),
        ]
        .into();
        let bytes = package.to_json().unwrap();
        let reopened = crate::package::GamePackage::from_json(&bytes).unwrap();
        let fonts = reopened.ui_font_bytes().unwrap();
        let mut label = crate::Entity::ui_control(UiKind::Label, [0.; 3]);
        let ui = label.ui.as_mut().unwrap();
        ui.caption = "A 한글".into();
        let render = |fonts| {
            let mut game_fonts = GameFonts::new(fonts).unwrap();
            rasterize_entity(label.id, ui, [1.; 4], [192, 48], game_fonts.as_mut())
        };
        let actual = render(fonts);
        let primary_only = render(vec![primary.to_vec()]);
        assert_ne!(actual.rgba, primary_only.rgba);
        assert_eq!(
            hex::encode(Sha256::digest(&actual.rgba)),
            "919f33ac61cc5f1e44854025bc4e7fbb7feb586934af0f33565d589a0261a505",
            "The same packaged fonts should produce identical glyph textures on each platform",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn narrow_native_caption_wraps_a_long_translation_inside_the_button() {
        let mut button = crate::Entity::ui_control(UiKind::Button, [0.; 3])
            .ui
            .unwrap();
        button.caption = "한국어 설정으로 게임 화면 해상도를 변경합니다".into();
        let [width, height] = [160, 40];
        let texture = rasterize_at(&button, [0.1, 0.1, 0.1, 1.], [width, height]);
        let rows: Vec<_> = texture
            .rgba
            .chunks_exact(width as usize * 4)
            .enumerate()
            .filter(|(_, row)| row.chunks_exact(4).any(|pixel| pixel[0] > 128))
            .map(|(y, _)| y)
            .collect();
        assert!(rows.iter().any(|&y| (3..16).contains(&y)));
        assert!(rows.iter().any(|&y| (24..37).contains(&y)));
        assert!(!rows.contains(&0) && !rows.contains(&(height as usize - 1)));
    }

    #[test]
    fn changing_control_width_preserves_korean_glyph_proportions_at_display_scale() {
        let mut label = crate::Entity::ui_control(UiKind::Label, [0.; 3])
            .ui
            .unwrap();
        label.caption = "설정".into();
        for height in [28., 72., 144.] {
            let ink = |width| {
                let [w, h] = dimensions(width, height);
                let pixels = rasterize_at(&label, [1.; 4], [w, h]);
                let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0, 0);
                for (i, px) in pixels.rgba.chunks_exact(4).enumerate() {
                    if px[3] > 128 {
                        let x = i as u32 % w;
                        let y = i as u32 / w;
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
                (
                    (max_x - min_x + 1) as f32 * width / w as f32,
                    (max_y - min_y + 1) as f32 * height / h as f32,
                )
            };
            let a = ink(height * 3.);
            let b = ink(height * 8.);
            assert!((a.0 - b.0).abs() < 1.1 && (a.1 - b.1).abs() < 1.1);
            assert!(a.1 > height * 0.35);
        }
    }

    #[test]
    fn captions_render_ink_and_use_the_correct_background() {
        for kind in [UiKind::Label, UiKind::Button] {
            let ui = UiControl {
                translation: None,
                english: None,
                settings_button: false,
                pinned_gear: None,
                toggle_effect: None,
                kind,
                caption: "MIR 버튼".into(),
            };
            let image = rasterize(&ui, [0.2, 0.3, 0.5, 1.]);
            assert_eq!(image.rgba[3], if kind == UiKind::Label { 0 } else { 255 });
            assert!(
                image
                    .rgba
                    .chunks_exact(4)
                    .any(|px| px[3] > 0 && px != &image.rgba[..4])
            );
        }
    }
}
