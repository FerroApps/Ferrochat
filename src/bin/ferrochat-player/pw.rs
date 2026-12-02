//! PipeWire video capture, loaded at run time.
//!
//! `libpipewire-0.3.so.0` is opened with `dlopen` (libloading) the first
//! time a portal camera or a screen share is used: the helper links no
//! PipeWire library, so it starts (and plays videos) on systems without
//! one, and `check-helper-libs.sh` keeps passing. Only exported functions
//! are called; the few PipeWire "methods" that are C macros (`get_registry`,
//! `add_listener` on a registry) go through the stable `spa_interface`
//! method tables, and format parameters are built and parsed as SPA PODs
//! by hand (`Pod`). Struct layouts are those of PipeWire 0.3 / 1.x on
//! 64-bit Linux and are checked against the headers in the tests' comments
//! (`pw_buffer` 40 bytes, `spa_data` 40, `pw_stream_events` v2 96, ...).
//!
//! A stream runs on PipeWire's own thread loop; its `process` callback
//! converts the newest buffer into an [`I420`] and leaves it in the
//! capture [`Slot`].

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use libloading::Library;

use super::capture::{Live, Slot};
use super::frame::I420;

// SPA constants (spa/utils/type.h, spa/param/*.h).
const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_MEDIA_SUBTYPE_MJPG: u32 = 0x20002;
const KEY_MEDIA_TYPE: u32 = 1;
const KEY_MEDIA_SUBTYPE: u32 = 2;
const KEY_VIDEO_FORMAT: u32 = 0x20001;
const KEY_VIDEO_SIZE: u32 = 0x20003;
const KEY_VIDEO_FRAMERATE: u32 = 0x20004;

/// `enum spa_video_format` values we convert.
const FMT_I420: u32 = 2;
const FMT_YUY2: u32 = 4;
const FMT_UYVY: u32 = 5;
const FMT_RGBX: u32 = 7;
const FMT_BGRX: u32 = 8;
const FMT_RGBA: u32 = 11;
const FMT_BGRA: u32 = 12;
const FMT_RGB: u32 = 15;
const FMT_BGR: u32 = 16;
const FMT_NV12: u32 = 23;

const PW_DIRECTION_INPUT: c_int = 0;
const PW_ID_ANY: u32 = 0xffff_ffff;
const PW_STREAM_FLAG_AUTOCONNECT: c_int = 1;
const PW_STREAM_FLAG_MAP_BUFFERS: c_int = 4;
const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
const PW_STREAM_STATE_STREAMING: c_int = 3;

// ------------------------------------------------------------------ ABI

#[repr(C)]
struct SpaHook {
    _private: [u64; 6],
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    kind: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

type Cb = Option<unsafe extern "C" fn()>;

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Cb,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Cb,
    io_changed: Cb,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const u8)>,
    add_buffer: Cb,
    remove_buffer: Cb,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Cb,
    command: Cb,
    trigger_done: Cb,
}

#[repr(C)]
struct SpaDictItem {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct SpaDict {
    flags: u32,
    n_items: u32,
    items: *const SpaDictItem,
}

#[repr(C)]
struct RegistryEvents {
    version: u32,
    global: Option<unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char, u32, *const SpaDict)>,
    global_remove: Cb,
}

#[repr(C)]
struct SpaInterface {
    kind: *const c_char,
    version: u32,
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
struct CoreMethods {
    version: u32,
    add_listener: Cb,
    hello: Cb,
    sync: Cb,
    pong: Cb,
    error: Cb,
    get_registry: Option<unsafe extern "C" fn(*mut c_void, u32, usize) -> *mut c_void>,
}

#[repr(C)]
struct RegistryMethods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(
            *mut c_void,
            *mut SpaHook,
            *const RegistryEvents,
            *mut c_void,
        ) -> c_int,
    >,
}

type Opaque = c_void;

/// The functions of libpipewire we call.
struct Api {
    _lib: Library,
    init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
    loop_new: unsafe extern "C" fn(*const c_char, *const Opaque) -> *mut Opaque,
    loop_get_loop: unsafe extern "C" fn(*mut Opaque) -> *mut Opaque,
    loop_start: unsafe extern "C" fn(*mut Opaque) -> c_int,
    loop_stop: unsafe extern "C" fn(*mut Opaque),
    loop_lock: unsafe extern "C" fn(*mut Opaque),
    loop_unlock: unsafe extern "C" fn(*mut Opaque),
    loop_destroy: unsafe extern "C" fn(*mut Opaque),
    context_new: unsafe extern "C" fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque,
    context_destroy: unsafe extern "C" fn(*mut Opaque),
    connect: unsafe extern "C" fn(*mut Opaque, *mut Opaque, usize) -> *mut Opaque,
    connect_fd: unsafe extern "C" fn(*mut Opaque, c_int, *mut Opaque, usize) -> *mut Opaque,
    disconnect: unsafe extern "C" fn(*mut Opaque) -> c_int,
    props_new_string: unsafe extern "C" fn(*const c_char) -> *mut Opaque,
    stream_new: unsafe extern "C" fn(*mut Opaque, *const c_char, *mut Opaque) -> *mut Opaque,
    stream_add_listener:
        unsafe extern "C" fn(*mut Opaque, *mut SpaHook, *const StreamEvents, *mut c_void),
    stream_connect:
        unsafe extern "C" fn(*mut Opaque, c_int, u32, c_int, *mut *const u8, u32) -> c_int,
    stream_dequeue: unsafe extern "C" fn(*mut Opaque) -> *mut PwBuffer,
    stream_queue: unsafe extern "C" fn(*mut Opaque, *mut PwBuffer) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut Opaque),
    proxy_destroy: unsafe extern "C" fn(*mut Opaque),
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature is PipeWire's public C API for this symbol.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .map_err(|e| format!("PipeWire is missing {}: {e}", $name))?
    };
}

impl Api {
    fn load() -> Result<Self, String> {
        // SAFETY: loading the system's PipeWire client library; its
        // initialisers are safe to run.
        let lib = unsafe { Library::new("libpipewire-0.3.so.0") }
            .map_err(|_| "PipeWire is not installed".to_string())?;
        let api = Api {
            init: sym!(lib, "pw_init"),
            loop_new: sym!(lib, "pw_thread_loop_new"),
            loop_get_loop: sym!(lib, "pw_thread_loop_get_loop"),
            loop_start: sym!(lib, "pw_thread_loop_start"),
            loop_stop: sym!(lib, "pw_thread_loop_stop"),
            loop_lock: sym!(lib, "pw_thread_loop_lock"),
            loop_unlock: sym!(lib, "pw_thread_loop_unlock"),
            loop_destroy: sym!(lib, "pw_thread_loop_destroy"),
            context_new: sym!(lib, "pw_context_new"),
            context_destroy: sym!(lib, "pw_context_destroy"),
            connect: sym!(lib, "pw_context_connect"),
            connect_fd: sym!(lib, "pw_context_connect_fd"),
            disconnect: sym!(lib, "pw_core_disconnect"),
            props_new_string: sym!(lib, "pw_properties_new_string"),
            stream_new: sym!(lib, "pw_stream_new"),
            stream_add_listener: sym!(lib, "pw_stream_add_listener"),
            stream_connect: sym!(lib, "pw_stream_connect"),
            stream_dequeue: sym!(lib, "pw_stream_dequeue_buffer"),
            stream_queue: sym!(lib, "pw_stream_queue_buffer"),
            stream_destroy: sym!(lib, "pw_stream_destroy"),
            proxy_destroy: sym!(lib, "pw_proxy_destroy"),
            _lib: lib,
        };
        // SAFETY: pw_init accepts null argc/argv.
        unsafe { (api.init)(std::ptr::null_mut(), std::ptr::null_mut()) };
        Ok(api)
    }
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref().map_err(Clone::clone)
}

/// Is PipeWire's client library on this system?
pub fn available() -> bool {
    api().is_ok()
}

// ------------------------------------------------------------------ PODs

/// SPA POD builder (8-byte aligned, native endian).
#[derive(Default)]
struct Pod(Vec<u8>);

impl Pod {
    fn u32(&mut self, v: u32) {
        self.0.extend(v.to_ne_bytes());
    }

    fn pad(&mut self) {
        while !self.0.len().is_multiple_of(8) {
            self.0.push(0);
        }
    }

    fn id(&mut self, v: u32) {
        self.u32(4);
        self.u32(SPA_TYPE_ID);
        self.u32(v);
        self.pad();
    }

    /// A choice of `kind` over values of `child` type, each `size` bytes.
    fn choice(&mut self, kind: u32, child: u32, size: u32, values: &[&[u32]]) {
        let body = 16 + size * values.len() as u32;
        self.u32(body);
        self.u32(SPA_TYPE_CHOICE);
        self.u32(kind);
        self.u32(0);
        self.u32(size);
        self.u32(child);
        for v in values {
            for x in *v {
                self.u32(*x);
            }
        }
        self.pad();
    }

    fn prop(&mut self, key: u32) {
        self.u32(key);
        self.u32(0);
    }

    /// An `EnumFormat` object: raw video in the formats we convert, or MJPEG.
    fn enum_format(mjpg: bool) -> Vec<u8> {
        let mut body = Pod::default();
        body.u32(SPA_TYPE_OBJECT_FORMAT);
        body.u32(SPA_PARAM_ENUM_FORMAT);
        body.prop(KEY_MEDIA_TYPE);
        body.id(SPA_MEDIA_TYPE_VIDEO);
        body.prop(KEY_MEDIA_SUBTYPE);
        body.id(if mjpg {
            SPA_MEDIA_SUBTYPE_MJPG
        } else {
            SPA_MEDIA_SUBTYPE_RAW
        });
        if !mjpg {
            body.prop(KEY_VIDEO_FORMAT);
            let fmts = [
                FMT_BGRX, FMT_BGRX, FMT_BGRA, FMT_RGBX, FMT_RGBA, FMT_YUY2, FMT_NV12, FMT_I420,
                FMT_UYVY, FMT_RGB, FMT_BGR,
            ];
            let vals: Vec<[u32; 1]> = fmts.iter().map(|f| [*f]).collect();
            let refs: Vec<&[u32]> = vals.iter().map(|v| v.as_slice()).collect();
            body.choice(SPA_CHOICE_ENUM, SPA_TYPE_ID, 4, &refs);
        }
        body.prop(KEY_VIDEO_SIZE);
        body.choice(
            SPA_CHOICE_RANGE,
            SPA_TYPE_RECTANGLE,
            8,
            &[&[1280, 720], &[1, 1], &[8192, 8192]],
        );
        body.prop(KEY_VIDEO_FRAMERATE);
        body.choice(
            SPA_CHOICE_RANGE,
            SPA_TYPE_FRACTION,
            8,
            &[&[30, 1], &[0, 1], &[1000, 1]],
        );
        let mut pod = Pod::default();
        pod.u32(body.0.len() as u32);
        pod.u32(SPA_TYPE_OBJECT);
        pod.0.extend(body.0);
        pod.0
    }
}

/// The negotiated format of a stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Negotiated {
    mjpg: bool,
    format: u32,
    width: u32,
    height: u32,
}

fn rd(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

/// Reads a `Format` object: media subtype, video format and size. A value
/// wrapped in a choice uses its first (default) entry.
fn parse_format(pod: &[u8]) -> Option<Negotiated> {
    let size = rd(pod, 0)? as usize;
    if rd(pod, 4)? != SPA_TYPE_OBJECT || pod.len() < 8 + size {
        return None;
    }
    let body = &pod[8..8 + size];
    let mut at = 8; // object type + id
    let mut n = Negotiated::default();
    let mut subtype = None;
    while at + 16 <= body.len() {
        let key = rd(body, at)?;
        let vsize = rd(body, at + 8)? as usize;
        let mut vtype = rd(body, at + 12)?;
        let mut v = at + 16;
        if vtype == SPA_TYPE_CHOICE {
            // choice kind, flags, child size, child type, values
            vtype = rd(body, v + 12)?;
            v += 16;
        }
        match (key, vtype) {
            (KEY_MEDIA_SUBTYPE, SPA_TYPE_ID) => subtype = rd(body, v),
            (KEY_VIDEO_FORMAT, SPA_TYPE_ID) => n.format = rd(body, v)?,
            (KEY_VIDEO_SIZE, SPA_TYPE_RECTANGLE) => {
                n.width = rd(body, v)?;
                n.height = rd(body, v + 4)?;
            }
            _ => {}
        }
        at += 16 + vsize.div_ceil(8) * 8;
    }
    n.mjpg = subtype == Some(SPA_MEDIA_SUBTYPE_MJPG);
    (n.width > 0 && n.height > 0).then_some(n)
}

fn convert(n: Negotiated, data: &[u8], stride: usize) -> Option<I420> {
    let (w, h) = (n.width as usize, n.height as usize);
    if n.mjpg {
        return I420::from_jpeg(data);
    }
    let s = |bpp: usize| if stride > 0 { stride } else { w * bpp };
    match n.format {
        FMT_BGRX | FMT_BGRA => I420::from_rgb32(data, w, h, s(4), [2, 1, 0]),
        FMT_RGBX | FMT_RGBA => I420::from_rgb32(data, w, h, s(4), [0, 1, 2]),
        FMT_YUY2 => I420::from_yuyv(data, w, h, s(2)),
        FMT_UYVY => I420::from_uyvy(data, w, h, s(2)),
        FMT_RGB => I420::from_rgb24_stride(data, w, h, s(3), false),
        FMT_BGR => I420::from_rgb24_stride(data, w, h, s(3), true),
        FMT_NV12 => I420::from_nv12(data, w, h, s(1)),
        FMT_I420 => I420::from_i420(data, w, h, s(1)),
        _ => None,
    }
}

// --------------------------------------------------------------- stream

/// State the callbacks see (lives in a `Box` until the stream is gone).
struct StreamData {
    api: &'static Api,
    stream: *mut Opaque,
    slot: Arc<Slot>,
    format: Mutex<Option<Negotiated>>,
    /// Last state (`pw_stream_state`).
    state: AtomicI32,
    error: Mutex<Option<String>>,
    frames: AtomicU32,
}

unsafe extern "C" fn on_state(data: *mut c_void, _old: c_int, state: c_int, err: *const c_char) {
    // SAFETY: `data` is the boxed StreamData registered with this listener.
    let d = unsafe { &*(data as *const StreamData) };
    d.state.store(state, Ordering::Relaxed);
    if state == PW_STREAM_STATE_ERROR {
        let msg = if err.is_null() {
            "PipeWire stream error".to_string()
        } else {
            // SAFETY: PipeWire passes a NUL-terminated message.
            unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned()
        };
        if let Ok(mut e) = d.error.lock() {
            *e = Some(msg);
        }
    }
}

unsafe extern "C" fn on_param(data: *mut c_void, id: u32, param: *const u8) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `data` is our StreamData; `param` is a POD whose first word
    // is its body size.
    let (d, pod) = unsafe {
        let size = std::ptr::read_unaligned(param as *const u32) as usize;
        (
            &*(data as *const StreamData),
            std::slice::from_raw_parts(param, 8 + size.min(1 << 16)),
        )
    };
    if let Ok(mut f) = d.format.lock() {
        *f = parse_format(pod);
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    // SAFETY: `data` is our StreamData, alive while the stream is.
    let d = unsafe { &*(data as *const StreamData) };
    let api = d.api;
    // Take the newest buffer, give back the older ones.
    let mut newest: *mut PwBuffer = std::ptr::null_mut();
    loop {
        // SAFETY: called on the stream's loop thread, as PipeWire requires.
        let b = unsafe { (api.stream_dequeue)(d.stream) };
        if b.is_null() {
            break;
        }
        if !newest.is_null() {
            // SAFETY: a buffer we dequeued from this stream.
            unsafe { (api.stream_queue)(d.stream, newest) };
        }
        newest = b;
    }
    if newest.is_null() {
        return;
    }
    let fmt = d.format.lock().ok().and_then(|g| *g);
    // SAFETY: PipeWire's buffer structs, mapped (MAP_BUFFERS) and valid
    // until queued back below; every size is checked before slicing.
    unsafe {
        let sb = (*newest).buffer;
        if let Some(n) = fmt
            && !sb.is_null()
            && (*sb).n_datas > 0
            && !(*sb).datas.is_null()
        {
            let sd = &*(*sb).datas;
            if !sd.data.is_null() && !sd.chunk.is_null() {
                let c = &*sd.chunk;
                let off = (c.offset as usize).min(sd.maxsize as usize);
                let len = (c.size as usize).min(sd.maxsize as usize - off);
                if len > 0 {
                    let bytes = std::slice::from_raw_parts((sd.data as *const u8).add(off), len);
                    if let Some(f) = convert(n, bytes, c.stride.max(0) as usize) {
                        d.slot.put(f);
                        d.frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        (api.stream_queue)(d.stream, newest);
    }
}

static STREAM_EVENTS: StreamEvents = StreamEvents {
    version: 2,
    destroy: None,
    state_changed: Some(on_state),
    control_info: None,
    io_changed: None,
    param_changed: Some(on_param),
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_process),
    drained: None,
    command: None,
    trigger_done: None,
};

/// A connected core on its own thread loop.
struct Core {
    api: &'static Api,
    tloop: *mut Opaque,
    context: *mut Opaque,
    core: *mut Opaque,
}

impl Core {
    /// Connects to `fd` (a portal's remote), or to the session's daemon.
    fn connect(fd: Option<OwnedFd>) -> Result<Self, String> {
        let api = api()?;
        let name = c"ferrochat-capture";
        // SAFETY: PipeWire API calls in the documented order; every pointer
        // is checked and released in Drop.
        unsafe {
            let tloop = (api.loop_new)(name.as_ptr(), std::ptr::null());
            if tloop.is_null() {
                return Err("PipeWire loop failed".into());
            }
            let context = (api.context_new)((api.loop_get_loop)(tloop), std::ptr::null_mut(), 0);
            if context.is_null() {
                (api.loop_destroy)(tloop);
                return Err("PipeWire context failed".into());
            }
            let mut me = Core {
                api,
                tloop,
                context,
                core: std::ptr::null_mut(),
            };
            if (api.loop_start)(tloop) < 0 {
                return Err("PipeWire loop failed to start".into());
            }
            (api.loop_lock)(tloop);
            me.core = match fd {
                // The core takes ownership of the descriptor.
                Some(fd) => (api.connect_fd)(context, fd.into_raw_fd(), std::ptr::null_mut(), 0),
                None => (api.connect)(context, std::ptr::null_mut(), 0),
            };
            (api.loop_unlock)(tloop);
            if me.core.is_null() {
                return Err("cannot connect to PipeWire".into());
            }
            Ok(me)
        }
    }

    fn lock(&self) {
        // SAFETY: a started thread loop.
        unsafe { (self.api.loop_lock)(self.tloop) };
    }

    fn unlock(&self) {
        // SAFETY: paired with `lock`.
        unsafe { (self.api.loop_unlock)(self.tloop) };
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: tears down what `connect` built, in reverse order.
        unsafe {
            (self.api.loop_stop)(self.tloop);
            if !self.core.is_null() {
                (self.api.disconnect)(self.core);
            }
            (self.api.context_destroy)(self.context);
            (self.api.loop_destroy)(self.tloop);
        }
    }
}

/// Lists `Video/Source` nodes (cameras) on a portal remote:
/// `(node id, description)`.
pub fn list_nodes(fd: Option<OwnedFd>) -> Result<Vec<(u32, String)>, String> {
    struct Found(Mutex<Vec<(u32, String)>>);
    unsafe extern "C" fn global(
        data: *mut c_void,
        id: u32,
        _perms: u32,
        kind: *const c_char,
        _version: u32,
        props: *const SpaDict,
    ) {
        // SAFETY: `data` is our `Found`; strings and the dict are valid for
        // the duration of the callback.
        unsafe {
            if kind.is_null() || props.is_null() {
                return;
            }
            if CStr::from_ptr(kind).to_bytes() != b"PipeWire:Interface:Node" {
                return;
            }
            let dict = &*props;
            let mut class = None;
            let mut name = None;
            let mut nick = None;
            for i in 0..dict.n_items as usize {
                let it = &*dict.items.add(i);
                if it.key.is_null() || it.value.is_null() {
                    continue;
                }
                let v = CStr::from_ptr(it.value).to_string_lossy().into_owned();
                match CStr::from_ptr(it.key).to_bytes() {
                    b"media.class" => class = Some(v),
                    b"node.description" => name = Some(v),
                    b"node.nick" => nick = Some(v),
                    _ => {}
                }
            }
            if class.as_deref() == Some("Video/Source") {
                let f = &*(data as *const Found);
                if let Ok(mut l) = f.0.lock() {
                    l.push((id, name.or(nick).unwrap_or_else(|| format!("Camera {id}"))));
                }
            }
        }
    }
    static EVENTS: RegistryEvents = RegistryEvents {
        version: 0,
        global: Some(global),
        global_remove: None,
    };
    let core = Core::connect(fd)?;
    let found = Box::new(Found(Mutex::new(Vec::new())));
    let mut hook = Box::new(SpaHook { _private: [0; 6] });
    core.lock();
    // SAFETY: `pw_core_get_registry` / `pw_registry_add_listener` are
    // macros over these method tables (spa_interface_call); the core and
    // registry are proxies whose first member is their `spa_interface`.
    let registry = unsafe {
        let iface = &*(core.core as *const SpaInterface);
        let m = &*(iface.funcs as *const CoreMethods);
        match m.get_registry {
            Some(get) => {
                let reg = get(iface.data, 3, 0);
                if !reg.is_null() {
                    let ri = &*(reg as *const SpaInterface);
                    let rm = &*(ri.funcs as *const RegistryMethods);
                    if let Some(add) = rm.add_listener {
                        add(
                            ri.data,
                            &mut *hook,
                            &EVENTS,
                            &*found as *const Found as *mut c_void,
                        );
                    }
                }
                reg
            }
            None => std::ptr::null_mut(),
        }
    };
    core.unlock();
    if registry.is_null() {
        return Err("PipeWire registry unavailable".into());
    }
    // The daemon announces every global right away.
    std::thread::sleep(Duration::from_millis(400));
    core.lock();
    // SAFETY: the registry proxy we created; destroying it removes our hook.
    unsafe { (core.api.proxy_destroy)(registry) };
    core.unlock();
    drop(core);
    drop(hook);
    let list = found.0.lock().map(|l| l.clone()).unwrap_or_default();
    Ok(list)
}

/// Captures node `target` (or, with `None`, whatever the session manager
/// links to a camera stream) from the remote `fd` into a [`Live`].
/// `keep` stays alive as long as the capture (the portal session).
pub fn capture(
    fd: Option<OwnedFd>,
    target: Option<u32>,
    camera: bool,
    keep: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Live, String> {
    let core = Core::connect(fd)?;
    let api = core.api;
    let props = if camera {
        c"media.type=Video media.category=Capture media.role=Camera"
    } else {
        c"media.type=Video media.category=Capture media.role=Screen"
    };
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    struct SendCore(Core);
    // SAFETY: the core is only used from the capture thread below (its
    // callbacks run on PipeWire's own loop thread, as designed).
    unsafe impl Send for SendCore {}
    impl SendCore {
        fn into_inner(self) -> Core {
            self.0
        }
    }
    let core = SendCore(core);
    let live = Live::spawn(move |slot| {
        let core = core.into_inner();
        let data = Box::new(StreamData {
            api,
            stream: std::ptr::null_mut(),
            slot: slot.clone(),
            format: Mutex::new(None),
            state: AtomicI32::new(PW_STREAM_STATE_UNCONNECTED),
            error: Mutex::new(None),
            frames: AtomicU32::new(0),
        });
        let data = Box::into_raw(data);
        let mut hook = Box::new(SpaHook { _private: [0; 6] });
        let params = [Pod::enum_format(false), Pod::enum_format(true)];
        let mut ptrs: Vec<*const u8> = params.iter().map(|p| p.as_ptr()).collect();
        core.lock();
        // SAFETY: stream creation under the loop lock; `data` and `hook`
        // outlive the stream (freed after pw_stream_destroy below).
        let ok = unsafe {
            let stream = (api.stream_new)(
                core.core,
                c"Ferrochat call".as_ptr(),
                (api.props_new_string)(props.as_ptr()),
            );
            if stream.is_null() {
                false
            } else {
                (*data).stream = stream;
                (api.stream_add_listener)(stream, &mut *hook, &STREAM_EVENTS, data as *mut c_void);
                (api.stream_connect)(
                    stream,
                    PW_DIRECTION_INPUT,
                    target.unwrap_or(PW_ID_ANY),
                    PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                    ptrs.as_mut_ptr(),
                    ptrs.len() as u32,
                ) >= 0
            }
        };
        core.unlock();
        // SAFETY: `data` is ours until freed below.
        let d = unsafe { &*data };
        if !ok {
            let _ = tx.send(Err("cannot create the PipeWire stream".into()));
        } else {
            // Wait for the first picture (or a failure) before reporting.
            let start = Instant::now();
            let mut reported = false;
            let mut was_streaming = false;
            while !slot.stopped() {
                let state = d.state.load(Ordering::Relaxed);
                let err = d.error.lock().ok().and_then(|e| e.clone());
                if let Some(e) = err {
                    if reported {
                        slot.end(e);
                    } else {
                        let _ = tx.send(Err(e));
                    }
                    break;
                }
                if state == PW_STREAM_STATE_STREAMING {
                    was_streaming = true;
                }
                if was_streaming && state == PW_STREAM_STATE_UNCONNECTED {
                    slot.end("");
                    break;
                }
                if !reported && d.frames.load(Ordering::Relaxed) > 0 {
                    reported = true;
                    let _ = tx.send(Ok(()));
                }
                if !reported && start.elapsed() > Duration::from_secs(10) {
                    let _ = tx.send(Err("no picture from PipeWire".into()));
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        core.lock();
        // SAFETY: destroy the stream under the lock; no callback runs after.
        unsafe {
            if !d.stream.is_null() {
                (api.stream_destroy)(d.stream);
            }
        }
        core.unlock();
        drop(core);
        // SAFETY: the stream (the only user of `data` / `hook`) is gone.
        unsafe { drop(Box::from_raw(data)) };
        drop(hook);
        drop(params);
        if let Some(k) = keep {
            k();
        }
    });
    match rx.recv_timeout(Duration::from_secs(12)) {
        Ok(Ok(())) => Ok(live),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("no picture from PipeWire".into()),
    }
}

/// A capture from the session's PipeWire daemon without a portal (tests).
#[cfg(test)]
pub fn capture_node(target: Option<u32>) -> Result<Live, String> {
    capture(None, target, true, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_match_pipewire() {
        // From the PipeWire 1.0 headers (gcc on x86_64).
        assert_eq!(std::mem::size_of::<PwBuffer>(), 40);
        assert_eq!(std::mem::size_of::<SpaBuffer>(), 24);
        assert_eq!(std::mem::size_of::<SpaData>(), 40);
        assert_eq!(std::mem::offset_of!(SpaData, data), 24);
        assert_eq!(std::mem::offset_of!(SpaData, chunk), 32);
        assert_eq!(std::mem::size_of::<SpaChunk>(), 16);
        assert_eq!(std::mem::size_of::<StreamEvents>(), 96);
        assert_eq!(std::mem::offset_of!(StreamEvents, state_changed), 16);
        assert_eq!(std::mem::offset_of!(StreamEvents, param_changed), 40);
        assert_eq!(std::mem::offset_of!(StreamEvents, process), 64);
        assert_eq!(std::mem::size_of::<SpaHook>(), 48);
        assert_eq!(std::mem::size_of::<RegistryEvents>(), 24);
        assert_eq!(std::mem::offset_of!(CoreMethods, get_registry), 48);
        assert_eq!(std::mem::offset_of!(RegistryMethods, add_listener), 8);
        assert_eq!(std::mem::size_of::<SpaInterface>(), 32);
    }

    #[test]
    fn enum_format_parses_back() {
        let raw = Pod::enum_format(false);
        assert_eq!(raw.len() % 8, 0);
        let n = parse_format(&raw).unwrap();
        // The choices' defaults.
        assert_eq!(
            (n.width, n.height, n.format, n.mjpg),
            (1280, 720, FMT_BGRX, false)
        );
        let mjpg = parse_format(&Pod::enum_format(true)).unwrap();
        assert!(mjpg.mjpg);
        assert!(parse_format(&[0; 8]).is_none());
        assert!(parse_format(&[]).is_none());
    }

    /// Against a running PipeWire + WirePlumber with a `Video/Source`
    /// named "Test Camera" (videotestsrc); set FERROCHAT_PW_TEST=1 to run.
    #[test]
    fn live_capture_from_a_test_source() {
        if std::env::var_os("FERROCHAT_PW_TEST").is_none() {
            return;
        }
        let nodes = list_nodes(None).unwrap();
        let (id, _) = nodes
            .iter()
            .find(|(_, n)| n == "Test Camera")
            .expect("test source listed");
        let live = capture_node(Some(*id)).expect("capture");
        let start = Instant::now();
        let mut frames = 0;
        while start.elapsed() < Duration::from_secs(3) {
            if let Some(f) = live.latest() {
                assert!(f.w >= 2 && f.h >= 2);
                frames += 1;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(frames > 10, "{frames} frames");
        drop(live);
    }

    #[test]
    fn negotiated_buffers_convert() {
        let n = Negotiated {
            mjpg: false,
            format: FMT_BGRX,
            width: 4,
            height: 2,
        };
        let f = convert(n, &[255, 255, 255, 0].repeat(8), 16).unwrap();
        assert_eq!(f.y[0], 235);
        assert!(convert(n, &[0; 10], 16).is_none());
    }
}
