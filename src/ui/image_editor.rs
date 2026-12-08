//! Edits a staged picture over the whole window, before it is sent: crops and
//! turns it, and draws, writes, sticks emoji and blurs on it. The marks are
//! only drawn here; `backend::picture_marks` puts them on the picture when
//! the edit is kept.

use egui::{Align, Color32, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2};

use super::widgets;
use crate::app::{App, Pending};
use crate::model::{
    Action, CropEdge, PICTURE_COLORS, PictureCrop, PictureEdit, PictureMark, PictureSource,
    PictureTool,
};
use crate::theme::{self, Icon};

/// Room left around the cropper, in points.
const MARGIN: f32 = 28.0;
/// Height of the row of controls above and below the picture.
const BAR: f32 = 44.0;
/// Width the top bar's own buttons need (the five tools, close and keep)
/// before it moves under the window's caption buttons.
const TOP_BAR_CONTENT: f32 = 300.0;
/// Side of a corner or edge handle, in points.
const HANDLE: f32 = 13.0;
/// How far around a handle a drag still counts as gripping it.
const GRIP: f32 = 22.0;
/// The crop's border, in points.
const BORDER: f32 = 2.0;
/// The round button that keeps the crop, like the composer's send button.
const KEEP: f32 = 36.0;

/// Side of a colour swatch or an emoji to stick, in points.
const SWATCH: f32 = 24.0;

/// The emoji offered to stick on a picture: the ones people reach for when
/// they mark one up.
const EMOJI: [&str; 16] = [
    "😀", "😂", "😍", "😎", "😮", "😢", "👍", "👎", "👏", "🙏", "❤️", "🔥", "⭐", "✅", "❌", "👉",
];

/// A change asked for by the controls around the picture. It is recorded
/// while the window is drawn and applied afterwards, so the edit is not
/// consumed from inside the closure that borrows it.
#[derive(Clone, Copy)]
enum Change {
    Reset,
    Turn { clockwise: bool },
    Tool(PictureTool),
    Color([u8; 3]),
    Emoji(&'static str),
    Undo,
}

/// The cropper's layer.
pub(crate) fn area_id() -> egui::Id {
    egui::Id::unique("picture-editor")
}

/// Where the cropper notes its "Keep these changes" button, which focus enters
/// on when the keys or a screen reader opened it.
pub(crate) fn keep_note_id() -> egui::Id {
    egui::Id::unique("picture-editor-keep")
}

/// Draws the cropper over the whole window and records whatever its controls
/// asked for. The staged picture is left alone until the crop is kept.
pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut edit) = app.picture_edit.clone() else {
        return;
    };
    let palette = app.palette;
    let locale = app.locale;
    // Captured before the edit is borrowed mutably, so the closure does not
    // need the whole app.
    let source = edit.source.clone();
    let pasted = pasted_texture(app, ctx, &edit);
    let screen = ctx.content_rect();
    let mut actions = Vec::new();
    let mut change = None;
    // It covers the window, so it keeps the keyboard as the viewer does:
    // Tab walks its own controls, never the chat hidden under it. The
    // pointer already met only the cropper.
    ctx.memory_mut(|memory| {
        memory.set_modal_layer(egui::LayerId::new(egui::Order::Foreground, area_id()));
    });
    egui::Area::new(area_id())
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::hover());
            // The window takes the theme's own colour, so the controls on it
            // read in a light theme as in a dark one.
            ui.painter().rect_filled(rect, 0.0, palette.window);
            let room = rect.shrink(MARGIN);
            let top = Rect::from_min_size(room.min, vec2(room.width(), BAR));
            // The top bar drags the window and keeps its buttons clear of the
            // caption buttons ZapFast draws over the window's corners: beside
            // them while it is wide enough, under them otherwise.
            super::caption_drag(ui, top);
            let caption = super::caption_room(ui.ctx(), top, TOP_BAR_CONTENT);
            let top = Rect::from_min_max(
                top.min + vec2(caption.left, caption.top),
                top.max + vec2(-caption.right, caption.top),
            );
            let bottom =
                Rect::from_min_size(pos2(room.min.x, room.max.y - BAR), vec2(room.width(), BAR));
            let (wide, tall) = edit.displayed_size();
            let inner =
                Rect::from_min_max(pos2(room.min.x, top.max.y), pos2(room.max.x, bottom.min.y));
            let picture = fitted(vec2(wide as f32, tall as f32), inner);
            let scale = picture.width() / wide.max(1) as f32;
            if let Some(id) = texture(ui, &source, pasted.as_ref(), picture.size()) {
                paint_turned(ui, id, picture, edit.turns);
            }
            paint_marks(ui, &edit.marks, picture, scale);
            if edit.tool == PictureTool::Crop {
                crop_controls(ui, &mut edit, picture, scale);
            } else {
                mark_controls(ui, &mut edit, picture, scale);
            }
            shade_outside(
                ui,
                palette,
                picture,
                to_screen(edit.crop, picture, scale),
                edit.tool == PictureTool::Crop,
            );
            typing_field(ui, &mut edit, picture, scale, palette);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(top)
                    .layout(Layout::right_to_left(Align::Center)),
                |ui| {
                    let close = crate::i18n::gettext(locale, "Cancel (Esc)");
                    if theme::icon_button(
                        ui,
                        Icon::X,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &close,
                    )
                    .clicked()
                    {
                        actions.push(Action::CancelPictureEdit);
                    }
                    let keep = crate::i18n::gettext(locale, "Keep these changes");
                    let kept = theme::circle_button(
                        ui,
                        Icon::Check,
                        KEEP,
                        palette.accent,
                        palette.accent_hover,
                        palette.on_accent,
                        &keep,
                    );
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(keep_note_id(), kept.id));
                    if kept.clicked() {
                        actions.push(Action::ApplyPictureEdit);
                    }
                },
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(top)
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| {
                    for (tool, icon, label) in [
                        (PictureTool::Crop, Icon::Crop, "Crop"),
                        (PictureTool::Draw, Icon::Pencil, "Draw"),
                        (PictureTool::Text, Icon::Type, "Text"),
                        (PictureTool::Emoji, Icon::Smile, "Emoji"),
                        (PictureTool::Blur, Icon::Grid, "Blur"),
                    ] {
                        let label = crate::i18n::gettext(locale, label);
                        let color = if edit.tool == tool {
                            palette.accent
                        } else {
                            palette.secondary
                        };
                        let hover = if edit.tool == tool {
                            palette.accent_hover
                        } else {
                            palette.text
                        };
                        if theme::icon_button(ui, icon, 18.0, color, hover, &label).clicked() {
                            change = Some(Change::Tool(tool));
                        }
                    }
                },
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(bottom)
                    .layout(Layout::right_to_left(Align::Center)),
                |ui| {
                    let reset = crate::i18n::gettext(locale, "Reset");
                    if theme::pill_button(ui, &palette, &reset, false).clicked() {
                        change = Some(Change::Reset);
                    }
                    let right = crate::i18n::gettext(locale, "Turn right");
                    if theme::icon_button(
                        ui,
                        Icon::RotateRight,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &right,
                    )
                    .clicked()
                    {
                        change = Some(Change::Turn { clockwise: true });
                    }
                    let left = crate::i18n::gettext(locale, "Turn left");
                    if theme::icon_button(
                        ui,
                        Icon::RotateLeft,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &left,
                    )
                    .clicked()
                    {
                        change = Some(Change::Turn { clockwise: false });
                    }
                },
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(bottom)
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| {
                    if !edit.marks.is_empty() {
                        let undo = crate::i18n::gettext(locale, "Undo");
                        if theme::icon_button(
                            ui,
                            Icon::Undo,
                            18.0,
                            palette.secondary,
                            palette.text,
                            &undo,
                        )
                        .clicked()
                        {
                            change = Some(Change::Undo);
                        }
                    }
                    match edit.tool {
                        PictureTool::Draw | PictureTool::Text => {
                            if let Some(color) = swatches(ui, palette, edit.color, locale) {
                                change = Some(Change::Color(color));
                            }
                        }
                        PictureTool::Emoji => {
                            if let Some(emoji) = emoji_row(ui, palette, locale) {
                                change = Some(Change::Emoji(emoji));
                            }
                        }
                        PictureTool::Crop | PictureTool::Blur => {}
                    }
                },
            );
        });
    match change {
        Some(Change::Reset) => edit = edit.reset(),
        Some(Change::Turn { clockwise }) => edit = edit.turned(clockwise),
        Some(Change::Tool(tool)) => {
            edit.commit_typing();
            edit.tool = tool;
        }
        Some(Change::Color(color)) => edit.color = color,
        Some(Change::Emoji(emoji)) => edit.add_emoji(emoji),
        Some(Change::Undo) => edit.undo(),
        None => {}
    }
    app.picture_edit = Some(edit);
    app.actions.extend(actions);
}

/// The crop's own controls: drags inside move it, its edges and corners
/// resize it.
fn crop_controls(ui: &mut egui::Ui, edit: &mut PictureEdit, picture: Rect, scale: f32) {
    let (wide, tall) = edit.displayed_size();
    // The region is kept in the picture's pixels, so a drag is turned into
    // pixels before it is applied.
    let moving = ui.interact(
        to_screen(edit.crop, picture, scale),
        ui.scope_id().with("crop-inside"),
        // `Sense::DRAG` is not focusable: a drag needs the pointer, and a
        // focusable area is a nameless Tab stop.
        Sense::DRAG,
    );
    if moving.dragged() {
        let delta = moving.drag_delta() / scale;
        edit.crop = edit.crop.drag(
            CropEdge::Inside,
            delta.x.round() as i64,
            delta.y.round() as i64,
            wide,
            tall,
        );
    }
    for (edge, at) in handles(to_screen(edit.crop, picture, scale)) {
        let grip = Rect::from_center_size(at, Vec2::splat(GRIP));
        let response = ui
            .interact(
                grip,
                ui.scope_id().with(("crop-edge", edge as u8)),
                Sense::DRAG,
            )
            .on_hover_cursor(cursor(edge));
        if response.dragged() {
            let delta = response.drag_delta() / scale;
            edit.crop = edit.crop.drag(
                edge,
                delta.x.round() as i64,
                delta.y.round() as i64,
                wide,
                tall,
            );
        }
    }
}

/// Where a point on screen falls in the picture's pixels.
fn in_picture(pos: Pos2, picture: Rect, scale: f32) -> [f32; 2] {
    let at = (pos - picture.min) / scale;
    [at.x, at.y]
}

/// Where a point in the picture's pixels is on screen.
fn on_screen([x, y]: [f32; 2], picture: Rect, scale: f32) -> Pos2 {
    picture.min + vec2(x * scale, y * scale)
}

/// The face text is written in on the picture: bold Inter, as
/// `picture_marks` writes it.
fn text_font(size: f32) -> egui::FontId {
    theme::tabular(fastframe_fonts::Weight::Bold, size.max(1.0))
}

/// The colour of a mark, as egui paints it.
fn color32([red, green, blue]: [u8; 3]) -> Color32 {
    Color32::from_rgb(red, green, blue)
}

/// Where a text or an emoji mark sits on screen, for picking it up.
fn mark_rect(ui: &egui::Ui, mark: &PictureMark, picture: Rect, scale: f32) -> Option<Rect> {
    match mark {
        PictureMark::Text { at, text, size, .. } => {
            let galley =
                ui.painter()
                    .layout_no_wrap(text.clone(), text_font(size * scale), Color32::WHITE);
            Some(Rect::from_min_size(
                on_screen(*at, picture, scale),
                galley.size(),
            ))
        }
        PictureMark::Emoji { at, size, .. } => Some(Rect::from_center_size(
            on_screen(*at, picture, scale),
            Vec2::splat(size * scale),
        )),
        PictureMark::Stroke { .. } | PictureMark::Blur { .. } => None,
    }
}

/// The topmost text or emoji under `pos`, by its index.
fn movable_at(
    ui: &egui::Ui,
    marks: &[PictureMark],
    pos: Pos2,
    picture: Rect,
    scale: f32,
) -> Option<usize> {
    marks.iter().enumerate().rev().find_map(|(index, mark)| {
        mark_rect(ui, mark, picture, scale)
            .filter(|rect| rect.expand(4.0).contains(pos))
            .map(|_| index)
    })
}

/// The pointer's work on the picture with a marking tool: drawing, placing
/// and moving text and emoji, and blurring a region.
fn mark_controls(ui: &mut egui::Ui, edit: &mut PictureEdit, picture: Rect, scale: f32) {
    let cursor = match edit.tool {
        PictureTool::Draw | PictureTool::Blur => egui::CursorIcon::Crosshair,
        PictureTool::Text => egui::CursorIcon::Text,
        PictureTool::Emoji | PictureTool::Crop => egui::CursorIcon::Grab,
    };
    // `Sense::click_and_drag` would be a nameless Tab stop; the pointer is
    // what marks a picture, so neither is focusable.
    let response = ui
        .interact(
            picture,
            ui.scope_id().with("marking"),
            Sense::CLICK | Sense::DRAG,
        )
        .on_hover_cursor(cursor);
    let anchor_id = ui.scope_id().with("blur-anchor");
    let pointer = response.interact_pointer_pos();
    if response.drag_started()
        && let Some(pos) = pointer
    {
        let at = in_picture(pos, picture, scale);
        edit.grabbed = match edit.tool {
            PictureTool::Draw => {
                edit.marks.push(PictureMark::Stroke {
                    points: vec![at],
                    color: edit.color,
                    width: edit.stroke_width(),
                });
                Some(edit.marks.len() - 1)
            }
            PictureTool::Blur => {
                edit.marks.push(PictureMark::Blur {
                    rect: [at[0], at[1], 0.0, 0.0],
                });
                ui.data_mut(|data| data.insert_temp(anchor_id, at));
                Some(edit.marks.len() - 1)
            }
            PictureTool::Text | PictureTool::Emoji => {
                movable_at(ui, &edit.marks, pos, picture, scale)
            }
            PictureTool::Crop => None,
        };
    }
    if response.dragged()
        && let Some(index) = edit.grabbed
        && let Some(pos) = pointer
    {
        let at = in_picture(pos, picture, scale);
        let delta = response.drag_delta() / scale;
        let anchor = ui.data(|data| data.get_temp::<[f32; 2]>(anchor_id));
        match edit.marks.get_mut(index) {
            Some(PictureMark::Stroke { points, .. }) => {
                let far_enough = points
                    .last()
                    .is_none_or(|last| (last[0] - at[0]).hypot(last[1] - at[1]) * scale >= 1.5);
                if far_enough {
                    points.push(at);
                }
            }
            Some(PictureMark::Blur { rect }) => {
                if let Some(from) = anchor {
                    *rect = [
                        from[0].min(at[0]),
                        from[1].min(at[1]),
                        (at[0] - from[0]).abs(),
                        (at[1] - from[1]).abs(),
                    ];
                }
            }
            Some(mark) => mark.moved(delta.x, delta.y),
            None => {}
        }
    }
    if response.drag_stopped() {
        // A blur too small to see is a slip of the hand.
        if let Some(index) = edit.grabbed
            && let Some(PictureMark::Blur { rect }) = edit.marks.get(index)
            && (rect[2] * scale < 4.0 || rect[3] * scale < 4.0)
        {
            edit.marks.remove(index);
        }
        edit.grabbed = None;
    }
    if response.clicked()
        && let Some(pos) = pointer
    {
        let at = in_picture(pos, picture, scale);
        match edit.tool {
            PictureTool::Draw => edit.marks.push(PictureMark::Stroke {
                points: vec![at],
                color: edit.color,
                width: edit.stroke_width(),
            }),
            PictureTool::Text => {
                edit.commit_typing();
                // A click on text written before opens it again.
                let hit = movable_at(ui, &edit.marks, pos, picture, scale);
                if let Some(index) = hit
                    && let PictureMark::Text { .. } = &edit.marks[index]
                    && let PictureMark::Text {
                        at, text, color, ..
                    } = edit.marks.remove(index)
                {
                    edit.color = color;
                    edit.typing = Some((at, text));
                } else {
                    edit.typing = Some((at, String::new()));
                }
            }
            PictureTool::Emoji | PictureTool::Blur | PictureTool::Crop => {}
        }
    }
}

/// Draws the marks over the picture as they will be put on it.
fn paint_marks(ui: &egui::Ui, marks: &[PictureMark], picture: Rect, scale: f32) {
    let painter = ui.painter().with_clip_rect(picture);
    for mark in marks {
        match mark {
            PictureMark::Stroke {
                points,
                color,
                width,
            } => {
                let color = color32(*color);
                let width = width * scale;
                let screen: Vec<Pos2> = points
                    .iter()
                    .map(|point| on_screen(*point, picture, scale))
                    .collect();
                // Round ends and bends, as the picture gets them.
                for point in &screen {
                    painter.circle_filled(*point, width / 2.0, color);
                }
                if screen.len() > 1 {
                    painter.add(egui::Shape::line(screen, Stroke::new(width, color)));
                }
            }
            PictureMark::Text {
                at,
                text,
                color,
                size,
            } => {
                let galley =
                    painter.layout_no_wrap(text.clone(), text_font(size * scale), Color32::WHITE);
                let place = on_screen(*at, picture, scale);
                let fall = size * scale * crate::backend::picture_marks::SHADOW;
                painter.galley_with_override_text_color(
                    place + vec2(fall, fall),
                    galley.clone(),
                    Color32::from_black_alpha(110),
                );
                painter.galley_with_override_text_color(place, galley, color32(*color));
            }
            PictureMark::Emoji { at, emoji, size } => {
                let rect = Rect::from_center_size(
                    on_screen(*at, picture, scale),
                    Vec2::splat(size * scale),
                );
                if picture.intersects(rect) {
                    crate::emoji::paint_cluster(ui, emoji, rect);
                }
            }
            PictureMark::Blur { rect } => {
                let rect = Rect::from_min_size(
                    on_screen([rect[0], rect[1]], picture, scale),
                    vec2(rect[2] * scale, rect[3] * scale),
                );
                // Blocks, as the picture gets them, in a neutral grey here.
                painter.rect_filled(rect, 0.0, Color32::from_gray(128).gamma_multiply(0.92));
                let block = 10.0;
                let mut x = rect.min.x + block;
                while x < rect.max.x {
                    painter.vline(x, rect.y_range(), Stroke::new(1.0, Color32::from_gray(110)));
                    x += block;
                }
                let mut y = rect.min.y + block;
                while y < rect.max.y {
                    painter.hline(rect.x_range(), y, Stroke::new(1.0, Color32::from_gray(110)));
                    y += block;
                }
            }
        }
    }
}

/// The field text is typed into where it was clicked, in its own colour and
/// size, until Enter places it.
fn typing_field(
    ui: &mut egui::Ui,
    edit: &mut PictureEdit,
    picture: Rect,
    scale: f32,
    palette: theme::Palette,
) {
    let size = edit.text_size() * scale;
    let color = color32(edit.color);
    let Some((at, text)) = edit.typing.as_mut() else {
        return;
    };
    let place = on_screen(*at, picture, scale);
    let font = text_font(size);
    let measured = ui
        .painter()
        .layout_no_wrap(text.clone(), font.clone(), color)
        .size();
    let field = Rect::from_min_size(
        place,
        vec2(
            measured.x.max(size * 4.0) + size,
            measured.y.max(size * 1.2),
        ),
    );
    ui.painter().rect_stroke(
        field.expand(4.0),
        4.0,
        Stroke::new(1.5, palette.accent),
        StrokeKind::Outside,
    );
    let response = ui.put(
        field,
        egui::TextEdit::singleline(text)
            .font(font)
            .text_color(color)
            .frame(egui::Frame::NONE)
            .desired_width(field.width()),
    );
    if !response.has_focus() && !response.lost_focus() {
        response.request_focus();
    }
}

/// The colours strokes and text come in; answers with the one clicked.
fn swatches(
    ui: &mut egui::Ui,
    palette: theme::Palette,
    current: [u8; 3],
    locale: crate::i18n::Locale,
) -> Option<[u8; 3]> {
    let mut picked = None;
    ui.add_space(8.0);
    for color in PICTURE_COLORS {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(SWATCH), Sense::click());
        let name = crate::i18n::gettext(locale, "Colour");
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::Role::RadioButton,
                true,
                color == current,
                name.as_ref(),
            )
        });
        let ring = if color == current {
            palette.accent
        } else if response.hovered() {
            palette.text
        } else {
            palette.secondary
        };
        ui.painter()
            .circle_filled(rect.center(), SWATCH / 2.0 - 3.0, color32(color));
        ui.painter()
            .circle_stroke(rect.center(), SWATCH / 2.0 - 1.0, Stroke::new(2.0, ring));
        if response.clicked() {
            picked = Some(color);
        }
    }
    picked
}

/// The emoji to stick on the picture; answers with the one clicked.
fn emoji_row(
    ui: &mut egui::Ui,
    palette: theme::Palette,
    locale: crate::i18n::Locale,
) -> Option<&'static str> {
    let mut picked = None;
    ui.add_space(8.0);
    let label = crate::i18n::gettext(locale, "Emoji");
    for emoji in EMOJI {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(SWATCH + 6.0), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{label} {emoji}"))
        });
        if response.hovered() {
            ui.painter()
                .rect_filled(rect, 6.0, palette.secondary.gamma_multiply(0.25));
        }
        crate::emoji::paint_cluster(ui, emoji, rect.shrink(3.0));
        if response.clicked() {
            picked = Some(emoji);
        }
    }
    picked
}

/// The largest rectangle of `shape`'s proportions centred in `room`.
fn fitted(shape: Vec2, room: Rect) -> Rect {
    let scale = (room.width() / shape.x.max(1.0)).min(room.height() / shape.y.max(1.0));
    Rect::from_center_size(room.center(), shape * scale)
}

/// The texture to draw a pasted picture with, built from its buffer when the
/// strip no longer has it. Cropping a pasted picture leaves a file on disk and
/// takes the strip's copy of the pixels with it, so on the second visit the
/// pixels have to come from the buffer the crop was taken from.
fn pasted_texture(
    app: &mut App,
    ctx: &egui::Context,
    edit: &crate::model::PictureEdit,
) -> Option<egui::TextureHandle> {
    if let Some(at) = app.staged_at(edit.target)
        && let Some(Pending::Picture {
            texture: Some(handle),
            ..
        }) = app.pending.get(at).map(|staged| &staged.item)
    {
        return Some(handle.clone());
    }
    let PictureSource::Pasted(rgba) = &edit.source else {
        return None;
    };
    let key = std::sync::Arc::as_ptr(rgba) as usize;
    if let Some((cached, handle)) = &app.picture_texture
        && *cached == key
    {
        return Some(handle.clone());
    }
    let image = pasted_image(rgba, edit.width, edit.height)?;
    let handle = ctx.load_texture(
        format!("edited-picture-{key}"),
        image,
        egui::TextureOptions::LINEAR,
    );
    app.picture_texture = Some((key, handle.clone()));
    Some(handle)
}

/// A pasted buffer as an image to upload, capped the way the strip caps its own
/// copy so a large paste does not meet the GPU's texture limit here.
fn pasted_image(rgba: &[u8], width: u32, height: u32) -> Option<egui::ColorImage> {
    let full = image::RgbaImage::from_raw(width.max(1), height.max(1), rgba.to_vec())?;
    let small = if width > 1024 || height > 1024 {
        let scale = 1024.0 / width.max(height) as f32;
        let (wide, tall) = (
            ((width as f32 * scale) as u32).max(1),
            ((height as f32 * scale) as u32).max(1),
        );
        image::imageops::resize(&full, wide, tall, image::imageops::FilterType::Triangle)
    } else {
        full
    };
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [small.width() as usize, small.height() as usize],
        &small,
    ))
}

/// The picture's texture, once it is ready to draw.
fn texture(
    ui: &mut egui::Ui,
    source: &PictureSource,
    pasted: Option<&egui::TextureHandle>,
    size: Vec2,
) -> Option<egui::TextureId> {
    match source {
        PictureSource::File(path) => {
            let image = widgets::file_image(ui, path);
            match image.load_for_size(ui.ctx(), size) {
                Ok(egui::load::TexturePoll::Ready { texture }) => Some(texture.id),
                _ => None,
            }
        }
        PictureSource::Pasted(_) => pasted.map(egui::TextureHandle::id),
    }
}

/// Which corner of the texture each corner of the picture takes, turned by
/// whole quarter turns clockwise. Read as the picture's own corners, going
/// clockwise from the top left.
fn turned_corners(turns: u8) -> [Pos2; 4] {
    let quarter = usize::from(turns % 4);
    let corners = [
        Pos2::new(0.0, 0.0),
        Pos2::new(1.0, 0.0),
        Pos2::new(1.0, 1.0),
        Pos2::new(0.0, 1.0),
    ];
    [
        corners[(4 - quarter) % 4],
        corners[(5 - quarter) % 4],
        corners[(6 - quarter) % 4],
        corners[(7 - quarter) % 4],
    ]
}

/// Draws the picture into `rect`, turned by whole quarter turns clockwise.
/// The turn is taken out of the texture's own corners, so the pixels are
/// never copied and turning a picture costs nothing.
fn paint_turned(ui: &egui::Ui, texture: egui::TextureId, rect: Rect, turns: u8) {
    let places = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let mut mesh = egui::epaint::Mesh {
        texture_id: texture,
        ..Default::default()
    };
    for (place, uv) in places.into_iter().zip(turned_corners(turns)) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: place,
            uv,
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    ui.painter().add(egui::Shape::mesh(mesh));
}

/// Where a crop's edges and corners are on screen.
fn handles(crop: Rect) -> [(CropEdge, Pos2); 8] {
    [
        (CropEdge::TopLeft, crop.left_top()),
        (CropEdge::Top, crop.center_top()),
        (CropEdge::TopRight, crop.right_top()),
        (CropEdge::Right, crop.right_center()),
        (CropEdge::BottomRight, crop.right_bottom()),
        (CropEdge::Bottom, crop.center_bottom()),
        (CropEdge::BottomLeft, crop.left_bottom()),
        (CropEdge::Left, crop.left_center()),
    ]
}

/// The crop's place on screen, given where the picture is drawn.
fn to_screen(crop: PictureCrop, picture: Rect, scale: f32) -> Rect {
    Rect::from_min_size(
        picture.min + vec2(crop.x as f32 * scale, crop.y as f32 * scale),
        vec2(crop.width as f32 * scale, crop.height as f32 * scale),
    )
}

/// The cursor that fits the edge being dragged.
fn cursor(edge: CropEdge) -> egui::CursorIcon {
    match edge {
        CropEdge::Left | CropEdge::Right => egui::CursorIcon::ResizeHorizontal,
        CropEdge::Top | CropEdge::Bottom => egui::CursorIcon::ResizeVertical,
        CropEdge::TopLeft | CropEdge::BottomRight => egui::CursorIcon::ResizeNwSe,
        CropEdge::TopRight | CropEdge::BottomLeft => egui::CursorIcon::ResizeNeSw,
        CropEdge::Inside => egui::CursorIcon::Grab,
    }
}

/// Fades what the crop leaves out toward the window, and marks the crop's
/// border and handles in the theme's accent.
fn shade_outside(
    ui: &egui::Ui,
    palette: theme::Palette,
    picture: Rect,
    crop: Rect,
    with_handles: bool,
) {
    let shade = palette.window.gamma_multiply(0.7);
    for outside in [
        Rect::from_min_max(picture.min, pos2(picture.max.x, crop.min.y)),
        Rect::from_min_max(pos2(picture.min.x, crop.max.y), picture.max),
        Rect::from_min_max(
            pos2(picture.min.x, crop.min.y),
            pos2(crop.min.x, crop.max.y),
        ),
        Rect::from_min_max(
            pos2(crop.max.x, crop.min.y),
            pos2(picture.max.x, crop.max.y),
        ),
    ] {
        if outside.is_positive() {
            ui.painter().rect_filled(outside, 0.0, shade);
        }
    }
    ui.painter().rect_stroke(
        crop,
        0.0,
        Stroke::new(BORDER, palette.accent),
        StrokeKind::Inside,
    );
    if !with_handles {
        return;
    }
    for (_, at) in handles(crop) {
        let handle = Rect::from_center_size(at, Vec2::splat(HANDLE));
        ui.painter().rect_filled(handle, 2.0, palette.accent);
        ui.painter().rect_stroke(
            handle,
            2.0,
            Stroke::new(1.0, palette.on_accent),
            StrokeKind::Inside,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_fills_the_room_in_one_direction() {
        let room = Rect::from_min_size(egui::pos2(10.0, 10.0), vec2(1000.0, 500.0));
        let wide = fitted(vec2(1920.0, 1080.0), room);
        assert!((wide.height() - 500.0).abs() < 0.01);
        assert!((wide.width() - 500.0 * 16.0 / 9.0).abs() < 0.01);
        assert_eq!(wide.center(), room.center());
        let tall = fitted(vec2(100.0, 1000.0), room);
        assert!((tall.height() - 500.0).abs() < 0.01 && tall.width() < 60.0);
    }

    #[test]
    fn a_quarter_turn_clockwise_puts_the_top_left_at_the_top_right() {
        assert_eq!(
            turned_corners(1),
            [
                Pos2::new(0.0, 1.0),
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
            ]
        );
    }

    #[test]
    fn turning_takes_whole_quarters_and_comes_back_round() {
        assert_eq!(
            turned_corners(0),
            [
                Pos2::new(0.0, 0.0),
                Pos2::new(1.0, 0.0),
                Pos2::new(1.0, 1.0),
                Pos2::new(0.0, 1.0),
            ]
        );
        assert_eq!(turned_corners(4), turned_corners(0));
        assert_eq!(turned_corners(7), turned_corners(3));
        // Half a turn puts each corner where the one across from it was.
        assert_eq!(turned_corners(2)[0], Pos2::new(1.0, 1.0));
        assert_eq!(turned_corners(2)[1], Pos2::new(0.0, 1.0));
    }
}
