//! The primary display through desktop duplication, which repeats frames while the screen is still.
use crate::{
    Settings,
    engine::{Source, Video, args, fit},
};
use anyhow::{Context, Result};
use windows::Win32::{
    Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
    System::StationsAndDesktops::*,
};

/// The encoder works on at most this many frames and holds two before writing them.
pub const ENCODER: &[&str] = &["-surfaces", "6", "-delay", "2"];

pub struct Screen;
impl Screen {
    pub fn new() -> Self {
        Self
    }
}
impl Source for Screen {
    fn blocked(&mut self) -> Option<String> {
        (!desktop_visible()).then(|| "Waiting for Windows to unlock the screen".into())
    }
    fn open(&mut self, s: &Settings, epoch: u64) -> Result<Video> {
        let (output, width, height) = primary_display()?;
        let fps = s.fps;
        let size = fit(s, (width, height));
        // Native frames stay on the GPU. FFmpeg 8.1 cannot scale them there on NVIDIA.
        let scale = if size == (width, height) {
            String::new()
        } else {
            let (w, h) = size;
            format!(",hwdownload,format=bgra,scale={w}:{h}:flags=area,format=nv12")
        };
        // WASAPI starts before the first screen frame. Pad that gap to keep A/V aligned.
        let filter = format!(
            "ddagrab=output_idx={output}:framerate={fps}{scale},setpts='PTS-STARTPTS+if(eq(N,0),st(0,max(0,(RTCTIME-{epoch}000)/1000000/TB)),ld(0))',fps=fps={fps}:start_time=0[v]"
        );
        Ok(Video {
            options: args(["-init_hw_device", "d3d11va", "-thread_queue_size", "256"]),
            input: vec![],
            filter,
            size,
            patience: 10,
        })
    }
}

/// The primary display's DXGI output index, width and height in pixels.
fn primary_display() -> Result<(u32, u32, u32)> {
    unsafe {
        // DXGI lists the adapter that owns the primary display first.
        let adapter = CreateDXGIFactory1::<IDXGIFactory1>()?.EnumAdapters1(0)?;
        let mut index = 0;
        loop {
            let output = adapter
                .EnumOutputs(index)
                .context("No primary display found")?;
            let area = output.GetDesc()?.DesktopCoordinates;
            // Windows places the primary display at the origin.
            if (area.left, area.top) == (0, 0) {
                return Ok((index, area.right as u32, area.bottom as u32));
            }
            index += 1;
        }
    }
}
/// False on the lock screen and during a UAC prompt, when Windows blocks desktop capture.
fn desktop_visible() -> bool {
    unsafe {
        OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS)
            .and_then(|desktop| CloseDesktop(desktop))
            .is_ok()
    }
}
