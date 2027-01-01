//! Mixes desktop audio and the microphone into one continuous stream for FFmpeg.
use crate::{
    log,
    os::{
        self,
        audio::{Host, Input},
    },
};
use anyhow::{Result, bail};
use std::{
    io::Write,
    process::ChildStdin,
    sync::{
        Arc,
        atomic::{
            AtomicBool,
            Ordering::{Relaxed, Release},
        },
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const RATE: usize = 48000;
const BLOCK: usize = 480;
const SIZE: usize = RATE * 2;
/// Blocks kept while FFmpeg is busy starting the GPU. 30 seconds.
const BACKLOG: usize = 30 * RATE / BLOCK;
pub fn sample_pos(ticks: u64) -> u64 {
    ((ticks as u128 * RATE as u128) / 10_000_000) as u64
}

#[derive(Default)]
pub struct AudioState {
    pub active: AtomicBool,
    pub system: AtomicBool,
    pub mic: AtomicBool,
    pub mic_on: AtomicBool,
}
/// Two seconds of one device, positioned on the shared monotonic timeline.
pub struct Track {
    data: Vec<i16>,
    next: Option<u64>,
    slack: u64,
}
impl Track {
    /// `slack` is how far a packet's measured position may drift before it is moved.
    pub fn new(slack: u64) -> Self {
        Self {
            data: vec![0; SIZE * 2],
            next: None,
            slack,
        }
    }
    /// Store interleaved stereo samples, or silence, captured at `measured`.
    pub fn put(&mut self, measured: u64, frames: usize, samples: Option<&[i16]>) {
        let base = self
            .next
            .filter(|&next| next.abs_diff(measured) < self.slack)
            .unwrap_or(measured);
        let offset = base as usize % SIZE;
        for j in 0..frames {
            let pos = ((offset + j) % SIZE) * 2;
            self.data[pos] = samples.map_or(0, |s| s[j * 2]);
            self.data[pos + 1] = samples.map_or(0, |s| s[j * 2 + 1]);
        }
        self.next = Some(base + frames as u64);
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
fn feed(pipe: mpsc::SyncSender<Vec<u8>>, state: &AudioState, start: u64) -> Result<()> {
    let mut host = Host::new()?;
    let mut sources: [Option<Input>; 2] = [None, None];
    let mut pos = sample_pos(start);
    let mut poll = Instant::now();
    let mut was_mic = false;
    let mut last_warning = [None, None];
    let mut gain = 1.0_f32;
    while state.active.load(Relaxed) {
        let mic = state.mic_on.load(Relaxed);
        let refresh_now = Instant::now() >= poll || mic != was_mic;
        if refresh_now {
            poll = Instant::now() + Duration::from_secs(2);
        }
        was_mic = mic;
        for (i, s) in sources.iter_mut().enumerate() {
            if i == 1 && !mic {
                *s = None;
                state.mic.store(false, Release);
                continue;
            }
            let result = (|| -> Result<()> {
                if refresh_now && host.refresh(s, i == 1)? {
                    log(if i == 1 {
                        "Microphone connected"
                    } else {
                        "Desktop audio connected"
                    });
                }
                if let Some(src) = s {
                    src.read()?;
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
            (if i == 1 { &state.mic } else { &state.system }).store(s.is_some(), Release);
        }
        let target = sample_pos(os::ticks()).saturating_sub(os::audio::LAG);
        if target.saturating_sub(pos) > RATE as u64 * 5 {
            bail!("Audio fell behind real time")
        }
        while pos + BLOCK as u64 <= target {
            let mut mix = [0_i32; BLOCK * 2];
            for s in sources.iter_mut().flatten() {
                s.track.mix(pos, &mut mix);
            }
            let peak = mix.iter().map(|s| s.abs()).max().unwrap_or(0).max(1) as f32;
            gain = (gain + 0.01).min(1.0).min(32000.0 / peak);
            let mut bytes = vec![0_u8; BLOCK * 4];
            for (chunk, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(mix) {
                chunk.copy_from_slice(&((sample as f32 * gain) as i16).to_le_bytes());
            }
            match pipe.try_send(bytes) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => bail!("FFmpeg fell behind real time"),
                Err(mpsc::TrySendError::Disconnected(_)) => bail!("FFmpeg closed its audio input"),
            }
            pos += BLOCK as u64;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
pub fn spawn(mut pipe: ChildStdin, start: u64, state: Arc<AudioState>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        // Write from a second thread, so a busy FFmpeg cannot stop the devices from being read.
        // It ends with either side: when this loop stops or when FFmpeg closes the pipe.
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(BACKLOG);
        thread::spawn(move || rx.iter().try_for_each(|b| pipe.write_all(&b)));
        if let Err(e) = feed(tx, &state, start)
            && state.active.load(Relaxed)
        {
            log(format!("Audio stopped: {e:#}"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jitter_stays_contiguous_and_real_gaps_stay_silent() {
        let mut t = Track::new(100);
        t.put(1000, 2, Some(&[1, 1, 2, 2]));
        t.put(1050, 1, Some(&[3, 3])); // Late by 48 frames, still the next sample.
        t.put(1200, 1, Some(&[4, 4])); // The device really was silent in between.
        let mut out = [0; 8];
        t.mix(1000, &mut out);
        assert_eq!(out, [1, 1, 2, 2, 3, 3, 0, 0]);
        let mut out = [0; 2];
        t.mix(1200, &mut out);
        assert_eq!(out, [4, 4]);
        t.mix(1200, &mut out);
        assert_eq!(out, [4, 4], "Samples are consumed once");
    }
}
