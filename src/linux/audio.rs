//! Default output and microphone through the PulseAudio protocol, which PipeWire also serves.
use super::wait;
use crate::{
    audio::{RATE, Track, sample_pos},
    os,
};
use anyhow::{Context, Result, bail};
use pulseaudio::{Client, RecordStream, protocol::*};
use std::{
    io::{self, Write},
    process::ChildStdin,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

/// How far the mixer runs behind live, in samples. See `capture::DELAY` before raising it.
pub const LAG: u64 = RATE as u64 * 80 / 1000;
const FRAME: usize = 4;
/// Ask for 10 ms packets.
const PACKET: usize = RATE / 100 * FRAME;
const LIMIT: Duration = Duration::from_secs(2);

/// FFmpeg stops reading for seconds while the GPU starts. Write from a second thread, so the mixer
/// can keep draining the devices. The thread ends when either side closes.
pub fn output(mut pipe: ChildStdin) -> Backlog {
    // 30 seconds of the mixer's 10 ms blocks.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(3000);
    thread::spawn(move || rx.iter().try_for_each(|b| pipe.write_all(&b)));
    Backlog(tx)
}
pub struct Backlog(mpsc::SyncSender<Vec<u8>>);
impl Write for Backlog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.0.try_send(bytes.into()) {
            Ok(()) => Ok(bytes.len()),
            Err(mpsc::TrySendError::Full(_)) => Err(io::Error::other("FFmpeg fell behind")),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One connection to the audio server, reopened after it restarts.
pub struct Host(Option<Client>);
impl Host {
    pub fn new() -> Result<Self> {
        Ok(Self(None))
    }
    /// Follow the default device. Returns true after connecting to a new one.
    pub fn refresh(&mut self, input: &mut Option<Input>, mic: bool) -> Result<bool> {
        let result = self.connect(input, mic);
        if result.is_err() {
            self.0 = None;
        }
        result
    }
    fn connect(&mut self, input: &mut Option<Input>, mic: bool) -> Result<bool> {
        let client = match &self.0 {
            Some(c) => c,
            None => self
                .0
                .insert(Client::from_env(c"RustClipper").context("Connecting to PulseAudio")?),
        };
        let source = if mic {
            let info = wait(
                LIMIT,
                client.source_info_by_name(c"@DEFAULT_SOURCE@".into()),
            )?
            .context("No microphone")?;
            // With no microphone, the default source can be the desktop audio again.
            if info.monitor_of_sink_index.is_some() {
                bail!("No microphone connected")
            }
            info.index
        } else {
            wait(LIMIT, client.sink_info_by_name(c"@DEFAULT_SINK@".into()))?
                .context("No audio output")?
                .monitor_source_index
                .context("The audio output cannot be recorded")?
        };
        if let Some(x) = input
            && x.source == source
        {
            x.measure()?;
            return Ok(false);
        }
        *input = None;
        *input = Some(Input::new(client, source, mic)?);
        Ok(true)
    }
}
#[derive(Default)]
struct Queue {
    bytes: Vec<u8>,
    /// Arrival time of the newest sample.
    at: u64,
}
pub struct Input {
    stream: RecordStream,
    source: u32,
    queue: Arc<Mutex<Queue>>,
    spare: Vec<u8>,
    samples: Vec<i16>,
    /// Frames between the sound and its arrival here.
    delay: u64,
    pub track: Track,
}
impl Input {
    fn new(client: &Client, source: u32, mic: bool) -> Result<Self> {
        let mut props = Props::new();
        props.set(
            Prop::MediaName,
            if mic {
                c"Replay microphone"
            } else {
                c"Replay desktop audio"
            },
        );
        let params = RecordStreamParams {
            sample_spec: SampleSpec {
                format: SampleFormat::S16Le,
                channels: 2,
                sample_rate: RATE as u32,
            },
            channel_map: ChannelMap::stereo(),
            source_index: Some(source),
            buffer_attr: stream::BufferAttr {
                max_length: u32::MAX,
                fragment_size: PACKET as u32,
                ..Default::default()
            },
            flags: stream::StreamFlags {
                adjust_latency: true,
                no_move: true,
                ..Default::default()
            },
            props,
            ..Default::default()
        };
        let queue = Arc::new(Mutex::new(Queue::default()));
        let sink = queue.clone();
        let stream = wait(
            LIMIT,
            client.create_record_stream(params, move |data: &[u8]| {
                let mut q = sink.lock().unwrap();
                // The reader drains every few milliseconds. Never grow past a second.
                if q.bytes.len() > RATE * FRAME {
                    q.bytes.clear();
                }
                q.bytes.extend_from_slice(data);
                q.at = os::ticks();
            }),
        )?
        .context("Opening the audio stream")?;
        let mut input = Self {
            stream,
            source,
            queue,
            spare: vec![],
            samples: vec![],
            delay: 0,
            // Packets are timed on arrival, so allow for scheduling delays.
            track: Track::new(RATE as u64 * 30 / 1000),
        };
        input.measure()?;
        Ok(input)
    }
    fn measure(&mut self) -> Result<()> {
        let t = wait(LIMIT, self.stream.timing_info())?.context("Reading audio latency")?;
        self.delay = t.source_usec.min(200_000) * RATE as u64 / 1_000_000;
        Ok(())
    }
    pub fn read(&mut self, mixed: u64) -> Result<()> {
        let at = {
            let mut q = self.queue.lock().unwrap();
            if q.bytes.is_empty() {
                return Ok(());
            }
            self.spare.clear();
            std::mem::swap(&mut self.spare, &mut q.bytes);
            q.at
        };
        self.samples.clear();
        self.samples.extend(
            self.spare
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b)),
        );
        let frames = self.samples.len() / 2;
        let start = sample_pos(at).saturating_sub(self.delay + frames as u64);
        self.track.put(start, frames, Some(&self.samples), mixed);
        Ok(())
    }
}
