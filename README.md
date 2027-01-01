<p align="center">
  <img src="assets/rally.webp" width="100%" alt="An orange and ivory rally car with the RustClipper emblem on its door clears a mountain crest at sunset">
</p>

<h1 align="center"><img src="assets/logo.png" width="44" height="44" align="center" alt=""> RustClipper</h1>

<p align="center">
  <strong>Land the jump. Then hit <kbd>Alt</kbd> + <kbd>F10</kbd>.</strong><br>
  Instant replay for Windows and Linux, written in Rust. The last ten minutes of your screen, in 4K at 60 fps.
</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#controls">Controls</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#how-it-works">How it works</a>
</p>

RustClipper sits in your tray and keeps a rolling recording of your screen, system sound and microphone. When something worth keeping happens, press a key and it becomes an MP4.

- **4K at 60 fps in AV1**, encoded on your NVIDIA GPU.
- **38% less memory** than NVIDIA Instant Replay on Windows.
- **One clip, start to finish.** Recording carries on when you Alt+Tab, switch apps or plug in a monitor.
- **Everything stays on your PC.** No account, no uploads.

## Controls

| Control | What it does |
| --- | --- |
| <kbd>Alt</kbd> + <kbd>F10</kbd> | Save the full replay. |
| <kbd>Alt</kbd> + <kbd>Z</kbd> | Open the menu on Windows. Clicking the tray icon does the same. |
| **Save a different length** | Save the last 30 seconds, a few minutes or everything still buffered. |
| **Change clips folder…** | Choose where clips and the buffer go. |
| **Mute microphone** | Keep recording without your mic. |
| **Pause recording** | Stop recording until you resume. |
| **Start with Windows** or **Start at sign-in** | Be ready every time you sign in. |

The tray icon is **green** while recording, **gray** while paused and **amber** when something needs a moment, such as a missing microphone.

The same menu sets the replay length from one minute to an hour, the resolution to 1080p, 1440p or 2160p, the frame rate to 30 or 60 fps, and the video quality.

On Linux, `pkill -USR1 RustClipper` saves a clip too. Bind it to a key if your desktop does not give apps shortcuts, such as GNOME 47 and older on Wayland.

## Performance

![RustClipper used 189.5 MiB of private RAM and 0.21% CPU. NVIDIA Instant Replay used 307.4 MiB and 0.13%.](assets/resources.svg)

Measured on Windows. Both recorded the same moving 4K scene at the same time for 90 seconds, on a Ryzen 7 9800X3D and a GeForce RTX 5070 Ti. Run it yourself with [measure.ps1](bench/measure.ps1), or see the [samples](bench/samples.csv).

Ten minutes of 4K takes up to about 3 GB of disk, and the space is reused as the replay rolls forward.

## Install

You need 64-bit Windows or Linux and an NVIDIA GPU with AV1 encoding, which means a GeForce RTX 40 series or newer.

### Windows

1. Install [Rust](https://rustup.rs/) and [FFmpeg](https://www.gyan.dev/ffmpeg/builds/) 8.1 or later. `winget install Rustlang.Rustup Gyan.FFmpeg` gets both. Rust also needs a linker: Visual Studio Build Tools, or `winget install BrechtSanders.WinLibs.POSIX.MSVCRT` with the GNU toolchain.
2. Open PowerShell in the project folder and run `.\build.ps1 -Install`.
3. Open **RustClipper** from Start and choose **Resume recording**.

### Linux

1. Install [Rust](https://rustup.rs/), a C linker and FFmpeg 6.1 or later. On Ubuntu 24.04 or later, `sudo apt install build-essential ffmpeg` covers the last two. Wayland also needs `gstreamer1.0-tools gstreamer1.0-pipewire gstreamer1.0-plugins-base gstreamer1.0-gl`.
2. Run `./build.sh --install` in the project folder.
3. Open **RustClipper** from your app launcher, then choose **Resume recording** in the tray. Wayland asks once which screen to share.

GNOME shows tray icons through the AppIndicator extension, which Ubuntu includes.

> [!IMPORTANT]
> RustClipper records your whole primary screen, system sound and microphone. The microphone is on by default. Mute it or pause from the tray whenever you need privacy.

To update, quit RustClipper and run the install command again. To remove it, turn off starting at sign-in, quit, then delete the app, its settings and its shortcut. Your clips stay where they are.

## Your files

| Location | Contents |
| --- | --- |
| `RustClipper` in your Videos folder | Your clips. |
| `.rustclipper` inside that | The rolling buffer, which cleans up after itself. |
| `%LOCALAPPDATA%\RustClipper` | On Windows, the app, its settings and its log. |
| `~/.config/RustClipper` | On Linux, the settings and the log. The app is `~/.local/bin/RustClipper`, with its shortcut in `~/.local/share/applications`. |

Move clips to another drive at any time with **Change clips folder…**. Recording pauses when a drive drops below 10 GB free and resumes by itself once there is room.

After a crash, RustClipper recovers the buffered footage the next time it starts and finishes any save that was interrupted.

## How it works

FFmpeg captures the desktop and encodes it on the GPU into two-second pieces. RustClipper keeps the pieces that still matter and deletes the rest. Saving sets the right pieces aside and joins them without re-encoding, so clips keep their full quality.

Windows interrupts desktop capture whenever a full-screen game opens, closes or loses focus. RustClipper is recording again in under half a second and keeps it all in one clip.

| File | Role |
| --- | --- |
| [main.rs](src/main.rs) | Settings and startup |
| [engine.rs](src/engine.rs) | Recording, recovery and saves |
| [replay.rs](src/replay.rs) | The rolling buffer and MP4 export |
| [ui.rs](src/ui.rs) | What the menu says and does |
| [win.rs](src/win.rs) | Windows calls, screen capture and the tray |
| [wasapi.rs](src/wasapi.rs) | System sound and microphone mixing on Windows |
| [linux.rs](src/linux.rs) | Linux calls, X11 and sound capture, and the tray |
| [wayland.rs](src/wayland.rs) | Wayland capture and shortcut |

`.\build.ps1 -Test` or `./build.sh --test` builds the app and runs every test, including a full record, crash and export cycle on the GPU.

---

Released under the [MIT License](LICENSE). Inspired by [ClipKeeper](https://github.com/nicholasmayerrupert/clipkeeper) and the visual presentation of [frame-rust](https://github.com/aliumutidiz/frame-rust).
