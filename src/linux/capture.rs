//! Screen capture. X11 uses FFmpeg directly. Wayland asks the desktop for a PipeWire stream.
use super::portal::Portal;
use crate::{Result, Settings, engine::log_errors, now_ms, os};
use anyhow::{Context, bail};
use std::{
    env,
    io::PipeReader,
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xproto::ConnectionExt as _},
    rust_connection::RustConnection,
};

/// Frames the encoder holds before writing them.
///
/// FFmpeg pauses whichever input is ahead. A paused screen loses frames, so finished video has to
/// trail finished audio: this delay must stay longer than `audio::LAG` plus one AAC packet.
pub const DELAY: u32 = 10;
/// Seconds allowed before the first finished segment. CUDA compiles its scaler on first use.
pub const FIRST_SEGMENT: u64 = 30;

pub enum View {
    Ready,
    /// The display changed size or moved. Start a new recording session.
    Changed,
    /// Nothing to record until the user or the desktop acts.
    Waiting(String),
}
/// The screen being recorded. It outlives encoder restarts, so Wayland asks only once.
pub enum Screen {
    X11(Box<Monitor>),
    Wayland(Portal),
}
impl Screen {
    pub fn new() -> Self {
        if super::wayland() {
            Self::Wayland(Portal::default())
        } else {
            Self::X11(Box::default())
        }
    }
    pub fn poll(&mut self) -> View {
        match self {
            Self::X11(m) => m.poll(),
            Self::Wayland(p) => p.poll(),
        }
    }
    /// Stop sharing while paused, so the desktop's recording indicator turns off.
    pub fn release(&mut self) {
        match self {
            Self::X11(m) => **m = Monitor::default(),
            Self::Wayland(p) => p.release(),
        }
    }
    /// Returns whether to try the other conversion method next. On Wayland the shared screen
    /// itself may be gone, so ask for it again before blaming the GPU.
    pub fn reconnect(&mut self, failures: u32) -> bool {
        self.release();
        matches!(self, Self::X11(_)) || failures.is_multiple_of(4)
    }
    /// `fallback` scales and converts on the CPU instead of the GPU.
    pub fn open(&mut self, s: &Settings, fallback: bool, epoch: u64) -> Result<Source> {
        match self {
            Self::X11(m) => m.open(s, fallback, epoch),
            Self::Wayland(p) => {
                let (node, size) = p.stream()?;
                stream(s, fallback, epoch, p.remote()?, node, size)
            }
        }
    }
}
/// FFmpeg arguments for one recording session, plus the process feeding it on Wayland.
pub struct Source {
    pub global: Vec<String>,
    pub video: Vec<String>,
    pub filter: String,
    pub name: &'static str,
    clock: i128,
    feeder: Option<Child>,
    pipe: Option<PipeReader>,
}
/// Video uses wall-clock times and audio a clock that stops during sleep. Returns the distance
/// between them in milliseconds, which only changes after a suspend or a clock correction.
fn clock() -> i128 {
    now_ms() as i128 - os::ticks() as i128 / 10_000
}
impl Source {
    pub fn attach(&self, cmd: &mut Command) {
        if let Some(pipe) = &self.pipe {
            inherit(cmd, pipe.as_raw_fd());
        }
    }
    /// FFmpeg has its own copy of the pipe now. Close ours so either side notices an exit.
    pub fn attached(&mut self) {
        self.pipe = None;
    }
    pub fn check(&mut self) -> Result<()> {
        if clock().abs_diff(self.clock) > 200 {
            bail!("The system slept or changed its clock")
        }
        if let Some(c) = &mut self.feeder
            && let Some(exit) = c.try_wait()?
        {
            bail!("Screen stream ended ({exit})")
        }
        Ok(())
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        if let Some(mut c) = self.feeder.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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
/// Capture timestamps are wall-clock times. Keep them so the filter can use them.
fn global(fallback: bool) -> Vec<String> {
    let mut list = args(["-copyts"]);
    if !fallback {
        list.extend(args(["-init_hw_device", "cuda"]));
    }
    list
}
fn args<const N: usize>(list: [&str; N]) -> Vec<String> {
    list.map(String::from).into()
}
/// Frames carry their capture time. Place them on the audio timeline, which starts at `epoch`,
/// then hold the first frame back to zero so both streams start together.
fn on_timeline(epoch: u64) -> String {
    format!("setpts='PTS-{epoch}/1000/TB'")
}
fn cfr(fps: u32) -> String {
    format!("fps=fps={fps}:start_time=0")
}
/// Largest even size inside `limit` with the shape of `size`.
fn fit(size: (u32, u32), limit: (u32, u32)) -> (u32, u32) {
    let (w, h) = (size.0.max(1) as u64, size.1.max(1) as u64);
    let (mw, mh) = (limit.0 as u64, limit.1 as u64);
    let (w, h) = if w * mh > h * mw {
        (mw, h * mw / w)
    } else {
        (w * mh / h, mh)
    };
    ((w as u32).max(2) & !1, (h as u32).max(2) & !1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}
/// The primary X11 monitor.
#[derive(Default)]
pub struct Monitor {
    conn: Option<(RustConnection, u32)>,
    area: Option<Area>,
    checked: Option<Instant>,
}
impl Monitor {
    fn poll(&mut self) -> View {
        if self
            .checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return View::Ready;
        }
        match self.measure() {
            Ok(area) => {
                self.checked = Some(Instant::now());
                let old = self.area.replace(area);
                if old.is_some_and(|old| old != area) {
                    View::Changed
                } else {
                    View::Ready
                }
            }
            Err(e) => {
                *self = Self::default();
                View::Waiting(format!("X11 display unavailable: {e:#}"))
            }
        }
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
    fn open(&self, s: &Settings, fallback: bool, epoch: u64) -> Result<Source> {
        let area = self.area.context("No X11 display")?;
        let (w, h) = (area.w & !1, area.h & !1);
        let mut video = args(["-f", "x11grab", "-framerate"]);
        video.extend([
            s.fps.to_string(),
            "-video_size".into(),
            format!("{w}x{h}"),
            "-grab_x".into(),
            area.x.to_string(),
            "-grab_y".into(),
            area.y.to_string(),
            "-i".into(),
            env::var("DISPLAY").context("DISPLAY is not set")?,
        ]);
        Ok(Source {
            global: global(fallback),
            video,
            filter: x11_filter(s, fallback, epoch, (w, h)),
            name: if fallback {
                "X11 capture, CPU scaling"
            } else {
                "X11 capture"
            },
            clock: clock(),
            feeder: None,
            pipe: None,
        })
    }
}
fn x11_filter(s: &Settings, fallback: bool, epoch: u64, size: (u32, u32)) -> String {
    let (w, h) = (s.height * 16 / 9, s.height);
    let inside = fit(size, (w, h));
    let scale = if fallback {
        format!(
            ",scale={}:{}:out_color_matrix=bt709:out_range=tv,format=nv12,pad={w}:{h}:-1:-1,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            inside.0, inside.1
        )
    } else if size == (w, h) {
        // NVENC converts the desktop's own pixels. Uploading first keeps its queue out of RAM.
        ",hwupload_cuda".into()
    } else if inside == (w, h) {
        format!(",hwupload_cuda,scale_cuda={w}:{h}")
    } else {
        // Add black bars first. The result has the shape of the recording.
        let (pw, ph) = if size.0 * h > size.1 * w {
            (size.0, (size.0 * h).div_ceil(w).next_multiple_of(2))
        } else {
            ((size.1 * w).div_ceil(h).next_multiple_of(2), size.1)
        };
        format!(",pad={pw}:{ph}:-1:-1,hwupload_cuda,scale_cuda={w}:{h}")
    };
    format!("[1:v]{}{scale},{}[v]", on_timeline(epoch), cfr(s.fps))
}

/// GStreamer reads the PipeWire stream, converts it to NV12 and pipes raw frames to FFmpeg.
fn stream(
    s: &Settings,
    fallback: bool,
    epoch: u64,
    remote: std::os::fd::OwnedFd,
    node: u32,
    size: Option<(u32, u32)>,
) -> Result<Source> {
    let (w, h) = (s.height * 16 / 9, s.height);
    let (iw, ih) = fit(size.unwrap_or((w, h)), (w, h));
    let (pipe, out) = std::io::pipe()?;
    // Room for more than one page run of a 4K frame. Smaller limits still work.
    unsafe { libc::fcntl(out.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20) };
    let convert = if fallback {
        format!(
            "videoconvertscale add-borders=false ! video/x-raw,format=NV12,width={iw},height={ih},pixel-aspect-ratio=1/1"
        )
    } else {
        format!(
            "glupload ! glcolorconvert ! glcolorscale ! video/x-raw(memory:GLMemory),format=RGBA,width={iw},height={ih},pixel-aspect-ratio=1/1 ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709 ! gldownload ! video/x-raw,format=NV12"
        )
    };
    // Desktops send frames only when something changes. Repeat the last one in between.
    // A fixed rate also keeps fast monitors from sending more than the recording needs.
    let pipeline = format!(
        "pipewiresrc fd={} path={node} do-timestamp=true keepalive-time={} ! videorate skip-to-first=true ! video/x-raw(ANY),framerate={}/1 ! {convert} ! queue max-size-buffers=2 leaky=downstream ! fdsink fd={} sync=false",
        remote.as_raw_fd(),
        1000 / s.fps,
        s.fps,
        out.as_raw_fd()
    );
    let mut cmd = os::command(Path::new("gst-launch-1.0"));
    cmd.arg("-q")
        .args(pipeline.split(' '))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    inherit(&mut cmd, remote.as_raw_fd());
    inherit(&mut cmd, out.as_raw_fd());
    let mut feeder = cmd
        .spawn()
        .context("Starting gst-launch-1.0. Install the GStreamer tools")?;
    if let Some(stderr) = feeder.stderr.take() {
        log_errors("GStreamer", stderr);
    }
    let mut video = args([
        "-use_wallclock_as_timestamps",
        "1",
        "-f",
        "rawvideo",
        "-pixel_format",
        "nv12",
        // Only sets the clock to milliseconds. Arrival times decide the real rate.
        "-framerate",
        "1000",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-video_size",
    ]);
    video.extend([
        format!("{iw}x{ih}"),
        "-i".into(),
        format!("pipe:{}", pipe.as_raw_fd()),
    ]);
    let mut finish = String::new();
    if (iw, ih) != (w, h) {
        finish += &format!(",pad={w}:{h}:-1:-1");
    }
    if !fallback {
        finish += ",hwupload_cuda";
    }
    Ok(Source {
        global: global(fallback),
        video,
        filter: format!("[1:v]{}{finish},{}[v]", on_timeline(epoch), cfr(s.fps)),
        name: if fallback {
            "PipeWire capture, CPU scaling"
        } else {
            "PipeWire capture"
        },
        clock: clock(),
        feeder: Some(feeder),
        pipe: Some(pipe),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn screens_keep_their_shape() {
        assert_eq!(fit((2560, 1440), (3840, 2160)), (3840, 2160));
        assert_eq!(fit((3440, 1440), (1920, 1080)), (1920, 802));
        assert_eq!(fit((1920, 1200), (1920, 1080)), (1728, 1080));
        assert_eq!(fit((1080, 1920), (1920, 1080)), (606, 1080));
        assert_eq!(fit((1366, 768), (1920, 1080)), (1920, 1078));
    }
    #[test]
    fn video_finishes_after_audio() {
        let packet = 1024; // One AAC frame.
        let audio = os::audio::LAG + 2 * packet;
        let video = DELAY as u64 * crate::audio::RATE as u64 / 60;
        assert!(video > audio, "FFmpeg would pause the screen");
    }
    #[test]
    fn native_size_skips_scaling() {
        let s = Settings {
            height: 1440,
            ..Default::default()
        };
        assert!(!x11_filter(&s, false, 1, (2560, 1440)).contains("scale"));
        assert!(!x11_filter(&s, false, 1, (3840, 2160)).contains("pad"));
        let ultrawide = x11_filter(&s, false, 1, (3440, 1440));
        assert!(ultrawide.contains("pad=3440:1936:-1:-1,hwupload_cuda,scale_cuda=2560:1440"));
        let tall = x11_filter(&s, false, 1, (1920, 1200));
        assert!(tall.contains("pad=2134:1200:-1:-1"));
    }
}
