//! The video helper of a call, on the app side: spawns `ferrochat-player
//! --call` (capture, H.264 encode / decode; no codec in this process),
//! moves encoded access units between it and the library, and keeps the
//! newest self-view and peer pictures for the UI.
//!
//! Everything is bounded so a slow side never piles up memory or blocks
//! the UI or the audio path:
//! * our access units go to the library through a 4-slot channel; when it
//!   is full the unit is dropped and the helper makes the next one a
//!   keyframe (the engine waits for one after a gap anyway);
//! * peer access units queue at most [`PEER_QUEUE`] deep for the helper,
//!   oldest dropped first;
//! * pictures are "newest wins" slots (one per side), so the UI only ever
//!   sees the latest one and is woken once per new picture.
//!
//! The helper runs only while the call has video. Dropping [`VideoHelper`]
//! kills it at once (nothing in it needs a clean exit: the portal session
//! and the PipeWire stream die with its connections), so hang-up and quit
//! stay fast.

use std::collections::VecDeque;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

use crate::media::call_proto::{CALL_FLAG, Camera, Cmd, Msg, Notice, SourceKind};
use crate::net::{CallVideo, PeerFrame};

/// Peer access units waiting to be written to the helper.
pub const PEER_QUEUE: usize = 8;
/// Notices kept until the UI reads them.
const MAX_NOTICES: usize = 16;

/// A picture: width, height, RGBA.
pub type Picture = (u32, u32, Vec<u8>);

/// What the helper produced since the UI last looked.
#[derive(Debug, Clone, Default)]
pub struct Inbox {
    /// Newest self-view picture.
    pub local: Option<Picture>,
    /// Newest peer picture.
    pub remote: Option<Picture>,
    /// Status reports, oldest first.
    pub notices: Vec<(Notice, String)>,
    /// Cameras the helper found.
    pub cameras: Option<Vec<Camera>>,
    /// The helper exited.
    pub ended: bool,
}

impl Inbox {
    /// Nothing new.
    pub fn is_empty(&self) -> bool {
        self.local.is_none()
            && self.remote.is_none()
            && self.notices.is_empty()
            && self.cameras.is_none()
            && !self.ended
    }
}

/// The inbox and its wake-up, shared with the UI subscription.
#[derive(Debug, Default)]
pub struct Shared {
    inbox: Mutex<Inbox>,
    notify: tokio::sync::Notify,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut Inbox)) {
        if let Ok(mut g) = self.inbox.lock() {
            f(&mut g);
        }
        self.notify.notify_one();
    }

    /// Waits for news and takes it.
    pub async fn next(&self) -> Inbox {
        loop {
            self.notify.notified().await;
            let inbox = self
                .inbox
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            if !inbox.is_empty() {
                return inbox;
            }
        }
    }
}

/// Commands for the helper's stdin: control first, peer units after.
#[derive(Default)]
struct Outbox {
    state: Mutex<OutState>,
    cv: Condvar,
}

#[derive(Default)]
struct OutState {
    control: VecDeque<Cmd>,
    units: VecDeque<Cmd>,
    closed: bool,
}

impl Outbox {
    fn push(&self, cmd: Cmd) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        if s.closed {
            return;
        }
        if matches!(cmd, Cmd::PeerAu { .. }) {
            if s.units.len() >= PEER_QUEUE {
                s.units.pop_front();
            }
            s.units.push_back(cmd);
        } else if s.control.len() < 64 {
            s.control.push_back(cmd);
        }
        self.cv.notify_one();
    }

    fn close(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.closed = true;
        }
        self.cv.notify_all();
    }

    /// Next command, `None` once closed.
    fn pop(&self) -> Option<Cmd> {
        let mut s = self.state.lock().ok()?;
        loop {
            if s.closed {
                return None;
            }
            if let Some(c) = s.control.pop_front().or_else(|| s.units.pop_front()) {
                return Some(c);
            }
            s = self.cv.wait(s).ok()?;
        }
    }
}

/// A running video helper.
pub struct VideoHelper {
    child: Option<Child>,
    out: Arc<Outbox>,
    peer_rx: async_channel::Receiver<PeerFrame>,
    /// Pictures and notices for the UI.
    pub shared: Arc<Shared>,
}

impl std::fmt::Debug for VideoHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoHelper")
    }
}

impl VideoHelper {
    /// Starts `helper --call` feeding the encoder from `source` (`device`:
    /// camera id, empty = default). Returns the helper and the video ends
    /// for the client.
    pub fn spawn(
        helper: &Path,
        source: SourceKind,
        device: &str,
    ) -> Result<(Self, CallVideo), String> {
        let mut child = Command::new(helper)
            .arg(CALL_FLAG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start the video helper: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("no pipes to the video helper".into());
        };
        let (video, au_tx, peer_rx) = CallVideo::channels();
        let out = Arc::new(Outbox::default());
        let shared = Arc::new(Shared::default());
        out.push(Cmd::Source {
            kind: source,
            device: device.to_string(),
        });

        // stderr: drained (a full pipe would stall the helper), last lines logged.
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in BufReader::new(stderr.take(1 << 20)).lines() {
                let Ok(line) = line else { break };
                tracing::debug!(target: "ferrochat::call_video", "{}", line.chars().take(300).collect::<String>());
            }
        });

        // stdin writer.
        {
            let out = out.clone();
            std::thread::spawn(move || {
                let mut w = BufWriter::new(stdin);
                while let Some(cmd) = out.pop() {
                    if cmd.write(&mut w).and_then(|()| w.flush()).is_err() {
                        break;
                    }
                }
                let _ = Cmd::Quit.write(&mut w).and_then(|()| w.flush());
            });
        }

        // Peer units: library -> helper.
        {
            let out = out.clone();
            let peer_rx = peer_rx.clone();
            std::thread::spawn(move || {
                while let Ok(f) = peer_rx.recv_blocking() {
                    out.push(Cmd::PeerAu {
                        keyframe: f.keyframe,
                        orientation: f.orientation,
                        data: f.data,
                    });
                }
            });
        }

        // stdout reader.
        {
            let out = out.clone();
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::with_capacity(1 << 16, stdout);
                loop {
                    match Msg::read(&mut r) {
                        Ok(Some(Msg::Au { data, .. })) => {
                            if let Err(async_channel::TrySendError::Full(_)) = au_tx.try_send(data)
                            {
                                // The engine waits for a keyframe after a gap.
                                out.push(Cmd::Keyframe);
                            }
                        }
                        Ok(Some(Msg::Local {
                            width,
                            height,
                            rgba,
                        })) => shared.update(|i| {
                            i.local = Some((u32::from(width), u32::from(height), rgba));
                        }),
                        Ok(Some(Msg::Remote {
                            width,
                            height,
                            rgba,
                        })) => shared.update(|i| {
                            i.remote = Some((u32::from(width), u32::from(height), rgba));
                        }),
                        Ok(Some(Msg::Notice(n, text))) => shared.update(|i| {
                            if i.notices.len() < MAX_NOTICES {
                                i.notices.push((n, text));
                            }
                        }),
                        Ok(Some(Msg::Cameras(list))) => shared.update(|i| i.cameras = Some(list)),
                        Ok(None) | Err(_) => break,
                    }
                }
                shared.update(|i| i.ended = true);
            });
        }

        Ok((
            Self {
                child: Some(child),
                out,
                peer_rx,
                shared,
            },
            video,
        ))
    }

    /// Sends a command (never blocks).
    pub fn send(&self, cmd: Cmd) {
        self.out.push(cmd);
    }
}

impl Drop for VideoHelper {
    fn drop(&mut self) {
        self.out.close();
        self.peer_rx.close();
        if let Some(mut child) = self.child.take() {
            // Nothing in the helper needs a clean exit; reaping happens off
            // the UI thread.
            let _ = child.kill();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbox_puts_control_first_and_drops_the_oldest_units() {
        let o = Outbox::default();
        for i in 0..(PEER_QUEUE + 3) {
            o.push(Cmd::PeerAu {
                keyframe: false,
                orientation: 0,
                data: vec![i as u8],
            });
        }
        o.push(Cmd::Keyframe);
        assert_eq!(o.pop(), Some(Cmd::Keyframe));
        let Some(Cmd::PeerAu { data, .. }) = o.pop() else {
            panic!();
        };
        assert_eq!(data, vec![3], "the three oldest were dropped");
        for _ in 1..PEER_QUEUE {
            assert!(o.pop().is_some());
        }
        o.close();
        assert_eq!(o.pop(), None);
        o.push(Cmd::Keyframe);
        assert_eq!(o.pop(), None);
    }

    #[tokio::test]
    async fn inbox_keeps_only_the_newest_picture() {
        let s = Shared::default();
        s.update(|i| i.remote = Some((1, 1, vec![1; 4])));
        s.update(|i| i.remote = Some((1, 1, vec![2; 4])));
        let got = s.next().await;
        assert_eq!(got.remote.unwrap().2, vec![2; 4]);
        assert!(got.local.is_none());
    }

    #[test]
    fn a_missing_helper_is_an_error_not_a_panic() {
        let r = VideoHelper::spawn(
            Path::new("/nonexistent/ferrochat-player"),
            SourceKind::Pattern,
            "",
        );
        assert!(r.is_err());
    }
}
