//! The call video helper end to end, without a camera, portal or network:
//! `ferrochat-player --call` encodes the generated test pattern, the
//! access units go through the app side (`call::helper::VideoHelper`)
//! exactly as the library would read them, are fed back as the peer's
//! video, and the helper decodes them into pictures that still show the
//! pattern's colour bars.

use std::path::Path;
use std::time::Duration;

use ferrochat::call::helper::VideoHelper;
use ferrochat::media::call_proto::{BARS, Cmd, Notice, SourceKind};
use ferrochat::net::PeerFrame;

const HELPER: &str = env!("CARGO_BIN_EXE_ferrochat-player");

fn near(a: &[u8], b: &[u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) < 40)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pattern_is_encoded_looped_back_and_decoded() {
    let (helper, video) =
        VideoHelper::spawn(Path::new(HELPER), SourceKind::Pattern, "").expect("spawn helper");
    let shared = helper.shared.clone();

    // The library's side: read our access units, hand them back as the peer's.
    let source = video.source.clone();
    let sink = video.sink.clone();
    let pump = tokio::spawn(async move {
        let mut units = 0u32;
        let mut first_key = None;
        while let Ok(au) = source.recv().await {
            assert!(au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]));
            let keyframe = ferrochat::net::call::has_idr(&au);
            first_key.get_or_insert(keyframe);
            units += 1;
            let _ = sink
                .send(PeerFrame {
                    data: au,
                    keyframe,
                    orientation: 0,
                })
                .await;
            if units >= 60 {
                break;
            }
        }
        (units, first_key)
    });

    let mut local = None;
    let mut remote = None;
    let mut started = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    // The first pictures may still be the black frames from before the
    // pattern source started: wait for a picture of the start rung.
    let pattern =
        |r: &Option<(u32, u32, Vec<u8>)>| r.as_ref().is_some_and(|p| (p.0, p.1) == (640, 360));
    while (local.is_none() || !pattern(&remote) || !started)
        && tokio::time::Instant::now() < deadline
    {
        let Ok(inbox) = tokio::time::timeout(Duration::from_secs(10), shared.next()).await else {
            break;
        };
        assert!(!inbox.ended, "the helper exited");
        started |= inbox
            .notices
            .iter()
            .any(|(n, _)| *n == Notice::CameraStarted);
        local = inbox.local.or(local);
        if inbox.remote.is_some() && !pattern(&remote) {
            remote = inbox.remote;
        }
    }
    assert!(started, "the pattern source reports itself started");
    let (lw, lh, lpx) = local.expect("self view");
    assert!(lw <= 320 && lh <= 240 && lpx.len() == (lw * lh * 4) as usize);
    let (w, h, px) = remote.expect("decoded peer picture");
    assert_eq!((w, h), (640, 360), "start rung, 16:9");
    // Colour bars survive the round trip (sample the middle of bars 0..3).
    for (i, bar) in BARS.iter().enumerate().take(4) {
        let x = (w as usize * (2 * i + 1)) / (2 * BARS.len());
        let y = h as usize / 3;
        let o = (y * w as usize + x) * 4;
        assert!(
            near(&px[o..o + 3], bar),
            "bar {i}: {:?} vs {bar:?}",
            &px[o..o + 3]
        );
    }

    // A keyframe request and a rung change are accepted mid-stream.
    helper.send(Cmd::Keyframe);
    helper.send(Cmd::Quality(0));
    let (units, first_key) = pump.await.unwrap();
    assert_eq!(first_key, Some(true), "the stream starts with a keyframe");
    assert!(units >= 60);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut small = false;
    while !small && tokio::time::Instant::now() < deadline {
        let Ok(inbox) = tokio::time::timeout(Duration::from_secs(5), shared.next()).await else {
            break;
        };
        small |= inbox.local.is_some_and(|(w, _, _)| w <= 320);
    }
    assert!(small);
    drop(helper);
}

#[tokio::test]
async fn black_and_screen_pattern_sources_switch_live() {
    let (helper, video) =
        VideoHelper::spawn(Path::new(HELPER), SourceKind::Black, "").expect("spawn helper");
    let shared = helper.shared.clone();
    // Keep the library side reading so the encoder never stalls.
    let source = video.source.clone();
    tokio::spawn(async move { while source.recv().await.is_ok() {} });
    helper.send(Cmd::Source {
        kind: SourceKind::ScreenPattern,
        device: String::new(),
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut screen = false;
    let mut wide = false;
    while !(screen && wide) && tokio::time::Instant::now() < deadline {
        let Ok(inbox) = tokio::time::timeout(Duration::from_secs(5), shared.next()).await else {
            break;
        };
        screen |= inbox
            .notices
            .iter()
            .any(|(n, _)| *n == Notice::ScreenStarted);
        // Screens get the next rung up: 960x540, previewed at 320x180.
        wide |= screen && inbox.local.is_some_and(|(w, h, _)| (w, h) == (320, 180));
    }
    assert!(screen && wide);
    drop(video);
}

#[tokio::test]
async fn dropping_the_helper_ends_it_at_once() {
    let (helper, _video) =
        VideoHelper::spawn(Path::new(HELPER), SourceKind::Pattern, "").expect("spawn helper");
    let shared = helper.shared.clone();
    // Let it get going (encoder up, pictures flowing).
    let _ = tokio::time::timeout(Duration::from_secs(10), shared.next()).await;
    let t = std::time::Instant::now();
    drop(helper);
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "hang-up / quit must not wait for the helper"
    );
    // The process is gone: its stdout closes within a second.
    let ended = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if shared.next().await.ended {
                break;
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "helper still running after drop");
}
