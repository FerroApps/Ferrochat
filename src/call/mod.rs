//! Calls on the app side: the call state machine (pure, unit tested) and
//! the audio devices (`audio`).
//!
//! The state machine takes protocol signals ([`CallSignal`]) and user
//! actions and answers with [`Effect`]s the app carries out (send a decline,
//! start the ringtone, write a call bubble, ...). Time comes in as Unix
//! seconds so the tests control it.

pub mod audio;
pub mod helper;
pub mod video;

use crate::i18n::{tr, trf};
use std::collections::VecDeque;

use crate::net::{
    CallLog, CallOutcome, CallSignal, ChatId, IncomingCallInfo, PeerVideo, is_group_jid,
};

/// An outgoing call that nobody answers is cancelled after this long, like
/// the official client.
pub const RING_TIMEOUT_SECS: i64 = 60;
/// Incoming offers remembered (so a late "missed" knows chat and media).
const MAX_SEEN: usize = 16;
/// Call ids already written to a chat (each call is logged once).
const MAX_LOGGED: usize = 64;

/// Where the current call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Ringing here; waiting for Accept / Decline.
    Incoming,
    /// We are placing the call (offer not sent yet).
    Calling,
    /// Offer sent; the peer's phone rings.
    Ringing,
    /// Answered; media is being set up.
    Connecting,
    /// Talking since this Unix second.
    Active(i64),
}

/// The peer's video as we last heard of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    /// No picture yet.
    Waiting,
    /// Its camera is on.
    On,
    /// Its camera is off or paused.
    Off,
}

/// What our encoder is fed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The camera.
    Camera,
    /// Camera off: black frames keep the stream (and the peer's decoder)
    /// alive instead of freezing the last picture.
    Black,
    /// The shared screen.
    Screen,
}

/// The video side of a call (present while the call is a video call).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    /// Our camera is on.
    pub camera: bool,
    /// We share the screen (it replaces the camera).
    pub sharing: bool,
    /// The peer's video.
    pub remote: Remote,
    /// We asked the peer to switch to video and wait for its answer.
    pub requested: bool,
    /// Quality ladder.
    pub adapt: video::Adapter,
}

impl Video {
    fn new(requested: bool) -> Self {
        Self {
            camera: true,
            sharing: false,
            remote: Remote::Waiting,
            requested,
            adapt: video::Adapter::default(),
        }
    }

    /// What the encoder should be fed.
    pub fn source(&self) -> Source {
        if self.sharing {
            Source::Screen
        } else if self.camera {
            Source::Camera
        } else {
            Source::Black
        }
    }
}

/// The call shown in the call panel (at most one at a time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// Call id (unknown while an outgoing call is being placed).
    pub call_id: Option<String>,
    /// The chat the call belongs to.
    pub chat: ChatId,
    /// The other person (the caller in a group call).
    pub peer: String,
    /// Incoming (true) or placed by us.
    pub incoming: bool,
    /// Video was offered.
    pub video: bool,
    /// Group call (answer on the phone).
    pub group: bool,
    /// Phase.
    pub phase: Phase,
    /// Our microphone is muted.
    pub muted: bool,
    /// When the current phase started (Unix seconds).
    pub since: i64,
    /// Video media (a video call, or a voice call switched to video).
    pub vid: Option<Video>,
    /// The peer asks to switch this voice call to video.
    pub peer_asks_video: bool,
}

impl Call {
    /// The status line of the call panel.
    pub fn status(&self, now: i64) -> String {
        match self.phase {
            Phase::Incoming if self.video => tr("Incoming video call").into(),
            Phase::Incoming => tr("Incoming voice call").into(),
            Phase::Calling => tr("Calling…").into(),
            Phase::Ringing => tr("Ringing…").into(),
            Phase::Connecting => tr("Connecting…").into(),
            Phase::Active(t) => {
                let s = (now - t).max(0) as u32;
                if s >= 3600 {
                    format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
                } else {
                    format!("{:02}:{:02}", s / 60, s % 60)
                }
            }
        }
    }

    /// Can this device answer it? Group calls are not implemented: those
    /// are answered on the phone.
    pub fn can_answer(&self) -> bool {
        !self.group
    }

    /// Is this a video call right now (video media up or being set up)?
    pub fn is_video(&self) -> bool {
        self.vid.is_some()
    }
}

/// Something the app must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Start the ringtone, notify, and bring the window up.
    Ring,
    /// Stop the ringtone.
    StopRing,
    /// Send the decline for this call.
    Reject(String),
    /// Answer this call (open the audio devices, and the video helper
    /// when `video`, first).
    Accept {
        /// Call id.
        id: String,
        /// Answer with video.
        video: bool,
    },
    /// Place a call to this chat (open the audio devices, and the video
    /// helper when `video`, first).
    Start {
        /// Chat.
        chat: ChatId,
        /// A video call.
        video: bool,
    },
    /// Hang up / cancel this call.
    End(String),
    /// Close the audio devices.
    CloseAudio,
    /// Open the video helper and ask the peer to switch to video.
    RequestVideo(String),
    /// Open the video helper and accept the peer's switch to video.
    AcceptVideo(String),
    /// Switch back to voice: tell the library, then close the helper.
    StopVideo(String),
    /// Close the video helper (the library already released the video).
    CloseVideo,
    /// Feed the encoder from this source.
    SetSource(Source),
    /// Mark (or unmark) our video as a screen share.
    Share {
        /// Call id.
        id: String,
        /// Sharing.
        on: bool,
    },
    /// The peer needs a keyframe.
    Keyframe,
    /// Encode at this ladder rung ([`video::LEVELS`]).
    Quality(u8),
    /// Write a call bubble into a chat.
    Log(LogEntry),
    /// Tell the user something.
    Toast(String),
}

/// A call bubble to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// Message id (`call-<call id>`, so redelivery is idempotent).
    pub id: String,
    /// Chat.
    pub chat: ChatId,
    /// Who called (incoming) — empty for ours.
    pub sender: String,
    /// Incoming call.
    pub incoming: bool,
    /// Unix seconds.
    pub ts: i64,
    /// What happened.
    pub log: CallLog,
}

/// All call state of the app.
#[derive(Debug, Default)]
pub struct Calls {
    /// The call in the panel.
    pub current: Option<Call>,
    /// Offers seen (also ones that rang while we were busy).
    seen: VecDeque<IncomingCallInfo>,
    /// Calls already logged.
    logged: VecDeque<String>,
}

impl Calls {
    /// Is a call in progress (ringing, placing or talking)?
    pub fn busy(&self) -> bool {
        self.current.is_some()
    }

    fn is_current(&self, call_id: &str) -> bool {
        self.current
            .as_ref()
            .and_then(|c| c.call_id.as_deref())
            .is_some_and(|id| id == call_id)
    }

    fn remember(&mut self, info: &IncomingCallInfo) {
        self.seen.retain(|i| i.call_id != info.call_id);
        if self.seen.len() >= MAX_SEEN {
            self.seen.pop_front();
        }
        self.seen.push_back(info.clone());
    }

    fn log(&mut self, call_id: &str, entry: LogEntry, out: &mut Vec<Effect>) {
        if self.logged.iter().any(|id| id == call_id) {
            return;
        }
        if self.logged.len() >= MAX_LOGGED {
            self.logged.pop_front();
        }
        self.logged.push_back(call_id.to_string());
        out.push(Effect::Log(entry));
    }

    /// Ends the current call and logs it with `outcome`.
    fn finish(&mut self, outcome: CallOutcome, now: i64, out: &mut Vec<Effect>) {
        let Some(call) = self.current.take() else {
            return;
        };
        if call.phase == Phase::Incoming {
            out.push(Effect::StopRing);
        } else {
            out.push(Effect::CloseAudio);
        }
        if call.vid.is_some() {
            out.push(Effect::CloseVideo);
        }
        let Some(id) = call.call_id.clone() else {
            return;
        };
        let seconds = match call.phase {
            Phase::Active(t) => (now - t).clamp(0, i64::from(u32::MAX)) as u32,
            _ => 0,
        };
        let entry = LogEntry {
            id: format!("call-{id}"),
            chat: call.chat.clone(),
            sender: if call.incoming {
                call.peer.clone()
            } else {
                String::new()
            },
            incoming: call.incoming,
            ts: now,
            log: CallLog {
                video: call.video,
                group: call.group,
                outcome,
                seconds,
            },
        };
        self.log(&id, entry, out);
    }

    /// Logs a call that is not the current one (it rang while we were busy,
    /// or the offer came from the offline queue).
    fn log_other(
        &mut self,
        call_id: &str,
        caller: &str,
        ts: i64,
        outcome: CallOutcome,
        out: &mut Vec<Effect>,
    ) {
        let info = self.seen.iter().find(|i| i.call_id == call_id).cloned();
        let (chat, sender, video, group) = match &info {
            Some(i) => (
                i.chat().to_string(),
                i.caller.clone(),
                i.video,
                i.group.is_some(),
            ),
            None if !caller.is_empty() => (caller.to_string(), caller.to_string(), false, false),
            None => return,
        };
        let entry = LogEntry {
            id: format!("call-{call_id}"),
            chat,
            sender,
            incoming: true,
            ts,
            log: CallLog {
                video,
                group,
                outcome,
                seconds: 0,
            },
        };
        self.log(call_id, entry, out);
    }

    /// Applies a protocol signal.
    pub fn on_signal(&mut self, signal: CallSignal, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        match signal {
            CallSignal::Ringing(info) => {
                self.remember(&info);
                if self.busy() || self.logged.iter().any(|id| *id == info.call_id) {
                    // Busy: the caller's other devices / the phone still ring;
                    // it is logged as missed when it ends.
                    return out;
                }
                self.current = Some(Call {
                    call_id: Some(info.call_id.clone()),
                    chat: info.chat().to_string(),
                    peer: info.caller.clone(),
                    incoming: true,
                    video: info.video,
                    group: info.group.is_some() || is_group_jid(info.chat()),
                    phase: Phase::Incoming,
                    muted: false,
                    since: now,
                    vid: None,
                    peer_asks_video: false,
                });
                out.push(Effect::Ring);
            }
            CallSignal::Missed {
                call_id,
                caller,
                ts,
            } => {
                if self.is_current(&call_id) {
                    self.finish(CallOutcome::Missed, now, &mut out);
                } else {
                    self.log_other(&call_id, &caller, ts, CallOutcome::Missed, &mut out);
                }
            }
            CallSignal::Elsewhere { call_id, accepted } => {
                let outcome = if accepted {
                    CallOutcome::Elsewhere
                } else {
                    CallOutcome::Declined
                };
                if self.is_current(&call_id) {
                    self.finish(outcome, now, &mut out);
                } else {
                    self.log_other(&call_id, "", now, outcome, &mut out);
                }
            }
            CallSignal::PeerAccepted { call_id } => {
                if let Some(c) = self.current.as_mut().filter(|c| !c.incoming)
                    && c.call_id.as_deref() == Some(call_id.as_str())
                    && matches!(c.phase, Phase::Calling | Phase::Ringing)
                {
                    c.phase = Phase::Connecting;
                    c.since = now;
                }
            }
            CallSignal::Connected { call_id } => {
                if let Some(c) = self.current.as_mut()
                    && c.call_id.as_deref() == Some(call_id.as_str())
                    && !matches!(c.phase, Phase::Active(_) | Phase::Incoming)
                {
                    c.phase = Phase::Active(now);
                    c.since = now;
                }
            }
            CallSignal::PeerRejected { call_id, busy } => {
                // `busy` speaks for one device only; the others keep ringing.
                if !busy
                    && self.is_current(&call_id)
                    && self.current.as_ref().is_some_and(|c| !c.incoming)
                {
                    self.finish(CallOutcome::Declined, now, &mut out);
                }
            }
            CallSignal::PeerEnded { call_id } => {
                if let Some(c) = self.current.as_ref().filter(|_| self.is_current(&call_id)) {
                    let outcome = match c.phase {
                        Phase::Active(_) => CallOutcome::Answered,
                        Phase::Incoming => CallOutcome::Missed,
                        Phase::Connecting if c.incoming => CallOutcome::Failed,
                        _ => CallOutcome::NoAnswer,
                    };
                    self.finish(outcome, now, &mut out);
                } else if self.seen.iter().any(|i| i.call_id == call_id) {
                    self.log_other(&call_id, "", now, CallOutcome::Missed, &mut out);
                }
            }
            CallSignal::MediaEnded { call_id, error } => {
                if let Some(c) = self.current.as_ref().filter(|_| self.is_current(&call_id)) {
                    let outcome = match c.phase {
                        Phase::Active(_) => CallOutcome::Answered,
                        Phase::Ringing | Phase::Calling => CallOutcome::NoAnswer,
                        _ => CallOutcome::Failed,
                    };
                    if let Some(e) = error {
                        out.push(Effect::Toast(e));
                    }
                    self.finish(outcome, now, &mut out);
                }
            }
            CallSignal::PeerVideo { call_id, change } => {
                if self.is_current(&call_id) {
                    self.peer_video(change, &mut out);
                }
            }
            CallSignal::VideoFeedback {
                call_id,
                keyframe,
                loss,
                dropped,
            } => {
                if self.is_current(&call_id)
                    && let Some(v) = self.current.as_mut().and_then(|c| c.vid.as_mut())
                {
                    if keyframe {
                        out.push(Effect::Keyframe);
                    }
                    let now_ms = u64::try_from(now).unwrap_or(0) * 1000;
                    if let Some(level) = v.adapt.feedback(loss, dropped, now_ms) {
                        out.push(Effect::Quality(level));
                    }
                }
            }
        }
        out
    }

    fn peer_video(&mut self, change: PeerVideo, out: &mut Vec<Effect>) {
        let Some(c) = self.current.as_mut() else {
            return;
        };
        match change {
            PeerVideo::On => {
                if let Some(v) = c.vid.as_mut() {
                    v.requested = false;
                    v.remote = Remote::On;
                }
            }
            PeerVideo::Off | PeerVideo::Paused => {
                if let Some(v) = c.vid.as_mut() {
                    v.remote = Remote::Off;
                }
            }
            PeerVideo::UpgradeRequested => {
                if c.vid.is_none() && matches!(c.phase, Phase::Active(_) | Phase::Connecting) {
                    c.peer_asks_video = true;
                }
            }
            PeerVideo::UpgradeWithdrawn => c.peer_asks_video = false,
            PeerVideo::UpgradeRefused => {
                if c.vid.as_ref().is_some_and(|v| v.requested) {
                    c.vid = None;
                    out.push(Effect::CloseVideo);
                    out.push(Effect::Toast(
                        tr("The video call request was not accepted.").into(),
                    ));
                }
            }
            PeerVideo::Downgraded => {
                c.peer_asks_video = false;
                if c.vid.take().is_some() {
                    out.push(Effect::CloseVideo);
                    out.push(Effect::Toast(tr("Switched to a voice call.").into()));
                }
            }
        }
    }

    /// A picture of the peer arrived (its camera is evidently on).
    pub fn remote_frame(&mut self) {
        if let Some(v) = self.current.as_mut().and_then(|c| c.vid.as_mut())
            && v.remote == Remote::Waiting
        {
            v.remote = Remote::On;
        }
    }

    /// The user declined the ringing call.
    pub fn decline(&mut self, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(id) = self
            .current
            .as_ref()
            .filter(|c| c.phase == Phase::Incoming)
            .and_then(|c| c.call_id.clone())
        else {
            return out;
        };
        out.push(Effect::Reject(id));
        self.finish(CallOutcome::Declined, now, &mut out);
        out
    }

    /// The user answered the ringing call with voice only.
    pub fn accept(&mut self, now: i64) -> Vec<Effect> {
        self.answer(false, now)
    }

    /// The user answered a ringing video call with video.
    pub fn accept_video(&mut self, now: i64) -> Vec<Effect> {
        if !self.current.as_ref().is_some_and(|c| c.video) {
            return Vec::new();
        }
        self.answer(true, now)
    }

    fn answer(&mut self, video: bool, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(c) = self
            .current
            .as_mut()
            .filter(|c| c.phase == Phase::Incoming && c.can_answer())
        else {
            return out;
        };
        let Some(id) = c.call_id.clone() else {
            return out;
        };
        c.phase = Phase::Connecting;
        c.since = now;
        if video {
            c.vid = Some(Video::new(false));
        }
        out.push(Effect::StopRing);
        out.push(Effect::Accept { id, video });
        out
    }

    /// The user starts a voice call from a chat.
    pub fn start(&mut self, chat: &str, now: i64) -> Vec<Effect> {
        self.place(chat, false, now)
    }

    /// The user starts a video call from a chat.
    pub fn start_video(&mut self, chat: &str, now: i64) -> Vec<Effect> {
        self.place(chat, true, now)
    }

    fn place(&mut self, chat: &str, video: bool, now: i64) -> Vec<Effect> {
        if self.busy() {
            return vec![Effect::Toast(tr("You're already in a call.").into())];
        }
        if is_group_jid(chat) {
            return vec![Effect::Toast(
                tr("Group calls are not supported yet. Start the call on your phone.").into(),
            )];
        }
        self.current = Some(Call {
            call_id: None,
            chat: chat.to_string(),
            peer: chat.to_string(),
            incoming: false,
            video,
            group: false,
            phase: Phase::Calling,
            muted: false,
            since: now,
            vid: video.then(|| Video::new(false)),
            peer_asks_video: false,
        });
        vec![Effect::Start {
            chat: chat.to_string(),
            video,
        }]
    }

    /// The call was placed (`Ok(call id)`) or could not be.
    pub fn started(&mut self, chat: &str, result: Result<String, String>, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let placing = self
            .current
            .as_ref()
            .is_some_and(|c| !c.incoming && c.phase == Phase::Calling && c.chat == chat);
        match result {
            Ok(id) if placing => {
                if let Some(c) = self.current.as_mut() {
                    c.call_id = Some(id);
                    c.phase = Phase::Ringing;
                    c.since = now;
                }
            }
            // Hung up while it was being placed: cancel it at once.
            Ok(id) => out.push(Effect::End(id)),
            Err(e) if placing => {
                if self.current.take().is_some_and(|c| c.vid.is_some()) {
                    out.push(Effect::CloseVideo);
                }
                out.push(Effect::CloseAudio);
                out.push(Effect::Toast(trf(
                    tr("Couldn't start the call: {error}"),
                    &[("error", &e)],
                )));
            }
            Err(_) => {}
        }
        out
    }

    /// The user hung up (or cancelled an outgoing call).
    pub fn hang_up(&mut self, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(c) = self.current.as_ref() else {
            return out;
        };
        if c.phase == Phase::Incoming {
            return self.decline(now);
        }
        let outcome = match c.phase {
            Phase::Active(_) => CallOutcome::Answered,
            _ if c.incoming => CallOutcome::Failed,
            _ => CallOutcome::NoAnswer,
        };
        if let Some(id) = c.call_id.clone() {
            out.push(Effect::End(id));
        }
        self.finish(outcome, now, &mut out);
        out
    }

    /// Toggles our microphone; returns the call id and the new state.
    pub fn toggle_mute(&mut self) -> Option<(String, bool)> {
        let c = self.current.as_mut()?;
        c.muted = !c.muted;
        Some((c.call_id.clone()?, c.muted))
    }

    fn talking_id(&self) -> Option<String> {
        self.current
            .as_ref()
            .filter(|c| matches!(c.phase, Phase::Active(_) | Phase::Connecting))
            .and_then(|c| c.call_id.clone())
    }

    /// Camera on / off (off sends black frames; a screen share keeps going).
    pub fn toggle_camera(&mut self) -> Vec<Effect> {
        let Some(v) = self.current.as_mut().and_then(|c| c.vid.as_mut()) else {
            return Vec::new();
        };
        v.camera = !v.camera;
        if v.sharing {
            return Vec::new();
        }
        vec![Effect::SetSource(v.source())]
    }

    /// Starts or stops sharing the screen (the camera comes back after).
    pub fn toggle_share(&mut self) -> Vec<Effect> {
        let Some(id) = self.talking_id() else {
            return Vec::new();
        };
        let Some(v) = self.current.as_mut().and_then(|c| c.vid.as_mut()) else {
            return Vec::new();
        };
        v.sharing = !v.sharing;
        vec![
            Effect::SetSource(v.source()),
            Effect::Share { id, on: v.sharing },
        ]
    }

    /// The screen capture ended by itself (picker cancelled, the
    /// compositor stopped it, capture failed): back to the camera.
    pub fn share_ended(&mut self) -> Vec<Effect> {
        let id = self.current.as_ref().and_then(|c| c.call_id.clone());
        let Some(v) = self
            .current
            .as_mut()
            .and_then(|c| c.vid.as_mut())
            .filter(|v| v.sharing)
        else {
            return Vec::new();
        };
        v.sharing = false;
        let mut out = vec![Effect::SetSource(v.source())];
        if let Some(id) = id {
            out.push(Effect::Share { id, on: false });
        }
        out
    }

    /// The camera could not be opened: keep the call, send black.
    pub fn camera_failed(&mut self) {
        if let Some(v) = self.current.as_mut().and_then(|c| c.vid.as_mut()) {
            v.camera = false;
        }
    }

    /// Back to a voice call.
    pub fn switch_to_voice(&mut self) -> Vec<Effect> {
        let Some(id) = self.talking_id() else {
            return Vec::new();
        };
        match self.current.as_mut().and_then(|c| c.vid.take()) {
            Some(_) => vec![Effect::StopVideo(id)],
            None => Vec::new(),
        }
    }

    /// Asks the peer to switch this voice call to video.
    pub fn switch_to_video(&mut self) -> Vec<Effect> {
        let Some(id) = self.talking_id() else {
            return Vec::new();
        };
        let Some(c) = self
            .current
            .as_mut()
            .filter(|c| c.vid.is_none() && !c.group)
        else {
            return Vec::new();
        };
        if c.peer_asks_video {
            return self.accept_upgrade();
        }
        c.video = true;
        c.vid = Some(Video::new(true));
        vec![Effect::RequestVideo(id)]
    }

    /// Accepts the peer's request to switch to video.
    pub fn accept_upgrade(&mut self) -> Vec<Effect> {
        let Some(id) = self.talking_id() else {
            return Vec::new();
        };
        let Some(c) = self.current.as_mut().filter(|c| c.peer_asks_video) else {
            return Vec::new();
        };
        c.peer_asks_video = false;
        c.video = true;
        let mut v = Video::new(false);
        v.remote = Remote::On;
        c.vid = Some(v);
        vec![Effect::AcceptVideo(id)]
    }

    /// Ignores the peer's request (it times out on its side: the library
    /// has no "refuse" for a peer's request).
    pub fn decline_upgrade(&mut self) {
        if let Some(c) = self.current.as_mut() {
            c.peer_asks_video = false;
        }
    }

    /// Asking for / accepting video failed: back to voice.
    pub fn video_failed(&mut self, error: String) -> Vec<Effect> {
        match self.current.as_mut().and_then(|c| c.vid.take()) {
            Some(_) => vec![Effect::CloseVideo, Effect::Toast(error)],
            None => Vec::new(),
        }
    }

    /// Once a second while a call is up: gives up on unanswered calls.
    pub fn tick(&mut self, now: i64) -> Vec<Effect> {
        match &self.current {
            Some(c)
                if !c.incoming
                    && c.phase == Phase::Ringing
                    && now - c.since >= RING_TIMEOUT_SECS =>
            {
                self.hang_up(now)
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOB: &str = "34600111222@s.whatsapp.net";

    fn ring(id: &str, video: bool) -> CallSignal {
        CallSignal::Ringing(IncomingCallInfo {
            call_id: id.into(),
            caller: BOB.into(),
            group: None,
            video,
            ts: 100,
        })
    }

    fn logs(effects: &[Effect]) -> Vec<LogEntry> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Log(l) => Some(l.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn incoming_call_rings_and_decline_rejects_and_logs() {
        let mut c = Calls::default();
        let fx = c.on_signal(ring("A", false), 100);
        assert_eq!(fx, vec![Effect::Ring]);
        assert_eq!(
            c.current.as_ref().unwrap().status(100),
            "Incoming voice call"
        );
        let fx = c.decline(105);
        assert!(fx.contains(&Effect::Reject("A".into())));
        assert!(fx.contains(&Effect::StopRing));
        let l = logs(&fx);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].id, "call-A");
        assert_eq!(l[0].chat, BOB);
        assert!(l[0].incoming);
        assert_eq!(l[0].log.outcome, CallOutcome::Declined);
        assert!(c.current.is_none());
        // The caller's terminate after our reject logs nothing more.
        assert!(
            logs(&c.on_signal(
                CallSignal::PeerEnded {
                    call_id: "A".into()
                },
                106
            ))
            .is_empty()
        );
        assert!(
            logs(&c.on_signal(
                CallSignal::Missed {
                    call_id: "A".into(),
                    caller: BOB.into(),
                    ts: 106
                },
                106
            ))
            .is_empty()
        );
    }

    #[test]
    fn caller_giving_up_is_a_missed_call_logged_once() {
        let mut c = Calls::default();
        c.on_signal(ring("A", true), 100);
        let fx = c.on_signal(
            CallSignal::PeerEnded {
                call_id: "A".into(),
            },
            130,
        );
        assert!(fx.contains(&Effect::StopRing));
        let l = logs(&fx);
        assert_eq!(l[0].log.outcome, CallOutcome::Missed);
        assert!(l[0].log.video);
        assert_eq!(l[0].log.title(true), "Missed video call");
        let fx = c.on_signal(
            CallSignal::Missed {
                call_id: "A".into(),
                caller: BOB.into(),
                ts: 130,
            },
            130,
        );
        assert!(logs(&fx).is_empty());
    }

    #[test]
    fn offline_missed_call_is_logged_without_ringing() {
        let mut c = Calls::default();
        let fx = c.on_signal(
            CallSignal::Missed {
                call_id: "Z".into(),
                caller: BOB.into(),
                ts: 50,
            },
            100,
        );
        assert!(!fx.contains(&Effect::Ring));
        let l = logs(&fx);
        assert_eq!(l[0].chat, BOB);
        assert_eq!(l[0].ts, 50);
        assert!(c.current.is_none());
    }

    #[test]
    fn answered_elsewhere_stops_ringing() {
        let mut c = Calls::default();
        c.on_signal(ring("A", false), 100);
        let fx = c.on_signal(
            CallSignal::Elsewhere {
                call_id: "A".into(),
                accepted: true,
            },
            104,
        );
        assert!(fx.contains(&Effect::StopRing));
        assert_eq!(logs(&fx)[0].log.outcome, CallOutcome::Elsewhere);
        assert!(c.current.is_none());
    }

    #[test]
    fn accepted_call_runs_and_logs_its_duration() {
        let mut c = Calls::default();
        c.on_signal(ring("A", false), 100);
        let fx = c.accept(101);
        assert_eq!(
            fx,
            vec![
                Effect::StopRing,
                Effect::Accept {
                    id: "A".into(),
                    video: false
                }
            ]
        );
        c.on_signal(
            CallSignal::Connected {
                call_id: "A".into(),
            },
            102,
        );
        assert_eq!(c.current.as_ref().unwrap().status(167), "01:05");
        let fx = c.on_signal(
            CallSignal::PeerEnded {
                call_id: "A".into(),
            },
            227,
        );
        assert!(fx.contains(&Effect::CloseAudio));
        let l = logs(&fx);
        assert_eq!(l[0].log.outcome, CallOutcome::Answered);
        assert_eq!(l[0].log.seconds, 125);
        assert_eq!(l[0].log.detail(true), "2 min");
    }

    #[test]
    fn group_calls_ring_but_cannot_be_answered_here() {
        let mut c = Calls::default();
        c.on_signal(
            CallSignal::Ringing(IncomingCallInfo {
                call_id: "G".into(),
                caller: BOB.into(),
                group: Some("123@g.us".into()),
                video: false,
                ts: 1,
            }),
            1,
        );
        assert!(!c.current.as_ref().unwrap().can_answer());
        assert!(c.accept(2).is_empty());
        let fx = c.decline(3);
        assert_eq!(logs(&fx)[0].chat, "123@g.us");
    }

    #[test]
    fn second_call_while_busy_does_not_ring_and_is_missed() {
        let mut c = Calls::default();
        c.on_signal(ring("A", false), 1);
        assert!(c.on_signal(ring("B", false), 2).is_empty());
        let fx = c.on_signal(
            CallSignal::PeerEnded {
                call_id: "B".into(),
            },
            9,
        );
        assert_eq!(logs(&fx)[0].id, "call-B");
        assert_eq!(c.current.as_ref().unwrap().call_id.as_deref(), Some("A"));
    }

    #[test]
    fn outgoing_call_flow() {
        let mut c = Calls::default();
        assert_eq!(
            c.start(BOB, 0),
            vec![Effect::Start {
                chat: BOB.into(),
                video: false
            }]
        );
        assert_eq!(c.current.as_ref().unwrap().status(0), "Calling…");
        c.started(BOB, Ok("X".into()), 1);
        assert_eq!(c.current.as_ref().unwrap().phase, Phase::Ringing);
        c.on_signal(
            CallSignal::PeerAccepted {
                call_id: "X".into(),
            },
            5,
        );
        c.on_signal(
            CallSignal::Connected {
                call_id: "X".into(),
            },
            6,
        );
        let fx = c.hang_up(66);
        assert!(fx.contains(&Effect::End("X".into())));
        let l = logs(&fx);
        assert!(!l[0].incoming);
        assert_eq!(l[0].sender, "");
        assert_eq!(l[0].log.seconds, 60);
        // The engine's end after our hang-up changes nothing.
        assert!(
            c.on_signal(
                CallSignal::MediaEnded {
                    call_id: "X".into(),
                    error: None
                },
                67
            )
            .is_empty()
        );
    }

    #[test]
    fn unanswered_outgoing_call_times_out() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        c.started(BOB, Ok("X".into()), 0);
        assert!(c.tick(30).is_empty());
        let fx = c.tick(RING_TIMEOUT_SECS);
        assert!(fx.contains(&Effect::End("X".into())));
        assert_eq!(logs(&fx)[0].log.outcome, CallOutcome::NoAnswer);
    }

    #[test]
    fn peer_decline_ends_but_busy_does_not() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        c.started(BOB, Ok("X".into()), 0);
        assert!(
            c.on_signal(
                CallSignal::PeerRejected {
                    call_id: "X".into(),
                    busy: true
                },
                1
            )
            .is_empty()
        );
        let fx = c.on_signal(
            CallSignal::PeerRejected {
                call_id: "X".into(),
                busy: false,
            },
            2,
        );
        assert_eq!(logs(&fx)[0].log.outcome, CallOutcome::Declined);
        assert_eq!(logs(&fx)[0].log.detail(false), "Declined");
    }

    #[test]
    fn failed_start_and_group_and_busy_starts_toast() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        let fx = c.started(BOB, Err("offline".into()), 1);
        assert!(matches!(fx.last(), Some(Effect::Toast(_))));
        assert!(c.current.is_none());
        assert!(matches!(c.start("1@g.us", 0)[0], Effect::Toast(_)));
        c.on_signal(ring("A", false), 0);
        assert!(matches!(c.start(BOB, 0)[0], Effect::Toast(_)));
    }

    #[test]
    fn hang_up_while_placing_cancels_the_late_call() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        c.hang_up(1);
        assert!(c.current.is_none());
        assert_eq!(
            c.started(BOB, Ok("X".into()), 2),
            vec![Effect::End("X".into())]
        );
    }

    #[test]
    fn mute_toggles() {
        let mut c = Calls::default();
        assert!(c.toggle_mute().is_none());
        c.start(BOB, 0);
        c.started(BOB, Ok("X".into()), 0);
        assert_eq!(c.toggle_mute(), Some(("X".into(), true)));
        assert_eq!(c.toggle_mute(), Some(("X".into(), false)));
    }

    fn peer_video(id: &str, change: PeerVideo) -> CallSignal {
        CallSignal::PeerVideo {
            call_id: id.into(),
            change,
        }
    }

    fn connected(c: &mut Calls, id: &str, t: i64) {
        c.on_signal(CallSignal::Connected { call_id: id.into() }, t);
    }

    #[test]
    fn video_call_out_starts_with_the_camera_and_closes_video_at_the_end() {
        let mut c = Calls::default();
        assert_eq!(
            c.start_video(BOB, 0),
            vec![Effect::Start {
                chat: BOB.into(),
                video: true
            }]
        );
        let call = c.current.as_ref().unwrap();
        assert!(call.video && call.is_video());
        assert_eq!(call.vid.as_ref().unwrap().source(), Source::Camera);
        c.started(BOB, Ok("V".into()), 1);
        connected(&mut c, "V", 2);
        // The first picture means the peer's camera is on.
        assert_eq!(
            c.current.as_ref().unwrap().vid.as_ref().unwrap().remote,
            Remote::Waiting
        );
        c.remote_frame();
        assert_eq!(
            c.current.as_ref().unwrap().vid.as_ref().unwrap().remote,
            Remote::On
        );
        c.on_signal(peer_video("V", PeerVideo::Off), 3);
        assert_eq!(
            c.current.as_ref().unwrap().vid.as_ref().unwrap().remote,
            Remote::Off
        );
        let fx = c.hang_up(10);
        assert!(fx.contains(&Effect::CloseVideo) && fx.contains(&Effect::CloseAudio));
        assert!(logs(&fx)[0].log.video);
    }

    #[test]
    fn a_failed_video_call_closes_the_helper() {
        let mut c = Calls::default();
        c.start_video(BOB, 0);
        let fx = c.started(BOB, Err("offline".into()), 1);
        assert!(fx.contains(&Effect::CloseVideo));
        assert!(c.current.is_none());
    }

    #[test]
    fn incoming_video_call_answers_with_or_without_video() {
        let mut c = Calls::default();
        c.on_signal(ring("A", true), 0);
        let fx = c.accept_video(1);
        assert!(fx.contains(&Effect::Accept {
            id: "A".into(),
            video: true
        }));
        assert!(c.current.as_ref().unwrap().is_video());

        let mut c = Calls::default();
        c.on_signal(ring("B", true), 0);
        let fx = c.accept(1);
        assert!(fx.contains(&Effect::Accept {
            id: "B".into(),
            video: false
        }));
        assert!(!c.current.as_ref().unwrap().is_video());
        // A voice offer cannot be answered with video.
        let mut c = Calls::default();
        c.on_signal(ring("C", false), 0);
        assert!(c.accept_video(1).is_empty());
    }

    #[test]
    fn camera_toggle_sends_black_and_share_replaces_the_camera() {
        let mut c = Calls::default();
        c.on_signal(ring("A", true), 0);
        c.accept_video(1);
        connected(&mut c, "A", 2);
        assert_eq!(c.toggle_camera(), vec![Effect::SetSource(Source::Black)]);
        assert_eq!(
            c.toggle_share(),
            vec![
                Effect::SetSource(Source::Screen),
                Effect::Share {
                    id: "A".into(),
                    on: true
                }
            ]
        );
        // Camera changes while sharing only take effect after it.
        assert!(c.toggle_camera().is_empty());
        assert_eq!(
            c.toggle_share(),
            vec![
                Effect::SetSource(Source::Camera),
                Effect::Share {
                    id: "A".into(),
                    on: false
                }
            ]
        );
        // The compositor ending the capture restores the camera once.
        c.toggle_share();
        assert_eq!(c.share_ended()[0], Effect::SetSource(Source::Camera));
        assert!(c.share_ended().is_empty());
    }

    #[test]
    fn voice_call_upgrades_when_the_peer_accepts() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        c.started(BOB, Ok("X".into()), 0);
        // Not while it still rings.
        assert!(c.switch_to_video().is_empty());
        connected(&mut c, "X", 1);
        assert_eq!(c.switch_to_video(), vec![Effect::RequestVideo("X".into())]);
        assert!(c.current.as_ref().unwrap().vid.as_ref().unwrap().requested);
        c.on_signal(peer_video("X", PeerVideo::On), 2);
        let v = c.current.as_ref().unwrap().vid.clone().unwrap();
        assert!(!v.requested);
        assert_eq!(v.remote, Remote::On);
        // And back to voice.
        assert_eq!(c.switch_to_voice(), vec![Effect::StopVideo("X".into())]);
        assert!(!c.current.as_ref().unwrap().is_video());
        assert!(c.switch_to_voice().is_empty());
    }

    #[test]
    fn refused_upgrade_closes_video_and_says_so() {
        let mut c = Calls::default();
        c.start(BOB, 0);
        c.started(BOB, Ok("X".into()), 0);
        connected(&mut c, "X", 1);
        c.switch_to_video();
        let fx = c.on_signal(peer_video("X", PeerVideo::UpgradeRefused), 6);
        assert_eq!(fx[0], Effect::CloseVideo);
        assert!(matches!(fx[1], Effect::Toast(_)));
        assert!(!c.current.as_ref().unwrap().is_video());
    }

    #[test]
    fn peer_upgrade_request_is_asked_and_can_be_accepted_or_ignored() {
        let mut c = Calls::default();
        c.on_signal(ring("A", false), 0);
        c.accept(1);
        connected(&mut c, "A", 2);
        c.on_signal(peer_video("A", PeerVideo::UpgradeRequested), 3);
        assert!(c.current.as_ref().unwrap().peer_asks_video);
        c.on_signal(peer_video("A", PeerVideo::UpgradeWithdrawn), 4);
        assert!(!c.current.as_ref().unwrap().peer_asks_video);
        c.on_signal(peer_video("A", PeerVideo::UpgradeRequested), 5);
        c.decline_upgrade();
        assert!(c.accept_upgrade().is_empty());
        c.on_signal(peer_video("A", PeerVideo::UpgradeRequested), 6);
        // Pressing "video" while the peer asks accepts its request.
        assert_eq!(c.switch_to_video(), vec![Effect::AcceptVideo("A".into())]);
        assert!(c.current.as_ref().unwrap().video);
        // A downgrade from the peer ends our video too.
        let fx = c.on_signal(peer_video("A", PeerVideo::Downgraded), 7);
        assert_eq!(fx[0], Effect::CloseVideo);
        assert!(!c.current.as_ref().unwrap().is_video());
    }

    #[test]
    fn feedback_requests_keyframes_and_adapts_quality() {
        let mut c = Calls::default();
        let fb = |keyframe, loss, dropped| CallSignal::VideoFeedback {
            call_id: "A".into(),
            keyframe,
            loss,
            dropped,
        };
        // Ignored without video.
        c.on_signal(ring("A", true), 0);
        assert!(c.on_signal(fb(true, None, 0), 1).is_empty());
        c.accept_video(1);
        connected(&mut c, "A", 2);
        assert_eq!(c.on_signal(fb(true, None, 0), 3), vec![Effect::Keyframe]);
        assert_eq!(
            c.on_signal(fb(false, Some(80), 0), 4),
            vec![Effect::Quality(video::START_LEVEL - 1)]
        );
        assert!(c.on_signal(fb(false, Some(0), 0), 5).is_empty());
    }

    #[test]
    fn video_failure_falls_back_to_voice() {
        let mut c = Calls::default();
        c.on_signal(ring("A", true), 0);
        c.accept_video(1);
        let fx = c.video_failed("no camera".into());
        assert_eq!(fx[0], Effect::CloseVideo);
        assert!(c.current.is_some() && !c.current.as_ref().unwrap().is_video());
        c.camera_failed();
    }
}
