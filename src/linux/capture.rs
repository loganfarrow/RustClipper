//! Screen capture. X11 uses FFmpeg directly. Wayland asks the desktop for a PipeWire stream.
use super::portal::Portal;
use crate::{
    Result, Settings,
    engine::{Source, Video, args, fit, log_errors},
    now_ms, os,
};
use anyhow::{Context, bail};
use std::{
    env,
    io::{BufRead, BufReader, PipeReader},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xproto::ConnectionExt as _},
    rust_connection::RustConnection,
};

/// FFmpeg pauses whichever input is ahead. A paused screen loses frames, so finished video has to
/// trail finished audio. This delay, in frames, must stay longer than `audio::LAG` plus one AAC
/// packet.
///
/// AAC puts one empty packet before the sound. Trimming as much keeps every piece exactly two
/// seconds long. FFmpeg 6.1 cannot join them otherwise.
pub const ENCODER: &[&str] = &[
    "-surfaces",
    "14",
    "-delay",
    "10",
    "-af",
    "atrim=start_sample=1024",
];

pub struct Screen {
    kind: Kind,
    clock: i128,
}
enum Kind {
    X11(Box<Monitor>),
    Wayland(Box<SharedScreen>),
}
impl Screen {
    pub fn new() -> Self {
        let kind = if super::wayland() {
            Kind::Wayland(Box::default())
        } else {
            Kind::X11(Box::default())
        };
        Self { kind, clock: 0 }
    }
}
/// Video uses wall-clock times and audio a clock that stops during sleep. Returns the distance
/// between them in milliseconds, which only changes after a suspend or a clock correction.
fn clock() -> i128 {
    now_ms() as i128 - os::ticks() as i128 / 10_000
}
impl Source for Screen {
    fn blocked(&mut self) -> Option<String> {
        match &mut self.kind {
            Kind::X11(m) => m.blocked(),
            Kind::Wayland(w) => w.portal.poll(),
        }
    }
    fn open(&mut self, s: &Settings, epoch: u64) -> Result<Video> {
        self.clock = clock();
        let (input, filter, size) = match &mut self.kind {
            Kind::X11(m) => m.open(s)?,
            Kind::Wayland(w) => w.open(s)?,
        };
        // Frames carry the time they were captured. Place them on the audio timeline, which starts
        // at `epoch`, then hold the first frame back to zero so both streams start together.
        let fps = s.fps;
        let filter =
            format!("[1:v]setpts='PTS-{epoch}/1000/TB'{filter},fps=fps={fps}:start_time=0[v]");
        Ok(Video {
            options: args(["-copyts", "-init_hw_device", "cuda"]),
            input,
            // CUDA can spend several seconds compiling its scaler the first time.
            patience: if filter.contains("scale_cuda") {
                30
            } else {
                10
            },
            filter,
            size,
        })
    }
    fn check(&mut self) -> Result<()> {
        if clock().abs_diff(self.clock) > 200 {
            bail!("The system slept or changed its clock")
        }
        match &mut self.kind {
            Kind::X11(m) => m.check(),
            Kind::Wayland(w) => w.check(),
        }
    }
    fn failed(&mut self, times: u32) {
        if let Kind::Wayland(w) = &mut self.kind {
            w.failed(times)
        }
    }
    fn release(&mut self) {
        if let Kind::Wayland(w) = &mut self.kind {
            // The desktop's recording indicator turns off too.
            w.feeder = None;
            w.portal.release();
        }
    }
}
/// FFmpeg's input arguments, the filter that prepares its frames, and the recording's size.
type Input = (Vec<String>, String, (u32, u32));

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}
/// The primary X11 monitor.
#[derive(Default)]
struct Monitor {
    conn: Option<(RustConnection, u32)>,
    area: Option<Area>,
    checked: Option<Instant>,
}
impl Monitor {
    fn blocked(&mut self) -> Option<String> {
        match self.measure() {
            Ok(area) => {
                self.area = Some(area);
                self.checked = Some(Instant::now());
                None
            }
            Err(e) => {
                *self = Self::default();
                Some(format!("X11 display unavailable: {e:#}"))
            }
        }
    }
    fn check(&mut self) -> Result<()> {
        if self.checked.is_some_and(|t| t.elapsed().as_secs() < 2) {
            return Ok(());
        }
        self.checked = Some(Instant::now());
        if Some(self.measure()?) != self.area {
            bail!("The display changed")
        }
        Ok(())
    }
    fn measure(&mut self) -> Result<Area> {
        let (conn, root) = match &self.conn {
            Some(c) => c,
            None => {
                let (conn, screen) = x11rb::connect(None)?;
                let root = conn.setup().roots[screen].root;
                self.conn.insert((conn, root))
            }
        };
        let monitors = conn.randr_get_monitors(*root, true)?.reply();
        if let Ok(r) = monitors
            && let Some(m) = r.monitors.iter().find(|m| m.primary).or(r.monitors.first())
        {
            return Ok(Area {
                x: m.x.into(),
                y: m.y.into(),
                w: m.width.into(),
                h: m.height.into(),
            });
        }
        let g = conn.get_geometry(*root)?.reply()?;
        Ok(Area {
            x: 0,
            y: 0,
            w: g.width.into(),
            h: g.height.into(),
        })
    }
    fn open(&self, s: &Settings) -> Result<Input> {
        let area = self.area.context("No X11 display")?;
        let screen = (area.w & !1, area.h & !1);
        let mut input = args(["-f", "x11grab", "-framerate"]);
        input.extend([
            s.fps.to_string(),
            "-video_size".into(),
            format!("{}x{}", screen.0, screen.1),
            "-grab_x".into(),
            area.x.to_string(),
            "-grab_y".into(),
            area.y.to_string(),
            "-i".into(),
            env::var("DISPLAY").context("DISPLAY is not set")?,
        ]);
        let size = fit(s, screen);
        Ok((input, upload(screen, size), size))
    }
}
/// NVENC converts the desktop's own pixels. Uploading first keeps its queue out of RAM.
fn upload(screen: (u32, u32), size: (u32, u32)) -> String {
    if size == screen {
        ",hwupload_cuda".into()
    } else {
        format!(",hwupload_cuda,scale_cuda={}:{}", size.0, size.1)
    }
}

/// A screen shared through the desktop portal. It outlives each capture, so the desktop asks once.
#[derive(Default)]
struct SharedScreen {
    portal: Portal,
    feeder: Option<Feeder>,
    /// Scale and convert on the CPU instead of with OpenGL.
    cpu: bool,
}
impl SharedScreen {
    /// GStreamer reads the PipeWire stream, converts it to NV12 and pipes raw frames to FFmpeg.
    fn open(&mut self, s: &Settings) -> Result<Input> {
        self.feeder = None;
        let screen = self.measure()?;
        let (w, h) = fit(s, screen);
        let (pipe, out) = std::io::pipe()?;
        // Room for more than one page run of a 4K frame. Smaller limits still work.
        unsafe { libc::fcntl(out.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20) };
        let convert = if self.cpu {
            format!(
                "videoconvertscale add-borders=false ! video/x-raw,format=NV12,width={w},height={h},pixel-aspect-ratio=1/1"
            )
        } else {
            format!(
                "glupload ! glcolorconvert ! glcolorscale ! video/x-raw(memory:GLMemory),format=RGBA,width={w},height={h},pixel-aspect-ratio=1/1 ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709 ! gldownload ! video/x-raw,format=NV12"
            )
        };
        // Desktops send frames only when something changes. Repeat the last one in between.
        // A fixed rate also keeps fast monitors from sending more than the recording needs.
        let (child, sizes) = self.pipeline(
            &format!(
                "do-timestamp=true keepalive-time={} ! videorate skip-to-first=true ! video/x-raw(ANY),framerate={}/1 ! {convert} ! queue max-size-buffers=2 leaky=downstream ! fdsink fd={} sync=false",
                1000 / s.fps,
                s.fps,
                out.as_raw_fd()
            ),
            Some(out.as_raw_fd()),
        )?;
        // FFmpeg starts next and needs this end of the pipe under the same number.
        unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFD, 0) };
        let mut input = args(["-use_wallclock_as_timestamps", "1", "-f", "rawvideo"]);
        input.extend(args(["-pixel_format", "nv12", "-color_range", "tv"]));
        input.extend(args(["-colorspace", "bt709", "-color_trc", "bt709"]));
        // The rate only sets the clock to milliseconds. Arrival times decide the real one.
        input.extend(args(["-color_primaries", "bt709", "-framerate", "1000"]));
        input.extend([
            "-video_size".into(),
            format!("{w}x{h}"),
            "-i".into(),
            format!("pipe:{}", pipe.as_raw_fd()),
        ]);
        self.feeder = Some(Feeder {
            child,
            pipe: Some(pipe),
            screen,
            sizes,
        });
        Ok((input, ",hwupload_cuda".into(), (w, h)))
    }
    /// The portal only reports the size in scaled desktop units. Ask the stream for its pixels.
    fn measure(&mut self) -> Result<(u32, u32)> {
        // Plain memory works everywhere, with or without the GPU.
        let (mut child, sizes) = self.pipeline("! video/x-raw ! fakesink", None)?;
        let size = sizes.recv_timeout(Duration::from_secs(5));
        let _ = child.kill();
        let _ = child.wait();
        let Ok((w, h)) = size else {
            // This share is dead. Ask the desktop for a new one.
            self.portal.release();
            bail!("The shared screen sent no picture")
        };
        Ok((w & !1, h & !1))
    }
    /// Start GStreamer on the shared screen. Also returns the screen's size whenever it changes.
    fn pipeline(
        &mut self,
        rest: &str,
        out: Option<RawFd>,
    ) -> Result<(Child, mpsc::Receiver<(u32, u32)>)> {
        let (remote, node): (OwnedFd, u32) = self.portal.stream()?;
        let mut cmd = Command::new("gst-launch-1.0");
        cmd.arg("-v")
            .args(format!("pipewiresrc name=screen fd={}", remote.as_raw_fd()).split(' '))
            .args(format!("path={node} {rest}").split(' '))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        inherit(&mut cmd, remote.as_raw_fd());
        if let Some(out) = out {
            inherit(&mut cmd, out);
        }
        let mut child = os::spawn(&mut cmd).context("Install the GStreamer tools")?;
        let (tx, sizes) = mpsc::channel();
        let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        log_errors("GStreamer", stderr);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(size) = caps_size(&line) {
                    let _ = tx.send(size);
                }
            }
        });
        Ok((child, sizes))
    }
    fn check(&mut self) -> Result<()> {
        if let Some(why) = self.portal.poll() {
            bail!(why)
        }
        let feeder = self.feeder.as_mut().context("No screen stream")?;
        // FFmpeg has its own copy by now. Close ours so GStreamer notices when FFmpeg exits.
        feeder.pipe = None;
        if let Some(exit) = feeder.child.try_wait()? {
            bail!("Screen stream ended ({exit})")
        }
        for (w, h) in feeder.sizes.try_iter() {
            if (w & !1, h & !1) != feeder.screen {
                bail!("The display changed")
            }
        }
        Ok(())
    }
    /// The shared screen itself may be gone, so ask for it again before blaming the GPU.
    fn failed(&mut self, times: u32) {
        self.feeder = None;
        if times >= 2 {
            self.portal.release();
        }
        if times.is_multiple_of(4) {
            self.cpu = !self.cpu;
        }
    }
}
struct Feeder {
    child: Child,
    pipe: Option<PipeReader>,
    /// The shared screen's size in pixels when this capture started.
    screen: (u32, u32),
    sizes: mpsc::Receiver<(u32, u32)>,
}
impl Drop for Feeder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
/// Let a child keep one descriptor open under the same number.
fn inherit(cmd: &mut Command, fd: RawFd) {
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
/// Read the screen's size from the format that `gst-launch-1.0 -v` prints for it.
fn caps_size(line: &str) -> Option<(u32, u32)> {
    let (_, caps) = line.split_once("GstPipeWireSrc:screen.GstPad:src: caps = ")?;
    let field = |name| {
        let (_, rest) = caps.split_once(name)?;
        let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
        digits.parse().ok().filter(|&n| n > 1)
    };
    Some((field(" width=(int)")?, field(" height=(int)")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn video_finishes_after_audio() {
        let packet = 1024; // One AAC frame.
        let audio = os::audio::LAG + 2 * packet;
        let delay: u64 = ENCODER[3].parse().unwrap();
        let video = delay * crate::audio::RATE as u64 / 60;
        assert!(video > audio, "FFmpeg would pause the screen");
    }
    #[test]
    fn clips_keep_the_shape_of_the_screen() {
        let s = Settings {
            height: 1440,
            ..Default::default()
        };
        assert_eq!(fit(&s, (1920, 1080)), (1920, 1080));
        assert_eq!(fit(&s, (3840, 1600)), (3456, 1440));
        assert_eq!(upload((1920, 1080), (1920, 1080)), ",hwupload_cuda");
        let scaled = upload((3840, 1600), (3456, 1440));
        assert!(scaled.ends_with(",scale_cuda=3456:1440"));
    }
    #[test]
    fn stream_size_comes_from_the_source_only() {
        let pad = "/GstPipeline:pipeline0/GstPipeWireSrc:screen.GstPad:src: caps = ";
        let caps = "video/x-raw, format=(string)BGRx, width=(int)3840, height=(int)2160, max-framerate=(fraction)60/1";
        assert_eq!(caps_size(&format!("{pad}{caps}")), Some((3840, 2160)));
        assert_eq!(caps_size(&format!("{pad}video/x-raw(ANY)")), None);
        let scaled = "/GstPipeline:pipeline0/GstFdSink:fdsink0.GstPad:sink: caps = ";
        assert_eq!(caps_size(&format!("{scaled}{caps}")), None);
    }
}
