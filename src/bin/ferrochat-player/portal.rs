//! xdg-desktop-portal Camera and ScreenCast (through `ashpd`, already in
//! the app for file dialogs), feeding PipeWire streams (`pw.rs`).
//!
//! The portal calls are D-Bus requests run to completion on this thread
//! (`futures::executor::block_on`; zbus drives its own connection). The
//! screen-cast session stays open as long as the capture and is closed
//! when it stops; the helper exiting closes it too (the portal ends the
//! sessions of a client that leaves the bus).

use std::os::fd::OwnedFd;

use ashpd::desktop::PersistMode;
use ashpd::desktop::camera::Camera as CameraPortal;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ferrochat::media::call_proto::Camera;

use super::capture::Live;
use super::pw;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    futures::executor::block_on(f)
}

/// A PipeWire remote with the cameras the portal lets us see, `None` when
/// there is no portal, no camera, or access was refused.
fn camera_remote() -> Result<OwnedFd, String> {
    if !pw::available() {
        return Err("PipeWire is not installed".into());
    }
    block_on(async {
        let portal = CameraPortal::new()
            .await
            .map_err(|e| format!("no camera portal ({e})"))?;
        if !portal.is_present().await.unwrap_or(false) {
            return Err("the camera portal has no camera".to_string());
        }
        portal
            .request_access()
            .await
            .and_then(|r| r.response())
            .map_err(|e| format!("camera access was not granted ({e})"))?;
        portal
            .open_pipe_wire_remote()
            .await
            .map_err(|e| format!("the camera portal failed ({e})"))
    })
}

/// Cameras the portal offers (`pw:<node>`), empty without a portal.
pub fn cameras() -> Vec<Camera> {
    let Ok(fd) = camera_remote() else {
        return Vec::new();
    };
    pw::list_nodes(Some(fd))
        .unwrap_or_default()
        .into_iter()
        .map(|(id, name)| Camera {
            id: format!("pw:{id}"),
            name,
        })
        .collect()
}

/// Opens a portal camera (`None`: the session manager's default camera).
pub fn open_camera(node: Option<u32>) -> Result<Live, String> {
    let fd = camera_remote()?;
    pw::capture(Some(fd), node, true, None)
}

/// Shows the desktop's screen / window picker and captures the choice.
pub fn open_screen() -> Result<Live, String> {
    if !pw::available() {
        return Err("PipeWire is not installed".into());
    }
    let started = block_on(async {
        let proxy = Screencast::new()
            .await
            .map_err(|e| format!("screen sharing is not available ({e})"))?;
        let cursor = match proxy.available_cursor_modes().await {
            Ok(m) if m.contains(CursorMode::Embedded) => CursorMode::Embedded,
            _ => CursorMode::Hidden,
        };
        let session = proxy
            .create_session()
            .await
            .map_err(|e| format!("screen sharing failed ({e})"))?;
        proxy
            .select_sources(
                &session,
                cursor,
                SourceType::Monitor | SourceType::Window,
                false,
                None,
                PersistMode::DoNot,
            )
            .await
            .and_then(|r| r.response())
            .map_err(|e| cancelled(&e))?;
        let streams = proxy
            .start(&session, None)
            .await
            .and_then(|r| r.response())
            .map_err(|e| cancelled(&e))?;
        let node = streams
            .streams()
            .first()
            .map(|s| s.pipe_wire_node_id())
            .ok_or_else(|| "nothing was chosen".to_string())?;
        let fd = proxy
            .open_pipe_wire_remote(&session)
            .await
            .map_err(|e| format!("screen sharing failed ({e})"))?;
        Ok::<_, String>((fd, node, session))
    })?;
    let (fd, node, session) = started;
    let close: Box<dyn FnOnce() + Send> = Box::new(move || {
        let _ = block_on(session.close());
    });
    pw::capture(Some(fd), Some(node), false, Some(close))
}

/// The user closing the picker is not an error worth a message.
fn cancelled(e: &ashpd::Error) -> String {
    match e {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => String::new(),
        _ => format!("screen sharing failed ({e})"),
    }
}
