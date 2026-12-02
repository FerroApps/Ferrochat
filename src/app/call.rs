//! Calls in the app: runs the [`crate::call::Calls`] state machine and
//! carries out its effects (decline/answer/hang up through the client,
//! ringtone, notification, audio devices, call bubbles).

use crate::i18n::{tr, trf};
use std::sync::Arc;

use futures::StreamExt;
use iced::Task;
use iced::widget::image;

use super::message::{Done, Message, Ui};
use super::{App, blocking};
use crate::call::audio::{Devices, Ringer, Tone};
use crate::call::helper::{Inbox, Shared, VideoHelper};
use crate::call::{Effect, LogEntry, Phase, Source};
use crate::media::call_proto::{Camera, Cmd, Notice, SourceKind};
use crate::net::{
    self, CallAudio, CallOutcome, CallSignal, CallVideo, Content, Message as ChatMessage, Origin,
    ReceiptStatus,
};

/// Call buttons and timers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallUi {
    /// Call button in a chat header (`video`: the video button).
    Start {
        /// Chat.
        chat: String,
        /// Video requested.
        video: bool,
    },
    /// Answer the ringing call.
    Accept,
    /// Decline the ringing call.
    Decline,
    /// Hang up / cancel.
    HangUp,
    /// Answer a ringing video call with video.
    AcceptVideo,
    /// Mute / unmute the microphone.
    ToggleMute,
    /// Camera on / off.
    ToggleCamera,
    /// Start / stop sharing the screen.
    ToggleShare,
    /// Video call -> voice call.
    SwitchToVoice,
    /// Voice call -> video call (asks the peer).
    SwitchToVideo,
    /// Accept the peer's request to switch to video.
    AcceptUpgrade,
    /// Ignore the peer's request to switch to video.
    DeclineUpgrade,
    /// Open / close the camera list.
    ToggleCameraMenu,
    /// Use this camera (`Camera::id`).
    PickCamera(String),
    /// One second passed while a call is up.
    Tick,
}

/// Results of call tasks.
#[derive(Debug, Clone)]
pub enum CallDone {
    /// `start_call` finished.
    Started {
        /// Chat.
        chat: String,
        /// Call id or error.
        result: Result<String, String>,
    },
    /// `accept_call` finished.
    Accepted {
        /// Call id.
        call_id: String,
        /// Error, if answering failed.
        error: Option<String>,
    },
    /// A decline or hang-up could not be sent.
    Failed(String),
    /// Asking for / accepting video failed (the call goes on as voice).
    VideoFailed(String),
}

/// Pictures and notices of the video helper, tagged with its session (a
/// helper of an earlier call or video period is ignored). Session 0 is the
/// screenshot scenes' generated pictures.
#[derive(Debug, Clone)]
pub struct CallVideoMsg {
    /// Helper session.
    pub session: u32,
    /// What it produced.
    pub inbox: Inbox,
}

/// The video call view's state: pictures as image handles (made in
/// `update` when they arrive, never in `view`) and the camera list.
#[derive(Debug, Default)]
pub struct CallView {
    /// Newest self-view picture.
    pub local: Option<image::Handle>,
    /// Its size.
    pub local_size: (u32, u32),
    /// Newest peer picture.
    pub remote: Option<image::Handle>,
    /// Its size.
    pub remote_size: (u32, u32),
    /// Cameras the helper found.
    pub cameras: Vec<Camera>,
    /// The camera in use (`Camera::id`, empty = default).
    pub camera: String,
    /// The camera list is open.
    pub menu: bool,
}

/// Audio and video state of the call (owned by the app, dropped when the
/// call ends).
#[derive(Debug, Default)]
pub struct CallMedia {
    /// The open microphone / speaker.
    devices: Option<Devices>,
    /// The ringtone / ringback that is playing.
    ringer: Option<(Tone, Ringer)>,
    /// The capture / codec helper, only while the call has video.
    video: Option<VideoHelper>,
    /// Session of the current helper.
    session: u32,
}

/// Subscription key: one stream per helper session.
#[derive(Clone)]
pub struct CallVideoKey {
    session: u32,
    shared: Arc<Shared>,
}

impl std::hash::Hash for CallVideoKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.session.hash(state);
    }
}

/// News of one helper session; each item carries only the newest
/// pictures, so a slow UI skips frames instead of queueing them.
pub fn call_video_stream(key: &CallVideoKey) -> futures::stream::BoxStream<'static, Message> {
    let session = key.session;
    let shared = key.shared.clone();
    futures::stream::unfold((shared, false), move |(shared, ended)| async move {
        if ended {
            return None;
        }
        let inbox = shared.next().await;
        let ended = inbox.ended;
        Some((
            Message::CallVideo(Box::new(CallVideoMsg { session, inbox })),
            (shared, ended),
        ))
    })
    .boxed()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl App {
    /// No sound card in `--mock`, tests and screenshots.
    fn call_sound(&self) -> bool {
        !self.cfg.mock && self.cfg.screenshot.is_none()
    }

    pub(super) fn on_call_signal(&mut self, mut signal: CallSignal) -> Task<Message> {
        // Calls arrive LID-addressed; show them under the phone number.
        match &mut signal {
            CallSignal::Ringing(info) => {
                info.caller = self.lid_map.normalize(&info.caller);
            }
            CallSignal::Missed { caller, .. } => *caller = self.lid_map.normalize(caller),
            _ => {}
        }
        let fx = self.calls.on_signal(signal, now());
        self.apply_call_effects(fx)
    }

    pub(super) fn on_call_ui(&mut self, ui: CallUi) -> Task<Message> {
        let t = now();
        let fx = match ui {
            CallUi::Start { chat, video: true } => self.calls.start_video(&chat, t),
            CallUi::Start { chat, video: false } => self.calls.start(&chat, t),
            CallUi::Accept => self.calls.accept(t),
            CallUi::AcceptVideo => self.calls.accept_video(t),
            CallUi::ToggleCamera => self.calls.toggle_camera(),
            CallUi::ToggleShare => self.calls.toggle_share(),
            CallUi::SwitchToVoice => self.calls.switch_to_voice(),
            CallUi::SwitchToVideo => self.calls.switch_to_video(),
            CallUi::AcceptUpgrade => self.calls.accept_upgrade(),
            CallUi::DeclineUpgrade => {
                self.calls.decline_upgrade();
                Vec::new()
            }
            CallUi::ToggleCameraMenu => {
                self.call_view.menu = !self.call_view.menu;
                Vec::new()
            }
            CallUi::PickCamera(id) => {
                self.call_view.menu = false;
                self.call_view.camera = id;
                // Turning to a camera also turns the camera on.
                let on = self
                    .calls
                    .current
                    .as_ref()
                    .and_then(|c| c.vid.as_ref())
                    .is_some_and(|v| v.camera);
                let mut fx = if on {
                    Vec::new()
                } else {
                    self.calls.toggle_camera()
                };
                if on
                    && let Some(src) = self
                        .calls
                        .current
                        .as_ref()
                        .and_then(|c| c.vid.as_ref())
                        .map(|v| v.source())
                {
                    fx.push(Effect::SetSource(src));
                }
                fx
            }
            CallUi::Decline => self.calls.decline(t),
            CallUi::HangUp => self.calls.hang_up(t),
            CallUi::ToggleMute => {
                if let (Some((id, muted)), Some(c)) = (self.calls.toggle_mute(), &self.client) {
                    c.set_call_muted(&id, muted);
                }
                Vec::new()
            }
            CallUi::Tick => self.calls.tick(t),
        };
        self.apply_call_effects(fx)
    }

    pub(super) fn on_call_done(&mut self, done: CallDone) -> Task<Message> {
        let t = now();
        let fx = match done {
            CallDone::Started { chat, result } => self.calls.started(&chat, result, t),
            CallDone::Accepted {
                call_id,
                error: Some(e),
            } => self.calls.on_signal(
                CallSignal::MediaEnded {
                    call_id,
                    error: Some(e),
                },
                t,
            ),
            CallDone::Accepted { .. } => Vec::new(),
            CallDone::Failed(e) => vec![Effect::Toast(e)],
            CallDone::VideoFailed(e) => self.calls.video_failed(e),
        };
        self.apply_call_effects(fx)
    }

    fn apply_call_effects(&mut self, fx: Vec<Effect>) -> Task<Message> {
        let mut tasks = Vec::new();
        for e in fx {
            tasks.push(self.apply_call_effect(e));
        }
        self.sync_ringer();
        Task::batch(tasks)
    }

    /// Ringtone while ringing here, ringback while the peer's phone rings.
    fn sync_ringer(&mut self) {
        let want = self.calls.current.as_ref().and_then(|c| match c.phase {
            Phase::Incoming => Some(Tone::Ring),
            Phase::Calling | Phase::Ringing => Some(Tone::Ringback),
            _ => None,
        });
        let have = self.call_media.ringer.as_ref().map(|(t, _)| *t);
        if want == have {
            return;
        }
        self.call_media.ringer = match want {
            Some(t) if self.call_sound() => Some((t, Ringer::start(t))),
            _ => None,
        };
    }

    /// Starts the video helper (camera on), or in screenshot mode and unit
    /// tests nothing at all: the ends are then closed channels (no process,
    /// no camera). `--mock` runs the helper on the test pattern.
    fn open_call_video(&mut self) -> Result<CallVideo, String> {
        self.close_call_video();
        self.call_media.session = self.call_media.session.wrapping_add(1).max(1);
        if self.cfg.screenshot.is_some() || cfg!(test) {
            let (video, _, _) = CallVideo::channels();
            return Ok(video);
        }
        let helper = crate::media::video::helper_path().ok_or_else(|| {
            trf(
                tr("The {helper} helper was not found next to Ferrochat."),
                &[("helper", &crate::media::video::HELPER_NAME)],
            )
        })?;
        let (kind, device) = self.source_kind(Source::Camera);
        let (h, video) = VideoHelper::spawn(&helper, kind, &device)
            .map_err(|e| trf(tr("Couldn't start video: {e}"), &[("e", &e)]))?;
        self.call_media.video = Some(h);
        Ok(video)
    }

    /// What the helper is told for `src` (`--mock`: generated pictures).
    fn source_kind(&self, src: Source) -> (SourceKind, String) {
        let mock = self.cfg.mock;
        match src {
            Source::Black => (SourceKind::Black, String::new()),
            Source::Camera if mock => (SourceKind::Pattern, String::new()),
            Source::Camera => (SourceKind::Camera, self.call_view.camera.clone()),
            Source::Screen if mock => (SourceKind::ScreenPattern, String::new()),
            Source::Screen => (SourceKind::Screen, String::new()),
        }
    }

    fn close_call_video(&mut self) {
        // Dropping the helper kills it.
        self.call_media.video = None;
        let camera = std::mem::take(&mut self.call_view.camera);
        self.call_view = CallView {
            camera,
            ..CallView::default()
        };
    }

    /// Subscription of the running helper.
    pub(super) fn call_video_key(&self) -> Option<CallVideoKey> {
        self.call_media.video.as_ref().map(|h| CallVideoKey {
            session: self.call_media.session,
            shared: h.shared.clone(),
        })
    }

    /// Pictures become image handles here (never in `view`); notices go
    /// through the state machine.
    pub(super) fn on_call_video(&mut self, m: CallVideoMsg) -> Task<Message> {
        let live = m.session == self.call_media.session && self.call_media.video.is_some();
        let shot = m.session == 0 && self.cfg.screenshot.is_some();
        if !(live || shot) || !self.calls.current.as_ref().is_some_and(|c| c.is_video()) {
            return Task::none();
        }
        let inbox = m.inbox;
        // No window (hidden to the tray): nothing to draw into.
        let drawn = self.window_id.is_some() || shot;
        if let Some((w, h, px)) = inbox.local.filter(|_| drawn) {
            self.call_view.local_size = (w, h);
            self.call_view.local = Some(image::Handle::from_rgba(w, h, px));
        }
        if let Some((w, h, px)) = inbox.remote {
            self.calls.remote_frame();
            if drawn {
                self.call_view.remote_size = (w, h);
                self.call_view.remote = Some(image::Handle::from_rgba(w, h, px));
            }
        }
        if let Some(list) = inbox.cameras {
            self.call_view.cameras = list;
        }
        let mut fx = Vec::new();
        for (n, detail) in inbox.notices {
            match n {
                Notice::CameraFailed => {
                    self.calls.camera_failed();
                    fx.push(Effect::Toast(trf(
                        tr("Couldn't open the camera: {detail}"),
                        &[("detail", &detail)],
                    )));
                }
                Notice::ScreenEnded => {
                    if !detail.is_empty() {
                        fx.push(Effect::Toast(trf(
                            tr("Screen sharing stopped: {detail}"),
                            &[("detail", &detail)],
                        )));
                    }
                    fx.extend(self.calls.share_ended());
                }
                Notice::EncoderFailed => {
                    fx.push(Effect::Toast(trf(
                        tr("Video stopped: {detail}"),
                        &[("detail", &detail)],
                    )));
                }
                Notice::CameraStarted | Notice::ScreenStarted => {}
            }
        }
        if inbox.ended && live {
            self.call_media.video = None;
            fx.extend(
                self.calls
                    .video_failed(tr("The video helper stopped.").into()),
            );
        }
        self.apply_call_effects(fx)
    }

    fn open_call_audio(&mut self) -> CallAudio {
        if !self.call_sound() {
            return CallAudio::silent();
        }
        let (audio, devices) = Devices::open();
        self.call_media.devices = Some(devices);
        audio
    }

    fn apply_call_effect(&mut self, e: Effect) -> Task<Message> {
        match e {
            Effect::Ring => self.announce_call(),
            // The ringer follows the phase (`sync_ringer`).
            Effect::StopRing => Task::none(),
            Effect::CloseAudio => {
                self.call_media.devices = None;
                Task::none()
            }
            Effect::CloseVideo => {
                self.close_call_video();
                Task::none()
            }
            Effect::SetSource(src) => {
                let (kind, device) = self.source_kind(src);
                tracing::debug!(target: "ferrochat::call_video", "video source {kind:?}");
                if let Some(h) = &self.call_media.video {
                    h.send(Cmd::Source { kind, device });
                }
                if self.cfg.screenshot.is_some() {
                    return Task::done(Message::CallVideo(Box::new(scene_frames(
                        src == Source::Screen,
                    ))));
                }
                Task::none()
            }
            Effect::Keyframe => {
                if let Some(h) = &self.call_media.video {
                    h.send(Cmd::Keyframe);
                }
                Task::none()
            }
            Effect::Quality(level) => {
                if let Some(h) = &self.call_media.video {
                    h.send(Cmd::Quality(level));
                }
                Task::none()
            }
            Effect::Share { id, on } => {
                let Some(c) = self.client.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move { c.set_call_screen_share(&id, on).await },
                    |()| Message::done(Done::Nothing),
                )
            }
            Effect::StopVideo(id) => {
                self.close_call_video();
                let Some(c) = self.client.clone() else {
                    return Task::none();
                };
                Task::perform(async move { c.stop_call_video(&id).await }, |r| match r {
                    Ok(()) => Message::done(Done::Nothing),
                    Err(e) => Message::done(Done::Call(CallDone::Failed(trf(
                        tr("Couldn't switch to voice: {e}"),
                        &[("e", &e.user_message())],
                    )))),
                })
            }
            Effect::RequestVideo(id) => self.upgrade_video(id, true),
            Effect::AcceptVideo(id) => self.upgrade_video(id, false),
            Effect::Toast(t) => {
                self.toast(t);
                Task::none()
            }
            Effect::Log(entry) => self.log_call(entry),
            Effect::Reject(id) => {
                let Some(c) = self.client.clone() else {
                    return Task::none();
                };
                Task::perform(async move { c.reject_call(&id).await }, |r| match r {
                    Ok(()) => Message::done(Done::Nothing),
                    Err(e) => Message::done(Done::Call(CallDone::Failed(trf(
                        tr("Couldn't decline the call: {error}"),
                        &[("error", &e.user_message())],
                    )))),
                })
            }
            Effect::End(id) => {
                let Some(c) = self.client.clone() else {
                    return Task::none();
                };
                Task::perform(async move { c.end_call(&id).await }, |r| match r {
                    Ok(()) => Message::done(Done::Nothing),
                    Err(e) => Message::done(Done::Call(CallDone::Failed(trf(
                        tr("Couldn't hang up: {error}"),
                        &[("error", &e.user_message())],
                    )))),
                })
            }
            Effect::Accept { id, video } => {
                let audio = self.open_call_audio();
                let (video, failed) = self.video_for_call(video);
                let Some(c) = self.client.clone() else {
                    return Task::none();
                };
                let accept = Task::perform(
                    async move {
                        let error = c
                            .accept_call(&id, audio, video)
                            .await
                            .err()
                            .map(|e| e.user_message());
                        CallDone::Accepted { call_id: id, error }
                    },
                    |d| Message::done(Done::Call(d)),
                );
                Task::batch([failed, accept])
            }
            Effect::Start { chat, video } => {
                let audio = self.open_call_audio();
                let (video, failed) = self.video_for_call(video);
                let Some(c) = self.client.clone() else {
                    return self.on_call_done(CallDone::Started {
                        chat,
                        result: Err(tr("not connected").into()),
                    });
                };
                let start = Task::perform(
                    async move {
                        let result = c
                            .start_call(&chat, audio, video)
                            .await
                            .map_err(|e| e.user_message());
                        CallDone::Started { chat, result }
                    },
                    |d| Message::done(Done::Call(d)),
                );
                Task::batch([failed, start])
            }
        }
    }

    fn upgrade_video(&mut self, id: String, request: bool) -> Task<Message> {
        let video = match self.open_call_video() {
            Ok(v) => v,
            Err(e) => return self.on_call_done(CallDone::VideoFailed(e)),
        };
        let Some(c) = self.client.clone() else {
            return Task::none();
        };
        Task::perform(
            async move {
                if request {
                    c.start_call_video(&id, video).await
                } else {
                    c.accept_call_video(&id, video).await
                }
            },
            |r| match r {
                Ok(()) => Message::done(Done::Nothing),
                Err(e) => Message::done(Done::Call(CallDone::VideoFailed(trf(
                    tr("Couldn't switch to video: {e}"),
                    &[("e", &e.user_message())],
                )))),
            },
        )
    }

    /// Video ends for a call answered / placed with video; when the helper
    /// cannot start, the call goes on as voice and the task says why.
    fn video_for_call(&mut self, video: bool) -> (Option<CallVideo>, Task<Message>) {
        if !video {
            return (None, Task::none());
        }
        match self.open_call_video() {
            Ok(v) => {
                let shot = if self.cfg.screenshot.is_some() {
                    Task::done(Message::CallVideo(Box::new(scene_frames(false))))
                } else {
                    Task::none()
                };
                (Some(v), shot)
            }
            Err(e) => (
                None,
                Task::done(Message::done(Done::Call(CallDone::VideoFailed(e)))),
            ),
        }
    }

    /// Notification + window, like the official client's incoming call.
    fn announce_call(&mut self) -> Task<Message> {
        let Some(c) = self.calls.current.clone() else {
            return Task::none();
        };
        let name = self.chats.resolve(&c.peer, None).plain();
        let kind = if c.video { tr("video") } else { tr("voice") };
        let summary = crate::notify::escape_markup(&if c.group {
            format!("{} @ {}", name, self.chats.plain_name(&c.chat))
        } else {
            name
        });
        let body =
            crate::notify::escape_markup(&trf(tr("Incoming {kind} call"), &[("kind", &kind)]));
        let effect = self.window.show();
        let show = self.apply(effect);
        if self.cfg.screenshot.is_some() || self.cfg.mock {
            return show;
        }
        let chat = c.chat.clone();
        Task::batch([
            show,
            blocking(
                move || {
                    let on_click: crate::notify::OnClick = Box::new(move || {
                        crate::ext::send(crate::ext::External::Show { chat: Some(chat) })
                    });
                    crate::notify::show(&summary, &body, Some(on_click))
                },
                |_| Message::done(Done::Nothing),
            ),
        ])
    }

    /// Writes the call bubble through the normal message path. A missed
    /// incoming call counts as unread and notifies, like the official
    /// client; everything else is just history.
    fn log_call(&mut self, e: LogEntry) -> Task<Message> {
        let missed = e.incoming && e.log.outcome == CallOutcome::Missed;
        let m = ChatMessage {
            id: e.id,
            chat: e.chat,
            sender: e.sender,
            sender_name: None,
            from_me: !e.incoming,
            timestamp: e.ts,
            content: Content::Call(e.log),
            status: if e.incoming {
                ReceiptStatus::Read
            } else {
                ReceiptStatus::Sent
            },
            expires_at: None,
            reply: None,
            edited: false,
            forwarded: None,
            mentions: Vec::new(),
            reactions: Vec::new(),
        };
        let origin = if missed {
            Origin::Live
        } else {
            Origin::History
        };
        self.on_net(net::Event::Messages {
            messages: vec![m],
            origin,
        })
    }
}

/// `Ui` wrapper so views can build call messages.
pub fn ui(c: CallUi) -> Message {
    Message::Ui(Ui::Call(c))
}

/// Generated pictures for the screenshot scenes (no helper runs there):
/// the peer's camera, and our camera or shared screen as the self view.
fn scene_frames(sharing: bool) -> CallVideoMsg {
    use crate::media::call_proto::test_pattern;
    let (rw, rh) = (960, 540);
    let (lw, lh) = if sharing { (320, 200) } else { (320, 180) };
    CallVideoMsg {
        session: 0,
        inbox: Inbox {
            local: Some((lw, lh, test_pattern(lw, lh, 40, sharing))),
            remote: Some((rw, rh, test_pattern(rw, rh, 70, false))),
            ..Inbox::default()
        },
    }
}

/// Which video screenshot to stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VideoScene {
    /// A video call ringing here.
    Incoming,
    /// A video call in progress.
    Active,
    /// A video call in progress, sharing the screen.
    Sharing,
}

/// Screenshot scenes of video calls.
pub(super) fn video_scene(chat: &str, scene: VideoScene) -> Vec<Task<Message>> {
    use crate::net::{Event, IncomingCallInfo};
    let mut v = vec![Task::done(Message::Net(Event::Call(CallSignal::Ringing(
        IncomingCallInfo {
            call_id: "SHOT-VIDEO".into(),
            caller: chat.into(),
            group: None,
            video: true,
            ts: now(),
        },
    ))))];
    if scene != VideoScene::Incoming {
        v.push(Task::done(ui(CallUi::AcceptVideo)));
        v.push(Task::done(Message::Net(Event::Call(
            CallSignal::PeerVideo {
                call_id: "SHOT-VIDEO".into(),
                change: net::PeerVideo::On,
            },
        ))));
    }
    if scene == VideoScene::Sharing {
        v.push(Task::done(ui(CallUi::ToggleShare)));
    }
    v
}

/// Screenshot scenes: two call bubbles in `chat`, then a call from it that
/// rings (`active`: answered).
pub(super) fn scene(chat: &str, active: bool) -> Vec<Task<Message>> {
    use crate::net::{CallLog, Event, IncomingCallInfo};
    let t = now();
    let bubble = |id: &str, from_me: bool, ts: i64, outcome, seconds| ChatMessage {
        id: id.into(),
        chat: chat.into(),
        sender: if from_me { String::new() } else { chat.into() },
        sender_name: None,
        from_me,
        timestamp: ts,
        content: Content::Call(CallLog {
            video: false,
            group: false,
            outcome,
            seconds,
        }),
        status: ReceiptStatus::Read,
        expires_at: None,
        reply: None,
        edited: false,
        forwarded: None,
        mentions: Vec::new(),
        reactions: Vec::new(),
    };
    let mut v = vec![Task::done(Message::Net(Event::Messages {
        messages: vec![
            bubble("call-shot-1", false, t - 120, CallOutcome::Missed, 0),
            bubble("call-shot-2", true, t - 60, CallOutcome::Answered, 263),
        ],
        origin: Origin::History,
    }))];
    v.push(Task::done(Message::Net(Event::Call(CallSignal::Ringing(
        IncomingCallInfo {
            call_id: "SHOT-CALL".into(),
            caller: chat.into(),
            group: None,
            video: false,
            ts: t,
        },
    )))));
    if active {
        v.push(Task::done(ui(CallUi::Accept)));
    }
    v
}
