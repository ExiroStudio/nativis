<div align="center">
  <h1>🌌 Nativis</h1>
  <p><b>Cross-Platform Live Wallpaper Engine built with Rust</b></p>

  <p>
    <a href="https://github.com/ExiroStudio/nativis/releases"><img src="https://img.shields.io/github/v/release/ExiroStudio/nativis?style=flat-square" alt="Latest Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square" alt="License" /></a>
    <img src="https://img.shields.io/badge/Rust-1.80%2B-orange?style=flat-square&logo=rust" alt="Rust 1.80+" />
    <img src="https://img.shields.io/badge/Platform-Linux%20%7C%20Windows-success?style=flat-square" alt="Linux and Windows Platform" />
  </p>
</div>

---

**Nativis** is a multi-process multimedia live wallpaper engine engineered with Rust. Designed for native operating system and desktop environment integration, Nativis interfaces directly with native wallpaper layers and compositor protocols rather than drawing borderless background windows.

---

## ✨ Key Features

- **Native Desktop Integration**: Integrates with KDE Plasma 5/6 (`kwin_x11` / `kwin_wayland`), Wayland `zwlr_layer_shell_v1` compositors, and Windows `WorkerW` / `Progman` desktop layers.
- **User-Space Installation**: Runs and installs in user-space (`$HOME/.local/share/...` on Linux, `%LOCALAPPDATA%\Nativis\` on Windows) without requiring administrator or `sudo` privileges.
- **Shared-Memory & Native Present Pipeline**: Delivers planar NV12/RGBA frames over POSIX Shared Memory (`SHM`) on Linux and Direct3D 11 on Windows.
- **Hardware Decode with CPU Baseline**: Uses VAAPI on Linux (`vp8_vaapi`, `vp9_vaapi`, `av1_vaapi` + GPU `scale_vaapi`) and D3D11VA on Windows with automatic CPU software decode fallback (`libvpx`/`libdav1d` + `swscale`). Note that Linux release binaries dynamically load system `libva` (`libva.so.2`) and `libva-drm` (`libva-drm.so.2`) at runtime, plus an appropriate VA-API GPU driver (`iHD`/`radeonsi`/etc.) for hardware acceleration.
- **Desktop UI & CLI**: Manage wallpapers and status through the Slint desktop UI (including an About dialog) or scriptable CLI commands (`--no-gui`, `status`, `pause`, `resume`, `stop`, `restart`, `--license`, `--notices`).
- **Built-In CC0 Sample Assets**: Ships with self-generated `CC0-1.0` sample assets ([`assets/samples/`](assets/samples/)) and embedded sample media (`nativis-sample.png` and `nativis-sample.webm`) so standalone binaries start cleanly from any directory.

---

## 🚀 Platform & Desktop Support

Nativis follows a **Platform Independence & Decoupling** model: core runtime and frame contracts remain platform-agnostic, with isolated adapters per desktop environment.

| Desktop Environment / Compositor | Display Server | Support Status | Integration Method | Sudo / Admin Required? |
|:---|:---|:---:|:---|:---:|
| **KDE Plasma 6** | Wayland | 🟢 **Supported** | Native Qt6 Wallpaper Package (`nativis-platform-kde-wayland`) | ❌ **No (User-Space)** |
| **Hyprland / Sway / River / COSMIC** | Wayland | 🟢 **Supported** | Native Layer Shell (`zwlr_layer_shell_v1`, `Layer::Background`) | ❌ **No (Direct Protocol)** |
| **KDE Plasma 5** | X11 | 🟢 **Supported** | Native Qt5 Wallpaper Package (`nativis-platform-kde`) | ❌ **No (User-Space)** |
| **Windows 11 / 10 Desktop** | DWM / DXGI | 🟡 **Active (Windows CI)** | Native `WorkerW` / `Progman` desktop hook + Direct3D 11 (`nativis-platform-windows`) | ❌ **No (User Session)** |
| **GNOME Shell** | Wayland / X11 | 🚧 Planned | Dedicated GNOME Shell Extension | ❌ **No (User Extension)** |
| **macOS** | Quartz | 🚧 Planned | Native AppKit `NSWindow` desktop layer | ❌ **No (User Session)** |

> 📖 **Platform Isolation Architecture:** Read our [Platform Independence & Isolation Policy](docs/PLATFORM_INDEPENDENCE.md) for architectural rules and isolation guarantees.

---

## 🎞️ Media & Codec Support

### Video Codecs per Build Type

Official release binaries bundle our own minimal `LGPL-2.1-or-later` build of FFmpeg (`n9.1`) with static `dav1d` (`1.6.0`), compiled with `--disable-gpl --disable-version3 --disable-nonfree --disable-everything` and without H.264 or HEVC decoders. Source builds without `bundle-ffmpeg` dynamically link the system FFmpeg installed on your machine.

| Build | VP8/VP9/AV1 | H.264/HEVC | Hardware decode |
|---|---|---|---|
| **Release binaries** | ✅ bundled | ❌ not included | Linux: VAAPI (`vp8_vaapi`, `vp9_vaapi`, `av1_vaapi`, `scale_vaapi`) proven on `/dev/dri/renderD*` with `libdav1d` CPU fallback (requires runtime `libva`/`libva-drm`). Windows: D3D11VA (`vp9_d3d11va`/`d3d11va2`, `av1_d3d11va`/`d3d11va2`) configured in build script (unverified locally in this Linux environment) |
| **Built from source with system FFmpeg** | ⚙️ depends on system | ⚙️ depends on system | ⚙️ depends on system |

### Codec & Image Format Matrix

| Codec / Format | Type | Release Binaries | Source Build (System FFmpeg) | Hardware Decode (Release) | Reason / Notes |
|:---|:---:|:---:|:---:|:---|:---|
| **VP8** (`vp8`) | Video | ✅ | ⚙️ Depends on system FFmpeg | ✅ Linux VAAPI (`vp8_vaapi`), ❌ D3D11VA (FFmpeg has no `vp8_d3d11va`, CPU decode on Windows) | Enabled in minimal `LGPL-2.1` FFmpeg build (`--enable-decoder=vp8`, `--enable-parser=vp8`). |
| **VP9** (`vp9`) | Video | ✅ | ⚙️ Depends on system FFmpeg | ✅ Linux VAAPI (`vp9_vaapi`), Windows D3D11VA (`vp9_d3d11va` / `vp9_d3d11va2`) | Enabled in minimal `LGPL-2.1` FFmpeg build (`--enable-decoder=vp9`, `--enable-parser=vp9`). |
| **AV1** (`av1` / `libdav1d`) | Video | ✅ | ⚙️ Depends on system FFmpeg | ✅ Linux VAAPI (`av1_vaapi`), Windows D3D11VA (`av1_d3d11va` / `av1_d3d11va2`), CPU fallback via `libdav1d` | Native `av1` used for HW decode; static `dav1d` `1.6.0` (`BSD-2-Clause`) used as software baseline. |
| **H.264 / AVC** (`h264`, `libx264`) | Video | ❌ | ⚙️ Depends on system FFmpeg | ❌ | Not bundled in official releases: intentionally excluded from minimal `--disable-everything` `LGPL-2.1` FFmpeg build (licensing & codec-distribution scope). Convert to VP9/AV1 or build from source with system FFmpeg. |
| **HEVC / H.265** (`hevc`, `libx265`) | Video | ❌ | ⚙️ Depends on system FFmpeg | ❌ | Not bundled in official releases: intentionally excluded from minimal `--disable-everything` `LGPL-2.1` FFmpeg build (licensing & codec-distribution scope). Convert to VP9/AV1 or build from source with system FFmpeg. |
| **Other video codecs** (`mpeg4`, `vc1`, `wmv`, `theora`, `prores`, etc.) | Video | ❌ | ⚙️ Depends on system FFmpeg | ❌ | Disabled by `--disable-everything` in release FFmpeg build to keep the binary minimal (`VP8`/`VP9`/`AV1` only). |
| **PNG** (`.png`) | Image | ✅ | ✅ | GPU upload / shader scaling | Enabled in `image` crate (`png` feature). |
| **JPEG** (`.jpg`, `.jpeg`) | Image | ✅ | ✅ | GPU upload / shader scaling | Enabled in `image` crate (`jpeg` feature). |
| **WebP** (`.webp`) | Image | ✅ | ✅ | GPU upload / shader scaling | Enabled in `image` crate (`webp` feature). |
| **BMP / GIF / TGA** (`.bmp`, `.gif`, `.tga`) | Image | ❌ | ❌ | ❌ | Extensions exist in `ImageBackend::supports`, but Cargo features on `image = "0.25"` are restricted to `["png", "jpeg", "webp"]`. |

### Containers

| Container / Extension | Release Binaries | Source Build (System FFmpeg) | Reason / Notes |
|:---|:---:|:---:|:---|
| **MKV / WebM** (`.mkv`, `.webm`) | ✅ | ⚙️ Depends on system FFmpeg | Enabled via `--enable-demuxer=matroska` (must carry VP8, VP9, or AV1 stream in release builds). |
| **MP4 / MOV / M4V** (`.mp4`, `.mov`, `.m4v`) | ✅ | ⚙️ Depends on system FFmpeg | Enabled via `--enable-demuxer=mov` (must carry VP8, VP9, or AV1 stream in release builds; H.264/HEVC streams are rejected with an error). |
| **AVI / TS / FLV / WMV** (`.avi`, `.ts`, `.flv`, `.wmv`) | ❌ | ⚙️ Depends on system FFmpeg | Recognized by `VideoBackend::supports`, but their demuxers are disabled by `--disable-everything` in release builds. |

### Converting H.264 / HEVC Videos to VP9 or AV1

If you have an H.264 or HEVC video and are running an official release binary, convert it to VP9 or AV1 first:

```bash
# Convert to VP9 WebM (recommended: fast, widely supported)
ffmpeg -i input.mp4 -c:v libvpx-vp9 -crf 30 -b:v 0 -an output.webm

# Or convert to AV1 WebM
ffmpeg -i input.mp4 -c:v libsvtav1 -crf 32 -an output-av1.webm
```

---

## 📦 Installation & Releases

### Download Pre-built Binaries

Grab the latest release from the [GitHub Releases](https://github.com/ExiroStudio/nativis/releases) page:
- **`nativis-linux-x86_64`**: Standalone Linux binary with statically linked minimal `LGPL-2.1` FFmpeg + `dav1d` and embedded KDE Plasma bundles and fallback sample image.
- **`nativis-linux-x86_64.tar.gz`**: Linux binary packaged with `LICENSE`, `THIRD_PARTY_NOTICES.md`, `licenses/`, `assets/samples/`, and `platforms/` KDE Plasma bundles.
- **`nativis-windows-x86_64.exe`**: Standalone Windows portable bootstrapper embedding `nativis.exe`, minimal `LGPL-2.1` FFmpeg DLLs, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `licenses/`, and `assets/samples/`.
- **`nativis-windows-x86_64.zip`**: Portable Windows folder archive with the same runtime files.
- **FFmpeg & `dav1d` Source Archives**: Published alongside each release (`ffmpeg-*-src.tar.gz`, `dav1d-*-src.tar.gz`, `FFMPEG_SOURCES.txt`, `build-ffmpeg.sh`).

Extract and run (Linux):
```bash
tar -xzf nativis-linux-x86_64.tar.gz
./nativis
```

---

## 🛠️ Building from Source

### Option A: Build with System FFmpeg (Default)

When built without `nativis-plugin-video/bundle-ffmpeg`, Nativis dynamically links your OS-provided FFmpeg libraries (and inherits whichever codecs your system FFmpeg ships).

**Fedora / RHEL:**
```bash
sudo dnf install gcc gcc-c++ cmake make clang clang-devel pkg-config \
    qt6-qtbase-devel qt6-qtdeclarative-devel qt6-qtshadertools-devel \
    wayland-devel mesa-libGL-devel mesa-libEGL-devel fontconfig-devel \
    ffmpeg-free-devel
```

**Ubuntu / Debian:**
```bash
sudo apt update
sudo apt install -y build-essential cmake pkg-config clang libclang-dev \
    qt6-base-dev qt6-declarative-dev qt6-shader-baker qt6-shadertools-dev \
    libgl1-mesa-dev libegl1-mesa-dev libfontconfig1-dev libfreetype-dev libwayland-dev \
    libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libavfilter-dev
```
*(Optional for KDE Plasma 5 X11 builds: `qtbase5-dev qtdeclarative5-dev libqt5opengl5-dev`)*

Assemble the KDE bundles (optional, needed for KDE Plasma integration) and build:
```bash
cargo run -p xtask -- bundle-all   # or bundle-kde-wayland / bundle-kde
cargo build --release --bin nativis
```

### Option B: Build with Bundled Minimal LGPL-2.1 FFmpeg + dav1d (Same as Releases)

Install `meson`, `ninja-build`, `nasm`, `libva-dev`, and `libdrm-dev`, build the pinned minimal FFmpeg + `dav1d`, and point `PKG_CONFIG_PATH` at it:

```bash
bash scripts/build-ffmpeg.sh --target linux --prefix "$PWD/target/ffmpeg-install-linux"
cargo run -p xtask -- bundle-all
PKG_CONFIG_PATH="$PWD/target/ffmpeg-install-linux/lib/pkgconfig" \
  cargo build --release --bin nativis --target x86_64-unknown-linux-gnu \
  --features nativis-plugin-video/bundle-ffmpeg,nativis-plugin-video/vaapi
```

---

## 🎮 Usage & CLI Commands

### Graphical User Interface (Default)
Running `nativis` without arguments starts the background daemon (if not already running) and opens the Slint GUI:
```bash
nativis
```

### Direct Wallpaper Launch
Apply a video or image wallpaper directly from your terminal:
```bash
nativis /path/to/wallpaper.webm
nativis /path/to/picture.png
```

### CLI Control & License Inspection

```bash
nativis status          # Check daemon status, platform adapter, and active wallpaper
nativis pause           # Pause decode and frame updates (daemon remains resident)
nativis resume          # Resume playback
nativis stop            # Stop background daemon
nativis restart         # Restart daemon with saved configuration
nativis --no-gui        # Run daemon headlessly (ideal for systemd user services)
nativis --version       # Show version and git commit
nativis --license       # Print Nativis Apache-2.0 license text
nativis --notices       # Print third-party notices
nativis --verify-ffmpeg # Verify linked FFmpeg license and registered codecs/parsers
```

---

## 🧩 Architecture Overview

```mermaid
flowchart TD
    subgraph UI_CLI ["User Interfaces"]
        GUI["Slint Desktop UI"]
        CLI["Command Line Interface"]
    end

    subgraph ENGINE ["Nativis Core Engine (Rust)"]
        IPC["IPC Control (Unix Socket / Windows Named Pipe)"]
        Orchestrator["Runtime Conductor & Clock"]
        MediaPlugin["Media Backends (Video FFmpeg / Image)"]
        Transport["SHM Ring (Linux) / Direct3D 11 Sink (Windows)"]
    end

    subgraph PLATFORMS ["Platform Adapters (User-Space)"]
        KDE6["KDE Plasma 6 Wayland Plugin (Qt6 NV12 QSB)"]
        KDE5["KDE Plasma 5 X11 Plugin (Qt5 GLSL)"]
        Wayland["Generic Wayland (zwlr_layer_shell_v1)"]
        Win["Windows WorkerW / Progman (D3D11)"]
    end

    UI_CLI -->|JSON Commands| IPC
    IPC --> Orchestrator
    MediaPlugin -->|NV12 / RGBA Buffers| Orchestrator
    Orchestrator -->|SHM Frame Write / D3D11 Present| Transport
    Transport -->|Memory Map| KDE6
    Transport -->|Memory Map| KDE5
    Transport -->|Direct Present| Wayland
    Transport -->|Desktop Swapchain| Win
```

---

## 📄 License

* **Nativis:** Licensed under the **Apache License, Version 2.0** ([`LICENSE`](LICENSE)).
* **Third-Party Notices:** Complete notices and dependency license texts are in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) and [`licenses/`](licenses/).
* **Slint UI Toolkit:** Used in desktop applications only (not embedded systems) under `LicenseRef-Slint-Royalty-free-2.0` ([`licenses/LicenseRef-Slint-Royalty-free-2.0.md`](licenses/LicenseRef-Slint-Royalty-free-2.0.md)), with attribution displayed via `AboutSlint` in the in-app **About** dialog.
* **FFmpeg & `dav1d`:** Official release binaries bundle a minimal `LGPL-2.1-or-later` FFmpeg build with `dav1d` (`BSD-2-Clause`) and **do not bundle H.264/HEVC decoders**. Source archives and build scripts (`scripts/build-ffmpeg.sh`) are published with every release; Linux users can rebuild and relink against custom FFmpeg builds using the `bundle-ffmpeg` instructions above.
* **Sample Assets:** [`assets/samples/`](assets/samples/) are original procedurally generated works dedicated under **CC0 1.0 Universal (`CC0-1.0`)**.