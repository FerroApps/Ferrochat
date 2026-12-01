//! Wire format between the app and the `ferrochat-player --call` helper,
//! which captures (camera / screen), encodes our video to H.264 and decodes
//! the peer's. Codecs stay in the helper (`ferrochat` links none); the app
//! only moves encoded access units between the helper and the library, and
//! turns the RGBA pictures the helper sends into image handles.
//!
//! Both directions use the same framing: a tag byte, a little-endian `u32`
//! payload length, then the payload. Lengths are checked before anything
//! is allocated ([`MAX_PAYLOAD`]).
//!
//! App → helper ([`Cmd`]):
//!
//! | tag | payload |
//! |---|---|
//! | `A` peer access unit | `u8` flags (1 = keyframe), `u8` orientation (0..=3), Annex-B bytes |
//! | `S` source | `u8` kind ([`SourceKind`]), UTF-8 camera id (empty = default) |
//! | `Q` quality | `u8` ladder rung ([`crate::call::video::LEVELS`]) |
//! | `K` keyframe | — |
//! | `X` quit | — |
//!
//! Helper → app ([`Msg`]):
//!
//! | tag | payload |
//! |---|---|
//! | `D` cameras | `u16` count, then per camera `u16`-prefixed id and name |
//! | `E` encoded access unit | `u8` flags (1 = keyframe), Annex-B bytes |
//! | `L` self view | `u16` width, `u16` height, RGBA |
//! | `R` peer picture | `u16` width, `u16` height, RGBA |
//! | `N` notice | `u8` [`Notice`], UTF-8 detail |

use std::io::{self, Read, Write};

/// Largest payload accepted (an RGBA 1280x720 picture is 3.7 MB).
pub const MAX_PAYLOAD: usize = 8 * 1024 * 1024;
/// Largest picture edge accepted.
pub const MAX_EDGE: u16 = 2048;
/// Longest text accepted (camera names, notices).
pub const MAX_TEXT: usize = 512;
/// Most cameras listed.
pub const MAX_CAMERAS: usize = 16;
/// The helper's command-line flag for call mode.
pub const CALL_FLAG: &str = "--call";

/// Where the encoder's pictures come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Black frames (camera off).
    Black = 0,
    /// A camera.
    Camera = 1,
    /// The screen (portal picker).
    Screen = 2,
    /// Generated camera test pattern (`--mock`, tests).
    Pattern = 3,
    /// Generated "desktop" test pattern (`--mock` screen share, tests).
    ScreenPattern = 4,
}

impl SourceKind {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Black,
            1 => Self::Camera,
            2 => Self::Screen,
            3 => Self::Pattern,
            4 => Self::ScreenPattern,
            _ => return None,
        })
    }

    /// A shared screen (sized and paced for legibility).
    pub fn is_screen(self) -> bool {
        matches!(self, Self::Screen | Self::ScreenPattern)
    }
}

/// Something the helper reports outside the media flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// The camera is delivering pictures.
    CameraStarted = 1,
    /// No camera could be opened (detail says why); black is sent.
    CameraFailed = 2,
    /// The screen capture started.
    ScreenStarted = 3,
    /// The screen capture ended (picker cancelled, compositor stopped it,
    /// or it failed: detail says which).
    ScreenEnded = 4,
    /// The encoder failed: no more video is sent.
    EncoderFailed = 5,
}

impl Notice {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::CameraStarted,
            2 => Self::CameraFailed,
            3 => Self::ScreenStarted,
            4 => Self::ScreenEnded,
            5 => Self::EncoderFailed,
            _ => return None,
        })
    }
}

/// A camera the helper can open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    /// Stable id for [`Cmd::Source`] (`v4l2:/dev/video0`, `pw:<node>`).
    pub id: String,
    /// Name shown in the picker.
    pub name: String,
}

/// App → helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// A received access unit to decode.
    PeerAu {
        /// Starts a decodable sequence.
        keyframe: bool,
        /// Peer orientation in 90° steps.
        orientation: u8,
        /// Annex-B bytes.
        data: Vec<u8>,
    },
    /// Feed the encoder from this source.
    Source {
        /// Which.
        kind: SourceKind,
        /// Camera id (empty = default).
        device: String,
    },
    /// Ladder rung.
    Quality(u8),
    /// Make the next frame a keyframe.
    Keyframe,
    /// Stop and exit.
    Quit,
}

/// Helper → app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// Cameras found at start.
    Cameras(Vec<Camera>),
    /// One encoded access unit to send.
    Au {
        /// Holds an IDR.
        keyframe: bool,
        /// Annex-B bytes.
        data: Vec<u8>,
    },
    /// Self view picture.
    Local {
        /// Width.
        width: u16,
        /// Height.
        height: u16,
        /// RGBA.
        rgba: Vec<u8>,
    },
    /// Decoded peer picture.
    Remote {
        /// Width.
        width: u16,
        /// Height.
        height: u16,
        /// RGBA.
        rgba: Vec<u8>,
    },
    /// Status.
    Notice(Notice, String),
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Writes one frame: tag, length, payload parts (no copy of the parts).
pub fn write_frame<W: Write>(w: &mut W, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    if len > MAX_PAYLOAD {
        return Err(bad("payload too large"));
    }
    w.write_all(&[tag])?;
    w.write_all(&(len as u32).to_le_bytes())?;
    for p in parts {
        w.write_all(p)?;
    }
    Ok(())
}

/// Reads one frame; `Ok(None)` at a clean end of stream.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    if r.read(&mut tag)? == 0 {
        return Ok(None);
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_PAYLOAD {
        return Err(bad("payload too large"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((tag[0], payload)))
}

fn text(b: &[u8]) -> io::Result<String> {
    if b.len() > MAX_TEXT {
        return Err(bad("text too long"));
    }
    Ok(String::from_utf8_lossy(b).into_owned())
}

fn clip(s: &str) -> &[u8] {
    let mut end = s.len().min(MAX_TEXT);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

impl Cmd {
    /// Writes the command (not flushed).
    pub fn write<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            Cmd::PeerAu {
                keyframe,
                orientation,
                data,
            } => write_frame(w, b'A', &[&[u8::from(*keyframe), *orientation & 3], data]),
            Cmd::Source { kind, device } => write_frame(w, b'S', &[&[*kind as u8], clip(device)]),
            Cmd::Quality(l) => write_frame(w, b'Q', &[&[*l]]),
            Cmd::Keyframe => write_frame(w, b'K', &[]),
            Cmd::Quit => write_frame(w, b'X', &[]),
        }
    }

    /// Parses one frame.
    pub fn parse(tag: u8, p: Vec<u8>) -> io::Result<Self> {
        Ok(match tag {
            b'A' => {
                if p.len() < 2 {
                    return Err(bad("short access unit"));
                }
                Cmd::PeerAu {
                    keyframe: p[0] & 1 == 1,
                    orientation: p[1] & 3,
                    data: p[2..].to_vec(),
                }
            }
            b'S' => {
                let (&k, rest) = p.split_first().ok_or_else(|| bad("empty source"))?;
                Cmd::Source {
                    kind: SourceKind::from_u8(k).ok_or_else(|| bad("unknown source"))?,
                    device: text(rest)?,
                }
            }
            b'Q' => Cmd::Quality(*p.first().ok_or_else(|| bad("empty quality"))?),
            b'K' => Cmd::Keyframe,
            b'X' => Cmd::Quit,
            _ => return Err(bad("unknown command")),
        })
    }

    /// Reads one command; `Ok(None)` at end of stream.
    pub fn read<R: Read>(r: &mut R) -> io::Result<Option<Self>> {
        match read_frame(r)? {
            Some((tag, p)) => Self::parse(tag, p).map(Some),
            None => Ok(None),
        }
    }
}

fn picture(p: &[u8]) -> io::Result<(u16, u16, Vec<u8>)> {
    if p.len() < 4 {
        return Err(bad("short picture"));
    }
    let w = u16::from_le_bytes([p[0], p[1]]);
    let h = u16::from_le_bytes([p[2], p[3]]);
    if w == 0 || h == 0 || w > MAX_EDGE || h > MAX_EDGE {
        return Err(bad("picture size out of range"));
    }
    if p.len() - 4 != usize::from(w) * usize::from(h) * 4 {
        return Err(bad("picture size mismatch"));
    }
    Ok((w, h, p[4..].to_vec()))
}

/// Writes a picture message (`b'L'` or `b'R'`) without copying the pixels.
pub fn write_picture<W: Write>(
    w: &mut W,
    tag: u8,
    width: u16,
    height: u16,
    rgba: &[u8],
) -> io::Result<()> {
    if usize::from(width) * usize::from(height) * 4 != rgba.len() {
        return Err(bad("picture size mismatch"));
    }
    write_frame(w, tag, &[&width.to_le_bytes(), &height.to_le_bytes(), rgba])
}

impl Msg {
    /// Writes the message (not flushed).
    pub fn write<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            Msg::Cameras(list) => {
                let mut p = Vec::new();
                let list = &list[..list.len().min(MAX_CAMERAS)];
                p.extend((list.len() as u16).to_le_bytes());
                for c in list {
                    for s in [&c.id, &c.name] {
                        let b = clip(s);
                        p.extend((b.len() as u16).to_le_bytes());
                        p.extend(b);
                    }
                }
                write_frame(w, b'D', &[&p])
            }
            Msg::Au { keyframe, data } => write_frame(w, b'E', &[&[u8::from(*keyframe)], data]),
            Msg::Local {
                width,
                height,
                rgba,
            } => write_picture(w, b'L', *width, *height, rgba),
            Msg::Remote {
                width,
                height,
                rgba,
            } => write_picture(w, b'R', *width, *height, rgba),
            Msg::Notice(n, detail) => write_frame(w, b'N', &[&[*n as u8], clip(detail)]),
        }
    }

    /// Parses one frame.
    pub fn parse(tag: u8, p: Vec<u8>) -> io::Result<Self> {
        Ok(match tag {
            b'D' => {
                let mut list = Vec::new();
                let mut rest = p.as_slice();
                let mut take = |n: usize| -> io::Result<&[u8]> {
                    if rest.len() < n {
                        return Err(bad("short camera list"));
                    }
                    let (a, b) = rest.split_at(n);
                    rest = b;
                    Ok(a)
                };
                let n = take(2)?;
                let count = usize::from(u16::from_le_bytes([n[0], n[1]]));
                if count > MAX_CAMERAS {
                    return Err(bad("too many cameras"));
                }
                for _ in 0..count {
                    let mut fields = [String::new(), String::new()];
                    for f in &mut fields {
                        let l = take(2)?;
                        let l = usize::from(u16::from_le_bytes([l[0], l[1]]));
                        *f = text(take(l)?)?;
                    }
                    let [id, name] = fields;
                    list.push(Camera { id, name });
                }
                Msg::Cameras(list)
            }
            b'E' => {
                let (&f, data) = p.split_first().ok_or_else(|| bad("empty access unit"))?;
                Msg::Au {
                    keyframe: f & 1 == 1,
                    data: data.to_vec(),
                }
            }
            b'L' | b'R' => {
                let (width, height, rgba) = picture(&p)?;
                if tag == b'L' {
                    Msg::Local {
                        width,
                        height,
                        rgba,
                    }
                } else {
                    Msg::Remote {
                        width,
                        height,
                        rgba,
                    }
                }
            }
            b'N' => {
                let (&n, rest) = p.split_first().ok_or_else(|| bad("empty notice"))?;
                Msg::Notice(
                    Notice::from_u8(n).ok_or_else(|| bad("unknown notice"))?,
                    text(rest)?,
                )
            }
            _ => return Err(bad("unknown message")),
        })
    }

    /// Reads one message; `Ok(None)` at end of stream.
    pub fn read<R: Read>(r: &mut R) -> io::Result<Option<Self>> {
        match read_frame(r)? {
            Some((tag, p)) => Self::parse(tag, p).map(Some),
            None => Ok(None),
        }
    }
}

/// Colour bars of the camera test pattern, left to right (RGB).
pub const BARS: [[u8; 3]; 7] = [
    [235, 235, 235],
    [235, 235, 16],
    [16, 235, 235],
    [16, 235, 16],
    [235, 16, 235],
    [235, 16, 16],
    [16, 16, 235],
];

/// A generated RGBA picture for `--mock`, screenshots and tests: colour
/// bars with a square moving across the bottom (`screen = false`), or a
/// dark "desktop" with two windows and a moving cursor (`screen = true`).
/// No camera, no capture, deterministic for a given `frame`.
pub fn test_pattern(width: u32, height: u32, frame: u32, screen: bool) -> Vec<u8> {
    let (w, h) = (width.max(2) as usize, height.max(2) as usize);
    let mut px = vec![0u8; w * h * 4];
    let mut put = |x: usize, y: usize, c: [u8; 3]| {
        let o = (y * w + x) * 4;
        px[o..o + 3].copy_from_slice(&c);
        px[o + 3] = 255;
    };
    if screen {
        // Desktop, two windows with title bars and "text" lines, a cursor.
        let win = |x: usize, y: usize| {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            if (0.08..0.62).contains(&fx) && (0.1..0.8).contains(&fy) {
                if fy < 0.16 {
                    return Some([60, 64, 72]);
                }
                let line = ((fy - 0.16) * h as f32 / 14.0) as usize;
                if line.is_multiple_of(2)
                    && fx > 0.11
                    && fx < 0.2 + 0.4 * ((line * 7 % 10) as f32 / 10.0)
                {
                    return Some([120, 126, 136]);
                }
                return Some([245, 245, 245]);
            }
            if (0.55..0.92).contains(&fx) && (0.3..0.9).contains(&fy) {
                if fy < 0.36 {
                    return Some([32, 44, 51]);
                }
                return Some([0, 168, 132]);
            }
            None
        };
        let cx = (frame as usize * 7) % w;
        let cy = h / 2 + (frame as usize * 3) % (h / 4).max(1);
        for y in 0..h {
            for x in 0..w {
                let c = win(x, y).unwrap_or([20 + (y * 30 / h) as u8, 30, 60]);
                let (dx, dy) = (x.wrapping_sub(cx), y.wrapping_sub(cy));
                if dx < 10 && dy < 14 && dx <= dy {
                    put(x, y, [255, 255, 255]);
                } else {
                    put(x, y, c);
                }
            }
        }
    } else {
        let side = (h / 6).max(2);
        let sx = (frame as usize * 6) % w.saturating_sub(side).max(1);
        let sy = h - side - h / 20;
        for y in 0..h {
            for x in 0..w {
                let mut c = if y < h * 3 / 4 {
                    BARS[x * BARS.len() / w]
                } else {
                    let g = (x * 255 / w) as u8;
                    [g, g, g]
                };
                if (sx..sx + side).contains(&x) && (sy..sy + side).contains(&y) {
                    c = [255, 255, 255];
                }
                put(x, y, c);
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn commands_round_trip() {
        let cmds = [
            Cmd::PeerAu {
                keyframe: true,
                orientation: 3,
                data: vec![0, 0, 0, 1, 0x65, 9],
            },
            Cmd::Source {
                kind: SourceKind::Camera,
                device: "v4l2:/dev/video2".into(),
            },
            Cmd::Source {
                kind: SourceKind::ScreenPattern,
                device: String::new(),
            },
            Cmd::Quality(4),
            Cmd::Keyframe,
            Cmd::Quit,
        ];
        let mut buf = Vec::new();
        for c in &cmds {
            c.write(&mut buf).unwrap();
        }
        let mut r = Cursor::new(buf);
        for c in cmds {
            assert_eq!(Cmd::read(&mut r).unwrap(), Some(c));
        }
        assert_eq!(Cmd::read(&mut r).unwrap(), None);
    }

    #[test]
    fn messages_round_trip() {
        let msgs = [
            Msg::Cameras(vec![
                Camera {
                    id: "pw:42".into(),
                    name: "Integrated Camera".into(),
                },
                Camera {
                    id: "v4l2:/dev/video0".into(),
                    name: "USB cam ✓".into(),
                },
            ]),
            Msg::Au {
                keyframe: false,
                data: vec![0, 0, 1, 0x41],
            },
            Msg::Local {
                width: 2,
                height: 1,
                rgba: vec![1; 8],
            },
            Msg::Remote {
                width: 1,
                height: 2,
                rgba: vec![2; 8],
            },
            Msg::Notice(Notice::ScreenEnded, "cancelled".into()),
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.write(&mut buf).unwrap();
        }
        let mut r = Cursor::new(buf);
        for m in msgs {
            assert_eq!(Msg::read(&mut r).unwrap(), Some(m));
        }
        assert_eq!(Msg::read(&mut r).unwrap(), None);
    }

    #[test]
    fn hostile_frames_are_rejected_before_allocating() {
        // A length past the cap.
        let mut huge = vec![b'E'];
        huge.extend(((MAX_PAYLOAD + 1) as u32).to_le_bytes());
        assert!(Msg::read(&mut Cursor::new(huge)).is_err());
        // Picture size that does not match the payload.
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            b'R',
            &[&4u16.to_le_bytes(), &4u16.to_le_bytes(), &[0; 8]],
        )
        .unwrap();
        assert!(Msg::read(&mut Cursor::new(buf)).is_err());
        // Zero-sized picture.
        let mut buf = Vec::new();
        write_frame(&mut buf, b'L', &[&0u16.to_le_bytes(), &5u16.to_le_bytes()]).unwrap();
        assert!(Msg::read(&mut Cursor::new(buf)).is_err());
        // Truncated payload.
        let mut cut = vec![b'E'];
        cut.extend(10u32.to_le_bytes());
        cut.extend([1, 2, 3]);
        assert!(Msg::read(&mut Cursor::new(cut)).is_err());
        // Unknown tags and kinds.
        let mut buf = Vec::new();
        write_frame(&mut buf, b'Z', &[]).unwrap();
        assert!(Cmd::read(&mut Cursor::new(buf.clone())).is_err());
        assert!(Msg::read(&mut Cursor::new(buf)).is_err());
        let mut buf = Vec::new();
        write_frame(&mut buf, b'S', &[&[9]]).unwrap();
        assert!(Cmd::read(&mut Cursor::new(buf)).is_err());
        // A camera list claiming more entries than it carries.
        let mut buf = Vec::new();
        write_frame(&mut buf, b'D', &[&3u16.to_le_bytes()]).unwrap();
        assert!(Msg::read(&mut Cursor::new(buf)).is_err());
        // Writers refuse oversized pictures too.
        assert!(write_picture(&mut Vec::new(), b'L', 2, 2, &[0; 3]).is_err());
    }

    #[test]
    fn long_text_is_clipped_on_a_char_boundary() {
        let name = "é".repeat(MAX_TEXT);
        let mut buf = Vec::new();
        Msg::Notice(Notice::CameraFailed, name)
            .write(&mut buf)
            .unwrap();
        let Some(Msg::Notice(_, t)) = Msg::read(&mut Cursor::new(buf)).unwrap() else {
            panic!();
        };
        assert!(t.len() <= MAX_TEXT && t.chars().all(|c| c == 'é'));
    }

    #[test]
    fn test_patterns_are_deterministic_and_distinct() {
        let a = test_pattern(64, 36, 3, false);
        assert_eq!(a.len(), 64 * 36 * 4);
        assert_eq!(a, test_pattern(64, 36, 3, false));
        assert_ne!(a, test_pattern(64, 36, 4, false));
        // Top-left is the first bar.
        assert_eq!(&a[..3], &BARS[0]);
        assert_ne!(test_pattern(64, 36, 3, true), a);
    }
}
