//! `ferrochat-player --call`: the video side of one call.
//!
//! * stdin (main thread): [`Cmd`]s from the app. Peer access units go to
//!   the decoder through a bounded queue (oldest dropped); everything else
//!   updates the encoder's control block. End of stdin = the app is gone:
//!   exit at once.
//! * encoder thread: a fixed 20 Hz clock ([`VIDEO_FPS`]; the library stamps
//!   every access unit with the same RTP step, so exactly one unit per
//!   tick goes out). Each tick takes the newest picture of the source
//!   (camera, screen, black or a test pattern), scales it to the ladder
//!   rung, encodes it (OpenH264, Constrained Baseline, keyframes per
//!   [`Keyframes`]) and sends a small mirrored self view.
//! * decoder thread: peer units → OpenH264 → RGBA (rotated by the peer's
//!   orientation, at most 1280x720).
//! * writer thread: stdout, notices first, then access units, then the
//!   newest pictures (older ones are overwritten, never queued).

use std::collections::VecDeque;
use std::io::{self, BufWriter, Write};
use std::os::fd::AsFd;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ferrochat::call::video::{Keyframes, START_LEVEL, target};
use ferrochat::media::call_proto::{Cmd, Msg, Notice, SourceKind, test_pattern};
use ferrochat::net::call::VIDEO_FPS;
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, QpRange,
    RateControlMode, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};

use super::capture::{self, Live};
use super::frame::{I420, fit_even};
use super::yuv::{self, Matrix, Planes, Rotation};

/// Peer access units waiting for the decoder.
const DECODE_QUEUE: usize = 8;
/// Encoded units waiting for stdout (more means the app is not reading).
const AU_QUEUE: usize = 8;
/// Largest decoded peer picture sent to the app.
const REMOTE_MAX: (usize, usize) = (1280, 720);
/// Largest self-view picture.
const LOCAL_MAX: (usize, usize) = (320, 240);
/// Size of the black frames sent while the camera is off.
const BLACK: (usize, usize) = (320, 180);

/// stdout, shared by the threads.
#[derive(Default)]
struct Out {
    state: Mutex<OutState>,
    cv: Condvar,
}

#[derive(Default)]
struct OutState {
    msgs: VecDeque<Msg>,
    aus: VecDeque<(bool, Vec<u8>)>,
    local: Option<(u16, u16, Vec<u8>)>,
    remote: Option<(u16, u16, Vec<u8>)>,
    /// Units dropped because stdout was full: the next must be a keyframe.
    overflow: bool,
}

impl Out {
    fn with(&self, f: impl FnOnce(&mut OutState)) {
        if let Ok(mut s) = self.state.lock() {
            f(&mut s);
        }
        self.cv.notify_one();
    }

    fn notice(&self, n: Notice, detail: impl Into<String>) {
        let detail = detail.into();
        self.with(|s| s.msgs.push_back(Msg::Notice(n, detail)));
    }

    fn msg(&self, m: Msg) {
        self.with(|s| s.msgs.push_back(m));
    }

    /// Writes until stdout breaks (the app is gone), then exits.
    fn run(&self) -> ! {
        let file = match io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .map(std::fs::File::from)
        {
            Ok(f) => f,
            Err(_) => std::process::exit(2),
        };
        let mut w = BufWriter::with_capacity(1 << 20, file);
        loop {
            let (msgs, aus, local, remote) = {
                let Ok(mut s) = self.state.lock() else {
                    std::process::exit(0);
                };
                while s.msgs.is_empty()
                    && s.aus.is_empty()
                    && s.local.is_none()
                    && s.remote.is_none()
                {
                    s = match self.cv.wait(s) {
                        Ok(s) => s,
                        Err(_) => std::process::exit(0),
                    };
                }
                (
                    std::mem::take(&mut s.msgs),
                    std::mem::take(&mut s.aus),
                    s.local.take(),
                    s.remote.take(),
                )
            };
            let mut res = Ok(());
            for m in msgs {
                res = res.and_then(|()| m.write(&mut w));
            }
            for (keyframe, data) in aus {
                res = res.and_then(|()| Msg::Au { keyframe, data }.write(&mut w));
            }
            if let Some((width, height, rgba)) = local {
                res = res.and_then(|()| {
                    ferrochat::media::call_proto::write_picture(&mut w, b'L', width, height, &rgba)
                });
            }
            if let Some((width, height, rgba)) = remote {
                res = res.and_then(|()| {
                    ferrochat::media::call_proto::write_picture(&mut w, b'R', width, height, &rgba)
                });
            }
            if res.and_then(|()| w.flush()).is_err() {
                std::process::exit(0);
            }
        }
    }
}

/// What the app asked the encoder for.
#[derive(Default)]
struct Control {
    /// A new source to open.
    source: Option<(SourceKind, String)>,
    /// Ladder rung.
    level: Option<u8>,
    /// Keyframe wanted.
    keyframe: bool,
}

/// Entry point of `--call`.
pub fn run() -> ! {
    let out = Arc::new(Out::default());
    let control = Arc::new(Mutex::new(Control {
        level: Some(START_LEVEL),
        ..Control::default()
    }));
    let (dec_tx, dec_rx) = sync_channel::<(bool, u8, Vec<u8>)>(DECODE_QUEUE);

    // stdin.
    {
        let control = control.clone();
        std::thread::spawn(move || read_commands(control, dec_tx));
    }
    // Decoder.
    {
        let out = out.clone();
        std::thread::spawn(move || decode_loop(dec_rx, out));
    }
    // Encoder.
    {
        let out = out.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                encode_loop(control, out.clone())
            }));
            if res.is_err() {
                out.notice(Notice::EncoderFailed, "the encoder stopped");
            }
        });
    }
    out.run()
}

fn read_commands(control: Arc<Mutex<Control>>, dec: SyncSender<(bool, u8, Vec<u8>)>) {
    let stdin = io::stdin();
    let mut r = io::BufReader::with_capacity(1 << 16, stdin.lock());
    loop {
        match Cmd::read(&mut r) {
            Ok(Some(Cmd::PeerAu {
                keyframe,
                orientation,
                data,
            })) => {
                // A full queue drops this unit; the decoder conceals the gap
                // until the next keyframe.
                if let Err(TrySendError::Disconnected(_)) =
                    dec.try_send((keyframe, orientation, data))
                {
                    std::process::exit(0);
                }
            }
            Ok(Some(Cmd::Source { kind, device })) => {
                if let Ok(mut c) = control.lock() {
                    c.source = Some((kind, device));
                }
            }
            Ok(Some(Cmd::Quality(l))) => {
                if let Ok(mut c) = control.lock() {
                    c.level = Some(l);
                }
            }
            Ok(Some(Cmd::Keyframe)) => {
                if let Ok(mut c) = control.lock() {
                    c.keyframe = true;
                }
            }
            // Quit, end of stdin or garbage: the app is gone or broken.
            Ok(Some(Cmd::Quit)) | Ok(None) | Err(_) => std::process::exit(0),
        }
    }
}

/// Where pictures come from right now.
enum Feed {
    Black,
    Pattern { screen: bool, frame: u32 },
    Live { live: Live, screen: bool },
}

impl Feed {
    fn is_screen(&self) -> bool {
        matches!(
            self,
            Feed::Pattern { screen: true, .. } | Feed::Live { screen: true, .. }
        )
    }

    fn mirrored(&self) -> bool {
        matches!(
            self,
            Feed::Pattern { screen: false, .. } | Feed::Live { screen: false, .. }
        )
    }
}

/// A screen or camera being opened in the background (the portal dialog
/// can stay up for a while): the old feed keeps going meanwhile.
type Opening = std::sync::mpsc::Receiver<Result<Live, String>>;

fn open_async(kind: SourceKind, device: String) -> Opening {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(|| match kind {
            SourceKind::Screen => capture::open_screen(),
            _ => capture::open_camera(&device),
        })
        .unwrap_or_else(|_| Err("the capture could not start".into()));
        let _ = tx.send(r);
    });
    rx
}

fn new_encoder(level: u8, screen: bool) -> Result<Encoder, String> {
    let t = target(level, screen);
    let config = EncoderConfig::new()
        .profile(Profile::Baseline)
        .usage_type(if screen {
            UsageType::ScreenContentRealTime
        } else {
            UsageType::CameraVideoRealTime
        })
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(t.bitrate))
        .max_frame_rate(FrameRate::from_hz(VIDEO_FPS as f32))
        // One unit per tick, always: a skipped frame would shift the RTP clock.
        .skip_frames(false)
        .complexity(Complexity::Low)
        // The full QP range: without frame skipping, OpenH264 meets the
        // target bitrate only when it may raise QP that far.
        .qp(QpRange::new(10, 51))
        // Keyframes come from `Keyframes`, not from a fixed period.
        .intra_frame_period(IntraFramePeriod::from_num_frames(0));
    Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .map_err(|e| format!("the H.264 encoder could not start: {e}"))
}

/// Marks the SPS as Constrained Baseline (constraint_set0..2, like
/// WhatsApp's `avc1.42E01F`) and at least level 3.1. OpenH264's Baseline
/// uses no FMO / ASO / redundant slices, so the stream already conforms;
/// only the flags say so.
pub fn mark_constrained_baseline(au: &mut [u8]) {
    let mut i = 0;
    while i + 6 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let nal = i + 3;
            if au[nal] & 0x1f == 7 && au[nal + 1] == 66 {
                au[nal + 2] |= 0xE0;
                au[nal + 3] = au[nal + 3].max(31);
            }
            i = nal;
        } else {
            i += 1;
        }
    }
}

fn now_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

fn encode_loop(control: Arc<Mutex<Control>>, out: Arc<Out>) {
    let start = Instant::now();
    let tick = Duration::from_millis(u64::from(1000 / VIDEO_FPS));
    let mut feed = Feed::Black;
    let mut opening: Option<(SourceKind, Opening)> = None;
    let mut level = START_LEVEL;
    let mut encoder: Option<(Encoder, usize, usize, u8, bool)> = None;
    let mut keyframes = Keyframes::default();
    let mut last: Option<Arc<I420>> = None;
    let mut next = Instant::now();
    let mut listed = false;
    loop {
        // Control.
        let (src, lvl, kf) = match control.lock() {
            Ok(mut c) => (
                c.source.take(),
                c.level.take(),
                std::mem::take(&mut c.keyframe),
            ),
            Err(_) => return,
        };
        if kf {
            keyframes.request();
        }
        if let Some(l) = lvl {
            level = l;
        }
        if let Some((kind, device)) = src {
            match kind {
                SourceKind::Black => {
                    feed = Feed::Black;
                    opening = None;
                }
                SourceKind::Pattern | SourceKind::ScreenPattern => {
                    let screen = kind == SourceKind::ScreenPattern;
                    feed = Feed::Pattern { screen, frame: 0 };
                    opening = None;
                    if screen {
                        out.notice(Notice::ScreenStarted, "");
                    } else {
                        out.notice(Notice::CameraStarted, "");
                    }
                }
                SourceKind::Camera | SourceKind::Screen => {
                    if kind == SourceKind::Camera && !listed {
                        // Cameras for the picker, only once a real camera is
                        // wanted (`--mock` and tests never probe devices).
                        listed = true;
                        let out = out.clone();
                        std::thread::spawn(move || out.msg(Msg::Cameras(capture::list_cameras())));
                    }
                    opening = Some((kind, open_async(kind, device)));
                }
            }
            last = None;
            keyframes.request();
        }
        if let Some((kind, rx)) = &opening {
            match rx.try_recv() {
                Ok(Ok(live)) => {
                    let screen = *kind == SourceKind::Screen;
                    out.notice(
                        if screen {
                            Notice::ScreenStarted
                        } else {
                            Notice::CameraStarted
                        },
                        "",
                    );
                    feed = Feed::Live { live, screen };
                    last = None;
                    keyframes.request();
                    opening = None;
                }
                Ok(Err(e)) => {
                    if *kind == SourceKind::Screen {
                        out.notice(Notice::ScreenEnded, e);
                    } else {
                        out.notice(Notice::CameraFailed, e);
                        feed = Feed::Black;
                    }
                    opening = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => opening = None,
            }
        }

        // A capture that ended (unplugged camera, compositor stopped the
        // share) falls back to black; the app decides what comes next.
        if let Feed::Live { live, screen } = &feed
            && let Some(why) = live.ended()
        {
            let was_screen = *screen;
            feed = Feed::Black;
            if was_screen {
                out.notice(Notice::ScreenEnded, why);
            } else {
                out.notice(Notice::CameraFailed, why);
            }
        }

        // Picture.
        let screen = feed.is_screen();
        let box_ = target(level, screen);
        let picture: Arc<I420> = match &mut feed {
            Feed::Black => Arc::new(I420::black(BLACK.0, BLACK.1)),
            Feed::Pattern { screen, frame } => {
                *frame = frame.wrapping_add(1);
                let (w, h) = (box_.width, box_.height);
                let px = test_pattern(w, h, *frame, *screen);
                Arc::new(
                    I420::from_rgba(&px, w as usize, h as usize)
                        .unwrap_or_else(|| I420::black(w as usize, h as usize)),
                )
            }
            Feed::Live { live, .. } => {
                if let Some(f) = live.latest() {
                    last = Some(f.clone());
                    f
                } else {
                    // Nothing new: repeat the last picture (a tiny P-frame).
                    last.clone()
                        .unwrap_or_else(|| Arc::new(I420::black(BLACK.0, BLACK.1)))
                }
            }
        };
        let (w, h) = fit_even(
            picture.w,
            picture.h,
            box_.width as usize,
            box_.height as usize,
        );
        let scaled = if (w, h) == (picture.w, picture.h) {
            picture
        } else {
            Arc::new(picture.scaled(w, h))
        };

        // Encoder (re)built for a new size, rung or content kind.
        let stale = encoder
            .as_ref()
            .is_none_or(|(_, ew, eh, el, es)| (*ew, *eh, *el, *es) != (w, h, level, screen));
        if stale {
            match new_encoder(level, screen) {
                Ok(e) => encoder = Some((e, w, h, level, screen)),
                Err(e) => {
                    out.notice(Notice::EncoderFailed, e);
                    return;
                }
            }
            keyframes.reset();
        }
        let now = now_ms(start);
        if let Some((enc, ..)) = encoder.as_mut() {
            if keyframes.due(now) || out.state.lock().is_ok_and(|s| s.overflow) {
                enc.force_intra_frame();
                out.with(|s| s.overflow = false);
            }
            let yuv = YUVSlices::new(
                (&scaled.y, &scaled.u, &scaled.v),
                (scaled.w, scaled.h),
                (scaled.w, scaled.w / 2, scaled.w / 2),
            );
            match enc.encode(&yuv) {
                Ok(bs) => {
                    let mut au = bs.to_vec();
                    if !au.is_empty() {
                        mark_constrained_baseline(&mut au);
                        let key = ferrochat::net::call::has_idr(&au);
                        if key {
                            keyframes.sent(now);
                        }
                        out.with(|s| {
                            if s.aus.len() >= AU_QUEUE {
                                s.aus.clear();
                                s.overflow = true;
                            }
                            s.aus.push_back((key, au));
                        });
                    }
                }
                Err(e) => {
                    out.notice(Notice::EncoderFailed, format!("H.264 encoding failed: {e}"));
                    return;
                }
            }
        }

        // Self view.
        let mirrored = feed.mirrored();
        let (lw, lh) = fit_even(scaled.w, scaled.h, LOCAL_MAX.0, LOCAL_MAX.1);
        let small = scaled.scaled(lw, lh);
        let small = if mirrored { small.mirrored() } else { small };
        if let Some(rgba) = to_rgba(&small, Rotation::None, lw, lh) {
            out.with(|s| s.local = Some((lw as u16, lh as u16, rgba)));
        }

        // Fixed cadence; when a tick ran late, catch up without bursting.
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

fn to_rgba(f: &I420, rot: Rotation, out_w: usize, out_h: usize) -> Option<Vec<u8>> {
    yuv::to_rgba(
        &Planes {
            y: &f.y,
            u: &f.u,
            v: &f.v,
            strides: (f.w, f.w / 2, f.w / 2),
            width: f.w,
            height: f.h,
        },
        rot,
        out_w,
        out_h,
        Matrix::Bt601,
    )
}

/// The peer's orientation as the rotation to apply when showing it.
/// Needs checking against real phones (protocol §8.5): `<video
/// device_orientation>` counts 90° steps.
fn rotation(orientation: u8) -> Rotation {
    match orientation & 3 {
        1 => Rotation::Cw90,
        2 => Rotation::Cw180,
        3 => Rotation::Cw270,
        _ => Rotation::None,
    }
}

fn decode_loop(rx: std::sync::mpsc::Receiver<(bool, u8, Vec<u8>)>, out: Arc<Out>) {
    let new = || {
        Decoder::with_api_config(
            openh264::OpenH264API::from_source(),
            DecoderConfig::new().flush_after_decode(Flush::NoFlush),
        )
    };
    let Ok(mut decoder) = new() else {
        out.notice(Notice::EncoderFailed, "the H.264 decoder could not start");
        return;
    };
    let mut synced = false;
    let mut errors = 0u32;
    while let Ok((keyframe, orientation, data)) = rx.recv() {
        // Nothing decodes before the first keyframe.
        if !synced && !keyframe {
            continue;
        }
        synced = true;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match decoder.decode(&data) {
                Ok(Some(pic)) => {
                    let (w, h) = pic.dimensions();
                    let (ys, us, vs) = pic.strides();
                    let rot = rotation(orientation);
                    let (dw, dh) = rot.display(w, h);
                    let (ow, oh) = yuv::fit(dw, dh, REMOTE_MAX.0, REMOTE_MAX.1);
                    let rgba = yuv::to_rgba(
                        &Planes {
                            y: pic.y(),
                            u: pic.u(),
                            v: pic.v(),
                            strides: (ys, us, vs),
                            width: w,
                            height: h,
                        },
                        rot,
                        ow,
                        oh,
                        Matrix::for_height(h),
                    );
                    Ok(rgba.map(|px| (ow, oh, px)))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }));
        match res {
            Ok(Ok(Some((w, h, px)))) => {
                errors = 0;
                out.with(|s| s.remote = Some((w as u16, h as u16, px)));
            }
            Ok(Ok(None)) => errors = 0,
            Ok(Err(_)) | Err(_) => {
                errors += 1;
                if errors > 30 {
                    // Start over at the next keyframe with a fresh decoder.
                    if let Ok(d) = new() {
                        decoder = d;
                    }
                    synced = false;
                    errors = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sps_is_flagged_constrained_baseline() {
        let mut au = vec![0, 0, 0, 1, 0x67, 66, 0xC0, 30, 0xAA, 0, 0, 1, 0x68, 0xCE];
        mark_constrained_baseline(&mut au);
        assert_eq!(&au[4..8], &[0x67, 66, 0xE0, 31]);
        // Higher levels and other profiles are left alone.
        let mut au = vec![0, 0, 1, 0x67, 66, 0, 40, 1, 2, 3, 4];
        mark_constrained_baseline(&mut au);
        assert_eq!(au[6], 40);
        let mut main = vec![0, 0, 1, 0x67, 77, 0, 30, 1, 2, 3, 4];
        mark_constrained_baseline(&mut main);
        assert_eq!(main[5], 0);
    }

    #[test]
    fn bitrate_is_held_without_skipping_frames() {
        // Busy camera-like content (moving bars + grain) at the bottom rung.
        let t = target(0, false);
        let mut enc = new_encoder(0, false).unwrap();
        let (w, h) = (t.width as usize, t.height as usize);
        let mut seed = 1u32;
        let mut total = 0usize;
        for i in 0..40 {
            let mut px = test_pattern(t.width, t.height, i * 5, false);
            for p in px.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *p = p.saturating_add((seed >> 28) as u8 * 3);
            }
            let f = I420::from_rgba(&px, w, h).unwrap();
            let yuv = YUVSlices::new((&f.y, &f.u, &f.v), (w, h), (w, w / 2, w / 2));
            let n = enc.encode(&yuv).unwrap().to_vec().len();
            assert!(n > 0, "one access unit per frame, never a skip");
            total += n;
        }
        let bps = total * 8 * VIDEO_FPS as usize / 40;
        assert!(
            bps < t.bitrate as usize * 3 / 2,
            "{bps} bps for {}",
            t.bitrate
        );
    }

    #[test]
    fn orientation_maps_to_quarter_turns() {
        assert_eq!(rotation(0), Rotation::None);
        assert_eq!(rotation(1), Rotation::Cw90);
        assert_eq!(rotation(6), Rotation::Cw180);
    }

    #[test]
    fn encoder_output_is_annex_b_with_an_idr_first() {
        let mut enc = new_encoder(START_LEVEL, false).unwrap();
        let px = test_pattern(640, 360, 1, false);
        let f = I420::from_rgba(&px, 640, 360).unwrap();
        let yuv = YUVSlices::new((&f.y, &f.u, &f.v), (640, 360), (640, 320, 320));
        let mut au = enc.encode(&yuv).unwrap().to_vec();
        mark_constrained_baseline(&mut au);
        assert!(au.starts_with(&[0, 0, 0, 1]));
        assert!(ferrochat::net::call::has_idr(&au));
        // SPS with the constrained flags.
        let sps = au.windows(3).position(|w| w == [0x67, 66, 0xE0]);
        assert!(sps.is_some(), "{:02x?}", &au[..12]);
        let next = enc.encode(&yuv).unwrap().to_vec();
        assert!(!next.is_empty() && !ferrochat::net::call::has_idr(&next));
    }
}
