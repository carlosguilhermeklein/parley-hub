//! Sending contacts: the person picks saved people, who go to the chat as
//! contact cards, one message for all of them, as on the phone.

use egui::{Align, Layout, Sense, pos2, vec2};

use crate::app::App;
use crate::model::Action;
use crate::theme::{self, Icon};

/// The people a contact card can carry: only those whose number is known,
/// since a card without one offers nothing to message.
pub(super) fn shareable(app: &App, needle: &str) -> Vec<crate::model::Contact> {
    super::dialogs::contact_choices(app, needle)
        .into_iter()
        .filter(|contact| crate::model::phone_of(&contact.id).is_some())
        .collect()
}

pub fn show(app: &mut App, ui: &mut egui::Ui, chat: &str) {
    let palette = app.palette;
    ui.horizontal(|ui| {
        theme::icon(ui, Icon::Contact, 20.0, palette.accent);
        theme::text(
            ui,
            crate::i18n::gettext(app.locale, "Send contacts"),
            theme::bold(18.0),
            palette.text,
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(
                ui,
                Icon::X,
                16.0,
                palette.secondary,
                palette.text,
                &crate::i18n::gettext(app.locale, "Close"),
            )
            .clicked()
            {
                app.actions.push(Action::CloseDialog);
            }
        });
    });
    ui.add_space(8.0);
    let width = ui.available_width();
    let field = egui::Id::unique("share-contacts-search");
    let hint = crate::i18n::gettext(app.locale, "Search contacts");
    let search = super::widgets::search_field(
        ui,
        app.locale,
        &palette,
        field,
        &mut app.shared_contacts_search,
        &hint,
        width,
    );
    if ui.memory(|memory| memory.focused().is_none()) {
        search.request_focus();
    }
    let needle = crate::util::search_key(app.shared_contacts_search.trim());
    let contacts = shareable(app, &needle);
    let full = app.shared_contacts.len() >= crate::model::SHARED_CONTACTS_LIMIT;
    let row_height = theme::ROW_HEIGHT;
    let room = (ui.ctx().content_rect().height() - 300.0).clamp(100.0, 420.0);
    let list_height = (contacts.len().max(1) as f32 * row_height).min(room);
    egui::ScrollArea::vertical()
        .id_salt("share-contacts-list")
        .max_height(list_height)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, contacts.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for contact in &contacts[range] {
                let name = app.display_name(&contact.id);
                let selected = app.shared_contacts.contains(&contact.id);
                let blocked = full && !selected;
                let (rect, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_height), Sense::click());
                theme::reveal_focus(&response);
                response.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, &name)
                });
                if ui.is_rect_visible(rect) {
                    if (response.hovered() && !blocked) || selected {
                        super::widgets::dialog_row_highlight(ui, rect, palette.surface_hover);
                    }
                    let check = egui::Rect::from_center_size(
                        pos2(rect.right() - 18.0, rect.center().y),
                        egui::Vec2::splat(20.0),
                    );
                    if super::widgets::round_check(
                        ui,
                        &palette,
                        check,
                        &contact.id,
                        selected,
                        !blocked,
                        &name,
                    ) {
                        app.actions
                            .push(Action::ToggleSharedContact(contact.id.clone()));
                    }
                    let avatar = egui::Rect::from_center_size(
                        pos2(rect.left() + 23.0, rect.center().y),
                        egui::Vec2::splat(38.0),
                    );
                    let picture = app.avatar(&contact.id);
                    super::widgets::paint_avatar(
                        ui,
                        &palette,
                        avatar,
                        &name,
                        &contact.id,
                        picture.as_deref(),
                    );
                    let text_width = rect.width() - 90.0;
                    let title = super::widgets::line(
                        ui,
                        &name,
                        theme::medium(14.5),
                        palette.text,
                        text_width,
                        1,
                    );
                    let phone = crate::model::phone_of(&contact.id)
                        .map(crate::util::phone)
                        .unwrap_or_default();
                    let detail = super::widgets::line(
                        ui,
                        &phone,
                        theme::regular(12.5),
                        palette.secondary,
                        text_width,
                        1,
                    );
                    let top = rect.center().y - (title.size().y + detail.size().y) / 2.0;
                    let colour = if blocked {
                        palette.secondary
                    } else {
                        palette.text
                    };
                    title.paint(ui, pos2(rect.left() + 50.0, top), colour);
                    detail.paint(
                        ui,
                        pos2(rect.left() + 50.0, top + title.size().y),
                        palette.secondary,
                    );
                }
                let response = if blocked {
                    response
                } else {
                    response.on_hover_cursor(egui::CursorIcon::PointingHand)
                };
                if response.clicked() && !blocked {
                    app.actions
                        .push(Action::ToggleSharedContact(contact.id.clone()));
                }
            }
        });
    if contacts.is_empty() {
        theme::text(
            ui,
            crate::i18n::gettext(app.locale, "No matching contacts"),
            theme::regular(13.0),
            palette.secondary,
        );
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let cancel = crate::i18n::gettext(app.locale, "Cancel");
        if theme::soft_button(ui, &palette, None, cancel.as_ref(), false).clicked() {
            app.actions.push(Action::CloseDialog);
        }
        let count = app.shared_contacts.len();
        ui.add_enabled_ui(count > 0 && app.link.is_connected(), |ui| {
            let send = if count > 1 {
                crate::i18n::gettext(app.locale, "Send {count}")
                    .replace("{count}", &count.to_string())
            } else {
                crate::i18n::gettext(app.locale, "Send").into_owned()
            };
            if theme::pill_button(ui, &palette, &send, true).clicked() {
                app.actions.push(Action::SendContacts {
                    chat: chat.to_owned(),
                    contacts: app.shared_contacts.clone(),
                });
            }
        });
    });
}
