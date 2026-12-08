//! Puts what the picture editor drew, wrote, stuck and blurred on a picture
//! on its way out. Strokes and text are drawn with tiny-skia, text in Inter
//! from its outlines, emoji from the bundled colour emoji font's pictures,
//! all in-process, so nothing leaves the machine but the finished picture.

use resvg::tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform,
};
use skrifa::instance::Size;
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, MetadataProvider};

use crate::model::PictureMark;

/// Noto Color Emoji, whose pictures stamp the emoji.
const EMOJI_FONT: &[u8] = include_bytes!("../../assets/fonts/NotoColorEmoji.ttf");

/// The weight text is written in: bold, so it reads over a photo.
pub const TEXT_WEIGHT: f32 = 700.0;

/// Line height as a share of the text's size.
pub const LINE_HEIGHT: f32 = 1.25;

/// How far the text's shadow falls, as a share of its size.
pub const SHADOW: f32 = 0.06;

/// The blocks a blur turns a region into: this many across its longer side,
/// and never smaller than [`BLUR_BLOCK_LEAST`] pixels.
const BLUR_BLOCKS: f32 = 14.0;
const BLUR_BLOCK_LEAST: u32 = 8;

/// Draws `marks` on `picture`, in order.
pub fn draw(picture: &mut image::RgbaImage, marks: &[PictureMark]) {
    if marks.is_empty() {
        return;
    }
    let (width, height) = picture.dimensions();
    let Some(mut pixmap) = Pixmap::new(width.max(1), height.max(1)) else {
        return;
    };
    // tiny-skia works in premultiplied colour.
    for (into, from) in pixmap
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(picture.as_raw().as_chunks::<4>().0)
    {
        let alpha = u16::from(from[3]);
        for channel in 0..3 {
            into[channel] = ((u16::from(from[channel]) * alpha + 127) / 255) as u8;
        }
        into[3] = from[3];
    }
    for mark in marks {
        match mark {
            PictureMark::Stroke {
                points,
                color,
                width,
            } => stroke(&mut pixmap, points, *color, *width),
            PictureMark::Text {
                at,
                text,
                color,
                size,
            } => write_text(&mut pixmap, *at, text, *color, *size),
            PictureMark::Emoji { at, emoji, size } => stamp(&mut pixmap, *at, emoji, *size),
            PictureMark::Blur { rect } => blur(&mut pixmap, *rect),
        }
    }
    for (into, from) in picture
        .as_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pixmap.data().as_chunks::<4>().0)
    {
        let alpha = from[3];
        for channel in 0..3 {
            into[channel] = if alpha == 0 {
                0
            } else {
                ((u16::from(from[channel]) * 255 + u16::from(alpha) / 2) / u16::from(alpha))
                    .min(255) as u8
            };
        }
        into[3] = alpha;
    }
}

fn paint(color: [u8; 3], alpha: u8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color[0], color[1], color[2], alpha);
    paint.anti_alias = true;
    paint
}

/// A line through `points`, round at its ends and bends; a single point is
/// a dot.
fn stroke(pixmap: &mut Pixmap, points: &[[f32; 2]], color: [u8; 3], width: f32) {
    let Some(first) = points.first() else { return };
    let mut path = PathBuilder::new();
    if points.len() == 1 {
        let Some(dot) = PathBuilder::from_circle(first[0], first[1], width / 2.0) else {
            return;
        };
        pixmap.fill_path(
            &dot,
            &paint(color, 255),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        return;
    }
    path.move_to(first[0], first[1]);
    for point in &points[1..] {
        path.line_to(point[0], point[1]);
    }
    let Some(path) = path.finish() else { return };
    let line = Stroke {
        width: width.max(1.0),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(
        &path,
        &paint(color, 255),
        &line,
        Transform::identity(),
        None,
    );
}

/// Turns a glyph's outline into a path, from the font's upward y to the
/// picture's downward y, placed at `origin` on the baseline.
struct Pen {
    path: PathBuilder,
    origin: [f32; 2],
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.origin[0] + x, self.origin[1] - y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.origin[0] + x, self.origin[1] - y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.path.quad_to(
            self.origin[0] + cx0,
            self.origin[1] - cy0,
            self.origin[0] + x,
            self.origin[1] - y,
        );
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.path.cubic_to(
            self.origin[0] + cx0,
            self.origin[1] - cy0,
            self.origin[0] + cx1,
            self.origin[1] - cy1,
            self.origin[0] + x,
            self.origin[1] - y,
        );
    }
    fn close(&mut self) {
        self.path.close();
    }
}

/// The outline of `text` in bold Inter, its block's top left at `at`, or
/// `None` when nothing in it has an outline.
pub fn text_path(at: [f32; 2], text: &str, size: f32) -> Option<resvg::tiny_skia::Path> {
    let font = FontRef::new(fastframe_fonts::INTER).ok()?;
    let location = font.axes().location([("wght", TEXT_WEIGHT)]);
    let size_of = Size::new(size);
    let metrics = font.metrics(size_of, &location);
    let advances = font.glyph_metrics(size_of, &location);
    let outlines = font.outline_glyphs();
    let charmap = font.charmap();
    let mut pen = Pen {
        path: PathBuilder::new(),
        origin: [0.0, 0.0],
    };
    for (row, line) in text.split('\n').enumerate() {
        let baseline = at[1] + row as f32 * size * LINE_HEIGHT + metrics.ascent;
        let mut x = at[0];
        for character in line.chars() {
            let Some(glyph) = charmap.map(character) else {
                x += size * 0.3;
                continue;
            };
            pen.origin = [x, baseline];
            if let Some(outline) = outlines.get(glyph) {
                let _ = outline.draw(DrawSettings::unhinted(size_of, &location), &mut pen);
            }
            x += advances.advance_width(glyph).unwrap_or(size * 0.5);
        }
    }
    pen.path.finish()
}

/// Writes `text` with a soft shadow under it, so it reads on any picture.
fn write_text(pixmap: &mut Pixmap, at: [f32; 2], text: &str, color: [u8; 3], size: f32) {
    let Some(path) = text_path(at, text, size) else {
        return;
    };
    let fall = size * SHADOW;
    pixmap.fill_path(
        &path,
        &paint([0, 0, 0], 110),
        FillRule::Winding,
        Transform::from_translate(fall, fall),
        None,
    );
    pixmap.fill_path(
        &path,
        &paint(color, 255),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// The emoji's picture from the bundled font, `side` pixels square, in
/// premultiplied colour; `None` for one it does not draw.
pub fn emoji_picture(emoji: &str, side: u32) -> Option<image::RgbaImage> {
    let font = FontRef::new(EMOJI_FONT).ok()?;
    let character = emoji.chars().next()?;
    let glyph = font.charmap().map(character)?;
    let bitmap = font
        .bitmap_strikes()
        .glyph_for_size(Size::new(128.0), glyph)?;
    let skrifa::bitmap::BitmapData::Png(png) = bitmap.data else {
        return None;
    };
    let picture = image::load_from_memory(png).ok()?.to_rgba8();
    Some(image::imageops::resize(
        &picture,
        side.max(1),
        side.max(1),
        image::imageops::FilterType::Lanczos3,
    ))
}

/// Puts the emoji's picture centred on `at`.
fn stamp(pixmap: &mut Pixmap, at: [f32; 2], emoji: &str, size: f32) {
    let side = size.round().max(1.0) as u32;
    let Some(picture) = emoji_picture(emoji, side) else {
        return;
    };
    let Some(mut sticker) = Pixmap::new(side, side) else {
        return;
    };
    for (into, from) in sticker
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(picture.as_raw().as_chunks::<4>().0)
    {
        let alpha = u16::from(from[3]);
        for channel in 0..3 {
            into[channel] = ((u16::from(from[channel]) * alpha + 127) / 255) as u8;
        }
        into[3] = from[3];
    }
    let half = side as f32 / 2.0;
    pixmap.draw_pixmap(
        (at[0] - half).round() as i32,
        (at[1] - half).round() as i32,
        sticker.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// The side of a blur's blocks for a region of this size.
pub fn blur_block(width: f32, height: f32) -> u32 {
    ((width.max(height) / BLUR_BLOCKS) as u32).max(BLUR_BLOCK_LEAST)
}

/// Turns the region to blocks of one colour each, the average of what they
/// cover, coarse enough that text in it cannot be read back.
fn blur(pixmap: &mut Pixmap, [x, y, width, height]: [f32; 4]) {
    let (wide, tall) = (pixmap.width() as i64, pixmap.height() as i64);
    let left = (x.floor() as i64).clamp(0, wide);
    let top = (y.floor() as i64).clamp(0, tall);
    let right = ((x + width).ceil() as i64).clamp(0, wide);
    let bottom = ((y + height).ceil() as i64).clamp(0, tall);
    if right <= left || bottom <= top {
        return;
    }
    let block = i64::from(blur_block(width, height));
    let stride = wide as usize * 4;
    let data = pixmap.data_mut();
    let mut block_top = top;
    while block_top < bottom {
        let block_bottom = (block_top + block).min(bottom);
        let mut block_left = left;
        while block_left < right {
            let block_right = (block_left + block).min(right);
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for row in block_top..block_bottom {
                for column in block_left..block_right {
                    let at = row as usize * stride + column as usize * 4;
                    for channel in 0..4 {
                        sum[channel] += u64::from(data[at + channel]);
                    }
                    count += 1;
                }
            }
            let mean = sum.map(|total| (total / count.max(1)) as u8);
            for row in block_top..block_bottom {
                for column in block_left..block_right {
                    let at = row as usize * stride + column as usize * 4;
                    data[at..at + 4].copy_from_slice(&mean);
                }
            }
            block_left = block_right;
        }
        block_top = block_bottom;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_pixel(width, height, image::Rgba([0, 0, 255, 255]))
    }

    #[test]
    fn a_stroke_colours_the_pixels_it_crosses_and_no_others() {
        let mut picture = blank(40, 40);
        draw(
            &mut picture,
            &[PictureMark::Stroke {
                points: vec![[5.0, 20.0], [35.0, 20.0]],
                color: [255, 0, 0],
                width: 4.0,
            }],
        );
        assert_eq!(*picture.get_pixel(20, 20), image::Rgba([255, 0, 0, 255]));
        assert_eq!(*picture.get_pixel(20, 5), image::Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn a_single_point_is_a_dot() {
        let mut picture = blank(20, 20);
        draw(
            &mut picture,
            &[PictureMark::Stroke {
                points: vec![[10.0, 10.0]],
                color: [255, 255, 255],
                width: 6.0,
            }],
        );
        assert_eq!(
            *picture.get_pixel(10, 10),
            image::Rgba([255, 255, 255, 255])
        );
    }

    #[test]
    fn text_is_written_where_it_was_placed() {
        let mut picture = blank(200, 80);
        draw(
            &mut picture,
            &[PictureMark::Text {
                at: [10.0, 10.0],
                text: "HI".into(),
                color: [255, 255, 255],
                size: 48.0,
            }],
        );
        let white = |x0: u32, x1: u32| {
            (x0..x1)
                .flat_map(|x| (0..80).map(move |y| (x, y)))
                .filter(|&(x, y)| picture.get_pixel(x, y)[0] > 200)
                .count()
        };
        assert!(white(10, 80) > 50, "the letters are drawn");
        assert_eq!(white(120, 200), 0, "nothing past them");
    }

    #[test]
    fn an_emoji_is_stamped_in_colour() {
        let mut picture = blank(64, 64);
        draw(
            &mut picture,
            &[PictureMark::Emoji {
                at: [32.0, 32.0],
                emoji: "😀".into(),
                size: 48.0,
            }],
        );
        // The yellow face covers the middle, where the picture was blue.
        let middle = picture.get_pixel(32, 20);
        assert!(middle[0] > 150 && middle[2] < 150, "got {middle:?}");
        assert!(emoji_picture("not an emoji", 16).is_none());
    }

    #[test]
    fn a_blur_makes_each_block_one_colour_and_leaves_the_rest() {
        let mut picture = image::RgbaImage::from_fn(64, 64, |x, y| {
            image::Rgba([(x * 4) as u8, (y * 4) as u8, 0, 255])
        });
        let before = picture.clone();
        draw(
            &mut picture,
            &[PictureMark::Blur {
                rect: [0.0, 0.0, 32.0, 32.0],
            }],
        );
        let block = blur_block(32.0, 32.0);
        assert_eq!(
            picture.get_pixel(0, 0),
            picture.get_pixel(block - 1, block - 1)
        );
        assert_ne!(picture.get_pixel(0, 0), before.get_pixel(0, 0));
        assert_eq!(picture.get_pixel(40, 40), before.get_pixel(40, 40));
    }

    #[test]
    fn see_through_pixels_survive_the_round_trip() {
        let mut picture = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 128]));
        draw(
            &mut picture,
            &[PictureMark::Blur {
                rect: [100.0, 100.0, 4.0, 4.0],
            }],
        );
        let pixel = picture.get_pixel(2, 2);
        assert_eq!(pixel[3], 128);
        assert!(pixel[0].abs_diff(10) <= 1 && pixel[2].abs_diff(30) <= 1);
    }
}
