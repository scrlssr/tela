# tela

Peer-to-peer screen sharing in Rust: **multiple viewers**, **audio**, and up to **1080p at 60 fps**. No server of its own, and all traffic is end-to-end encrypted and authenticated by public key.

## How to use

Download `tela.exe` (a single file, nothing to install) or build it:

```bash
cargo build --release
```

**Sharing:**
1. Open **Share screen** in the sidebar.
2. Choose **Full screen** (a monitor) or **App** (a single window).
3. Paste each viewer's ID under **Invite**.
4. Pick the quality and audio source, then click **Go live**.
5. Send your own ID (the **Copy ID** button at the bottom-left) to your viewers.

You can switch screen, app and quality while live. Removing someone from the viewer list disconnects them immediately.

**Watching:**
1. Open **Watch** in the sidebar.
2. Send your ID to the person sharing.
3. Paste their ID and click **Watch**. Mute, volume, actual size and full screen are in the controls below the video.

The interface is in English by default; switch to Portuguese under **Language** in the sidebar.

## How it works

| Part | Technology |
|---|---|
| Connection | iroh (QUIC + TLS 1.3, hole punching, ID = public key) |
| Screen capture | DXGI Desktop Duplication (monitor) and Windows Graphics Capture (app window), on the GPU; GDI as fallback |
| Video | H.264 on the GPU (NVENC, Quick Sync or AMF via Media Foundation); multi-core OpenH264 as fallback → reliable QUIC stream |
| Audio | Per-app WASAPI capture → Opus 96 kbps at 48 kHz → QUIC datagrams (unreliable, no delay) |
| Interface | `egui` / `eframe`, icons from [Lucide](https://lucide.dev) |

- **One encoder, many viewers:** each frame is encoded once and sent to everyone.
- **Viewers who join late** start from a keyframe requested on the spot.
- **Adaptive bitrate:** it drops when a viewer's connection is congested and recovers slowly, like WebRTC.
- **A viewer with slow internet doesn't hold back the others:** their stale frames are dropped and they resume at the next keyframe.
- Capture and encoding run on separate threads. With nobody watching, nothing is captured.

## Audio

- **Full screen:** shares the computer's sound **except** the programs in the **Voice chat filter** (Discord, TeamSpeak, Mumble, Zoom, Teams, and others by default). This keeps viewers from hearing their own voice from a voice chat app. Pick which programs to filter from the list of running processes.
- **App:** shares only that app's sound.
- Per-app audio needs Windows 10 version 2004 or later, or Windows 11. On older versions, the whole computer's sound is shared and the app shows a warning.

## Security

- Everything is end-to-end encrypted (QUIC/TLS 1.3).
- **The ID is the public key.** Only people on the list who prove they hold the matching private key can connect.
- New keys every launch, so old IDs are useless.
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

- Rust (MSVC toolchain on Windows), a C compiler and **CMake** (`openh264` and `opus` build their C libraries). `.cargo/config.toml` already handles CMake 4.
- The release build links the C runtime statically, so the `.exe` doesn't need the Visual C++ Redistributable.

## Platforms

Windows 10/11 is the main target. GPU capture, GPU encoding, app sharing and per-app audio are Windows-only.

On other systems the code falls back to CPU capture and encoding (untested):
- **Linux:** `libasound2-dev` (ALSA) and the eframe dependencies (`libxkbcommon-dev`, `libgl1-mesa-dev`, etc.). `xcap` screen capture is limited on Wayland, so X11 works better.
- **macOS:** give the app or terminal "Screen Recording" and "Microphone" permission.

## Known limits

- Audio and video have no explicit sync. Both are low-latency, but there may be a small offset.
- The mouse cursor isn't shown when sharing a full monitor.
- On Windows 10, app sharing shows a yellow border around the shared window (required by Windows).
