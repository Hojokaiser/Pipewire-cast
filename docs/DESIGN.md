# pipewire-cast: design proposal

Goal: every Google Cast device on the home network (Chromecast, Google/Nest speakers,
Cast groups, TVs and the SHIELD) shows up in PipeWire as an ordinary audio output
(`media.class = Audio/Sink`). Any Linux app can then play on it, picked in GNOME's sound
settings like any other speaker.

Status: agreed and built (version 0.1.0). The format and delay were changed by the test results; see
[What the tests showed](#what-the-tests-showed) at the end.

## What exists already

| Project | How it works | Why it is not enough |
|---|---|---|
| PipeWire 1.6 itself | Has sinks for AirPlay (`module-raop-sink`), Snapcast, ROC, RTP and pipes. **No Cast module.** | Nothing for Cast. `module-raop-sink` is the closest model: a sink node whose audio goes out over the network. |
| [P-Cast](https://pypi.org/project/p-cast/) (Python) | Null sink, then FFmpeg encodes it to HLS, then one Cast device plays it | About 3 s delay; one device at a time; needs Python and FFmpeg |
| [mkchromecast](https://github.com/muammar/mkchromecast) (Python) | Records the desktop sound, FFmpeg encodes it, then serves it to one device | Old, built around PulseAudio, one device at a time, needs a tray app |
| [chromecast_audio_router](https://codeberg.org/pvdm/chromecast-audio-gui) (PyQt) | Null sink plus `pactl move-sink-input` | A GUI wrapper with the same pipeline |

None of these makes **one sink per device, all the time** as a small native background program.
An [LWN thread](https://lwn.net/Articles/847972/) asking for Cast in PipeWire concluded the same thing:
a separate program that provides the sink.

## What VLC teaches

VLC's `stream_out/chromecast` is the reference for a sender that serves its own stream:

* **Control:** Cast v2 protocol, TLS on TCP port 8009. The device's certificate is self-signed, so the sender
  does not verify it. Each message is a 4-byte big-endian length followed by a protobuf `CastMessage`
  (`protocol_version`, `source_id`, `destination_id`, `namespace`, `payload_type`, `payload_utf8`).
  The JSON payloads go on these namespaces:
  * `…tp.connection` `CONNECT`
  * `…tp.heartbeat` `PING`/`PONG` about every 5 s
  * `…receiver` `LAUNCH` with app `CC1AD845` (Default Media Receiver), `GET_STATUS`, `SET_VOLUME`, `STOP`
  * `…media` `LOAD` with the `transportId` from the receiver status
* **Media:** VLC runs its own little HTTP server (port 8010) and sends `LOAD` with that URL.
  The device then *pulls* the stream. VLC transcodes to whatever the device accepts. Its history shows that
  Vorbis caused trouble and MP3 is the "always works" fallback.
* **Groups:** a Cast group is announced in mDNS as its own service, on a different port of the
  group's leader speaker. You talk to it exactly like a single device.

## Proposed design

```
 any app ──► PipeWire ──► "Kitchen speaker (Cast)"   (Audio/Sink node, one per device)
                              │ raw PCM
                              ▼
                       pipewire-cast  ── HTTP  /stream/<device>.wav ◄── device pulls audio
                              │
                              └─ Cast v2 over TLS :8009 ── LAUNCH CC1AD845, LOAD http://<this PC>:<port>/…
```

1. **Language: Rust**, the same toolchain as AudioDeck. A single binary.
2. **The sink:** a PipeWire *stream* with `media.class = Audio/Sink`. This is the same thing `module-raop-sink`
   and `pw-loopback` do internally, so it is a real sink that apps, GNOME settings, `pavucontrol` and AudioDeck all see.
   libpipewire is **loaded at run time** (dlopen, the way AudioDeck already loads libraries with `libloading`),
   instead of using the `pipewire` crate. That crate needs `libpipewire-0.3-dev`, `libclang-dev` and
   `pkg-config` installed to compile. Loading at run time needs **no extra system packages** to build, and the binary
   runs on any distribution that has PipeWire. The cost is about 300 lines of hand-written bindings for the
   few functions it uses (`pw_stream_*`, the main loop and the audio-format description).
3. **Discovery:** mDNS `_googlecast._tcp` with the pure-Rust `mdns-sd` crate, as in AudioDeck. It coexists with
   avahi. The TXT record gives `fn` (name), `md` (model), `id` and `ca` (capabilities). A sink appears when a device
   appears and goes away a while after the device stops answering. Groups are included automatically.
   Devices without audio output (none on this network) would be skipped.
4. **Only take over the speaker while something plays.** All sinks exist all the time, but a Cast session
   starts only when PipeWire actually sends audio to that sink. After about 15 s of silence or no app connected,
   pipewire-cast stops its session, so the speaker goes back to idle and Spotify Connect or voice commands work
   normally. If someone else takes over the speaker (for example from a phone), pipewire-cast notices
   (`RECEIVER_STATUS` shows another app) and does not grab it back until new sound arrives.
5. **Stream format:** the Default Media Receiver lists WAV (LPCM), FLAC, MP3, AAC, Vorbis and Opus. For an endless
   live stream:
   * **WAV/LPCM, 48 kHz, 16-bit stereo** first. There is no encoder, so it adds the least delay and the code stays
     tiny. The header says "unknown length" (`0xFFFFFFFF`), the trick pulseaudio-dlna and mkchromecast use.
     It is 1.5 Mbit/s per device, which is fine on a home network.
   * **FLAC** as the second choice (about half the data, still lossless), for Wi-Fi with many devices or if a
     device refuses endless WAV.
   * **MP3** last, as VLC does, only if some device accepts neither of the two.

   It is sent as `streamType: "LIVE"`, plain HTTP progressive (not HLS: HLS cuts audio into segments,
   which is where P-Cast's 3 s come from).
6. **Delay to expect:** roughly **1–2 s** on a single speaker and somewhat more on a group (groups add a sync buffer).
   That is fine for music, podcasts and notifications. It is not fine for lip-sync with video unless the player has
   an audio-delay setting. pipewire-cast will report its delay to PipeWire (node latency) so that players that respect
   it can compensate. The real numbers will be measured on your Nest Audio pair, a Mi speaker and a group.
7. **Volume:** first version: the PipeWire slider changes the audio level in software and the speaker's own volume
   is left alone. Later, optionally: the slider drives the speaker's real volume (`SET_VOLUME`) and follows it when you
   change it on the speaker or by voice.
8. **Network:** an HTTP server on one fixed port (default 8765, can be changed) that serves only the
   `/stream/<device>` URLs. The URL uses this PC's address on the network the device is on. If a firewall (ufw) is on,
   that one port must be allowed. The README will say how.
9. **Packaging:** **a plain binary plus a systemd *user* service** (`pipewire-cast.service`, started with the
   desktop session after PipeWire). `pipewire-cast install` sets the service up and `pipewire-cast uninstall` removes
   it; nothing needs root. A Flatpak is possible, but it is a poor fit for a program with no window that must run in the
   background from login. It can come later if wanted. A `.deb`/AUR package is a later option.
10. **Config:** optional `~/.config/pipewire-cast/config.toml`: port, format (`wav`/`flac`), devices to hide,
    idle timeout. Without the file, everything works with defaults.

## Code layout (first version)

```
src/main.rs        start-up, install/uninstall subcommands
src/pw.rs          run-time loaded libpipewire bindings + sink stream
src/discovery.rs   mDNS browse → device list
src/cast.rs        Cast v2 client: TLS, protobuf framing (hand-written, 6 fields), heartbeat, LAUNCH/LOAD/STOP
src/server.rs      HTTP server, WAV header, per-device ring buffer
```

Crates: `mdns-sd`, `rustls` (TLS, no OpenSSL needed), `serde_json`, `libloading`. No protobuf compiler is needed.

## First milestone ("done")

* Start `pipewire-cast` and a sink appears for every Cast device and group found.
* Choose one in GNOME sound settings, play anything: it sounds on that speaker.
* Stop playing and after the idle timeout the speaker is released.
* Tested here on: Nest Audio pair, a Mi Smart Speaker, a Cast group, the TV/SHIELD.

## What the tests showed

Measured on 2026-12-15 against a Mi Smart Speaker ("Living room") and a Nest Audio stereo pair ("TV pair").
The delay is how far behind the stream the speaker plays, from its own `MEDIA_STATUS` reports: `currentTime` against
the seconds sent (WAV) or the end of `liveSeekableRange` plus one piece (HLS).

| Stream | Result |
|---|---|
| Endless WAV, 48 kHz 16-bit, `streamType: LIVE` | plays, but **~9 s** behind. The same with 2× and 4× the data rate, and with a WAV length of 0. So it waits a fixed time, not for an amount of data. A `SEEK` to the live point only works briefly: it builds the buffer back up. |
| HLS, AAC 256 kbit/s in fMP4, 1 s pieces | plays, ~0.75 s behind the newest piece |
| HLS, AAC in fMP4, 0.5 s pieces | plays, **~1.2 s** behind on a single speaker, **~3.4 s** on the stereo pair (a Cast group) |
| HLS, FLAC in fMP4 (with and without `CODECS="fLaC"`) | refused (`IDLE`/`ERROR`) |
| HLS, Opus in fMP4 | refused |

So the default became **HLS with AAC, encoded by FFmpeg** (which the machine already had). The plan's "WAV first" stays
as a fallback when FFmpeg is missing. AAC at 256 kbit/s is transparent in practice; lossless would need a format the
receiver accepts over HLS, and none was found.

Other findings:
* mDNS sometimes reports a device first with only a link-local IPv6 address. Those reports are skipped; the IPv4
  address follows within seconds.
* Some devices answer mDNS only after 20–30 s, so all outputs can take that long to appear after start-up.
* A Cast session starts 1.5–4 s after the first sound. HLS then starts at the live point, so that first stretch of sound
  is not heard.
* The TLS handshake has to finish before the short read timeout used for the message loop is set. Otherwise a send can
  fail with `EAGAIN` halfway through the handshake.
