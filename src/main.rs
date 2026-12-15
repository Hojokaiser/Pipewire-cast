//! pipewire-cast: every Google Cast device on the network as a PipeWire audio output.

mod cast;
mod discovery;
mod pw;
mod server;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use discovery::{Device, Event};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// a device that stopped announcing itself keeps its output this long, so a short Wi-Fi hiccup
/// doesn't throw the apps playing on it over to another output
const LOST_GRACE: Duration = Duration::from_secs(90);
/// after a failed attempt, wait this long before trying the device again
const RETRY: Duration = Duration::from_secs(10);

static QUIT: AtomicBool = AtomicBool::new(false);

macro_rules! log { ($($t:tt)*) => { eprintln!($($t)*) } }

#[derive(Clone)]
struct Config { port: u16, idle: Duration, hide: Vec<String>, format: Format }

/// How the audio is sent to the devices.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    /// AAC in half-second HLS pieces, made by FFmpeg: about 1-2 s behind
    Hls,
    /// one endless WAV file: needs nothing else, but the devices buffer about 9 s of it
    Wav,
}

impl Default for Config {
    fn default() -> Self { Config { port: 8765, idle: Duration::from_secs(15), hide: Vec::new(), format: Format::Hls } }
}

fn home() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into()) }
fn xdg(var: &str, fallback: &str) -> PathBuf { std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(fallback)) }
fn config_path() -> PathBuf { xdg("XDG_CONFIG_HOME", ".config").join("pipewire-cast/config.toml") }

/// Reads the few `key = value` lines of config.toml; anything missing keeps its default.
fn load_config() -> Config {
    let mut c = Config::default();
    let Ok(text) = std::fs::read_to_string(config_path()) else { return c };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "port" => c.port = v.parse().unwrap_or(c.port),
            "idle_seconds" => c.idle = v.parse().map(Duration::from_secs).unwrap_or(c.idle),
            "format" => match v.trim_matches('"') {
                "hls" | "aac" => c.format = Format::Hls,
                "wav" => c.format = Format::Wav,
                v => log!("config.toml: unknown format \"{v}\" (use \"hls\" or \"wav\")"),
            },
            "hide" => c.hide = v.trim_matches(['[', ']']).split(',').map(|s| s.trim().trim_matches('"').to_string()).filter(|s| !s.is_empty()).collect(),
            k => log!("config.toml: unknown setting \"{k}\""),
        }
    }
    c
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        None | Some("run") => run(),
        Some("list") => list(),
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("--version" | "-V") => { println!("pipewire-cast {VERSION}"); Ok(()) }
        Some("help" | "--help" | "-h") => { usage(); Ok(()) }
        Some(other) => { usage(); Err(format!("unknown command \"{other}\"")) }
    };
    if let Err(e) = r {
        log!("pipewire-cast: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    println!(
        "pipewire-cast {VERSION}: Google Cast speakers, groups and TVs as PipeWire audio outputs\n\n\
         pipewire-cast            run (outputs appear while it runs)\n\
         pipewire-cast list       show the Cast devices on the network and quit\n\
         pipewire-cast install    start it automatically at login (systemd user service)\n\
         pipewire-cast uninstall  undo install\n\n\
         Settings (optional): {}",
        config_path().display()
    );
}

fn list() -> Result<(), String> {
    let (tx, rx) = channel();
    let d = discovery::browse(tx)?;
    let end = Instant::now() + Duration::from_secs(4);
    let mut seen = HashMap::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Event::Found(dev)) => { seen.insert(dev.id.clone(), dev); }
            Ok(Event::Lost(_)) => {}
            Err(_) => break,
        }
    }
    let _ = d.shutdown();
    let mut all: Vec<_> = seen.into_values().collect();
    all.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    if all.is_empty() { println!("No Cast devices found."); }
    for d in all { println!("{:<32} {:<24} {}", d.name, d.model, d.addr); }
    Ok(())
}

extern "C" fn on_signal(_: libc::c_int) { QUIT.store(true, Ordering::Relaxed); }

/// Shared between the main loop and one device's control thread.
struct Ctl {
    dev: Mutex<Device>,
    hub: Arc<server::Hub>,
    key: String,
    quit: AtomicBool,
}

struct Entry {
    ctl: Arc<Ctl>,
    thread: JoinHandle<()>,
    _sink: pw::Sink<'static>,
    lost_at: Option<Instant>,
}

fn key_for(id: &str) -> String { id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>().to_lowercase() }

fn run() -> Result<(), String> {
    let mut cfg = load_config();
    if cfg.format == Format::Hls && !server::ffmpeg_available() {
        log!("FFmpeg isn't installed, so the audio goes out as WAV: that works, but the speakers play about 9 s late. Install ffmpeg for about 1-2 s.");
        cfg.format = Format::Wav;
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let pw: &'static pw::PipeWire = Box::leak(Box::new(pw::PipeWire::connect()?));
    let port = server::start(cfg.port).map_err(|e| format!("can't open network port {} ({e}); change \"port\" in {}", cfg.port, config_path().display()))?;
    let (tx, rx) = channel();
    let _mdns = discovery::browse(tx)?;
    log!("pipewire-cast {VERSION}: looking for Cast devices; streams ({:?}) are served on port {port}", cfg.format);
    let title = std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "Linux".into());
    let mut devices: HashMap<String, Entry> = HashMap::new();
    while !QUIT.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Event::Found(d)) => {
                if cfg.hide.iter().any(|h| h.eq_ignore_ascii_case(&d.name)) { continue; }
                if let Some(e) = devices.get_mut(&d.id) {
                    let mut cur = e.ctl.dev.lock().unwrap();
                    if *cur != d { log!("{}: now at {}", d.name, d.addr); *cur = d; }
                    e.lost_at = None;
                    continue;
                }
                let key = key_for(&d.id);
                let hub = server::publish(&key);
                let h = hub.clone();
                let sink = match pw.sink(&format!("cast_output.{key}"), &format!("{} (Cast)", d.name), Box::new(move |pcm| h.push(pcm))) {
                    Ok(s) => s,
                    Err(e) => { log!("{}: {e}", d.name); server::unpublish(&key); continue; }
                };
                log!("{}: added ({}, {})", d.name, if d.model.is_empty() { "Cast device" } else { &d.model }, d.addr);
                let ctl = Arc::new(Ctl { dev: Mutex::new(d.clone()), hub, key, quit: AtomicBool::new(false) });
                let (c, cfg, title) = (ctl.clone(), cfg.clone(), title.clone());
                let thread = std::thread::Builder::new().name("device".into()).spawn(move || control(c, cfg, port, title)).map_err(|e| e.to_string())?;
                devices.insert(d.id, Entry { ctl, thread, _sink: sink, lost_at: None });
            }
            Ok(Event::Lost(id)) => {
                if let Some(e) = devices.get_mut(&id) { e.lost_at.get_or_insert_with(Instant::now); }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("network search stopped".into()),
        }
        let gone: Vec<String> = devices
            .iter()
            .filter(|(_, e)| e.lost_at.is_some_and(|t| t.elapsed() > LOST_GRACE) && e.ctl.hub.since_loud() > cfg.idle)
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            let e = devices.remove(&id).unwrap();
            log!("{}: gone from the network, output removed", e.ctl.dev.lock().unwrap().name);
            remove(e);
        }
    }
    log!("stopping");
    for (_, e) in devices.drain() { remove(e); }
    Ok(())
}

fn remove(e: Entry) {
    e.ctl.quit.store(true, Ordering::Relaxed);
    let _ = e.thread.join();
    server::unpublish(&e.ctl.key);
}

struct Running { stop: Arc<AtomicBool>, thread: JoinHandle<cast::End> }

/// One device: starts a Cast session when sound arrives on its sink and ends it after `idle` of silence.
fn control(ctl: Arc<Ctl>, cfg: Config, port: u16, title: String) {
    let name = || ctl.dev.lock().unwrap().name.clone();
    let mut session: Option<Running> = None;
    // someone else took the device over: leave it alone until our sink has been silent for a while
    let mut yielded = false;
    let mut retry_at = Instant::now();
    loop {
        let quit = ctl.quit.load(Ordering::Relaxed);
        let since_loud = ctl.hub.since_loud();
        match &session {
            Some(r) if r.thread.is_finished() => {
                let r = session.take().unwrap();
                match r.thread.join().unwrap_or(cast::End::Failed("crashed".into())) {
                    cast::End::Stopped => log!("{}: released", name()),
                    cast::End::TakenOver => { log!("{}: taken over by another app, leaving it alone", name()); yielded = true; }
                    cast::End::Failed(e) => { log!("{}: {e}", name()); retry_at = Instant::now() + RETRY; }
                }
            }
            Some(r) if quit || since_loud > cfg.idle => r.stop.store(true, Ordering::Relaxed),
            Some(_) => {}
            None if quit => return,
            None if yielded => yielded = since_loud < cfg.idle,
            None if since_loud < Duration::from_secs(1) && Instant::now() >= retry_at => {
                let dev = ctl.dev.lock().unwrap().clone();
                match server::local_ip_for(dev.addr.ip()) {
                    None => { log!("{}: no network route to {}", dev.name, dev.addr); retry_at = Instant::now() + RETRY; }
                    Some(ip) => {
                        let host = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
                        let hls = cfg.format == Format::Hls;
                        let (path, content_type) = if hls { (server::hls_path(&ctl.key), "application/x-mpegurl") } else { (server::wav_path(&ctl.key), "audio/wav") };
                        let media = cast::Media { url: format!("http://{host}:{port}{path}"), content_type: content_type.into(), title: title.clone(), hls };
                        log!("{}: sound arrived, casting {}", dev.name, media.url);
                        let stop = Arc::new(AtomicBool::new(false));
                        let (s, c) = (stop.clone(), ctl.clone());
                        let thread = std::thread::spawn(move || {
                            let n = dev.name.clone();
                            // the encoder lives exactly as long as the session
                            let _encoder = if hls {
                                match server::Encoder::start(&c.key, &c.hub).and_then(|mut e| e.wait_ready().map(|_| e)) {
                                    Ok(e) => Some(e),
                                    Err(e) => return cast::End::Failed(e),
                                }
                            } else { None };
                            cast::session(dev.addr, &media, &s, &|| c.hub.served_seconds(), &|m| log!("{n}: {m}"))
                        });
                        session = Some(Running { stop, thread });
                    }
                }
            }
            None => {}
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

const UNIT: &str = "pipewire-cast.service";

fn unit_path() -> PathBuf { xdg("XDG_CONFIG_HOME", ".config").join("systemd/user").join(UNIT) }
fn bin_path() -> PathBuf { home().join(".local/bin/pipewire-cast") }

fn systemctl(args: &[&str]) -> Result<(), String> {
    let ok = Command::new("systemctl").arg("--user").args(args).status().map_err(|e| format!("systemctl: {e}"))?.success();
    if ok { Ok(()) } else { Err(format!("systemctl --user {} failed", args.join(" "))) }
}

fn install() -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = bin_path();
    if me != bin {
        std::fs::create_dir_all(bin.parent().unwrap()).map_err(|e| e.to_string())?;
        // copy next to it and rename, so a running copy is never overwritten in place
        let tmp = bin.with_extension("new");
        std::fs::copy(&me, &tmp).and_then(|_| std::fs::rename(&tmp, &bin)).map_err(|e| format!("can't copy to {}: {e}", bin.display()))?;
    }
    let unit = format!(
        "[Unit]\nDescription=Google Cast devices as PipeWire audio outputs\nAfter=pipewire.service network-online.target\nWants=pipewire.service\n\n\
         [Service]\nExecStart={}\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
        bin.display()
    );
    let up = unit_path();
    std::fs::create_dir_all(up.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&up, unit).map_err(|e| format!("can't write {}: {e}", up.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", UNIT])?;
    systemctl(&["restart", UNIT])?;
    println!("Installed: pipewire-cast now runs in the background and starts at every login.\nProgram: {}\nService: {}", bin.display(), up.display());
    Ok(())
}

fn uninstall() -> Result<(), String> {
    let _ = systemctl(&["disable", "--now", UNIT]);
    let _ = std::fs::remove_file(unit_path());
    let _ = systemctl(&["daemon-reload"]);
    let _ = std::fs::remove_file(bin_path());
    println!("Removed: pipewire-cast no longer runs. Your settings in {} were kept.", config_path().display());
    Ok(())
}
