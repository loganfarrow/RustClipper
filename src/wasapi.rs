use crate::{log, win};
use anyhow::{Context, Result};
use std::{
    io::Write,
    process::ChildStdin,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{Media::Audio::*, System::Com::*};

const RATE: usize = 48000;
const BLOCK: usize = 480;
const SIZE: usize = RATE * 2;
fn sample_pos(ticks: u64) -> u64 {
    ((ticks as u128 * RATE as u128) / 10_000_000) as u64
}

#[derive(Default)]
pub struct AudioState {
    pub active: AtomicBool,
    pub system: AtomicBool,
    pub mic: AtomicBool,
    pub mic_on: AtomicBool,
}
struct Input {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    id: String,
    data: Vec<i16>,
    next: Option<u64>,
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
        let id = win::take_string(dev.GetId()?)?;
        Ok((dev, id))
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
                data: vec![0; SIZE * 2],
                next: None,
            })
        }
    }
    // Position both devices on the same Windows performance-counter timeline.
    // Skip sound from before `mixed`. Its slot in the ring already belongs to the future.
    fn read(&mut self, mixed: u64) -> Result<()> {
        unsafe {
            for _ in 0..64 {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let (mut buf, mut n, mut flags, mut t) = (null_mut(), 0, 0, 0);
                self.capture
                    .GetBuffer(&mut buf, &mut n, &mut flags, None, Some(&mut t))?;
                let frames = n as usize;
                let current = win::qpc();
                let measured = if t == 0
                    || t.abs_diff(current) > 10_000_000
                    || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0
                {
                    sample_pos(current).saturating_sub(n as u64)
                } else {
                    sample_pos(t)
                };
                let base = self
                    .next
                    .filter(|&next| next.abs_diff(measured) < 240)
                    .unwrap_or(measured);
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !buf.is_null()
                {
                    Some(std::slice::from_raw_parts(buf.cast::<i16>(), frames * 2))
                } else {
                    None
                };
                let offset = base as usize % SIZE;
                for j in (mixed.saturating_sub(base) as usize)..frames {
                    let pos = ((offset + j) % SIZE) * 2;
                    self.data[pos] = samples.map_or(0, |s| s[j * 2]);
                    self.data[pos + 1] = samples.map_or(0, |s| s[j * 2 + 1]);
                }
                self.next = Some(base + n as u64);
                self.capture.ReleaseBuffer(n)?;
            }
        }
        Ok(())
    }
    fn mix(&mut self, pos: u64, out: &mut [i32]) {
        let offset = (pos as usize % SIZE) * 2;
        for (j, d) in out.iter_mut().enumerate() {
            let v = &mut self.data[(offset + j) % (SIZE * 2)];
            *d += *v as i32;
            *v = 0;
        }
    }
}
fn refresh(input: &mut Option<Input>, mic: bool) -> Result<()> {
    let (device, id) = endpoint(mic)?;
    if input.as_ref().is_none_or(|x| x.id != id) {
        *input = Some(Input::new(device, id, mic)?);
        log(if mic {
            "Microphone connected"
        } else {
            "Desktop audio connected"
        });
    }
    Ok(())
}
fn feed(mut pipe: ChildStdin, state: &AudioState, start: u64) -> Result<()> {
    let mut sources: [Option<Input>; 2] = [None, None];
    let mut pos = sample_pos(start);
    let mut poll = Instant::now();
    let mut was_mic = false;
    let mut last_warning = [None, None];
    let mut gain = 1.0_f32;
    while state.active.load(Relaxed) {
        // Set the goal before reading. Opening a slow device must not skip sound still waiting in the other.
        let target = sample_pos(win::qpc()).saturating_sub(7200);
        let mic = state.mic_on.load(Relaxed);
        let refresh_now = Instant::now() >= poll || mic != was_mic;
        if refresh_now {
            poll = Instant::now() + Duration::from_secs(2);
        }
        was_mic = mic;
        for (i, s) in sources.iter_mut().enumerate() {
            if i == 1 && !mic {
                *s = None;
                state.mic.store(false, Relaxed);
                continue;
            }
            let result = (|| -> Result<()> {
                if refresh_now {
                    refresh(s, i == 1)?
                }
                if let Some(src) = s {
                    src.read(pos)?;
                }
                Ok(())
            })();
            if let Err(e) = result {
                if last_warning[i].is_none_or(|t: Instant| t.elapsed().as_secs() >= 30) {
                    log(format!(
                        "{} audio will retry: {e:#}",
                        if i == 1 { "Mic" } else { "System" }
                    ));
                    last_warning[i] = Some(Instant::now());
                }
                *s = None;
            }
            (if i == 1 { &state.mic } else { &state.system }).store(s.is_some(), Relaxed);
        }
        if target.saturating_sub(pos) > RATE as u64 * 5 {
            anyhow::bail!("Audio fell behind real time")
        }
        while pos + BLOCK as u64 <= target {
            let mut mix = [0_i32; BLOCK * 2];
            for s in sources.iter_mut().flatten() {
                s.mix(pos, &mut mix);
            }
            let peak = mix.iter().map(|s| s.abs()).max().unwrap_or(0).max(1) as f32;
            gain = (gain + 0.01).min(1.0).min(32000.0 / peak);
            let mut bytes = [0_u8; BLOCK * 4];
            for (chunk, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(mix) {
                chunk.copy_from_slice(&((sample as f32 * gain) as i16).to_le_bytes());
            }
            pipe.write_all(&bytes)?;
            pos += BLOCK as u64;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
pub fn spawn(pipe: ChildStdin, start: u64, state: Arc<AudioState>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let run = || {
            let _com = win::Com::new(COINIT_MULTITHREADED)?;
            feed(pipe, &state, start)
        };
        if let Err(e) = run()
            && state.active.load(Relaxed)
        {
            log(format!("Audio stopped: {e:#}"))
        }
    })
}
