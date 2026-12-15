//! libpipewire, loaded at run time: just enough to create sink nodes and read the audio sent to them.
//! Loading it with dlopen means no -dev packages to build and no link to one PipeWire version.
//! The structs here mirror PipeWire's stable C ABI (pw_stream_events v2, pw_buffer, spa_buffer, spa_data).

use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::OnceLock;

use libloading::Library;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// bytes per frame: 2 channels of signed 16-bit little endian
pub const FRAME: usize = 4;

type P = *mut c_void;

#[repr(C)]
struct SpaHook { link: [P; 2], cb: [P; 2], removed: P, priv_: P }

#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: P,
    state_changed: Option<unsafe extern "C" fn(P, c_int, c_int, *const c_char)>,
    control_info: P,
    io_changed: P,
    param_changed: P,
    add_buffer: P,
    remove_buffer: P,
    process: Option<unsafe extern "C" fn(P)>,
    drained: P,
    command: P,
    trigger_done: P,
}

#[repr(C)]
struct PwBuffer { buffer: *mut SpaBuffer }
#[repr(C)]
struct SpaBuffer { n_metas: u32, n_datas: u32, metas: P, datas: *mut SpaData }
#[repr(C)]
struct SpaData { type_: u32, flags: u32, fd: i64, mapoffset: u32, maxsize: u32, data: P, chunk: *mut SpaChunk }
#[repr(C)]
struct SpaChunk { offset: u32, size: u32, stride: i32, flags: i32 }

struct Api {
    _lib: Library,
    init: unsafe extern "C" fn(*mut c_int, *mut c_void),
    thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> P,
    thread_loop_get_loop: unsafe extern "C" fn(P) -> P,
    thread_loop_start: unsafe extern "C" fn(P) -> c_int,
    thread_loop_lock: unsafe extern "C" fn(P),
    thread_loop_unlock: unsafe extern "C" fn(P),
    context_new: unsafe extern "C" fn(P, P, usize) -> P,
    context_connect: unsafe extern "C" fn(P, P, usize) -> P,
    properties_new: unsafe extern "C" fn(*const c_char, ...) -> P,
    properties_set: unsafe extern "C" fn(P, *const c_char, *const c_char) -> c_int,
    stream_new: unsafe extern "C" fn(P, *const c_char, P) -> P,
    stream_add_listener: unsafe extern "C" fn(P, *mut SpaHook, *const StreamEvents, P),
    stream_connect: unsafe extern "C" fn(P, u32, u32, u32, *mut *const c_void, u32) -> c_int,
    stream_dequeue_buffer: unsafe extern "C" fn(P) -> *mut PwBuffer,
    stream_queue_buffer: unsafe extern "C" fn(P, *mut PwBuffer) -> c_int,
    stream_destroy: unsafe extern "C" fn(P),
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = Library::new("libpipewire-0.3.so.0").map_err(|e| format!("PipeWire's library isn't installed ({e})"))?;
        macro_rules! sym { ($n:literal) => { *lib.get($n).map_err(|e| format!("PipeWire is too old ({e})"))? } }
        Ok(Api {
            init: sym!("pw_init"),
            thread_loop_new: sym!("pw_thread_loop_new"),
            thread_loop_get_loop: sym!("pw_thread_loop_get_loop"),
            thread_loop_start: sym!("pw_thread_loop_start"),
            thread_loop_lock: sym!("pw_thread_loop_lock"),
            thread_loop_unlock: sym!("pw_thread_loop_unlock"),
            context_new: sym!("pw_context_new"),
            context_connect: sym!("pw_context_connect"),
            properties_new: sym!("pw_properties_new"),
            properties_set: sym!("pw_properties_set"),
            stream_new: sym!("pw_stream_new"),
            stream_add_listener: sym!("pw_stream_add_listener"),
            stream_connect: sym!("pw_stream_connect"),
            stream_dequeue_buffer: sym!("pw_stream_dequeue_buffer"),
            stream_queue_buffer: sym!("pw_stream_queue_buffer"),
            stream_destroy: sym!("pw_stream_destroy"),
            _lib: lib,
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn cstr(s: &str) -> CString { CString::new(s.replace('\0', "")).unwrap() }

/// The connection to the PipeWire daemon, with its own loop thread.
pub struct PipeWire { api: &'static Api, tl: P, core: P }
unsafe impl Send for PipeWire {}
unsafe impl Sync for PipeWire {}

struct Locked<'a>(&'a PipeWire);
impl Drop for Locked<'_> { fn drop(&mut self) { unsafe { (self.0.api.thread_loop_unlock)(self.0.tl) } } }

impl PipeWire {
    pub fn connect() -> Result<PipeWire, String> {
        let api = api()?;
        unsafe {
            (api.init)(std::ptr::null_mut(), std::ptr::null_mut());
            let name = cstr("pipewire-cast");
            let tl = (api.thread_loop_new)(name.as_ptr(), std::ptr::null());
            if tl.is_null() { return Err("PipeWire: can't make a loop".into()); }
            let ctx = (api.context_new)((api.thread_loop_get_loop)(tl), std::ptr::null_mut(), 0);
            if ctx.is_null() { return Err("PipeWire: can't make a context".into()); }
            if (api.thread_loop_start)(tl) < 0 { return Err("PipeWire: can't start its loop".into()); }
            (api.thread_loop_lock)(tl);
            let core = (api.context_connect)(ctx, std::ptr::null_mut(), 0);
            (api.thread_loop_unlock)(tl);
            if core.is_null() { return Err("PipeWire isn't running".into()); }
            Ok(PipeWire { api, tl, core })
        }
    }

    fn lock(&self) -> Locked<'_> { unsafe { (self.api.thread_loop_lock)(self.tl) }; Locked(self) }

    /// Creates an Audio/Sink node. `on_audio` gets interleaved S16LE stereo at 48 kHz, on PipeWire's loop thread.
    pub fn sink(&self, node_name: &str, description: &str, on_audio: Box<dyn FnMut(&[u8]) + Send>) -> Result<Sink<'_>, String> {
        let a = self.api;
        let _g = self.lock();
        unsafe {
            let props = (a.properties_new)(std::ptr::null::<c_char>());
            for (k, v) in [
                ("media.class", "Audio/Sink"),
                ("media.type", "Audio"),
                ("media.category", "Playback"),
                ("node.name", node_name),
                ("node.description", description),
                ("node.want-driver", "true"),
                ("device.icon-name", "audio-speakers"),
                // lower than real sound cards, so a Cast speaker is never picked as the default by itself
                ("priority.session", "500"),
                ("priority.driver", "500"),
                ("audio.channels", "2"),
                ("audio.position", "[ FL FR ]"),
            ] {
                let (k, v) = (cstr(k), cstr(v));
                (a.properties_set)(props, k.as_ptr(), v.as_ptr());
            }
            let name = cstr(node_name);
            let stream = (a.stream_new)(self.core, name.as_ptr(), props);
            if stream.is_null() { return Err("PipeWire refused to make the output".into()); }
            let mut inner = Box::new(Inner {
                hook: std::mem::zeroed(),
                events: StreamEvents {
                    version: 2,
                    destroy: std::ptr::null_mut(),
                    state_changed: Some(on_state),
                    control_info: std::ptr::null_mut(),
                    io_changed: std::ptr::null_mut(),
                    param_changed: std::ptr::null_mut(),
                    add_buffer: std::ptr::null_mut(),
                    remove_buffer: std::ptr::null_mut(),
                    process: Some(on_process),
                    drained: std::ptr::null_mut(),
                    command: std::ptr::null_mut(),
                    trigger_done: std::ptr::null_mut(),
                },
                api: a,
                stream,
                name: description.to_string(),
                on_audio,
            });
            let ip: *mut Inner = &mut *inner;
            (a.stream_add_listener)(stream, &mut (*ip).hook, &(*ip).events, ip as P);
            let pod = format_pod();
            let mut params = [pod.as_ptr() as *const c_void];
            // PW_DIRECTION_INPUT, PW_ID_ANY, MAP_BUFFERS; no AUTOCONNECT: apps link to us, as with module-raop-sink
            let r = (a.stream_connect)(stream, 0, u32::MAX, 1 << 2, params.as_mut_ptr(), 1);
            if r < 0 {
                (a.stream_destroy)(stream);
                return Err(format!("PipeWire refused to start the output (error {r})"));
            }
            Ok(Sink { pw: self, inner })
        }
    }
}

struct Inner {
    hook: SpaHook,
    events: StreamEvents,
    api: &'static Api,
    stream: P,
    name: String,
    on_audio: Box<dyn FnMut(&[u8]) + Send>,
}

/// One sink node; removed from PipeWire when dropped.
pub struct Sink<'a> { pw: &'a PipeWire, inner: Box<Inner> }
unsafe impl Send for Sink<'_> {}

impl Drop for Sink<'_> {
    fn drop(&mut self) {
        let _g = self.pw.lock();
        unsafe { (self.inner.api.stream_destroy)(self.inner.stream) }
    }
}

unsafe extern "C" fn on_state(data: P, _old: c_int, state: c_int, error: *const c_char) {
    let me = &*(data as *const Inner);
    if state == -1 {
        let e = if error.is_null() { "unknown error".into() } else { std::ffi::CStr::from_ptr(error).to_string_lossy() };
        // PipeWire went away or broke the node: quit, the systemd service starts us again
        eprintln!("PipeWire error on \"{}\": {e}; quitting", me.name);
        std::process::exit(1);
    }
}

unsafe extern "C" fn on_process(data: P) {
    let me = &mut *(data as *mut Inner);
    let b = (me.api.stream_dequeue_buffer)(me.stream);
    if b.is_null() { return; }
    let sb = (*b).buffer;
    if !sb.is_null() && (*sb).n_datas > 0 {
        let d = &*(*sb).datas;
        if !d.data.is_null() && !d.chunk.is_null() && d.maxsize > 0 {
            let c = &*d.chunk;
            let off = (c.offset % d.maxsize) as usize;
            let len = (c.size as usize).min(d.maxsize as usize - off);
            let bytes = std::slice::from_raw_parts((d.data as *const u8).add(off), len - len % FRAME);
            if !bytes.is_empty() { (me.on_audio)(bytes); }
        }
    }
    (me.api.stream_queue_buffer)(me.stream, b);
}

/// SPA_PARAM_EnumFormat object: audio/raw, S16LE, 48 kHz, 2 channels, FL FR.
fn format_pod() -> Vec<u64> {
    const ID: u32 = 3;
    const INT: u32 = 4;
    const ARRAY: u32 = 13;
    const OBJECT: u32 = 15;
    let mut body: Vec<u32> = vec![0x40003 /* Format */, 3 /* EnumFormat */];
    let mut prop = |key: u32, ty: u32, vals: &[u32]| {
        body.extend([key, 0]);
        if ty == ARRAY {
            body.extend([8 + 4 * vals.len() as u32, ARRAY, 4, ID]);
            body.extend(vals);
            if vals.len() % 2 == 1 { body.push(0); }
        } else {
            body.extend([4, ty, vals[0], 0]);
        }
    };
    prop(1, ID, &[1]); // mediaType audio
    prop(2, ID, &[1]); // mediaSubtype raw
    prop(0x10001, ID, &[0x103]); // format S16_LE
    prop(0x10003, INT, &[RATE]);
    prop(0x10004, INT, &[CHANNELS]);
    prop(0x10005, ARRAY, &[3, 4]); // FL FR
    let mut words = vec![(body.len() * 4) as u32, OBJECT];
    words.extend(body);
    words.chunks(2).map(|w| w[0] as u64 | (*w.get(1).unwrap_or(&0) as u64) << 32).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn pod_is_aligned_and_sized() {
        let p = super::format_pod();
        let size = (p[0] & 0xffff_ffff) as usize;
        assert_eq!(size + 8, p.len() * 8);
        assert_eq!(p[0] >> 32, 15);
    }
}
