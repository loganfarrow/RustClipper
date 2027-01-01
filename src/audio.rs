//! Mixes system sound and the microphone into one continuous stream for FFmpeg.
use crate::{
    log,
    os::{
        self,
        audio::{Host, Input, LAG},
    },
};
use anyhow::Result;
use std::{
    io::Write,
    process::ChildStdin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

pub const RATE: usize = 48000;
const BLOCK: usize = 480;
const SIZE: usize = RATE * 2;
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
/// Two seconds of one device, positioned on the clock that both devices share.
pub struct Track {
    data: Vec<i16>,
    next: Option<u64>,
    slack: u64,
}
impl Track {
    /// `slack` is how far a packet's measured position may drift before the packet is moved.
    pub fn new(slack: u64) -> Self {
        Self {
            data: vec![0; SIZE * 2],
            next: None,
            slack,
        }
    }
    /// Store stereo samples, or silence, captured at `measured`.
    /// Skip sound from before `mixed`. Its slot in the ring already belongs to the future.
    pub fn put(&mut self, measured: u64, frames: usize, samples: Option<&[i16]>, mixed: u64) {
        let base = self
            .next
            .filter(|&next| next.abs_diff(measured) < self.slack)
            .unwrap_or(measured);
        let offset = base as usize % SIZE;
        for j in (mixed.saturating_sub(base) as usize)..frames {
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
fn feed(mut pipe: impl Write, state: &AudioState, start: u64) -> Result<()> {
    let mut host = Host::new()?;
    let mut sources: [Option<Input>; 2] = [None, None];
    let mut pos = sample_pos(start);
    let mut poll = Instant::now();
    let mut was_mic = false;
    let mut last_warning = [None, None];
    let mut gain = 1.0_f32;
    while state.active.load(Relaxed) {
        // Set the goal before reading. Opening a slow device must not skip sound still waiting in the other.
        let target = sample_pos(os::ticks()).saturating_sub(LAG);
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
                if refresh_now && host.refresh(s, i == 1)? {
                    log(if i == 1 {
                        "Microphone connected"
                    } else {
                        "Desktop audio connected"
                    });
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
                s.track.mix(pos, &mut mix);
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
        if let Err(e) = feed(os::audio::output(pipe), &state, start)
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
        t.put(1000, 2, Some(&[1, 1, 2, 2]), 0);
        t.put(1050, 1, Some(&[3, 3]), 0); // Late by 48 frames, still the next sample.
        t.put(1200, 1, Some(&[4, 4]), 0); // The device really was silent in between.
        let mut out = [0; 8];
        t.mix(1000, &mut out);
        assert_eq!(out, [1, 1, 2, 2, 3, 3, 0, 0]);
        let mut out = [0; 2];
        t.mix(1200, &mut out);
        assert_eq!(out, [4, 4]);
        t.mix(1200, &mut out);
        assert_eq!(out, [4, 4], "Samples are consumed once");
    }
    #[test]
    fn late_sound_does_not_come_back_as_an_echo() {
        let mut t = Track::new(100);
        // The mixer has already passed 1001. Only the last frame is still useful.
        t.put(999, 3, Some(&[1, 1, 2, 2, 3, 3]), 1001);
        t.put(1002, 1, Some(&[4, 4]), 5000);
        let mut out = [0; 2 * SIZE];
        t.mix(1001, &mut out);
        assert_eq!(out[..2], [3, 3]);
        assert!(out[2..].iter().all(|&v| v == 0));
    }
}
