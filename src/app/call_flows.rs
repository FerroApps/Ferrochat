//! App-level call flows against the fake client: ringing panel, Decline,
//! Accept, placing a call and the call bubbles they leave in the chat.

use super::Ui;
use super::call::CallUi;
use super::test_support::Harness;
use crate::call::Phase;
use crate::net::fake::{FakeOptions, Sent};
use crate::net::{CallOutcome, CallSignal, Content, IncomingCallInfo};

const MARCOS: &str = "34622222222@s.whatsapp.net";

fn ring(id: &str, video: bool) -> CallSignal {
    CallSignal::Ringing(IncomingCallInfo {
        call_id: id.into(),
        caller: MARCOS.into(),
        group: None,
        video,
        ts: chrono::Utc::now().timestamp(),
    })
}

fn call_logs(h: &Harness, chat: &str) -> Vec<(bool, crate::net::CallLog)> {
    h.app
        .store
        .load_messages(chat, None, 200)
        .unwrap()
        .into_iter()
        .filter_map(|m| match m.content {
            Content::Call(l) => Some((m.from_me, l)),
            _ => None,
        })
        .collect()
}

async fn call(h: &mut Harness, c: CallUi) {
    h.ui(Ui::Call(c)).await;
}

#[tokio::test]
async fn incoming_call_shows_the_panel_and_decline_rejects_and_logs() {
    let mut h = Harness::new().await;
    let unread = h.app.chats.get(MARCOS).unwrap().meta.unread;
    h.net(crate::net::Event::Call(ring("CALL1", false))).await;
    let c = h.app.calls.current.as_ref().expect("ringing");
    assert_eq!(c.phase, Phase::Incoming);
    assert_eq!(c.chat, MARCOS);
    // The panel is part of the view.
    let _ = crate::ui::view(&h.app);
    assert!(crate::ui::call::panel(&h.app).is_some());

    call(&mut h, CallUi::Decline).await;
    assert!(h.app.calls.current.is_none());
    assert!(h.fake.log().contains(&Sent::RejectCall("CALL1".into())));
    let logs = call_logs(&h, MARCOS);
    assert_eq!(logs.len(), 1);
    assert!(!logs[0].0, "incoming bubble");
    assert_eq!(logs[0].1.outcome, CallOutcome::Declined);
    // Declining is not unread news.
    assert_eq!(h.app.chats.get(MARCOS).unwrap().meta.unread, unread);
    // The caller's terminate afterwards adds nothing.
    h.net(crate::net::Event::Call(CallSignal::PeerEnded {
        call_id: "CALL1".into(),
    }))
    .await;
    assert_eq!(call_logs(&h, MARCOS).len(), 1);
}

#[tokio::test]
async fn unanswered_call_becomes_an_unread_missed_call_bubble() {
    let mut h = Harness::new().await;
    let before = h.app.chats.get(MARCOS).unwrap().meta.unread;
    h.net(crate::net::Event::Call(ring("CALL2", true))).await;
    h.net(crate::net::Event::Call(CallSignal::PeerEnded {
        call_id: "CALL2".into(),
    }))
    .await;
    h.net(crate::net::Event::Call(CallSignal::Missed {
        call_id: "CALL2".into(),
        caller: MARCOS.into(),
        ts: 0,
    }))
    .await;
    assert!(h.app.calls.current.is_none());
    let logs = call_logs(&h, MARCOS);
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].1.outcome, CallOutcome::Missed);
    assert!(logs[0].1.video);
    let entry = h.app.chats.get(MARCOS).unwrap();
    assert_eq!(entry.meta.unread, before + 1);
    assert_eq!(
        entry.last.as_ref().unwrap().content.preview(),
        "Missed video call"
    );
}

#[tokio::test]
async fn accepted_call_runs_and_hang_up_logs_it() {
    let mut h = Harness::new().await;
    h.net(crate::net::Event::Call(ring("CALL3", false))).await;
    call(&mut h, CallUi::Accept).await;
    assert!(h.fake.log().contains(&Sent::AcceptCall("CALL3".into())));
    assert_eq!(
        h.app.calls.current.as_ref().unwrap().phase,
        Phase::Connecting
    );
    // What the fake's media engine reports next.
    h.net(crate::net::Event::Call(CallSignal::Connected {
        call_id: "CALL3".into(),
    }))
    .await;
    assert!(matches!(
        h.app.calls.current.as_ref().unwrap().phase,
        Phase::Active(_)
    ));
    call(&mut h, CallUi::ToggleMute).await;
    assert!(h.fake.log().contains(&Sent::MuteCall {
        call_id: "CALL3".into(),
        muted: true
    }));
    call(&mut h, CallUi::HangUp).await;
    assert!(h.fake.log().contains(&Sent::EndCall("CALL3".into())));
    assert!(h.app.calls.current.is_none());
    let logs = call_logs(&h, MARCOS);
    assert_eq!(logs[0].1.outcome, CallOutcome::Answered);
}

#[tokio::test]
async fn header_call_button_places_a_voice_call() {
    let mut h = Harness::new().await;
    call(
        &mut h,
        CallUi::Start {
            chat: MARCOS.into(),
            video: false,
        },
    )
    .await;
    let placed = h.fake.log().into_iter().find_map(|s| match s {
        Sent::StartCall { peer, call_id, .. } => Some((peer, call_id)),
        _ => None,
    });
    let (peer, id) = placed.expect("start_call");
    assert_eq!(peer, MARCOS);
    let c = h.app.calls.current.as_ref().unwrap();
    assert_eq!(c.phase, Phase::Ringing);
    assert!(!c.incoming);
    // Cancel before the peer answers: an outgoing "no answer" bubble.
    call(&mut h, CallUi::HangUp).await;
    assert!(h.fake.log().contains(&Sent::EndCall(id)));
    let logs = call_logs(&h, MARCOS);
    assert!(logs[0].0, "outgoing bubble");
    assert_eq!(logs[0].1.outcome, CallOutcome::NoAnswer);
}

#[tokio::test]
async fn video_button_places_a_video_call_and_shows_the_video_view() {
    let mut h = Harness::new().await;
    call(
        &mut h,
        CallUi::Start {
            chat: MARCOS.into(),
            video: true,
        },
    )
    .await;
    let id = h
        .fake
        .log()
        .into_iter()
        .find_map(|s| match s {
            Sent::StartCall {
                call_id,
                video: true,
                ..
            } => Some(call_id),
            _ => None,
        })
        .expect("video call placed");
    let c = h.app.calls.current.as_ref().unwrap();
    assert!(c.is_video() && c.video);
    // The video view replaces the panel.
    assert!(crate::ui::call::video_view(&h.app).is_some());
    assert!(crate::ui::call::panel(&h.app).is_none());
    let _ = crate::ui::view(&h.app);

    // Generated pictures (what the helper would send) become handles.
    let _ = h.app.on_call_video(super::call::CallVideoMsg {
        session: 0,
        inbox: crate::call::helper::Inbox::default(),
    });
    call(&mut h, CallUi::ToggleCamera).await;
    assert!(
        !h.app
            .calls
            .current
            .as_ref()
            .unwrap()
            .vid
            .as_ref()
            .unwrap()
            .camera
    );
    call(&mut h, CallUi::HangUp).await;
    assert!(h.fake.log().contains(&Sent::EndCall(id)));
    assert!(h.app.calls.current.is_none());
    assert!(h.app.call_view.local.is_none() && h.app.call_view.remote.is_none());
    let logs = call_logs(&h, MARCOS);
    assert!(logs[0].1.video);
}

#[tokio::test]
async fn incoming_video_call_offers_voice_or_video() {
    let mut h = Harness::new().await;
    h.net(crate::net::Event::Call(ring("V1", true))).await;
    // Ringing: the panel (three buttons), not the video view.
    assert!(crate::ui::call::panel(&h.app).is_some());
    assert!(crate::ui::call::video_view(&h.app).is_none());
    call(&mut h, CallUi::AcceptVideo).await;
    assert!(h.fake.log().contains(&Sent::AcceptVideoCall("V1".into())));
    h.net(crate::net::Event::Call(CallSignal::Connected {
        call_id: "V1".into(),
    }))
    .await;
    assert!(crate::ui::call::video_view(&h.app).is_some());
    // Share the screen and stop: the marker goes both ways.
    call(&mut h, CallUi::ToggleShare).await;
    call(&mut h, CallUi::ToggleShare).await;
    let log = h.fake.log();
    assert!(log.contains(&Sent::ScreenShare {
        call_id: "V1".into(),
        on: true
    }));
    assert!(log.contains(&Sent::ScreenShare {
        call_id: "V1".into(),
        on: false
    }));
    // Back to voice: the library is told, the view goes, the panel returns.
    call(&mut h, CallUi::SwitchToVoice).await;
    assert!(h.fake.log().contains(&Sent::StopVideo("V1".into())));
    assert!(crate::ui::call::video_view(&h.app).is_none());
    assert!(crate::ui::call::panel(&h.app).is_some());
}

#[tokio::test]
async fn voice_calls_switch_to_video_both_ways() {
    let mut h = Harness::new().await;
    h.net(crate::net::Event::Call(ring("U1", false))).await;
    call(&mut h, CallUi::Accept).await;
    h.net(crate::net::Event::Call(CallSignal::Connected {
        call_id: "U1".into(),
    }))
    .await;
    // We ask.
    call(&mut h, CallUi::SwitchToVideo).await;
    assert!(h.fake.log().contains(&Sent::StartVideo("U1".into())));
    // The peer refuses: back to voice with a word.
    h.net(crate::net::Event::Call(CallSignal::PeerVideo {
        call_id: "U1".into(),
        change: crate::net::PeerVideo::UpgradeRefused,
    }))
    .await;
    assert!(!h.app.calls.current.as_ref().unwrap().is_video());
    assert!(h.app.toast.is_some());
    // The peer asks; we accept.
    h.net(crate::net::Event::Call(CallSignal::PeerVideo {
        call_id: "U1".into(),
        change: crate::net::PeerVideo::UpgradeRequested,
    }))
    .await;
    assert!(h.app.calls.current.as_ref().unwrap().peer_asks_video);
    let _ = crate::ui::view(&h.app);
    call(&mut h, CallUi::AcceptUpgrade).await;
    assert!(h.fake.log().contains(&Sent::AcceptVideo("U1".into())));
    assert!(h.app.calls.current.as_ref().unwrap().is_video());
    // A keyframe request reaches nothing (no helper in tests) without harm.
    h.net(crate::net::Event::Call(CallSignal::VideoFeedback {
        call_id: "U1".into(),
        keyframe: true,
        loss: Some(200),
        dropped: 0,
    }))
    .await;
    call(&mut h, CallUi::HangUp).await;
    assert!(h.app.calls.current.is_none());
}

#[tokio::test]
async fn failed_call_start_toasts_and_clears() {
    let mut h = Harness::with(FakeOptions {
        auto_receipts: false,
        fail_sends: true,
        ..FakeOptions::default()
    })
    .await;
    call(
        &mut h,
        CallUi::Start {
            chat: MARCOS.into(),
            video: false,
        },
    )
    .await;
    assert!(h.app.calls.current.is_none());
    assert!(
        h.app
            .toast
            .as_deref()
            .unwrap()
            .starts_with("Couldn't start the call")
    );
}
