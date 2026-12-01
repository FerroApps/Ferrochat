//! Cameras through V4L2 directly (`/dev/video*`, memory-mapped streaming),
//! with a handful of ioctls instead of a binding crate. Formats: MJPEG
//! (preferred for 720p, decoded with the `image` crate), YUYV, NV12, I420.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use ferrochat::media::call_proto::Camera;

use super::capture::{Live, Slot};
use super::frame::I420;

const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16) | ((s[3] as u32) << 24)
}

const MJPG: u32 = fourcc(b"MJPG");
const YUYV: u32 = fourcc(b"YUYV");
const NV12: u32 = fourcc(b"NV12");
const YU12: u32 = fourcc(b"YU12");

// ioctl numbers (x86_64 / aarch64 layout; checked against videodev2.h).
const VIDIOC_QUERYCAP: libc::c_ulong = 0x8068_5600;
const VIDIOC_ENUM_FMT: libc::c_ulong = 0xc040_5602;
const VIDIOC_S_FMT: libc::c_ulong = 0xc0d0_5605;
const VIDIOC_REQBUFS: libc::c_ulong = 0xc014_5608;
const VIDIOC_QUERYBUF: libc::c_ulong = 0xc058_5609;
const VIDIOC_QBUF: libc::c_ulong = 0xc058_560f;
const VIDIOC_DQBUF: libc::c_ulong = 0xc058_5611;
const VIDIOC_STREAMON: libc::c_ulong = 0x4004_5612;
const VIDIOC_STREAMOFF: libc::c_ulong = 0x4004_5613;
const VIDIOC_S_PARM: libc::c_ulong = 0xc0cc_5616;

const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const MEMORY_MMAP: u32 = 1;
const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const CAP_STREAMING: u32 = 0x0400_0000;
const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const BUFFERS: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FmtDesc {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    private: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    _pad: u32,
    pix: PixFormat,
    _rest: [u8; 200 - 48],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Buffer {
    index: u32,
    kind: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    _pad: u32,
    timestamp: [u64; 2],
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u64,
    length: u32,
    reserved2: u32,
    request_fd: u32,
    _pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StreamParm {
    kind: u32,
    capability: u32,
    capturemode: u32,
    numerator: u32,
    denominator: u32,
    extendedmode: u32,
    readbuffers: u32,
    reserved: [u32; 44],
}

fn zeroed<T: Copy>() -> T {
    // SAFETY: only used for the plain-integer V4L2 structs above.
    unsafe { std::mem::zeroed() }
}

fn ioctl<T>(fd: &OwnedFd, req: libc::c_ulong, arg: &mut T) -> std::io::Result<()> {
    loop {
        // SAFETY: `arg` is the struct `req` expects (sizes checked in tests).
        let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, arg as *mut T) };
        if r >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn open_fd(path: &str) -> std::io::Result<OwnedFd> {
    let c = CString::new(path).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: plain open(2); the fd is owned right away.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

/// The formats a device offers that we can convert.
fn formats(fd: &OwnedFd) -> Vec<u32> {
    let mut out = Vec::new();
    for index in 0..32 {
        let mut d: FmtDesc = zeroed();
        d.index = index;
        d.kind = BUF_TYPE_VIDEO_CAPTURE;
        if ioctl(fd, VIDIOC_ENUM_FMT, &mut d).is_err() {
            break;
        }
        if [MJPG, YUYV, NV12, YU12].contains(&d.pixelformat) {
            out.push(d.pixelformat);
        }
    }
    out
}

/// Capture devices with a usable format (metadata nodes are skipped).
pub fn list() -> Vec<Camera> {
    let mut out = Vec::new();
    for n in 0..64 {
        let path = format!("/dev/video{n}");
        if !std::path::Path::new(&path).exists() {
            continue;
        }
        let Ok(fd) = open_fd(&path) else { continue };
        let mut cap: Capability = zeroed();
        if ioctl(&fd, VIDIOC_QUERYCAP, &mut cap).is_err() {
            continue;
        }
        let caps = if cap.capabilities & CAP_DEVICE_CAPS != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        if caps & CAP_VIDEO_CAPTURE == 0 || caps & CAP_STREAMING == 0 || formats(&fd).is_empty() {
            continue;
        }
        let name = cstr(&cap.card);
        out.push(Camera {
            id: format!("v4l2:{path}"),
            name: if name.is_empty() { path } else { name },
        });
    }
    out
}

struct Mapped {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: mapped by `start` with this length.
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

/// An open, streaming device.
struct Device {
    fd: OwnedFd,
    maps: Vec<Mapped>,
    format: u32,
    width: usize,
    height: usize,
    stride: usize,
}

impl Drop for Device {
    fn drop(&mut self) {
        let mut kind = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
        let _ = ioctl(&self.fd, VIDIOC_STREAMOFF, &mut kind);
        self.maps.clear();
    }
}

fn start(path: &str) -> Result<Device, String> {
    let fd = open_fd(path).map_err(|e| format!("cannot open the camera ({e})"))?;
    let offered = formats(&fd);
    // MJPEG gives 720p at full rate on USB 2 cameras; raw formats at 480p.
    let (format, (w, h)) = if offered.contains(&MJPG) {
        (MJPG, (1280, 720))
    } else if let Some(f) = [YUYV, NV12, YU12].into_iter().find(|f| offered.contains(f)) {
        (f, (640, 480))
    } else {
        return Err("the camera offers no supported picture format".into());
    };
    let mut f: Format = zeroed();
    f.kind = BUF_TYPE_VIDEO_CAPTURE;
    f.pix.width = w;
    f.pix.height = h;
    f.pix.pixelformat = format;
    f.pix.field = 1; // V4L2_FIELD_NONE
    ioctl(&fd, VIDIOC_S_FMT, &mut f).map_err(|e| format!("the camera refused the format ({e})"))?;
    if f.pix.pixelformat != format || f.pix.width == 0 || f.pix.height == 0 {
        return Err("the camera changed the picture format".into());
    }
    // 30 fps when the driver lets us choose; failure is harmless.
    let mut parm: StreamParm = zeroed();
    parm.kind = BUF_TYPE_VIDEO_CAPTURE;
    parm.numerator = 1;
    parm.denominator = 30;
    let _ = ioctl(&fd, VIDIOC_S_PARM, &mut parm);

    let mut req: RequestBuffers = zeroed();
    req.count = BUFFERS;
    req.kind = BUF_TYPE_VIDEO_CAPTURE;
    req.memory = MEMORY_MMAP;
    ioctl(&fd, VIDIOC_REQBUFS, &mut req).map_err(|e| format!("camera buffers ({e})"))?;
    if req.count == 0 {
        return Err("the camera gave no buffers".into());
    }
    let mut maps = Vec::new();
    for index in 0..req.count {
        let mut b: Buffer = zeroed();
        b.index = index;
        b.kind = BUF_TYPE_VIDEO_CAPTURE;
        b.memory = MEMORY_MMAP;
        ioctl(&fd, VIDIOC_QUERYBUF, &mut b).map_err(|e| format!("camera buffers ({e})"))?;
        // SAFETY: mapping the driver's buffer at the offset it gave.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                b.length as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                b.offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err("cannot map the camera buffers".into());
        }
        maps.push(Mapped {
            ptr,
            len: b.length as usize,
        });
        ioctl(&fd, VIDIOC_QBUF, &mut b).map_err(|e| format!("camera buffers ({e})"))?;
    }
    let mut kind = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
    ioctl(&fd, VIDIOC_STREAMON, &mut kind)
        .map_err(|e| format!("the camera did not start ({e})"))?;
    Ok(Device {
        fd,
        maps,
        format,
        width: f.pix.width as usize,
        height: f.pix.height as usize,
        stride: f.pix.bytesperline as usize,
    })
}

fn convert(d: &Device, data: &[u8]) -> Option<I420> {
    let (w, h) = (d.width, d.height);
    match d.format {
        MJPG => I420::from_jpeg(data),
        YUYV => I420::from_yuyv(data, w, h, d.stride.max(w * 2)),
        NV12 => I420::from_nv12(data, w, h, d.stride.max(w)),
        YU12 => I420::from_i420(data, w, h, d.stride.max(w)),
        _ => None,
    }
}

fn capture(dev: Device, slot: Arc<Slot>) {
    let mut idle = 0;
    while !slot.stopped() {
        let mut pfd = libc::pollfd {
            fd: dev.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, 200) };
        if r == 0 {
            idle += 1;
            if idle > 25 {
                slot.end("the camera stopped sending pictures");
                return;
            }
            continue;
        }
        if r < 0 || pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            slot.end("the camera was disconnected");
            return;
        }
        idle = 0;
        let mut b: Buffer = zeroed();
        b.kind = BUF_TYPE_VIDEO_CAPTURE;
        b.memory = MEMORY_MMAP;
        if ioctl(&dev.fd, VIDIOC_DQBUF, &mut b).is_err() {
            continue;
        }
        if let Some(m) = dev.maps.get(b.index as usize) {
            let used = (b.bytesused as usize).min(m.len);
            // SAFETY: the driver filled `used` bytes of this mapping and
            // hands it back only after the QBUF below.
            let data = unsafe { std::slice::from_raw_parts(m.ptr as *const u8, used) };
            if let Some(f) = convert(&dev, data) {
                slot.put(f);
            }
        }
        let _ = ioctl(&dev.fd, VIDIOC_QBUF, &mut b);
    }
}

/// Opens `path` and streams it into a new [`Live`].
pub fn open(path: &str) -> Result<Live, String> {
    if !path.starts_with("/dev/video") {
        return Err("unknown camera".into());
    }
    let dev = start(path)?;
    // The pointers in `Mapped` stay with the capture thread only.
    struct Send(Device);
    // SAFETY: the device (fd + mappings) is moved to one thread and used there only.
    unsafe impl std::marker::Send for Send {}
    impl Send {
        fn into_inner(self) -> Device {
            self.0
        }
    }
    let dev = Send(dev);
    Ok(Live::spawn(move |slot| {
        let dev = dev.into_inner();
        capture(dev, slot);
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structs_match_the_kernel_abi() {
        assert_eq!(std::mem::size_of::<Capability>(), 104);
        assert_eq!(std::mem::size_of::<FmtDesc>(), 64);
        assert_eq!(std::mem::size_of::<PixFormat>(), 48);
        assert_eq!(std::mem::size_of::<Format>(), 208);
        assert_eq!(std::mem::size_of::<RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<Buffer>(), 88);
        assert_eq!(std::mem::offset_of!(Buffer, offset), 64);
        assert_eq!(std::mem::offset_of!(Buffer, length), 72);
        assert_eq!(std::mem::offset_of!(Buffer, memory), 60);
        assert_eq!(std::mem::size_of::<StreamParm>(), 204);
        assert_eq!(fourcc(b"YUYV"), 0x5659_5559);
    }

    #[test]
    fn unknown_paths_are_refused() {
        assert!(open("/etc/passwd").is_err());
        assert!(open("/dev/video999").is_err());
    }
}
