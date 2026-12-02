//! Call views: the call bubble in a chat, the call panel (incoming call
//! with Accept / Decline, outgoing / active voice call with mute and hang
//! up) and the video call view, which replaces the whole window while a
//! call has video (like the video viewer: the chat behind it is not
//! rebuilt for every frame).

use crate::i18n::tr;
use iced::widget::{Space, button, column, container, image, mouse_area, row, stack, text};
use iced::{Alignment, ContentFit, Length};

use super::icons::Icon;
use super::{El, avatar_for, icon, theme};
use crate::app::App;
use crate::app::call::{CallUi, ui};
use crate::call::{Call, Phase, Remote, Video};
use crate::net::{CallLog, Message as ChatMessage, is_group_jid};

/// The body of a call bubble: icon, "Missed voice call" / "Voice call",
/// the detail line and the time. A click calls back (voice calls).
pub fn log_body<'a>(app: &'a App, msg: &'a ChatMessage, log: &CallLog, meta: El<'a>) -> El<'a> {
    let t = &app.theme;
    let p = t.palette;
    let incoming = !msg.from_me;
    let missed = log.is_missed(incoming);
    let glyph = match (log.video, missed, incoming) {
        (true, _, _) => Icon::Video,
        (false, true, _) => Icon::PhoneMissed,
        (false, false, true) => Icon::PhoneIncoming,
        (false, false, false) => Icon::PhoneOutgoing,
    };
    let tint = if missed { p.danger } else { p.text_primary };
    let badge = container(icon(glyph, 18.0, tint))
        .width(36)
        .height(36)
        .center_x(36)
        .center_y(36)
        .style(theme::rounded(
            if incoming { p.inset_in } else { p.inset_out },
            18.0,
        ));
    let sub = if incoming {
        p.text_secondary
    } else {
        p.bubble_out_meta
    };
    let body = row![
        badge,
        column![
            text(log.title(incoming)).size(t.metrics.text).color(tint),
            text(log.detail(incoming)).size(12.5).color(sub),
        ]
        .spacing(1),
        Space::new().width(14),
        container(meta).align_bottom(Length::Shrink),
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    if log.group || is_group_jid(&msg.chat) {
        return body.into();
    }
    mouse_area(body)
        .interaction(iced::mouse::Interaction::Pointer)
        .on_press(ui(CallUi::Start {
            chat: msg.chat.clone(),
            video: log.video,
        }))
        .into()
}

/// The voice / video buttons of a chat header.
pub fn header_buttons<'a>(app: &'a App, chat: &str) -> El<'a> {
    let t = &app.theme;
    let p = t.palette;
    let m = t.metrics;
    let busy = app.calls.busy();
    let btn = |glyph: Icon, video: bool| {
        let b = button(icon(glyph, m.icon, p.text_secondary))
            .padding(8)
            .style(theme::icon_button(t, false));
        if busy {
            b
        } else {
            b.on_press(ui(CallUi::Start {
                chat: chat.to_string(),
                video,
            }))
        }
    };
    row![btn(Icon::Video, true), btn(Icon::Phone, false)]
        .spacing(4)
        .into()
}

fn round<'a>(glyph: Icon, bg: iced::Color, msg: CallUi) -> El<'a> {
    round_sized(glyph, bg, msg, theme::CALL_BUTTON)
}

fn round_sized<'a>(glyph: Icon, bg: iced::Color, msg: CallUi, size: f32) -> El<'a> {
    button(
        container(icon(glyph, size * 0.42, iced::Color::WHITE))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .width(size)
    .height(size)
    .padding(0)
    .style(theme::call_button(bg))
    .on_press(ui(msg))
    .into()
}

/// A round button with a caption under it.
fn labelled<'a>(app: &'a App, button: El<'a>, label: &'a str) -> El<'a> {
    column![
        button,
        text(label)
            .size(11.5)
            .color(app.theme.palette.text_secondary)
    ]
    .spacing(6)
    .align_x(Alignment::Center)
    .into()
}

/// "<name> wants to switch to video" with Switch / Not now.
fn upgrade_prompt<'a>(app: &'a App, c: &Call) -> El<'a> {
    let t = &app.theme;
    let p = t.palette;
    let name = app.chats.plain_name(&c.peer);
    container(
        column![
            text(format!("{name} wants to switch to a video call"))
                .size(13)
                .color(p.text_primary)
                .align_x(Alignment::Center),
            row![
                button(text(tr("Not now")).size(13))
                    .style(theme::link_button(t))
                    .on_press(ui(CallUi::DeclineUpgrade)),
                button(text(tr("Switch")).size(13))
                    .style(theme::link_button(t))
                    .on_press(ui(CallUi::AcceptUpgrade)),
            ]
            .spacing(24),
        ]
        .spacing(6)
        .align_x(Alignment::Center),
    )
    .padding(10)
    .width(Length::Fill)
    .style(theme::rounded(p.bg_selected, 8.0))
    .into()
}

/// The call panel, floating over the window while a call rings or runs
/// (voice calls, and video calls while they ring here).
pub fn panel(app: &App) -> Option<El<'_>> {
    let c = app.calls.current.as_ref()?;
    if c.is_video() && c.phase != Phase::Incoming {
        return None;
    }
    let t = &app.theme;
    let p = t.palette;
    let now = chrono::Utc::now().timestamp();
    let name = app.chats.plain_name(&c.peer);
    let mut col = column![
        avatar_for(app, &c.peer, false, theme::CALL_AVATAR),
        text(name).size(20).color(p.text_primary),
    ]
    .spacing(8)
    .width(Length::Fill)
    .align_x(Alignment::Center);
    if c.group {
        col = col.push(
            text(app.chats.plain_name(&c.chat))
                .size(13)
                .color(p.text_secondary),
        );
    }
    col = col.push(text(c.status(now)).size(14).color(p.text_secondary));
    let note = match c.phase {
        Phase::Incoming if c.group => Some(tr(
            "Group calls are not supported yet: answer on your phone.",
        )),
        _ if c.vid.as_ref().is_some_and(|v| v.requested) => {
            Some(tr("Waiting for the other person to turn on video…"))
        }
        _ => None,
    };
    if let Some(n) = note {
        col = col.push(
            text(n)
                .size(12.5)
                .color(p.text_muted)
                .align_x(Alignment::Center),
        );
    }
    let buttons: El<'_> = match c.phase {
        Phase::Incoming if c.video && c.can_answer() => row![
            labelled(
                app,
                round(Icon::PhoneOff, p.danger, CallUi::Decline),
                tr("Decline")
            ),
            labelled(
                app,
                round(Icon::Phone, p.accent, CallUi::Accept),
                tr("Voice")
            ),
            labelled(
                app,
                round(Icon::Video, p.accent, CallUi::AcceptVideo),
                tr("Video")
            ),
        ]
        .spacing(28)
        .into(),
        Phase::Incoming => {
            let mut r = row![round(Icon::PhoneOff, p.danger, CallUi::Decline)].spacing(48);
            if c.can_answer() {
                r = r.push(round(Icon::Phone, p.accent, CallUi::Accept));
            }
            r.into()
        }
        _ => {
            let mut r = row![round(
                if c.muted { Icon::MicOff } else { Icon::Mic },
                if c.muted {
                    p.text_secondary
                } else {
                    p.bg_selected
                },
                CallUi::ToggleMute,
            )]
            .spacing(32);
            if matches!(c.phase, Phase::Active(_)) && !c.group {
                r = r.push(round(Icon::Video, p.bg_selected, CallUi::SwitchToVideo));
            }
            r.push(round(Icon::PhoneOff, p.danger, CallUi::HangUp))
                .into()
        }
    };
    if c.peer_asks_video {
        col = col.push(upgrade_prompt(app, c));
    }
    col = col.push(Space::new().height(12)).push(buttons);
    let card = container(col)
        .width(theme::CALL_PANEL_WIDTH)
        .padding(24)
        .style(theme::bordered(p.bg_elevated, p.bg_selected));
    Some(
        container(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Start)
            .padding(48)
            .into(),
    )
}

/// The video call view: the peer large (contained, never cropped), our
/// self view small in the bottom right corner, name and time on top and
/// the controls at the bottom. `None` unless the current call has video.
pub fn video_view(app: &App) -> Option<El<'_>> {
    let c = app.calls.current.as_ref()?;
    let v = c.vid.as_ref()?;
    if c.phase == Phase::Incoming {
        return None;
    }
    let t = &app.theme;
    let p = t.palette;
    let now = chrono::Utc::now().timestamp();
    let name = app.chats.plain_name(&c.peer);
    let view = &app.call_view;

    // The peer: video when its camera is on, else its avatar.
    let remote: El<'_> = match (&view.remote, v.remote) {
        (Some(h), Remote::On) => image(h.clone())
            .content_fit(ContentFit::Contain)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        (_, remote) => {
            let note = if v.requested {
                tr("Waiting for the other person to turn on video…")
            } else if remote == Remote::Off {
                tr("Camera off")
            } else if matches!(c.phase, Phase::Active(_)) {
                tr("Waiting for video…")
            } else {
                ""
            };
            container(
                column![
                    avatar_for(app, &c.peer, false, theme::VIDEO_CALL_AVATAR),
                    text(note).size(14).color(p.text_secondary),
                ]
                .spacing(14)
                .align_x(Alignment::Center),
            )
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into()
        }
    };

    let header = container(
        column![
            text(name).size(20).color(iced::Color::WHITE),
            text(if v.sharing {
                format!("{} · You're sharing your screen", c.status(now))
            } else {
                c.status(now)
            })
            .size(13)
            .color(p.text_secondary),
        ]
        .spacing(2)
        .align_x(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([14, 16])
    .center_x(Length::Fill)
    .style(theme::solid(theme::VIDEO_CALL_SCRIM));

    let controls = controls(app, c, v);
    let bottom = column![
        row![Space::new().width(Length::Fill), self_view(app, v)].padding([0, 20]),
        camera_menu(app, v),
        container(controls)
            .width(Length::Fill)
            .padding([14, 16])
            .center_x(Length::Fill)
            .style(theme::solid(theme::VIDEO_CALL_SCRIM)),
    ]
    .spacing(12);

    let overlay = column![header, Space::new().height(Length::Fill), bottom];
    Some(
        stack![
            container(remote)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::solid(theme::VIDEO_CALL_BG)),
            overlay,
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into(),
    )
}

/// Our picture (camera or shared screen), or "camera off".
fn self_view<'a>(app: &'a App, v: &Video) -> El<'a> {
    let p = app.theme.palette;
    let w = theme::SELF_VIEW_WIDTH;
    let (lw, lh) = app.call_view.local_size;
    let shown = v.sharing || v.camera;
    let body: El<'a> = match &app.call_view.local {
        Some(h) if shown && lw > 0 && lh > 0 => {
            let h_px = (w * lh as f32 / lw as f32).clamp(w * 0.4, w * 1.4);
            image(h.clone())
                .content_fit(ContentFit::Contain)
                .width(w)
                .height(h_px)
                .into()
        }
        _ => {
            let (glyph, label) = if shown {
                (Icon::Video, tr("Starting camera…"))
            } else {
                (Icon::VideoOff, tr("Your camera is off"))
            };
            container(
                column![
                    icon(glyph, 22.0, p.text_secondary),
                    text(label).size(12).color(p.text_secondary)
                ]
                .spacing(6)
                .align_x(Alignment::Center),
            )
            .width(w)
            .height(w * 9.0 / 16.0)
            .center_x(w)
            .center_y(w * 9.0 / 16.0)
            .into()
        }
    };
    container(body)
        .padding(2)
        .style(theme::bordered(p.bg_elevated, p.bg_selected))
        .into()
}

/// The camera list (only with more than one camera, while open).
fn camera_menu<'a>(app: &'a App, v: &Video) -> El<'a> {
    let view = &app.call_view;
    if !view.menu || view.cameras.len() < 2 || v.sharing {
        return Space::new().height(0).into();
    }
    let t = &app.theme;
    let p = t.palette;
    let current = if view.camera.is_empty() {
        view.cameras.first().map(|c| c.id.as_str()).unwrap_or("")
    } else {
        view.camera.as_str()
    };
    let mut list = column![].spacing(2);
    for cam in &view.cameras {
        let mark = if cam.id == current {
            Icon::Check
        } else {
            Icon::Video
        };
        list = list.push(
            button(
                row![
                    icon(mark, 16.0, p.text_secondary),
                    text(cam.name.as_str()).size(13).color(p.text_primary)
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([8, 12])
            .style(theme::menu_item(t))
            .on_press(ui(CallUi::PickCamera(cam.id.clone()))),
        );
    }
    container(
        container(list)
            .width(280)
            .padding(6)
            .style(theme::popup(t, 8.0)),
    )
    .center_x(Length::Fill)
    .into()
}

/// Camera, (camera list), microphone, share screen, voice, hang up.
fn controls<'a>(app: &'a App, c: &Call, v: &Video) -> El<'a> {
    let p = app.theme.palette;
    let size = theme::VIDEO_CALL_BUTTON;
    let off = p.text_secondary;
    let on = p.bg_selected;
    let mut cam = row![round_sized(
        if v.camera {
            Icon::Video
        } else {
            Icon::VideoOff
        },
        if v.camera { on } else { off },
        CallUi::ToggleCamera,
        size,
    )]
    .spacing(4)
    .align_y(Alignment::Center);
    if app.call_view.cameras.len() > 1 && !v.sharing {
        cam = cam.push(
            button(icon(
                if app.call_view.menu {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronUp
                },
                16.0,
                p.text_secondary,
            ))
            .padding(4)
            .style(theme::icon_button(&app.theme, false))
            .on_press(ui(CallUi::ToggleCameraMenu)),
        );
    }
    let talking = matches!(c.phase, Phase::Active(_) | Phase::Connecting);
    let mut bar = row![
        labelled(
            app,
            cam.into(),
            if v.camera {
                tr("Camera")
            } else {
                tr("Camera off")
            }
        ),
        labelled(
            app,
            round_sized(
                if c.muted { Icon::MicOff } else { Icon::Mic },
                if c.muted { off } else { on },
                CallUi::ToggleMute,
                size,
            ),
            if c.muted { tr("Unmute") } else { tr("Mute") },
        ),
    ]
    .spacing(28)
    .align_y(Alignment::End);
    if talking {
        bar = bar
            .push(labelled(
                app,
                round_sized(
                    Icon::MonitorUp,
                    if v.sharing { p.accent } else { on },
                    CallUi::ToggleShare,
                    size,
                ),
                if v.sharing {
                    tr("Stop sharing")
                } else {
                    tr("Share screen")
                },
            ))
            .push(labelled(
                app,
                round_sized(Icon::Phone, on, CallUi::SwitchToVoice, size),
                tr("Voice call"),
            ));
    }
    bar.push(labelled(
        app,
        round_sized(Icon::PhoneOff, p.danger, CallUi::HangUp, size),
        tr("End"),
    ))
    .into()
}
