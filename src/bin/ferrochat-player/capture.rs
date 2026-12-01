//! Camera and screen capture for `--call`.
//!
//! * Cameras: the xdg-desktop-portal Camera portal + PipeWire when the
//!   portal has cameras (sandboxes, libcamera-only laptops), else V4L2
//!   directly (`/dev/video*`). Camera ids are `pw:<node id>` and
//!   `v4l2:<path>`; an empty id means "the default".
//! * Screen: the ScreenCast portal (monitor or window picked in the
//!   desktop's own dialog, cursor embedded) + PipeWire.
//!
//! PipeWire is loaded at run time (`dlopen`, see `pw.rs`): the helper links
//! no PipeWire library and still starts (and plays videos) on systems
//! without one. A capture runs on its own thread and leaves its newest
//! picture in a [`Slot`]; dropping the [`Live`] stops it and closes the
//! device.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrochat::media::call_proto::Camera;

use super::frame::I420;
use super::{portal, pw, v4l2};

/// Where a capture thread leaves its pictures.
#[derive(Default)]
pub struct Slot {
    frame: Mutex<Option<Arc<I420>>>,
    ended: Mutex<Option<String>>,
    stop: AtomicBool,
}

impl Slot {
    /// A new picture (replaces one not yet taken).
    pub fn put(&self, f: I420) {
        if let Ok(mut g) = self.frame.lock() {
            *g = Some(Arc::new(f));
        }
    }

    /// The capture is over (device gone, compositor stopped it, error).
    pub fn end(&self, why: impl Into<String>) {
        if let Ok(mut g) = self.ended.lock()
            && g.is_none()
        {
            *g = Some(why.into());
        }
    }

    /// Should the capture thread stop?
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// A running capture. Dropping it stops the capture thread.
pub struct Live {
    slot: Arc<Slot>,
}

impl Live {
    /// Starts `run` on its own thread with a fresh slot.
    pub fn spawn(run: impl FnOnce(Arc<Slot>) + Send + 'static) -> Self {
        let slot = Arc::new(Slot::default());
        let s = slot.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(s.clone())));
            if res.is_err() {
                s.end("the capture stopped unexpectedly");
            }
        });
        Self { slot }
    }

    /// The newest picture not taken yet.
    pub fn latest(&self) -> Option<Arc<I420>> {
        self.slot.frame.lock().ok().and_then(|mut g| g.take())
    }

    /// Why the capture ended, once it has.
    pub fn ended(&self) -> Option<String> {
        self.slot.ended.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.slot.stop.store(true, Ordering::Relaxed);
    }
}

/// Every camera: the portal's first, then V4L2 devices.
pub fn list_cameras() -> Vec<Camera> {
    let mut list = portal::cameras();
    list.extend(v4l2::list());
    list
}

/// Opens a camera by id ([`Camera::id`]; empty = the first that works).
pub fn open_camera(id: &str) -> Result<Live, String> {
    if let Some(node) = id.strip_prefix("pw:") {
        let node: u32 = node.parse().map_err(|_| "unknown camera".to_string())?;
        return portal::open_camera(Some(node));
    }
    if let Some(path) = id.strip_prefix("v4l2:") {
        return v4l2::open(path);
    }
    // Default: the portal (it knows libcamera cameras too), then V4L2.
    let portal_err = match portal::open_camera(None) {
        Ok(live) => return Ok(live),
        Err(e) => e,
    };
    match v4l2::list().first() {
        Some(c) => v4l2::open(c.id.trim_start_matches("v4l2:")),
        None if pw::available() => Err(portal_err),
        None => Err("no camera found".into()),
    }
}

/// Asks the desktop which screen or window to share and captures it.
pub fn open_screen() -> Result<Live, String> {
    portal::open_screen()
}
