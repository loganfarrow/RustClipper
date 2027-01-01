//! WASAPI capture of the default output and microphone.
use crate::{
    audio::{RATE, Track, sample_pos},
    os,
};
use anyhow::{Context, Result, ensure};
use std::ptr::null_mut;
use windows::Win32::{Media::Audio::*, System::Com::*};

/// How far the mixer runs behind live, in samples. Late packets need this long to arrive.
pub const LAG: u64 = 7200;

/// Keeps COM initialized on the audio thread. Drop every Input first.
pub struct Host;
impl Host {
    pub fn new() -> Result<Self> {
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ensure!(com.is_ok(), "Could not initialize audio COM");
        Ok(Self)
    }
    /// Follow the default device. Returns true after connecting to a new one.
    pub fn refresh(&mut self, input: &mut Option<Input>, mic: bool) -> Result<bool> {
        let (device, id) = endpoint(mic)?;
        if input.as_ref().is_some_and(|x| x.id == id) {
            return Ok(false);
        }
        *input = Some(Input::new(device, id, mic)?);
        Ok(true)
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
pub struct Input {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    id: String,
    pub track: Track,
}
impl Drop for Input {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
fn endpoint(mic: bool) -> Result<(IMMDevice, String)> {
    unsafe {
        let devs: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = devs.GetDefaultAudioEndpoint(if mic { eCapture } else { eRender }, eConsole)?;
        let key = dev.GetId()?;
        let id = key.to_string();
        CoTaskMemFree(Some(key.0.cast()));
        Ok((dev, id?))
    }
}
impl Input {
    fn new(device: IMMDevice, id: String, mic: bool) -> Result<Self> {
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 2,
                nSamplesPerSec: RATE as u32,
                nAvgBytesPerSec: RATE as u32 * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | if mic { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 3_000_000, 0, &format, None)
                .context("Opening shared WASAPI stream")?;
            let capture = client.GetService::<IAudioCaptureClient>()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                id,
                track: Track::new(240),
            })
        }
    }
    // Position both devices on the same Windows performance-counter timeline.
    pub fn read(&mut self) -> Result<()> {
        unsafe {
            for _ in 0..64 {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let (mut buf, mut n, mut flags, mut t) = (null_mut(), 0, 0, 0);
                self.capture
                    .GetBuffer(&mut buf, &mut n, &mut flags, None, Some(&mut t))?;
                let frames = n as usize;
                let current = os::ticks();
                let measured = if t == 0
                    || t.abs_diff(current) > 10_000_000
                    || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0
                {
                    sample_pos(current).saturating_sub(n as u64)
                } else {
                    sample_pos(t)
                };
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !buf.is_null()
                {
                    Some(std::slice::from_raw_parts(buf.cast::<i16>(), frames * 2))
                } else {
                    None
                };
                self.track.put(measured, frames, samples);
                self.capture.ReleaseBuffer(n)?;
            }
        }
        Ok(())
    }
}
