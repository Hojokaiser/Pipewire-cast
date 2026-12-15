//! A minimal Cast v2 sender: TLS to port 8009, length-prefixed protobuf `CastMessage` frames with JSON payloads.
//! It launches the Default Media Receiver and LOADs our HTTP stream, as VLC's Chromecast output does.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::{json, Value};

pub const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
const SENDER: &str = "sender-0";
const RECEIVER: &str = "receiver-0";

/// How a session ended.
#[derive(Debug)]
pub enum End {
    /// we were asked to stop and released the device
    Stopped,
    /// someone else started something on the device
    TakenOver,
    Failed(String),
}

/// What to play.
pub struct Media { pub url: String, pub content_type: String, pub title: String, pub hls: bool }

/// Cast devices use self-signed certificates; like every Cast sender we don't check them.
#[derive(Debug)]
struct AnyCert(Vec<SignatureScheme>);
impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(&self, _: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> { Ok(ServerCertVerified::assertion()) }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> { Ok(HandshakeSignatureValid::assertion()) }
    fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> { Ok(HandshakeSignatureValid::assertion()) }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> { self.0.clone() }
}

fn tls_config() -> Arc<ClientConfig> {
    static CFG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        // ring, not aws-lc: it builds without cmake. Post-quantum key exchange doesn't matter for a speaker on the LAN.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let schemes = provider.signature_verification_algorithms.supported_schemes();
        Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("TLS versions")
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCert(schemes)))
                .with_no_client_auth(),
        )
    })
    .clone()
}

pub struct Msg { pub source: String, pub namespace: String, pub payload: Value }

pub struct Conn { tls: StreamOwned<ClientConnection, TcpStream>, buf: Vec<u8> }

impl Conn {
    pub fn open(addr: SocketAddr) -> Result<Conn, String> {
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| format!("can't reach {addr}: {e}"))?;
        tcp.set_nodelay(true).ok();
        let mut tcp = tcp;
        tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
        let name = ServerName::IpAddress(addr.ip().into());
        let mut conn = ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
        // finish the handshake before the short read timeout, or a write could fail half-way through it
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp).map_err(|e| format!("secure connection to {addr} failed: {e}"))?;
        }
        tcp.set_read_timeout(Some(Duration::from_millis(250))).ok();
        Ok(Conn { tls: StreamOwned::new(conn, tcp), buf: Vec::new() })
    }

    pub fn send(&mut self, dest: &str, namespace: &str, payload: &Value) -> Result<(), String> {
        let body = encode(SENDER, dest, namespace, &payload.to_string());
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend(body);
        self.tls.write_all(&frame).and_then(|_| self.tls.flush()).map_err(|e| format!("connection lost: {e}"))
    }

    /// Next message, or None if nothing arrived within the read timeout.
    pub fn recv(&mut self) -> Result<Option<Msg>, String> {
        loop {
            if self.buf.len() >= 4 {
                let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
                if len > 1 << 20 { return Err("bad message from the device".into()); }
                if self.buf.len() >= 4 + len {
                    let m = decode(&self.buf[4..4 + len]);
                    self.buf.drain(..4 + len);
                    match m { Some(m) => return Ok(Some(m)), None => continue }
                }
            }
            let mut chunk = [0u8; 4096];
            match self.tls.read(&mut chunk) {
                Ok(0) => return Err("the device closed the connection".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
                Err(e) => return Err(format!("connection lost: {e}")),
            }
        }
    }
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 { out.push(b); break; }
        out.push(b | 0x80);
    }
}

fn field(out: &mut Vec<u8>, num: u64, s: &str) {
    varint(out, num << 3 | 2);
    varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// protobuf CastMessage: 1 protocol_version, 2 source_id, 3 destination_id, 4 namespace, 5 payload_type, 6 payload_utf8
fn encode(src: &str, dst: &str, ns: &str, payload: &str) -> Vec<u8> {
    let mut out = vec![0x08, 0x00];
    field(&mut out, 2, src);
    field(&mut out, 3, dst);
    field(&mut out, 4, ns);
    out.extend([0x28, 0x00]);
    field(&mut out, 6, payload);
    out
}

fn decode(mut b: &[u8]) -> Option<Msg> {
    fn read_varint(b: &mut &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&x, rest) = b.split_first()?;
            *b = rest;
            v |= ((x & 0x7f) as u64) << shift;
            if x & 0x80 == 0 { return Some(v); }
        }
        None
    }
    let (mut source, mut namespace, mut payload) = (String::new(), String::new(), String::new());
    while !b.is_empty() {
        let key = read_varint(&mut b)?;
        match key & 7 {
            0 => { read_varint(&mut b)?; }
            2 => {
                let len = read_varint(&mut b)? as usize;
                if len > b.len() { return None; }
                let s = String::from_utf8_lossy(&b[..len]).into_owned();
                b = &b[len..];
                match key >> 3 { 2 => source = s, 4 => namespace = s, 6 => payload = s, _ => {} }
            }
            _ => return None,
        }
    }
    // binary payloads (device auth) are of no interest here
    let payload = serde_json::from_str(&payload).unwrap_or(Value::Null);
    Some(Msg { source, namespace, payload })
}

/// Launches the Default Media Receiver on the device, plays `media`, and keeps the session alive until `stop`
/// is set (then the app is stopped and the device released), the device is taken over, or something fails.
/// `served` says how many seconds of audio a progressive stream has sent; it is used to report the delay.
pub fn session(addr: SocketAddr, media: &Media, stop: &AtomicBool, served: &dyn Fn() -> f64, log: &dyn Fn(&str)) -> End {
    match run(addr, media, stop, served, log) { Ok(e) => e, Err(e) => End::Failed(e) }
}

fn run(addr: SocketAddr, media: &Media, stop: &AtomicBool, served: &dyn Fn() -> f64, log: &dyn Fn(&str)) -> Result<End, String> {
    let mut c = Conn::open(addr)?;
    c.send(RECEIVER, NS_CONNECTION, &json!({ "type": "CONNECT" }))?;
    c.send(RECEIVER, NS_RECEIVER, &json!({ "type": "LAUNCH", "appId": DEFAULT_MEDIA_RECEIVER, "requestId": 1 }))?;
    let started = Instant::now();
    let mut ping = Instant::now();
    let mut heard = Instant::now();
    // set once our app runs: (transportId, sessionId)
    let mut app: Option<(String, String)> = None;
    let mut playing = false;
    // a few seconds after playback starts, ask for the play position once, to log how far behind the device plays
    let mut measure: Option<(Instant, i64)> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            if let Some((_, session)) = &app {
                let _ = c.send(RECEIVER, NS_RECEIVER, &json!({ "type": "STOP", "sessionId": session, "requestId": 3 }));
            }
            return Ok(End::Stopped);
        }
        if ping.elapsed() > Duration::from_secs(5) {
            c.send(RECEIVER, NS_HEARTBEAT, &json!({ "type": "PING" }))?;
            ping = Instant::now();
        }
        if heard.elapsed() > Duration::from_secs(20) { return Err("the device stopped answering".into()); }
        if app.is_none() && started.elapsed() > Duration::from_secs(20) { return Err("the device didn't start its media player".into()); }
        if let (Some((t, media_session)), Some((transport, _))) = (measure, &app) {
            if t.elapsed() > Duration::from_secs(6) {
                c.send(transport, NS_MEDIA, &json!({ "type": "GET_STATUS", "mediaSessionId": media_session, "requestId": 4 }))?;
                measure = None;
            }
        }
        let Some(m) = c.recv()? else { continue };
        heard = Instant::now();
        let ty = m.payload["type"].as_str().unwrap_or("");
        match (m.namespace.as_str(), ty) {
            (NS_HEARTBEAT, "PING") => c.send(&m.source, NS_HEARTBEAT, &json!({ "type": "PONG" }))?,
            (NS_RECEIVER, "RECEIVER_STATUS") => {
                let apps = m.payload["status"]["applications"].as_array().cloned().unwrap_or_default();
                match &app {
                    None => {
                        let Some(a) = apps.iter().find(|a| a["appId"] == DEFAULT_MEDIA_RECEIVER) else { continue };
                        let (Some(t), Some(s)) = (a["transportId"].as_str(), a["sessionId"].as_str()) else { continue };
                        c.send(t, NS_CONNECTION, &json!({ "type": "CONNECT" }))?;
                        c.send(t, NS_MEDIA, &json!({
                            "type": "LOAD", "requestId": 2, "sessionId": s, "autoplay": true,
                            "media": media_json(media),
                        }))?;
                        app = Some((t.to_string(), s.to_string()));
                    }
                    Some((_, ours)) => {
                        if !apps.iter().any(|a| a["sessionId"].as_str() == Some(ours)) { return Ok(End::TakenOver); }
                    }
                }
            }
            (NS_RECEIVER, "LAUNCH_ERROR") => return Err(format!("the device refused to start its media player: {}", m.payload["reason"])),
            (NS_MEDIA, "LOAD_FAILED" | "LOAD_CANCELLED" | "INVALID_REQUEST") => return Err(format!("the device refused the stream ({ty})")),
            (NS_MEDIA, "MEDIA_STATUS") => {
                let Some(s) = m.payload["status"].as_array().and_then(|s| s.first()) else { continue };
                if m.payload["requestId"] == 4 {
                    let pos = s["currentTime"].as_f64().unwrap_or(0.0);
                    let behind = match s["liveSeekableRange"]["end"].as_f64() {
                        // HLS: how far behind the newest piece it plays, plus the piece being made
                        Some(end) if media.hls => end - pos + crate::server::HLS_PIECE,
                        _ => served() - pos,
                    };
                    log(&format!("plays about {behind:.1} s behind"));
                }
                match s["playerState"].as_str() {
                    Some("PLAYING") if !playing => {
                        playing = true;
                        log(&format!("playing ({:.1} s after starting)", started.elapsed().as_secs_f64()));
                        measure = s["mediaSessionId"].as_i64().map(|id| (Instant::now(), id));
                    }
                    Some("IDLE") => match s["idleReason"].as_str() {
                        Some("INTERRUPTED") => return Ok(End::TakenOver),
                        Some(r) => return Err(format!("the device stopped playing ({r})")),
                        None => {}
                    },
                    _ => {}
                }
            }
            (NS_CONNECTION, "CLOSE") if app.as_ref().is_some_and(|(t, _)| *t == m.source) => return Ok(End::TakenOver),
            _ => {}
        }
    }
}

fn media_json(media: &Media) -> Value {
    let mut v = json!({
        "contentId": media.url, "contentType": media.content_type, "streamType": "LIVE",
        "metadata": { "metadataType": 0, "title": media.title },
    });
    if media.hls { v["hlsSegmentFormat"] = "fmp4".into(); }
    v
}

#[cfg(test)]
mod tests {
    #[test]
    fn frame_round_trip() {
        let b = super::encode("sender-0", "receiver-0", super::NS_HEARTBEAT, r#"{"type":"PING"}"#);
        let m = super::decode(&b).unwrap();
        assert_eq!(m.source, "sender-0");
        assert_eq!(m.namespace, super::NS_HEARTBEAT);
        assert_eq!(m.payload["type"], "PING");
    }
}
