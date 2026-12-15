//! The HTTP server the Cast devices pull their audio from.
//!
//! Two kinds of stream, both live:
//! * HLS (preferred): FFmpeg turns the audio into AAC in half-second pieces; the device plays ~1-2 s behind.
//! * WAV: one endless file. Needs nothing else, but the device's player buffers ~9 s before it starts.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::pw::{CHANNELS, FRAME, RATE};

/// Below this a sample counts as silence (about -72 dBFS), so dither or noise doesn't keep a speaker busy.
const QUIET: u16 = 8;
/// Length of one HLS piece in seconds. Shorter means less delay but more requests.
pub const HLS_PIECE: f64 = 0.5;
const HLS_BITRATE: &str = "256k";

fn debug() -> bool { std::env::var_os("PIPEWIRE_CAST_DEBUG").is_some() }

/// The audio of one sink, handed to everything that streams it (HTTP clients, the encoder).
#[derive(Default)]
pub struct Hub {
    clients: Mutex<Vec<SyncSender<Arc<[u8]>>>>,
    last_loud: Mutex<Option<Instant>>,
    /// audio bytes sent on the newest WAV connection, to estimate how far the device lags behind
    served: AtomicU64,
}

impl Hub {
    /// Called from PipeWire's loop with each period of audio.
    pub fn push(&self, pcm: &[u8]) {
        if pcm.chunks_exact(2).any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > QUIET) {
            *self.last_loud.lock().unwrap() = Some(Instant::now());
        }
        let mut clients = self.clients.lock().unwrap();
        if clients.is_empty() { return; }
        let data: Arc<[u8]> = pcm.into();
        // a client that can't keep up loses this period; one that went away is dropped
        clients.retain(|c| !matches!(c.try_send(data.clone()), Err(TrySendError::Disconnected(_))));
    }

    /// How long ago something audible was played to the sink.
    pub fn since_loud(&self) -> Duration { self.last_loud.lock().unwrap().map_or(Duration::MAX, |t| t.elapsed()) }

    /// Seconds of audio sent to the device on its current WAV connection.
    pub fn served_seconds(&self) -> f64 { self.served.load(Ordering::Relaxed) as f64 / (RATE as usize * FRAME) as f64 }

    fn subscribe(&self) -> Receiver<Arc<[u8]>> {
        let (tx, rx) = sync_channel(64);
        self.clients.lock().unwrap().push(tx);
        rx
    }
}

/// Feeds `out` with the hub's audio in real time, filling gaps (sink suspended, app paused) with silence,
/// so the device never runs dry. Returns when `out` fails or the hub is gone.
fn pump(rx: Receiver<Arc<[u8]>>, mut out: impl FnMut(&[u8]) -> std::io::Result<()>) {
    let gap = Duration::from_millis(100);
    let silence = vec![0u8; (RATE as usize * FRAME) / 10];
    loop {
        let r = match rx.recv_timeout(gap) {
            Ok(d) => out(&d),
            Err(RecvTimeoutError::Timeout) => out(&silence),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if r.is_err() { return; }
    }
}

fn hubs() -> &'static Mutex<HashMap<String, Arc<Hub>>> {
    static H: OnceLock<Mutex<HashMap<String, Arc<Hub>>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Makes the streams of `key` available.
pub fn publish(key: &str) -> Arc<Hub> { hubs().lock().unwrap().entry(key.to_string()).or_default().clone() }

pub fn unpublish(key: &str) { hubs().lock().unwrap().remove(key); }

pub fn wav_path(key: &str) -> String { format!("/stream/{key}.wav") }
pub fn hls_path(key: &str) -> String { format!("/hls/{key}/live.m3u8") }

/// This PC's address as seen from `peer`: the one the device can reach us on.
pub fn local_ip_for(peer: IpAddr) -> Option<IpAddr> {
    let s = UdpSocket::bind(if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).ok()?;
    s.connect((peer, 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn hls_root() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("pipewire-cast")
}

/// FFmpeg making HLS pieces of one device's audio while a session runs; stops and cleans up when dropped.
pub struct Encoder { child: Child, dir: PathBuf }

impl Encoder {
    pub fn start(key: &str, hub: &Hub) -> Result<Encoder, String> {
        let dir = hls_root().join(key);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "s16le", "-ar", &RATE.to_string(), "-ac", &CHANNELS.to_string(), "-i", "pipe:0"])
            .args(["-c:a", "aac", "-b:a", HLS_BITRATE])
            .args(["-f", "hls", "-hls_time", &HLS_PIECE.to_string(), "-hls_list_size", "8", "-hls_delete_threshold", "4"])
            .args(["-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4"])
            .args(["-hls_flags", "delete_segments+independent_segments+omit_endlist+temp_file"])
            .arg("-hls_segment_filename").arg(dir.join("s%d.m4s"))
            .arg(dir.join("live.m3u8"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("can't start ffmpeg: {e}"))?;
        let stdin: ChildStdin = child.stdin.take().unwrap();
        let rx = hub.subscribe();
        std::thread::Builder::new().name("encoder".into()).spawn(move || {
            let mut stdin = stdin;
            pump(rx, |d| stdin.write_all(d));
        }).map_err(|e| e.to_string())?;
        Ok(Encoder { child, dir })
    }

    /// Waits until the playlist has a few pieces, so the device finds something to play right away.
    pub fn wait_ready(&mut self) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if let Ok(Some(s)) = self.child.try_wait() { return Err(format!("ffmpeg stopped ({s})")); }
            let pieces = std::fs::read_to_string(self.dir.join("live.m3u8")).map_or(0, |p| p.matches("#EXTINF").count());
            if pieces >= 2 { return Ok(()); }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("ffmpeg made no audio".into())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn start(port: u16) -> std::io::Result<u16> {
    let l = TcpListener::bind(("0.0.0.0", port))?;
    let port = l.local_addr()?.port();
    std::thread::Builder::new().name("http".into()).spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || { let _ = serve(c); });
        }
    })?;
    Ok(port)
}

fn wav_header() -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend(b"RIFF");
    h.extend(u32::MAX.to_le_bytes()); // endless
    h.extend(b"WAVEfmt ");
    h.extend(16u32.to_le_bytes());
    h.extend(1u16.to_le_bytes()); // PCM
    h.extend((CHANNELS as u16).to_le_bytes());
    h.extend(RATE.to_le_bytes());
    h.extend((RATE * FRAME as u32).to_le_bytes());
    h.extend((FRAME as u16).to_le_bytes());
    h.extend(16u16.to_le_bytes());
    h.extend(b"data");
    h.extend(u32::MAX.to_le_bytes());
    h
}

const COMMON: &str = "Cache-Control: no-cache, no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n";

fn not_found(c: &mut TcpStream) -> std::io::Result<()> {
    c.write_all(format!("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n{COMMON}\r\n").as_bytes())
}

fn serve(mut c: TcpStream) -> std::io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.set_write_timeout(Some(Duration::from_secs(10)))?;
    c.set_nodelay(true)?;
    let mut lines = BufReader::new(c.try_clone()?).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    while let Some(l) = lines.next().transpose()? { if l.is_empty() { break; } }
    if debug() { eprintln!("http {}: {request}", c.peer_addr()?); }
    let mut parts = request.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if method == "OPTIONS" {
        return c.write_all(format!("HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Methods: GET, HEAD\r\nAccess-Control-Allow-Headers: *\r\n{COMMON}\r\n").as_bytes());
    }
    if method != "GET" && method != "HEAD" { return not_found(&mut c); }
    let target = target.split('?').next().unwrap_or("");

    if let Some(rest) = target.strip_prefix("/hls/") {
        let Some((key, file)) = rest.split_once('/') else { return not_found(&mut c) };
        let safe = |s: &str| !s.is_empty() && !s.starts_with('.') && s.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch));
        if !safe(key) || !safe(file) || !hubs().lock().unwrap().contains_key(key) { return not_found(&mut c); }
        let Ok(body) = std::fs::read(hls_root().join(key).join(file)) else { return not_found(&mut c) };
        let ty = if file.ends_with(".m3u8") { "application/vnd.apple.mpegurl" } else { "audio/mp4" };
        c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n{COMMON}\r\n", body.len()).as_bytes())?;
        if method == "GET" { c.write_all(&body)?; }
        return Ok(());
    }

    let hub = target.strip_prefix("/stream/").and_then(|k| k.strip_suffix(".wav")).and_then(|k| hubs().lock().unwrap().get(k).cloned());
    let Some(hub) = hub else { return not_found(&mut c) };
    c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n{COMMON}\r\n").as_bytes())?;
    if method == "HEAD" { return Ok(()); }
    let rx = hub.subscribe();
    hub.served.store(0, Ordering::Relaxed);
    c.write_all(&wav_header())?;
    pump(rx, |d| {
        c.write_all(d)?;
        hub.served.fetch_add(d.len() as u64, Ordering::Relaxed);
        Ok(())
    });
    Ok(())
}
