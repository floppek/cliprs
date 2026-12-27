use egui::{Align, Align2, Frame, Layout, Margin, RichText, Sense, Stroke, Ui, Vec2};

use super::{
    components::{self, Icon},
    theme::*,
    ActiveTab,
};

pub(super) const HEIGHT: f32 = 58.0;

pub struct Header<'a> {
    pub tab: ActiveTab,
    pub hotkey: &'a str,
    pub available: bool,
    pub live: bool,
    pub paused: bool,
    pub waiting: bool,
    pub choosing_source: bool,
    pub can_save: bool,
    pub seconds: u64,
    pub details: &'a str,
}

pub enum Action {
    Switch(ActiveTab),
    Save,
    Toggle,
    CopyDiagnostics,
}

impl Header<'_> {
    pub fn show(&self, ui: &mut Ui) -> Option<Action> {
        let mut action = None;
        let panel = egui::Panel::top("navigation")
            .exact_size(HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(BG_SURFACE)
                    .inner_margin(Margin::symmetric(24, 0)),
            )
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), HEIGHT),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.add(
                            egui::Image::new(egui::include_image!(
                                "../../assets/icon/cliprs_64.png"
                            ))
                            .fit_to_exact_size(Vec2::splat(34.0)),
                        );
                        ui.label(RichText::new("cliprs").font(font_semibold(20.0)))
                            .on_hover_text(env!("CARGO_PKG_VERSION"));
                        ui.add_space(24.0);
                        for (tab, label) in [
                            (ActiveTab::Library, "Library"),
                            (ActiveTab::Editor, "Editor"),
                            (ActiveTab::Settings, "Settings"),
                        ] {
                            let (r, response) =
                                ui.allocate_exact_size(Vec2::new(82.0, HEIGHT), Sense::click());
                            let selected = self.tab == tab;
                            let color = if selected || response.hovered() || response.has_focus() {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            };
                            ui.painter().text(
                                r.center(),
                                Align2::CENTER_CENTER,
                                label,
                                font_medium(14.0),
                                color,
                            );
                            if selected || response.has_focus() {
                                ui.painter().hline(
                                    r.left() + 8.0..=r.right() - 8.0,
                                    r.bottom() - 1.5,
                                    Stroke::new(2.0, ACCENT),
                                );
                            }
                            if response
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = Some(Action::Switch(tab));
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add_enabled_ui(self.available, |ui| {
                                ui.add_enabled_ui(self.can_save, |ui| {
                                    if components::primary_button_with_hotkey(
                                        ui,
                                        None,
                                        "Save clip",
                                        self.hotkey,
                                    )
                                    .clicked()
                                    {
                                        action = Some(Action::Save);
                                    }
                                });
                                let (icon, tip) = if self.live
                                    || self.choosing_source
                                    || (self.waiting && !self.paused)
                                {
                                    (Icon::Pause, "Pause buffer")
                                } else {
                                    (Icon::Play, "Start buffer")
                                };
                                if components::icon_button(ui, icon, tip, false, false).clicked() {
                                    action = Some(Action::Toggle);
                                }
                            });
                            let (label, dot) = if self.live {
                                ("Buffering", STATUS_LIVE)
                            } else if self.choosing_source {
                                ("Selecting source", TEXT_MUTED)
                            } else if self.paused {
                                ("Paused", TEXT_MUTED)
                            } else if self.waiting {
                                ("Waiting for game", TEXT_MUTED)
                            } else {
                                ("Offline", DESTRUCTIVE)
                            };
                            let summary = if self.seconds > 0 || self.live {
                                format_duration_short(self.seconds as f64)
                            } else {
                                label.to_owned()
                            };
                            let health = ui
                                .add(
                                    egui::Label::new(text_mono(summary, 12.5, TEXT_PRIMARY))
                                        .sense(Sense::click()),
                                )
                                .on_hover_text("Recording health");
                            let (r, status) =
                                ui.allocate_exact_size(Vec2::splat(9.0), Sense::click());
                            let trigger = health
                                .union(status)
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            egui::Popup::menu(&trigger).width(308.0).show(|ui| {
                                ui.strong(format!("Recording health · {label}"));
                                ui.separator();
                                ui.label(self.details);
                                ui.separator();
                                if ui
                                    .button("Copy diagnostics")
                                    .on_hover_text(
                                        "Excludes game titles, file paths and account details",
                                    )
                                    .clicked()
                                {
                                    action = Some(Action::CopyDiagnostics);
                                    ui.close();
                                }
                            });
                            components::status_dot(ui.painter(), r.center(), dot, false);
                        });
                    },
                );
            });
        let r = panel.response.rect;
        ui.painter().hline(
            r.x_range(),
            r.bottom() - 0.5,
            Stroke::new(1.0, BORDER_SUBTLE),
        );
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};

    #[test]
    fn header_actions_fit_and_respond_at_minimum_width() {
        let ctx = Context::default();
        apply_cliprs_theme(&ctx);
        let header = Header {
            tab: ActiveTab::Library,
            hotkey: "Ctrl+Shift+Alt+F12",
            available: true,
            live: true,
            paused: false,
            waiting: false,
            choosing_source: false,
            can_save: true,
            seconds: 120,
            details: "Capture metrics",
        };
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(940.0, 620.0));
        let render = |events| {
            let mut action = None;
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = header.show(ui);
                },
            );
            output.textures_delta.clear();
            (output, action)
        };
        let (output, _) = render(vec![]);
        let click = |label: &str| {
            let rect = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(text) if text.galley.text() == label => {
                        Some(shape.shape.visual_bounding_rect())
                    }
                    _ => None,
                })
                .unwrap();
            assert!(screen.contains_rect(rect));
            let pos = rect.center();
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            render(vec![Event::PointerMoved(pos), button(true)]);
            render(vec![button(false)]).1
        };
        assert!(matches!(
            click("Editor"),
            Some(Action::Switch(ActiveTab::Editor))
        ));
        assert!(matches!(
            click("Settings"),
            Some(Action::Switch(ActiveTab::Settings))
        ));
        assert!(matches!(click("Save clip"), Some(Action::Save)));
        assert!(click("2:00").is_none());
        let (popup, _) = render(vec![]);
        assert!(popup
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text()=="Capture metrics")));
        let pos = popup
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == "Copy diagnostics" => {
                    Some(s.shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap();
        let press = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        render(vec![Event::PointerMoved(pos), press(true)]);
        assert!(matches!(
            render(vec![press(false)]).1,
            Some(Action::CopyDiagnostics)
        ));
    }
}
