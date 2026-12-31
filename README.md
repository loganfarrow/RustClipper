<p align="center">
  <img src="assets/rally.webp" width="100%" alt="An orange and ivory rally car with the Rust Clipper emblem on its door clears a mountain crest at sunset">
</p>

<h1 align="center"><img src="assets/logo.png" width="44" height="44" align="center" alt=""> Rust Clipper</h1>

<p align="center">
  <strong>Land the jump. Then hit <kbd>Alt</kbd> + <kbd>F10</kbd>.</strong><br>
  Instant replay for Windows, written in Rust. Keep the last ten minutes of your desktop in 4K at 60 fps.
</p>

<p align="center">
  <a href="#install-on-windows"><strong>Install on Windows</strong></a> ·
  <a href="#save-a-clip">Controls</a> ·
  <a href="#what-it-costs-to-run">Benchmarks</a> ·
  <a href="#inside-the-recorder">Source guide</a>
</p>

## Save a clip

You can finish the race first. Rust Clipper keeps recording while you play, switch to Discord or go back to the desktop. Press <kbd>Alt</kbd> + <kbd>F10</kbd> and the last ten minutes land in `D:\ReplayDesk\Clips` as an MP4. The next replay is already filling.

Only want the finish? Click the tray icon and choose **Save a different length → Last 30 seconds**. Saving a short clip leaves the longer replay available.

| Control | What happens |
| --- | --- |
| <kbd>Alt</kbd> + <kbd>F10</kbd> | Save up to the full replay length. Allow a few seconds for the MP4 to finish. |
| <kbd>Alt</kbd> + <kbd>Z</kbd> | Open the tray menu. You can also launch **Rust Clipper** from Start. |
| **Mute microphone** | Stop taking mic input. System audio continues. Earlier speech stays in the replay. |
| **Pause recording** | Stop new audio and video. The existing replay ages out normally. |
| **Open clips folder** | Find your saved MP4s. They stay there until you delete them. |

The tray icon is **green** while recording, **gray** while paused and **amber** while starting, recovering or waiting for audio. If another app has reserved a shortcut, Rust Clipper checks for that key combination directly. Both apps can respond.

### Change your mind halfway through

Switch from ten minutes to two and the last eight minutes are still there. Choose **Save a different length → Everything still buffered** before those older pieces expire. You can pick a replay window from one minute to an hour.

Changing the mic or replay length leaves the encoder running. Switching resolution, frame rate or quality restarts it. Finished pieces survive, but you can lose the two seconds currently being written. A save across that boundary gives you numbered MP4s.

## What it costs to run

In one 4K test, Rust Clipper used **194.6 MiB** of private RAM. The tray used 2.9 MiB and FFmpeg used 191.7 MiB. That put the whole recorder about **124 MiB below NVIDIA Instant Replay** and **5 MiB above continuous FFmpeg**. All three averaged less than 0.3% of total CPU capacity.

![Mean RAM and CPU. Rust Clipper 194.6 MiB and 0.23%, NVIDIA Instant Replay 318.8 MiB and 0.21%, continuous FFmpeg 189.7 MiB and 0.25%.](assets/resources.svg)

<details>
<summary><strong>How we measured it</strong> · hardware, settings and sample data</summary>

Windows 11 Home · Ryzen 7 9800X3D · GeForce RTX 5070 Ti · driver 610.88 · NVIDIA App 11.0.9.251 · FFmpeg 8.1.2

All three ran together against the same moving test pattern. FFplay scaled a 1920 × 1080 source to a 3840 × 2160 Direct3D window. NVIDIA's encoder session monitor confirmed three 4K streams targeting 60 fps. After ten seconds of warm-up we sampled Windows process counters once a second for 30 seconds.

| Path | Processes counted | What they did |
| --- | --- | --- |
| Rust Clipper | Rust tray and its FFmpeg child | Primary desktop, live system sound and mic, AV1, two-second files on disk |
| NVIDIA Instant Replay | Five Overlay processes and the NVIDIA container hosting the encoder | Test window, existing H.264 profile, five-minute replay setting |
| Continuous FFmpeg | One FFmpeg process | Same desktop and AV1 settings, silent stereo audio, one Matroska stream sent to the Windows null device |

RAM is the mean private working set, excluding GPU memory. CPU is the change in process CPU time divided by elapsed time and 16 logical processors. Other driver services, the NVIDIA settings window and the pattern player are excluded.

This is one short run with different audio, codecs and output paths. The continuous test skips disk writes. Small CPU differences may be noise. The test does not establish game frame rates, sustained capture FPS or equivalent picture quality.

[30 one-second samples](bench/samples.csv) · [PowerShell measurement script](bench/measure.ps1)

To repeat it, start the default Rust Clipper profile and NVIDIA Instant Replay on a 4K primary display. Run `.\bench\measure.ps1` with FFplay and `nvidia-smi` on PATH. A moving pattern covers the display for about 40 seconds. Check the three session IDs in the printed results before using the CSV. The script leaves both replay settings as it found them.

</details>

### How much stays on disk?

At the same 40 Mb/s, either recorder keeps about **3 GB** for a ten-minute window. The example below uses five minutes for NVIDIA and ten for Rust Clipper. Keep every minute of that stream for an hour and you have **18 GB**.

![Storage model at 40 Mb/s. Five minutes of NVIDIA replay retains 1.5 GB, ten minutes of Rust Clipper retains 3 GB and a full hour of continuous video retains 18 GB.](assets/storage.svg)

These are estimates in decimal GB. Multiply the total bitrate in Mb/s by seconds retained and divide by 8,000. The graph leaves out saved clips, container overhead and a few seconds of extra buffer. A rolling window limits space occupied. **It still writes to the drive the whole time.**

The default 4K profile uses variable bitrate AV1 with a 40 Mb/s video target, a 60 Mb/s maximum setting and 192 kb/s AAC. A quiet desktop and a high-speed race can produce very different file sizes.

## Install on Windows

You need 64-bit Windows, an NVIDIA GPU with AV1 encoding, a local NTFS `D:` drive with room above the 10 GB reserve, [stable Rust](https://rustup.rs/) and [FFmpeg](https://ffmpeg.org/download.html#build-windows) on PATH. Use a build with `gfxcapture` and `av1_nvenc`. We tested FFmpeg 8.1.2. The GNU Rust toolchain also needs MinGW-w64 `as` and `dlltool`.

> [!IMPORTANT]
> A fresh install starts recording immediately and at sign-in. **The microphone is live by default.** The primary screen, notifications, calls and default Windows audio devices can all enter the replay. Pause before handling sensitive material.

Open PowerShell in the project folder and run

```powershell
.\build.ps1 -Install
```

To build without starting capture, run `.\build.ps1`. Add `-Test` to run the tests, including an NVENC replay and export with a generated picture and tone. The hardware test also needs FFprobe next to FFmpeg.

<details>
<summary><strong>Settings, recovery and removal</strong></summary>

**Video.** Choose 1080p, 1440p or 2160p at 30 or 60 fps. The quality presets are Smaller files, Balanced and More detail. The desktop and microphone share a single stereo track. You cannot remove just the microphone after saving.

**Files.** The original Windows name, `ReplayDesk`, stays in the paths so existing installations keep their clips and settings.

| Location | Contents |
| --- | --- |
| `D:\ReplayDesk\Buffer` | Temporary two-second MKV files. They expire a few seconds past the replay window. |
| `D:\ReplayDesk\Jobs` | Hard links that keep requested exports safe while the buffer rolls over. |
| `D:\ReplayDesk\Clips` | Finished MP4s. |
| `%LOCALAPPDATA%\ReplayDesk` | Recorder, FFmpeg, settings and log. |

**Privacy.** Rust Clipper has no upload step. Buffer files are ordinary local files without app-level encryption. Deleting a segment does not securely erase it. A crash or power loss can leave files on disk until the next launch.

**Recovery.** The recorder retries stalled capture, reconnects default audio devices and pauses when free space drops below 10 GB. At startup it recovers recent finalized segments within the current window and retries interrupted saves.

**Update or remove.** Save anything you want to keep. For removal, first uncheck **Start at sign-in**. Choose **Quit and discard unsaved replay**. To update, run the install command again. To remove, delete the Start shortcut and the application folder in LocalAppData. Keep the Clips folder if you want your exports.

</details>

## Inside the recorder

One Cargo package, six Rust files. To follow a save, start with the shortcut in [ui.rs](src/ui.rs), then follow the request through [engine.rs](src/engine.rs) to [replay.rs](src/replay.rs). The recorder waits for the current piece to finish, pins the selected files and asks FFmpeg to copy the streams into an MP4 without re-encoding.

[main.rs](src/main.rs) owns settings and startup. [audio.rs](src/audio.rs) captures and mixes Windows audio. [win.rs](src/win.rs) handles process lifetime, disk space and sign-in.

---

Inspired by [ClipKeeper](https://github.com/nicholasmayerrupert/clipkeeper) and the visual presentation of [frame-rust](https://github.com/aliumutidiz/frame-rust). The rally artwork illustrates a replay moment. The measurements above use a generated test pattern.
