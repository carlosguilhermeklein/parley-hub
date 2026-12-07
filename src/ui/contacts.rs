//! An Openfire/Spark account's contact list, as Spark shows it: the roster's
//! groups, who is online first in each, and a click opens the chat.

use std::collections::{BTreeMap, HashMap};

use egui::{Align2, Sense, pos2, vec2};

use crate::app::{App, Presence};
use crate::model::{Action, Contact};
use crate::theme;

/// One contact as the list draws it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) online: bool,
}

/// The roster's groups in name order, contacts without one last under
/// `ungrouped`, each with who is online first and then by name. A contact in
/// several groups is in each, as in Spark. `query` keeps names or ids that
/// contain it, ignoring case.
pub(super) fn grouped(
    contacts: &HashMap<String, Contact>,
    groups: &HashMap<String, Vec<String>>,
    presence: &HashMap<String, Presence>,
    query: &str,
    ungrouped: &str,
    rooms: &str,
) -> Vec<(String, Vec<Row>)> {
    let query = query.trim().to_lowercase();
    let mut filed: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    let mut rest = Vec::new();
    let mut room_rows = Vec::new();
    for contact in contacts.values() {
        let name = contact.full_name.clone().unwrap_or_else(|| {
            contact
                .id
                .split('@')
                .next()
                .unwrap_or(&contact.id)
                .to_owned()
        });
        if !query.is_empty()
            && !name.to_lowercase().contains(&query)
            && !contact.id.to_lowercase().contains(&query)
        {
            continue;
        }
        let row = |name: String| Row {
            id: contact.id.clone(),
            name,
            online: presence.get(&contact.id).is_some_and(|seen| seen.online),
        };
        // Rooms on the conference service gather under their own heading.
        if contact
            .id
            .rsplit('@')
            .next()
            .is_some_and(|domain| domain.starts_with("conference."))
        {
            room_rows.push(row(name));
            continue;
        }
        match groups.get(&contact.id).filter(|names| !names.is_empty()) {
            Some(names) => {
                for group in names {
                    filed
                        .entry(group.clone())
                        .or_default()
                        .push(row(name.clone()));
                }
            }
            None => rest.push(row(name)),
        }
    }
    let mut list: Vec<(String, Vec<Row>)> = filed.into_iter().collect();
    if !room_rows.is_empty() {
        list.insert(0, (rooms.to_owned(), room_rows));
    }
    if !rest.is_empty() {
        list.push((ungrouped.to_owned(), rest));
    }
    for (_, rows) in &mut list {
        rows.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }
    list
}

pub fn list(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let ungrouped = crate::i18n::gettext(locale, "Other contacts");
    let rooms = crate::i18n::gettext(locale, "Rooms");
    let groups = grouped(
        &app.contacts,
        &app.xmpp_groups,
        &app.presence,
        &app.calls_search,
        &ungrouped,
        &rooms,
    );
    // Spark's "Send mass message", for the people in the list.
    if theme::soft_button(
        ui,
        &palette,
        Some(crate::theme::Icon::Send),
        &crate::i18n::gettext(locale, "Send mass message"),
        false,
    )
    .clicked()
    {
        app.actions
            .push(Action::ShowDialog(crate::model::Dialog::XmppBroadcast));
    }
    if groups.is_empty() {
        ui.add_space(24.0);
        theme::paragraph(
            ui,
            crate::i18n::gettext(
                locale,
                "No contacts yet. They appear once you are signed in.",
            ),
            theme::regular(13.5),
            palette.secondary,
        );
        return;
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (group, rows) in groups {
                let online = rows.iter().filter(|row| row.online).count();
                ui.add_space(10.0);
                theme::text(
                    ui,
                    format!("{group} ({online}/{})", rows.len()),
                    theme::semibold(12.5),
                    palette.secondary,
                );
                for row in rows {
                    let open = app.open_chat.as_deref() == Some(row.id.as_str());
                    let (rect, response) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
                    let status = if row.online {
                        crate::i18n::gettext(locale, "online")
                    } else {
                        crate::i18n::gettext(locale, "offline")
                    };
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::Button,
                            true,
                            format!("{}, {status}", row.name),
                        )
                    });
                    theme::reveal_focus(&response);
                    if ui.is_rect_visible(rect) {
                        let painter = ui.painter();
                        if open || response.hovered() || response.has_focus() {
                            painter.rect_filled(rect, 8.0, palette.surface_hover);
                        }
                        let dot = pos2(rect.left() + 16.0, rect.center().y);
                        if row.online {
                            painter.circle_filled(dot, 5.0, palette.accent);
                        } else {
                            painter.circle_stroke(dot, 4.5, egui::Stroke::new(1.5, palette.dim));
                        }
                        painter.text(
                            pos2(rect.left() + 32.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            &row.name,
                            theme::regular(14.5),
                            if row.online {
                                palette.text
                            } else {
                                palette.secondary
                            },
                        );
                    }
                    if response
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        app.actions.push(Action::StartChat {
                            id: row.id,
                            name: row.name,
                            dismiss_dialog: false,
                        });
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: &str, name: Option<&str>) -> (String, Contact) {
        (
            id.to_owned(),
            Contact {
                id: id.to_owned(),
                full_name: name.map(str::to_owned),
                first_name: None,
                push_name: None,
            },
        )
    }

    #[test]
    fn groups_list_who_is_online_first_and_keep_the_ungrouped_last() {
        let contacts = HashMap::from([
            contact("ana@localhost", Some("Ana")),
            contact("bia@localhost", Some("Bia")),
            contact("caio@localhost", None),
            contact("dani@localhost", Some("Dani")),
        ]);
        let groups = HashMap::from([
            ("ana@localhost".to_owned(), vec!["TI".to_owned()]),
            (
                "bia@localhost".to_owned(),
                vec!["TI".to_owned(), "Comercial".to_owned()],
            ),
            ("caio@localhost".to_owned(), vec!["TI".to_owned()]),
        ]);
        let presence = HashMap::from([(
            "caio@localhost".to_owned(),
            Presence {
                online: true,
                last_seen: None,
            },
        )]);
        let list = grouped(&contacts, &groups, &presence, "", "Outros", "Salas");
        let names: Vec<(&str, Vec<&str>)> = list
            .iter()
            .map(|(group, rows)| {
                (
                    group.as_str(),
                    rows.iter().map(|row| row.name.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("Comercial", vec!["Bia"]),
                ("TI", vec!["caio", "Ana", "Bia"]),
                ("Outros", vec!["Dani"]),
            ]
        );
        let found = grouped(&contacts, &groups, &presence, "DAN", "Outros", "Salas");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1[0].id, "dani@localhost");
    }
}
