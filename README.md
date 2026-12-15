# tela

Peer-to-peer screen sharing in Rust, organized in **rooms** like a Discord call: everyone in the room can go live, and you can **watch several screens at once**. With **audio** and up to **1080p at 60 fps**. No server of its own, and all traffic is end-to-end encrypted and authenticated by public key.

## How to use

Download `tela.exe` (a single file, nothing to install) or build it:

```bash
cargo build --release
```

**Rooms:**
1. Pick your name with the pencil button at the bottom-left (it's saved for next time).
2. **Create a room**, then copy its invite code with the **+** button next to the room name in the sidebar.
3. Your friends paste the code under **Join a room**. That's the only thing anyone has to send: after joining, everyone sees each other.

Anyone in the room can copy the invite, even if whoever created the room has left.

**Sharing:**
1. Open **Share screen** in the sidebar.
2. Choose **Full screen** (a monitor) or **App** (a single window), and the quality and audio source.
3. Click **Go live**. You get a red **LIVE** badge in the room, and everyone in the room can watch.

You can switch screen, app and quality while live, and keep watching other people's streams at the same time.

**Watching:**
1. Click someone with the **LIVE** badge in the sidebar. Click them again to stop watching.
2. Open as many streams as you like: they're laid out in a grid under **Streams**.
3. Double-click a stream to focus it (the others go to a strip at the bottom), and double-click again for full screen. Hover a stream for its volume slider and its mute, focus and close buttons. Each stream has its own volume, so you can turn one person down without touching the others. The focused one also has actual size and stats.

The interface is in English by default; switch to Portuguese under **Language** in the sidebar.

## How it works

| Part | Technology |
|---|---|
| Connection | iroh (QUIC + TLS 1.3, hole punching, ID = public key) |
| Rooms | iroh-gossip: signed presence messages between members, no server |
| Screen capture | **Windows:** DXGI Desktop Duplication (monitor) and Windows Graphics Capture (app window), on the GPU. **Linux X11:** MIT-SHM shared memory. **Linux Wayland:** xdg-desktop-portal + PipeWire |
| Video | H.264 on the GPU (**Windows:** NVENC, Quick Sync or AMF via Media Foundation; **Linux:** NVENC or VA-API via the system's `ffmpeg`); multi-core OpenH264 as fallback → reliable QUIC stream |
| Audio | Per-app capture (**Windows:** WASAPI process loopback; **Linux:** PulseAudio/PipeWire per-stream monitor) → Opus 96 kbps at 48 kHz → QUIC datagrams (unreliable, no delay) |
| Interface | `egui` / `eframe`, icons from [Lucide](https://lucide.dev) |

- **One encoder, many viewers:** each frame is encoded once and sent to everyone.
- **Viewers who join late** start from a keyframe requested on the spot.
- **Adaptive bitrate:** it drops when a viewer's connection is congested and recovers slowly, like WebRTC.
- **A viewer with slow internet doesn't hold back the others:** their stale frames are dropped and they resume at the next keyframe.
- Capture and encoding run on separate threads. With nobody watching, nothing is captured.

## Audio

- **Full screen:** shares the computer's sound **except** the programs in the **Voice chat filter** (Discord, TeamSpeak, Mumble, Zoom, Teams, and others by default). This keeps viewers from hearing their own voice from a voice chat app. Pick which programs to filter from the list of running processes.
- **App:** shares only that app's sound.
- **Windows:** per-app audio needs Windows 10 version 2004 or later, or Windows 11. On older versions, the whole computer's sound is shared and the app shows a warning.
- **Linux:** works with PulseAudio and with PipeWire (through `pipewire-pulse`, the default on current distros). It doesn't change your audio routing.
- **Linux on Wayland:** Wayland doesn't tell apps which program owns the window you picked, so in App mode you choose the app whose sound goes with the stream from a list of apps playing audio.

## Security

- Everything is end-to-end encrypted (QUIC/TLS 1.3).
- **The invite code is the key to the room.** It contains the room's secret 32-byte topic; only people who have it can join, and only room members can watch its streams. Share it like a password.
- **Every member is identified by a public key**, proven in the TLS handshake. Room messages (name, live or not) are signed, so nobody can pose as another member.
- Leaving the room cuts you off from its streams immediately.
- New keys every launch.
- 8 MB limit per packet against malicious allocations.

iroh uses n0's public servers to discover addresses and as a relay when a direct connection fails. They only see encrypted packets. You can host your own `iroh-relay`.

## Viewer limit

It's P2P: the sharer sends a copy to each viewer. Bandwidth per viewer (video + audio):

| Quality | Per viewer |
|---|---|
| 720p · 30 fps | ~2.9 Mbps |
| 720p · 60 fps | ~4.2 Mbps |
| 1080p · 30 fps | ~6.3 Mbps |
| 1080p · 60 fps | ~9.4 Mbps |

| Sharer's upload | Viewers at 720p30 | Viewers at 1080p30 |
|---|---|---|
| 10 Mbps | ~3 | ~1 |
| 20 Mbps | ~6 | ~3 |
| 50 Mbps | ~17 | ~7 |

With many viewers or a slow upload, choose 720p in the app.

## Build requirements

- Rust, a C compiler and **CMake** (`openh264` and `opus` build their C libraries). `.cargo/config.toml` already handles CMake 4.
- **Windows:** MSVC toolchain. The release build links the C runtime statically, so the `.exe` doesn't need the Visual C++ Redistributable.
- **Linux:** `clang` and the development packages for PipeWire, PulseAudio, ALSA, XCB and the eframe dependencies. On Debian/Ubuntu:

  ```bash
  sudo apt install build-essential cmake pkg-config clang libpipewire-0.3-dev libpulse-dev libasound2-dev libxcb1-dev libxkbcommon-dev libgl1-mesa-dev libwayland-dev
  ```

  On Arch: `sudo pacman -S base-devel cmake clang pipewire libpulse alsa-lib libxcb libxkbcommon wayland mesa`.

## Platforms

Windows 10/11 and Linux (X11 and Wayland) support every feature: GPU capture, GPU encoding, app sharing, per-app audio and the voice chat filter.

**Linux at runtime:**
- **Audio:** PulseAudio or PipeWire with `pipewire-pulse`.
- **Wayland:** `xdg-desktop-portal` plus the backend for your desktop (`xdg-desktop-portal-gnome`, `-kde`, `-wlr` or `-hyprland`). When you go live, the system asks which screen or window to share.
- **X11:** works with any window manager, including tiling ones like i3 and dwm.
- **GPU encoding (optional):** `ffmpeg` with NVENC (NVIDIA) or VA-API (Intel/AMD). Without it, the multi-core CPU encoder is used.

**macOS:** builds with CPU capture and encoding (untested). Give the app or terminal "Screen Recording" and "Microphone" permission.
