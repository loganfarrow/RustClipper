<p align="center">
  <img src="assets/rally.webp" width="100%" alt="An orange and ivory rally car with the RustClipper emblem on its door clears a mountain crest at sunset">
</p>

<h1 align="center"><img src="assets/logo.png" width="44" height="44" align="center" alt=""> RustClipper</h1>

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

You can finish the race first. RustClipper keeps recording while you play, switch to Discord or go back to the desktop. Press <kbd>Alt</kbd> + <kbd>F10</kbd> and the last ten minutes land in `D:\RustClipper\Clips` as an MP4. The next replay is already filling.

Only want the finish? Click the tray icon and choose **Save a different length → Last 30 seconds**. Saving a short clip leaves the longer replay available.

| Control | What happens |
| --- | --- |
| <kbd>Alt</kbd> + <kbd>F10</kbd> | Save up to the full replay length. Allow a few seconds for the MP4 to finish. |
| <kbd>Alt</kbd> + <kbd>Z</kbd> | Open the tray menu. You can also launch **RustClipper** from Start. |
| **Mute microphone** | Stop taking mic input. System audio continues. Earlier speech stays in the replay. |
| **Pause recording** | Stop new audio and video. The existing replay ages out normally. |
| **Open clips folder** | Find your saved MP4s. They stay there until you delete them. |

The tray icon is **green** while recording, **gray** while paused and **amber** while starting, recovering or waiting for audio. If another app has reserved a shortcut, use the tray menu. RustClipper uses Windows hotkey registration and does not poll your keyboard.

### Change your mind halfway through

Switch from ten minutes to two and the last eight minutes are still there. Choose **Save a different length → Everything still buffered** before those older pieces expire. You can pick a replay window from one minute to an hour.

Changing the mic or replay length leaves the encoder running. Switching resolution, frame rate or quality restarts it. Finished pieces survive, but you can lose the two seconds currently being written. A save across that boundary gives you numbered MP4s.

## What it costs to run

**Run 1 · 40% less private RAM than NVIDIA Instant Replay.** At 4K, RustClipper used **191.5 MiB** with the microphone and desktop audio live. NVIDIA used **319.3 MiB**. RustClipper also used less CPU in this run, 0.21% versus 0.30%.

![Run 1 of 3 at 4K. RustClipper used 191.5 MiB and 0.21% CPU, NVIDIA Instant Replay 319.3 MiB and 0.30%, and continuous FFmpeg 189.7 MiB and 0.33%. Three-run averages appear beneath each value.](assets/resources.svg)

**The memory advantage held in all three runs.** RustClipper averaged 192.3 MiB against NVIDIA’s 315.0 MiB, a 39% reduction. The Rust tray used 2.6 MiB on average. FFmpeg used the other 189.7 MiB, about the same as the continuous encoder on its own.

Run 1 was RustClipper’s strongest CPU result. NVIDIA used less CPU in runs 2 and 3 and averaged **0.21%** across all three, compared with **0.24%** for RustClipper and **0.30%** for continuous FFmpeg. All three recorded the same test pattern. NVIDIA used H.264 and both FFmpeg paths used AV1.

**How does it run on its own?** With the other recorders off, RustClipper averaged 187.2 MiB and 0.19% CPU during a minute of desktop capture. With the 4K test pattern moving, it averaged 192.3 MiB and 0.30% CPU. These are short measurements on one PC.

<details>
<summary><strong>How we measured it</strong> · results by run and a repeatable test</summary>

Windows 11 Home · Ryzen 7 9800X3D · GeForce RTX 5070 Ti · driver 610.88 · NVIDIA App 11.0.9.251 · FFmpeg 8.1.2

FFplay scaled the same moving 1920 × 1080 test pattern to a 3840 × 2160 Direct3D window. All three paths ran at once. We verified each encoder session with NVIDIA's monitor, allowed ten seconds to warm up and sampled once a second for 30 seconds. Then we repeated the test twice. RustClipper stayed open across the three runs.

| Path | Included processes | Input and output |
| --- | --- | --- |
| RustClipper | Rust tray and FFmpeg | Primary desktop, system audio and live mic, AV1, two-second files on disk |
| NVIDIA Instant Replay | Five Overlay processes and the container hosting the encoder | Test window, H.264, five-minute replay setting |
| Continuous FFmpeg | One FFmpeg process | Same desktop and AV1 settings, silent stereo audio, one Matroska stream sent to the Windows null device |

| Private RAM · CPU | Run 1 | Run 2 | Run 3 |
| --- | ---: | ---: | ---: |
| RustClipper | 191.5 MiB · 0.21% | 192.3 MiB · 0.26% | 193.0 MiB · 0.25% |
| NVIDIA Instant Replay | 319.3 MiB · 0.30% | 314.9 MiB · 0.19% | 310.9 MiB · 0.15% |
| Continuous FFmpeg | 189.7 MiB · 0.33% | 189.6 MiB · 0.28% | 189.7 MiB · 0.29% |

Each cell shows mean private working set and share of total CPU capacity. For each run we summed process CPU time deltas and divided by elapsed time and 16 logical processors. The bars show Run 1. Each average gives equal weight to the three run means. The test player, NVIDIA settings window and unrelated driver services are excluded.

The recorders used different codecs, audio sources and output paths. The continuous test skips disk writes. This comparison cannot tell you which codec looks better, how many frames a game loses, or whether every captured frame arrived on time.

The CSV also includes Windows dedicated GPU memory counters for each process group. [Windows counts some shared allocations against multiple processes](https://devblogs.microsoft.com/directx/gpus-in-the-task-manager/), so we leave those totals out of the RAM comparison.

**Repeat the experiment** with a 4K primary display, FFplay and `nvidia-smi` on PATH. Launch RustClipper at the default settings. With NVIDIA Overlay off, run `.\bench\measure.ps1 -Background` for the desktop sample. Turn on NVIDIA Instant Replay and run `.\bench\measure.ps1` three times, leaving a few seconds between runs. Turn NVIDIA Overlay off and run `.\bench\measure.ps1 -Solo` for the final sample. Each pattern covers your primary monitor for about 40 seconds. The script prints the output directory for each CSV and leaves your NVIDIA settings alone.

[PowerShell measurement script](bench/measure.ps1) · [All 180 samples](bench/samples.csv) · Runs 0 and 4 are the desktop and solo controls.

</details>

### How much stays on disk?

At the same 40 Mb/s, either recorder keeps about **3 GB** for a ten-minute window. The example below uses five minutes for NVIDIA and ten for RustClipper. Keep every minute of that stream for an hour and you have **18 GB**.

![Storage model at 40 Mb/s. Five minutes of NVIDIA replay retains 1.5 GB, ten minutes of RustClipper retains 3 GB and a full hour of continuous video retains 18 GB.](assets/storage.svg)

These are estimates in decimal GB. Multiply the total bitrate in Mb/s by seconds retained and divide by 8,000. The graph leaves out saved clips, container overhead and a few seconds of extra buffer. A rolling window limits space occupied. **It still writes to the drive the whole time.**

The default 4K profile uses variable bitrate AV1 with a 40 Mb/s video target, a 60 Mb/s maximum setting and 192 kb/s AAC. A quiet desktop and a high-speed race can produce very different file sizes.

## Install on Windows

> [!WARNING]
> Microsoft Defender quarantined a local build during Windows startup testing. The detection is unresolved. Hold off on installation and [leave flagged files in quarantine](https://support.microsoft.com/en-us/windows/security/windows-security/protection-history-in-the-windows-security-app) pending review.

You need 64-bit Windows, an NVIDIA GPU with AV1 encoding, a local NTFS `D:` drive with room above the 10 GB reserve, [stable Rust](https://rustup.rs/) and [FFmpeg](https://ffmpeg.org/download.html#build-windows) on PATH. Use a build with `gfxcapture` and `av1_nvenc`. We tested FFmpeg 8.1.2. The GNU Rust toolchain also needs MinGW-w64 `as`, `dlltool` and `windres`.

> [!IMPORTANT]
> A fresh install starts paused. Launch **RustClipper** from Start and choose **Resume recording**. The app remembers your choice the next time you open it. It does not launch at sign-in. **The microphone is live by default.** The primary screen, notifications, calls and default Windows audio devices can all enter the replay. Pause before handling sensitive material.

Open PowerShell in the project folder and run

```powershell
.\build.ps1 -Install
```

To build without installing, run `.\build.ps1`. Add `-Test` to run the tests, including an NVENC replay and export with a generated picture and tone. The hardware test also needs FFprobe next to FFmpeg.

<details>
<summary><strong>Settings, recovery and removal</strong></summary>

**Video.** Choose 1080p, 1440p or 2160p at 30 or 60 fps. The quality presets are Smaller files, Balanced and More detail. The desktop and microphone share a single stereo track. You cannot remove just the microphone after saving.

**Files.** The replay drive holds temporary video and saved clips. Windows keeps the application and settings in your local profile.

| Location | Contents |
| --- | --- |
| `D:\RustClipper\Buffer` | Temporary two-second MKV files. They expire a few seconds past the replay window. |
| `D:\RustClipper\Jobs` | Hard links that keep requested exports safe while the buffer rolls over. |
| `D:\RustClipper\Clips` | Finished MP4s. |
| `%LOCALAPPDATA%\RustClipper` | Recorder, FFmpeg, settings and log. |

**Privacy.** RustClipper has no upload step. Buffer files are ordinary local files without app-level encryption. Deleting a segment does not securely erase it. A crash or power loss can leave files on disk until the next launch.

**Recovery.** The recorder retries stalled capture, reconnects default audio devices and pauses when free space drops below 10 GB. At startup it recovers recent finalized segments within the current window and retries interrupted saves.

**Update or remove.** Save anything you want to keep. Choose **Quit and discard unsaved replay**. To update, run the install command again. To remove, delete the Start shortcut and the application folder in LocalAppData. Keep the Clips folder if you want your exports.

</details>

## Inside the recorder

One Cargo package, six application modules. [build.rs](build.rs) gives the Windows executable its name, version and icon. To follow a save, start with the shortcut in [ui.rs](src/ui.rs), then follow the request through [engine.rs](src/engine.rs) to [replay.rs](src/replay.rs). The recorder waits for the current piece to finish, pins the selected files and asks FFmpeg to copy the streams into an MP4 without re-encoding.

[main.rs](src/main.rs) owns settings and startup. [audio.rs](src/audio.rs) captures and mixes Windows audio. [win.rs](src/win.rs) handles process lifetime and disk space.

---

Inspired by [ClipKeeper](https://github.com/nicholasmayerrupert/clipkeeper) and the visual presentation of [frame-rust](https://github.com/aliumutidiz/frame-rust). The rally artwork illustrates a replay moment. The measurements above use a generated test pattern.
