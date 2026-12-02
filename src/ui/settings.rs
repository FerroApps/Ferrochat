//! Settings page: background (tray) and notification toggles.

use crate::i18n::{tr, trf};
use iced::widget::{Space, button, column, container, row, scrollable, text, text_input, toggler};
use iced::{Alignment, Length};

use super::icons::Icon;
use super::theme::{self, INTER_MEDIUM, INTER_SEMIBOLD};
use super::{El, icon};
use crate::app::{App, Message, Setting, Ui};

/// Id of the settings page scrollable.
pub const SCROLL_ID: &str = "settings";

/// The settings page, shown in place of the conversation.
pub fn view(app: &App) -> El<'_> {
    let t = &app.theme;
    let p = t.palette;
    let header = container(
        row![
            button(icon(Icon::ArrowLeft, 20.0, p.text_secondary))
                .on_press(Message::Ui(Ui::CloseSettings))
                .style(theme::icon_button(t, false))
                .padding(8),
            text(tr("Settings"))
                .size(19)
                .font(INTER_SEMIBOLD)
                .color(p.text_primary),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .padding([0, 16])
    .height(t.metrics.header_height)
    .width(Length::Fill)
    .align_y(Alignment::Center)
    .style(theme::solid(p.bg_elevated));

    let mut background = column![section(app, tr("Background"))].spacing(2);
    background = background
        .push(toggle_row(
            app,
            tr("Keep running in the system tray"),
            tr("Closing the window hides it; Ferrochat stays connected and keeps notifying you."),
            app.settings.close_to_tray,
            Setting::CloseToTray,
        ))
        .push(toggle_row(
            app,
            tr("Start minimized to tray"),
            tr("Launch without a window. Click the tray icon to open it."),
            app.settings.start_minimized,
            Setting::StartMinimized,
        ))
        .push(toggle_row(
            app,
            tr("Start Ferrochat at login"),
            tr("Adds an autostart entry that launches Ferrochat minimized."),
            app.autostart,
            Setting::Autostart,
        ));
    if app.tray_checked && !app.tray_up() {
        background = background.push(
            container(
                text(tr(
                    "No system tray was found on this desktop, so closing the window quits.",
                ))
                .size(13)
                .color(p.notice_text),
            )
            .padding([8, 20]),
        );
    }

    let notifications = column![
        section(app, tr("Notifications")),
        toggle_row(
            app,
            tr("Mute notifications"),
            tr("No desktop notifications for new messages. Unread counts still update."),
            app.settings.muted,
            Setting::Muted,
        ),
    ]
    .spacing(2);

    let body = container(
        column![
            background,
            Space::new().height(16),
            notifications,
            Space::new().height(16),
            language(app),
            Space::new().height(16),
            gifs(app),
            Space::new().height(16),
            super::update::section(app),
        ]
        .width(Length::Fill)
        .max_width(620),
    )
    .padding([20, 24])
    .center_x(Length::Fill);

    // A stable id keeps the scroll position across redraws.
    let body = scrollable(body)
        .id(SCROLL_ID)
        .direction(super::thin_scrollbar())
        .style(theme::scrollbar(t))
        .height(Length::Fill);
    container(column![header, body])
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::solid(p.bg_panel))
        .into()
}

/// "Language": the interface language. The names are never translated.
fn language(app: &App) -> El<'_> {
    use crate::i18n::LangPref;
    let t = &app.theme;
    let p = t.palette;
    let current = app.settings.language;
    let option = |label: &'static str, pref: LangPref| {
        button(text(label).size(14))
            .padding([6, 14])
            .style(theme::chip(t, current == pref))
            .on_press(Message::Ui(Ui::Language(pref)))
    };
    column![
        section(app, tr("Language")),
        container(
            row![
                column![
                    text(tr("Interface language"))
                        .size(15)
                        .color(p.text_primary),
                    text(tr("Changes apply immediately."))
                        .size(13)
                        .color(p.text_secondary),
                ]
                .spacing(2)
                .width(Length::Fill),
                row![
                    option("System", LangPref::System),
                    option("English", LangPref::En),
                    option("Español", LangPref::Es),
                ]
                .spacing(8),
            ]
            .spacing(16)
            .align_y(Alignment::Center),
        )
        .padding([12, 20]),
    ]
    .spacing(2)
    .into()
}

/// "GIFs": the user's own GIPHY key for GIF search (kept in the keyring).
fn gifs(app: &App) -> El<'_> {
    use crate::app::picker::{KeyState, PickerUi};
    let t = &app.theme;
    let p = t.palette;
    let status = match &app.picker.key {
        KeyState::Present(_) => tr("A GIPHY API key is saved in your system keyring.").to_string(),
        KeyState::Missing => {
            tr("No key saved: the GIF tab offers recent GIFs and GIF files only.").into()
        }
        KeyState::Error(e) => trf(tr("The keyring could not be read: {e}"), &[("e", e)]),
        KeyState::Unknown | KeyState::Loading => String::new(),
    };
    let mut actions = row![
        text_input(tr("Paste your GIPHY API key"), &app.picker.key_input)
            .on_input(|k| Message::Ui(Ui::Picker(PickerUi::KeyInput(k))))
            .on_submit(Message::Ui(Ui::Picker(PickerUi::SaveKey)))
            .secure(true)
            .size(14)
            .padding([8, 12])
            .style(theme::input(t))
            .width(Length::Fill),
        button(text(tr("Save")).size(14).font(INTER_MEDIUM))
            .padding([8, 16])
            .style(theme::primary_button(t))
            .on_press(Message::Ui(Ui::Picker(PickerUi::SaveKey))),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if app.picker.has_key() {
        actions = actions.push(
            button(text(tr("Remove")).size(14))
                .padding([8, 12])
                .style(theme::link_button(t))
                .on_press(Message::Ui(Ui::Picker(PickerUi::RemoveKey))),
        );
    }
    column![
        section(app, tr("GIFs")),
        container(
            column![
                text(tr("GIF search (GIPHY)"))
                    .size(15)
                    .color(p.text_primary),
                text(tr(
                    "WhatsApp's own GIF search uses a key only WhatsApp may use, so Ferrochat \
                     searches GIPHY with a free key of your own: create an app at \
                     developers.giphy.com and paste its API key here. Searches go from this \
                     computer straight to GIPHY."
                ))
                .size(13)
                .color(p.text_secondary),
                actions,
                text(status).size(13).color(p.text_secondary),
            ]
            .spacing(8),
        )
        .padding([12, 20])
        .style(theme::rounded(p.bg_sidebar, 8.0)),
    ]
    .spacing(2)
    .into()
}

fn section<'a>(app: &'a App, title: &'static str) -> El<'a> {
    container(
        text(title)
            .size(14)
            .font(INTER_MEDIUM)
            .color(app.theme.palette.accent),
    )
    .padding([8, 20])
    .into()
}

fn toggle_row<'a>(
    app: &'a App,
    title: &'static str,
    detail: &'static str,
    on: bool,
    setting: Setting,
) -> El<'a> {
    let t = &app.theme;
    let p = t.palette;
    container(
        row![
            column![
                text(title).size(15).color(p.text_primary),
                text(detail).size(13).color(p.text_secondary),
            ]
            .spacing(3)
            .width(Length::Fill),
            toggler(on)
                .on_toggle(move |_| Message::Ui(Ui::Toggle(setting)))
                .style(theme::toggler(t))
                .size(22),
        ]
        .spacing(16)
        .align_y(Alignment::Center),
    )
    .padding([12, 20])
    .style(theme::rounded(p.bg_sidebar, 8.0))
    .into()
}
