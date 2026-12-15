# pipewire-cast

Every Google Cast device on your home network appears as an ordinary sound output on Linux:
Chromecasts, Google/Nest speakers, Cast speaker groups, TVs and boxes with Cast built in.
Pick one in your sound settings, or in any app, and the sound plays there.

```
Sound output
  ◉ Sound Blaster X7
  ○ Living room (Cast)
  ○ TV pair (Cast)
  ○ Main House (Cast)
  …
```

It works with PipeWire, which is the sound system of current Ubuntu, Fedora, Debian, Arch and others.

## How it behaves

* **One output per device and per group**, all the time. They appear a few seconds to half a minute after start-up,
  as the devices answer on the network.
* **Speakers are only taken over while sound plays.** About 15 seconds after the sound stops, the speaker is let go
  again, so voice commands, Spotify and casting from your phone work as usual.
* **If someone else starts something on the speaker** (from a phone, for example), pipewire-cast steps back
  and only takes the speaker again after your sound has paused for a while.
* **Delay:** a single speaker plays about **1–2 seconds** after your PC, a speaker group about **3–4 seconds**.
  That's fine for music, radio and podcasts. For video, use the player's audio-delay setting.
  The first few seconds of sound after a pause are not heard, while the speaker starts up.
* **Volume:** the volume slider of the output turns the sound down on the PC; the speaker's own volume stays as it is.
* Your normal sound output stays the default. A Cast output is never chosen by itself.

## Install

You need PipeWire (already there on most current systems) and FFmpeg (`sudo apt install ffmpeg` on Ubuntu/Debian).
Without FFmpeg it still works, but the speakers play about 9 seconds late.

Build it (see [Build](#build)), then:

```bash
pipewire-cast install
```

This copies the program to `~/.local/bin/pipewire-cast` and starts it now and at every login, as a background service
of your user account. No administrator password is needed. To undo:

```bash
pipewire-cast uninstall
```

Other commands:

```bash
pipewire-cast list    # show the Cast devices on your network
pipewire-cast         # run it in this window instead of in the background (stop with Ctrl+C)
```

To see what the background service is doing:

```bash
journalctl --user -u pipewire-cast -f
```

### Firewall

The speakers fetch the sound from your PC on network port **8765**. If a firewall is switched on (on Ubuntu: `sudo ufw status`
shows "active"), allow that port:

```bash
sudo ufw allow 8765/tcp
```

## Settings

Optional. Create `~/.config/pipewire-cast/config.toml`:

```toml
port = 8765            # network port the speakers fetch the sound from
idle_seconds = 15      # let a speaker go this long after the sound stops
format = "hls"         # "hls" (AAC, 1-2 s delay, needs FFmpeg) or "wav" (no FFmpeg, about 9 s delay)
hide = ["TV", "SHIELD"]  # devices that should not get an output
```

Restart it after a change: `systemctl --user restart pipewire-cast`.

## How it works

* **Finding devices:** mDNS (`_googlecast._tcp`), the way phones find them.
* **The outputs:** for each device, the program creates a PipeWire node of class `Audio/Sink`, like PipeWire's own
  AirPlay output does. libpipewire is loaded at run time, so the program needs no PipeWire development files to build.
* **Playing:** as soon as real sound (not silence) reaches an output, the program connects to the device with the
  Cast protocol (TLS on port 8009), starts Google's Default Media Receiver (app `CC1AD845`) and tells it to play
  a live stream from the program's own little web server. The same approach is used by VLC's Chromecast output.
* **The stream:** FFmpeg encodes the sound as AAC at 256 kbit/s, in HLS pieces of half a second. Tests on Mi and Nest
  speakers showed:

  | Stream | Accepted | Delay |
  |---|---|---|
  | HLS, AAC in fMP4, 0.5 s pieces | yes | ~1.2 s single speaker, ~3.4 s stereo pair/group |
  | Endless WAV (LPCM) over HTTP | yes | ~9 s (the speaker's player buffers about 9 s before it starts) |
  | HLS with FLAC or Opus | no (refused) | – |

  More details: [docs/DESIGN.md](docs/DESIGN.md).

## Build

Needs a recent stable Rust and a C compiler; no other development packages.

```bash
./build.sh build --release
```

`build.sh` is `cargo` with a private toolchain, if the one AudioDeck's build uses is present in
`~/.cache/audiodeck-build`; otherwise it runs the `cargo` you have. The program ends up in
`~/.cache/pipewire-cast-build/target/release/pipewire-cast`.

For troubleshooting, run it with `PIPEWIRE_CAST_DEBUG=1` to log every request the speakers make.

## Not done yet

* Control the speaker's real volume from the output's slider.
* Report the delay to PipeWire, so video players can make up for it on their own.
* A package (`.deb`, AUR, Flatpak).

## Licence

MIT.
