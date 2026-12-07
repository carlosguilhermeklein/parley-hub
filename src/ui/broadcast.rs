//! Spark's "Send mass message" for an Openfire/Spark account: one text to
//! the contacts ticked in a list grouped as the roster is, as a normal
//! message in each chat or as an alert.

use egui::{Align, Layout};

use crate::app::App;
use crate::model::Action;
use crate::theme::{self, Icon};

pub fn show(app: &mut App, ui: &mut egui::Ui) {
    use crate::i18n::gettext;
    let palette = app.palette;
    let locale = app.locale;
    ui.horizontal(|ui| {
        theme::icon(ui, Icon::Send, 20.0, palette.accent);
        theme::text(
            ui,
            gettext(locale, "Send mass message"),
            theme::bold(18.0),
            palette.text,
        );
    });
    theme::paragraph(
        ui,
        gettext(locale, "Type the message to send to the selected people."),
        theme::regular(13.0),
        palette.secondary,
    );
    ui.add(
        egui::TextEdit::multiline(&mut app.broadcast.text)
            .font(theme::regular(14.0))
            .text_color(palette.text)
            .desired_rows(4)
            .desired_width(f32::INFINITY),
    );
    ui.horizontal(|ui| {
        ui.radio_value(
            &mut app.broadcast.alert,
            false,
            gettext(locale, "Normal message"),
        );
        ui.radio_value(
            &mut app.broadcast.alert,
            true,
            gettext(locale, "Notify as an alert"),
        );
    });
    ui.add_space(4.0);
    theme::text(
        ui,
        gettext(locale, "Send to these people"),
        theme::semibold(13.0),
        palette.text,
    );
    let ungrouped = gettext(locale, "Other contacts");
    let groups = super::contacts::grouped(
        &app.contacts,
        &app.xmpp_groups,
        &app.presence,
        "",
        &ungrouped,
        "",
    );
    let hide_offline = app.broadcast.hide_offline;
    egui::ScrollArea::vertical()
        .max_height(280.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // Rooms are not people: the empty heading is theirs.
            for (group, rows) in groups.iter().filter(|(group, _)| !group.is_empty()) {
                let rows: Vec<_> = rows
                    .iter()
                    .filter(|row| row.online || !hide_offline)
                    .collect();
                if rows.is_empty() {
                    continue;
                }
                let mut all = rows.iter().all(|row| app.broadcast.to.contains(&row.id));
                if ui
                    .checkbox(&mut all, egui::RichText::new(group).strong())
                    .changed()
                {
                    for row in &rows {
                        if all {
                            app.broadcast.to.insert(row.id.clone());
                        } else {
                            app.broadcast.to.remove(&row.id);
                        }
                    }
                }
                ui.indent(group.as_str(), |ui| {
                    for row in rows {
                        let mut on = app.broadcast.to.contains(&row.id);
                        ui.horizontal(|ui| {
                            let dot = if row.online {
                                palette.accent
                            } else {
                                palette.dim
                            };
                            let (spot, _) = ui
                                .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(spot.center(), 4.0, dot);
                            if ui.checkbox(&mut on, row.name.as_str()).changed() {
                                if on {
                                    app.broadcast.to.insert(row.id.clone());
                                } else {
                                    app.broadcast.to.remove(&row.id);
                                }
                            }
                        });
                    }
                });
            }
        });
    ui.checkbox(
        &mut app.broadcast.hide_offline,
        gettext(locale, "Hide offline users"),
    );
    ui.add_space(6.0);
    let ready = !app.broadcast.text.trim().is_empty() && !app.broadcast.to.is_empty();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if theme::pill_button(ui, &palette, &gettext(locale, "Close"), false).clicked() {
            app.dialog = None;
        }
        let send = format!("{} ({})", gettext(locale, "Send"), app.broadcast.to.len());
        if ui
            .add_enabled_ui(ready, |ui| theme::pill_button(ui, &palette, &send, true))
            .inner
            .clicked()
        {
            app.actions.push(Action::SendBroadcast);
        }
    });
}
