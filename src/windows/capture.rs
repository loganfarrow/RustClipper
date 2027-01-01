//! Primary monitor capture through filters built into FFmpeg.
use crate::{Result, Settings};
use std::process::Command;
use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::*};

/// Frames the encoder holds before writing them.
pub const DELAY: u32 = 2;
/// Seconds allowed before the first finished segment.
pub const FIRST_SEGMENT: u64 = 10;

pub enum View {
    Ready,
    // Linux desktops can change size or ask for permission. These filters follow on their own.
    #[allow(dead_code)]
    Changed,
    #[allow(dead_code)]
    Waiting(String),
}
pub struct Screen;
impl Screen {
    pub fn new() -> Self {
        Self
    }
    pub fn poll(&mut self) -> View {
        View::Ready
    }
    pub fn release(&mut self) {}
    /// Returns whether to try the other capture method next.
    pub fn reconnect(&mut self, _failures: u32) -> bool {
        true
    }
    /// `fallback` switches from Windows Graphics Capture to desktop duplication.
    pub fn open(&mut self, s: &Settings, fallback: bool, epoch: u64) -> Result<Source> {
        Ok(Source {
            global: ["-init_hw_device", "d3d11va", "-thread_queue_size", "256"]
                .map(String::from)
                .into(),
            video: vec![],
            filter: filter(s, fallback, epoch),
            name: if fallback {
                "Desktop duplication"
            } else {
                "Windows Graphics Capture"
            },
        })
    }
}
/// FFmpeg arguments for one recording session.
pub struct Source {
    pub global: Vec<String>,
    pub video: Vec<String>,
    pub filter: String,
    pub name: &'static str,
}
impl Source {
    pub fn attach(&self, _cmd: &mut Command) {}
    pub fn attached(&mut self) {}
    pub fn check(&mut self) -> Result<()> {
        Ok(())
    }
}
fn filter(s: &Settings, dda: bool, epoch: u64) -> String {
    let monitor =
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) } as usize;
    let (w, h, fps) = (s.height * 16 / 9, s.height, s.fps);
    let source = if dda {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetMonitorInfoW(monitor as _, &mut info) };
        let r = info.rcMonitor;
        let extra = if (r.right - r.left, r.bottom - r.top) == (w as i32, h as i32) {
            String::new()
        } else {
            format!(",hwdownload,format=bgra,scale={w}:{h},format=nv12")
        };
        format!("ddagrab=output_idx=0:framerate={fps}:dup_frames=1{extra}")
    } else {
        format!(
            "gfxcapture=hmonitor={monitor}:capture_cursor=1:max_framerate={fps}:width={w}:height={h}:resize_mode=scale_aspect:scale_mode=bicubic"
        )
    };
    // WASAPI starts before the first screen frame. Pad that gap to keep A/V aligned.
    format!(
        "{source},setpts='PTS-STARTPTS+if(eq(N,0),st(0,max(0,(RTCTIME-{epoch}000)/1000000/TB)),ld(0))',fps=fps={fps}:start_time=0[v]"
    )
}
