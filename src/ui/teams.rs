//! A Teams account's second rail tab in the list pane: its teams with their
//! channels, or its activity feed. A click opens the channel or chat beside it.

use egui::{Sense, pos2, vec2};

use crate::app::App;
use crate::model::{Action, TeamsActivity, TeamsTab};
use crate::theme;

pub fn list(app: &mut App, ui: &mut egui::Ui) {
    match app.teams_tab {
        TeamsTab::Channels => channels(app, ui),
        TeamsTab::Activity => activity(app, ui),
    }
}

/// Each team's channels whose team or channel name holds `query`, ignoring case.
fn matching<'a>(
    teams: &'a [(String, Vec<(String, String)>)],
    query: &str,
) -> Vec<(&'a str, Vec<&'a (String, String)>)> {
    let query = query.trim().to_lowercase();
    teams
        .iter()
        .filter_map(|(team, channels)| {
            let team_matches = team.to_lowercase().contains(&query);
            let kept: Vec<_> = channels
                .iter()
                .filter(|(_, name)| team_matches || name.to_lowercase().contains(&query))
                .collect();
            (!kept.is_empty()).then_some((team.as_str(), kept))
        })
        .collect()
}

fn empty(app: &App, ui: &mut egui::Ui, text: &'static str) {
    ui.add_space(24.0);
    theme::paragraph(
        ui,
        crate::i18n::gettext(app.locale, text),
        theme::regular(13.5),
        app.palette.secondary,
    );
}

fn channels(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let teams = app.teams_channels.clone();
    let shown = matching(&teams, &app.calls_search);
    if shown.is_empty() {
        empty(app, ui, "No teams yet. They appear once you are signed in.");
        return;
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (team, channels) in shown {
                ui.add_space(10.0);
                theme::text(ui, team, theme::semibold(12.5), palette.secondary);
                for (id, name) in channels {
                    let open = app.open_chat.as_deref() == Some(id.as_str());
                    if row(app, ui, &format!("# {name}"), None, open, false) {
                        app.actions.push(Action::StartChat {
                            id: id.clone(),
                            name: format!("{team} › {name}"),
                            dismiss_dialog: false,
                        });
                    }
                }
            }
        });
}

fn activity(app: &mut App, ui: &mut egui::Ui) {
    let query = app.calls_search.trim().to_lowercase();
    let items: Vec<TeamsActivity> = app
        .teams_activity
        .iter()
        .filter(|item| {
            query.is_empty()
                || item.who.to_lowercase().contains(&query)
                || item.place.to_lowercase().contains(&query)
                || item.preview.to_lowercase().contains(&query)
        })
        .cloned()
        .collect();
    if items.is_empty() {
        empty(
            app,
            ui,
            "No activity yet. Mentions, replies and reactions appear here.",
        );
        return;
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(6.0);
            for item in items {
                let title = if item.place.is_empty() {
                    item.who.clone()
                } else {
                    format!("{} · {}", item.who, item.place)
                };
                let open = app.open_chat.as_deref() == Some(item.chat.as_str());
                if row(app, ui, &title, Some(&item.preview), open, !item.read) {
                    let name = if item.place.is_empty() {
                        item.who
                    } else {
                        item.place
                    };
                    app.actions.push(Action::StartChat {
                        id: item.chat,
                        name,
                        dismiss_dialog: false,
                    });
                }
            }
        });
}

/// One clickable row: a title, an optional second line, lit while its chat
/// is open, with a dot while it is unread. Returns whether it was clicked.
fn row(
    app: &App,
    ui: &mut egui::Ui,
    title: &str,
    detail: Option<&str>,
    open: bool,
    unread: bool,
) -> bool {
    let palette = app.palette;
    let height = if detail.is_some() { 52.0 } else { 34.0 };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let label = match detail {
        Some(detail) => format!("{title}: {detail}"),
        None => title.to_owned(),
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label.as_str()));
    theme::reveal_focus(&response);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if open || response.hovered() || response.has_focus() {
            painter.rect_filled(rect, 8.0, palette.surface_hover);
        }
        if unread {
            painter.circle_filled(
                pos2(rect.left() + 8.0, rect.center().y),
                4.0,
                palette.accent,
            );
        }
        let left = rect.left() + 18.0;
        let width = (rect.width() - 26.0).max(0.0);
        let title_y = if detail.is_some() {
            rect.top() + 17.0
        } else {
            rect.center().y
        };
        let title = super::widgets::line(ui, title, theme::medium(14.0), palette.text, width, 1);
        title.paint(ui, pos2(left, title_y - title.size().y / 2.0), palette.text);
        if let Some(detail) = detail {
            let detail = super::widgets::line(
                ui,
                detail,
                theme::regular(12.5),
                palette.secondary,
                width,
                1,
            );
            detail.paint(
                ui,
                pos2(left, rect.top() + 36.0 - detail.size().y / 2.0),
                palette.secondary,
            );
        }
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_found_by_team_or_channel_name() {
        let teams = vec![
            (
                "TI".to_owned(),
                vec![("19:a@thread.tacv2".to_owned(), "Geral".to_owned())],
            ),
            (
                "Comercial".to_owned(),
                vec![
                    ("19:b@thread.tacv2".to_owned(), "Geral".to_owned()),
                    ("19:c@thread.tacv2".to_owned(), "Vendas".to_owned()),
                ],
            ),
        ];
        assert_eq!(matching(&teams, "").len(), 2);
        let found = matching(&teams, "vend");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "Comercial");
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(
            matching(&teams, "ti")[0].1.len(),
            1,
            "a team's name keeps all its channels"
        );
    }
}
