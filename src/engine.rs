use super::{
    audio::AudioState,
    os::capture::{DELAY, FIRST_SEGMENT, Screen, Source, View},
    replay::{RESERVE, Ring, STEP},
    *,
};
use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStderr, Stdio},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

fn encoder(s: &Settings) -> Vec<String> {
    let max = match s.height {
        2160 => 60,
        1440 => 40,
        _ => 24,
    };
    let target = match s.height {
        2160 => 40,
        1440 => 25,
        _ => 15,
    };
    let gop = (s.fps * STEP).to_string();
    [
        "-map",
        "[v]",
        "-map",
        "0:a",
        "-c:v",
        "av1_nvenc",
        "-preset",
        "p4",
        "-surfaces",
        &(DELAY + 4).to_string(),
        "-delay",
        &DELAY.to_string(),
        "-bf",
        "0",
        "-rc",
        "vbr",
        "-cq",
        &s.quality.to_string(),
        "-b:v",
        &format!("{target}M"),
        "-maxrate",
        &format!("{max}M"),
        "-bufsize",
        &format!("{}M", max * 2),
        "-g",
        &gop,
        "-forced-idr",
        "1",
        "-force_key_frames",
        &format!("expr:gte(t,n_forced*{STEP})"),
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-f",
        "segment",
        "-segment_time",
        &STEP.to_string(),
        "-reset_timestamps",
        "1",
        "-segment_format",
        "matroska",
    ]
    .iter()
    .map(|v| v.to_string())
    .collect()
}
/// Keep the first few complaints from a media process in the recorder log.
pub fn log_errors(name: &'static str, stderr: ChildStderr) {
    thread::spawn(move || {
        for (i, line) in BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .enumerate()
        {
            if i < 8 {
                log(format!("{name}: {line}"))
            }
        }
    });
}
struct Capture {
    child: Child,
    _job: os::Handle,
    source: Option<Source>,
    audio: Arc<AudioState>,
    pump: Option<thread::JoinHandle<()>>,
    progress: Arc<AtomicU64>,
    id: u64,
    seq: u64,
    dir: PathBuf,
    birth: Instant,
    last: Instant,
}
impl Capture {
    /// Without a screen, record a generated picture and tone.
    fn start(s: &Settings, screen: Option<&mut Screen>, fallback: bool) -> Result<Self> {
        let dir = s.root.join("Buffer");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(s.clips())?;
        anyhow::ensure!(
            os::free(&dir) > RESERVE + 500_000_000,
            "Less than 10.5 GB free on the replay drive"
        );
        // Wall and monotonic clocks for the same instant: video uses one, audio the other.
        let (id, start) = (now_ms(), os::ticks());
        let mut source = screen.map(|x| x.open(s, fallback, id)).transpose()?;
        let mut cmd = os::command(&s.ffmpeg);
        cmd.current_dir(&dir).args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-progress",
            "pipe:1",
            "-stats_period",
            "0.5",
        ]);
        if let Some(source) = &source {
            cmd.args(&source.global)
                .args([
                    "-probesize",
                    "32",
                    "-analyzeduration",
                    "0",
                    "-f",
                    "s16le",
                    "-ar",
                    "48000",
                    "-ac",
                    "2",
                    "-i",
                    "pipe:0",
                ])
                .args(&source.video)
                .args(["-filter_complex", &source.filter])
                .stdin(Stdio::piped());
            source.attach(&mut cmd);
        } else {
            cmd.args([
                "-re",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-filter_complex",
                &format!(
                    "testsrc2=size={}x{}:rate={}[v]",
                    s.height * 16 / 9,
                    s.height,
                    s.fps
                ),
            ])
            .stdin(Stdio::null());
        }
        let mut child = cmd
            .args(encoder(s))
            .arg(format!("RustClipper-{id}-%08d.mkv"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Starting FFmpeg")?;
        if let Some(source) = &mut source {
            source.attached();
        }
        let job = match os::bind(&mut child) {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let progress = Arc::new(AtomicU64::new(0));
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let count = progress.clone();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(n) = line
                    .strip_prefix("frame=")
                    .and_then(|s| s.trim().parse().ok())
                {
                    count.store(n, Relaxed);
                }
            }
        });
        log_errors("FFmpeg", stderr);
        let audio = Arc::new(AudioState::default());
        audio.active.store(true, Relaxed);
        audio.mic_on.store(s.mic, Relaxed);
        let pump = child
            .stdin
            .take()
            .map(|pipe| audio::spawn(pipe, start, audio.clone()));
        log(format!(
            "Capture started / {} / {} / {}",
            s.screen(),
            source.as_ref().map_or("test", |x| x.name),
            id
        ));
        Ok(Self {
            child,
            _job: job,
            source,
            audio,
            pump,
            progress,
            id,
            seq: 0,
            dir,
            birth: Instant::now(),
            last: Instant::now(),
        })
    }
    fn path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("RustClipper-{}-{n:08}.mkv", self.id))
    }
    fn collect(&mut self, s: &Settings, ring: &mut Ring) -> Result<bool> {
        let before = self.seq;
        while self.path(self.seq + 1).is_file() {
            let path = self.path(self.seq);
            let time = path
                .metadata()?
                .modified()?
                .duration_since(UNIX_EPOCH)?
                .as_millis() as u64;
            ring.add(path, self.id, s.minutes, time)?;
            self.seq += 1;
            self.last = Instant::now();
        }
        Ok(self.seq > before)
    }
    fn check(&mut self) -> Result<()> {
        if let Some(exit) = self.child.try_wait()? {
            bail!("FFmpeg exited ({exit})")
        }
        if self.pump.as_ref().is_some_and(|h| h.is_finished()) {
            bail!("Audio input disconnected")
        }
        if let Some(source) = &mut self.source {
            source.check()?;
        }
        let limit = if self.seq == 0 { FIRST_SEGMENT } else { 10 };
        if self.last.elapsed() > Duration::from_secs(limit) {
            bail!("No new segment for {limit} seconds")
        }
        Ok(())
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.audio.active.store(false, Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.pump.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(self.path(self.seq));
        log("Capture stopped");
    }
}
fn saver(cfg: Settings, shared: Shared, rx: mpsc::Receiver<PathBuf>) {
    for job in rx {
        shared.lock().unwrap().saving = true;
        match replay::finish(&cfg, &job) {
            Ok((file, n)) => {
                shared.lock().unwrap().last_save = Some(file.clone());
                notify(
                    &shared,
                    true,
                    if n == 1 {
                        format!("Saved {}", file.file_name().unwrap().to_string_lossy())
                    } else {
                        format!("Saved {n} parts across video changes")
                    },
                );
            }
            Err(e) => {
                log(format!("Save error: {e:#}"));
                notify(
                    &shared,
                    false,
                    "Save pending. Check disk space and restart to retry.".into(),
                )
            }
        }
        shared.lock().unwrap().saving = false;
    }
}
pub fn run(cfg: Settings, shared: Shared, rx: mpsc::Receiver<Action>) {
    loop_main(cfg, shared, rx, false)
}
fn loop_main(mut cfg: Settings, shared: Shared, rx: mpsc::Receiver<Action>, synthetic: bool) {
    let (job_tx, job_rx) = mpsc::channel();
    let save_cfg = cfg.clone();
    let status = shared.clone();
    let worker = thread::spawn(move || saver(save_cfg, status, job_rx));
    let buffer = cfg.root.join("Buffer");
    let jobs = cfg.root.join("Jobs");
    let mut setup = false;
    let mut session: Option<Capture> = None;
    let mut ring = Ring::default();
    let mut requested: Option<(u32, u64)> = None;
    let mut retry = Instant::now();
    let mut failures = 0u32;
    let mut fallback = false;
    let mut screen = (!synthetic).then(Screen::new);
    let mut waiting = false;
    let mut reason = String::new();
    let mut last_sweep = Instant::now();
    let mut last_save = 0_u64;
    loop {
        let mut exiting = false;
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(Action::Apply(new)) => {
                let video =
                    cfg.height != new.height || cfg.fps != new.fps || cfg.quality != new.quality;
                if new.minutes != cfg.minutes {
                    ring.extend(new.minutes)
                }
                if let Some(c) = session.as_mut() {
                    c.audio.mic_on.store(new.mic, Relaxed);
                    if video || !new.active {
                        let _ = c.collect(&cfg, &mut ring);
                        session = None;
                    }
                }
                cfg = new;
                retry = Instant::now();
                if video {
                    fallback = false;
                    failures = 0;
                }
            }
            Ok(Action::Save(n)) => {
                let at = now_ms();
                if requested.is_none() && at.saturating_sub(last_save) > 1200 {
                    requested = Some((n, at));
                    last_save = at;
                }
            }
            #[cfg(test)]
            Ok(Action::Fault) => {
                if let Some(c) = session.as_mut() {
                    let _ = c.child.kill();
                }
            }
            Ok(Action::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => exiting = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = now_ms();
        if !setup && Instant::now() >= retry {
            match os::private_dir(&cfg.root)
                .and_then(|_| fs::create_dir_all(&buffer))
                .and_then(|_| fs::create_dir_all(&jobs))
            {
                Ok(()) => {
                    if let Err(e) = replay::recover(&buffer, &mut ring, cfg.minutes) {
                        log(format!("Recovery: {e:#}"))
                    }
                    for dir in replay::pending(&jobs) {
                        let _ = job_tx.send(dir);
                    }
                    setup = true;
                }
                Err(e) => {
                    reason = format!("Replay drive unavailable: {e}");
                    retry = Instant::now() + Duration::from_secs(10);
                }
            }
        }
        let mut closed = false;
        if last_sweep.elapsed() >= Duration::from_secs(2) {
            ring.sweep(now);
            last_sweep = Instant::now();
            if session.is_some() && os::free(&buffer) < RESERVE {
                session = None;
                reason = "Paused to protect the last 10 GB of disk space".into();
                retry = Instant::now() + Duration::from_secs(15);
                notify(&shared, false, reason.clone());
            }
        }
        if let Some(screen) = &mut screen {
            let view = if cfg.active && setup {
                screen.poll()
            } else {
                screen.release();
                View::Ready
            };
            if !matches!(view, View::Ready)
                && let Some(c) = session.as_mut()
            {
                closed = c.collect(&cfg, &mut ring).unwrap_or(false);
                session = None;
            }
            waiting = matches!(view, View::Waiting(_));
            if let View::Waiting(why) = view {
                reason = why;
            }
        }
        if let Some(c) = session.as_mut() {
            match c.collect(&cfg, &mut ring).and_then(|new| {
                closed = new;
                c.check()
            }) {
                Ok(()) => {
                    if closed {
                        reason.clear();
                        failures = 0;
                    }
                }
                Err(e) => {
                    reason = e.to_string();
                    log(&reason);
                    let stalled = c.last.elapsed().as_secs() >= 10;
                    session = None;
                    failures += 1;
                    if stalled || failures.is_multiple_of(2) {
                        let swap = screen.as_mut().is_none_or(|x| x.reconnect(failures));
                        if swap {
                            fallback = !fallback;
                        }
                    }
                    if failures == 2 {
                        notify(
                            &shared,
                            false,
                            "Capture interrupted. Retrying automatically.".into(),
                        );
                    }
                    retry = Instant::now() + Duration::from_secs((1u64 << failures.min(4)) / 2);
                }
            }
        }
        if let Some((seconds, at)) = requested
            && (closed || session.is_none() || now.saturating_sub(at) > 4200 || exiting)
        {
            match ring.pin(&jobs, seconds, at) {
                Ok(job) => {
                    let _ = job_tx.send(job);
                }
                Err(e) => notify(&shared, false, e.to_string()),
            }
            requested = None;
        }
        if exiting {
            break;
        }
        if setup && cfg.active && !waiting && session.is_none() && Instant::now() >= retry {
            match Capture::start(&cfg, screen.as_mut(), fallback) {
                Ok(c) => session = Some(c),
                Err(e) => {
                    reason = format!("{e:#}");
                    log(&reason);
                    retry = Instant::now() + Duration::from_secs(10);
                }
            }
        }
        let mut st = shared.lock().unwrap();
        (st.seconds, st.bytes) = ring.stats();
        st.mic_live = session.as_ref().is_some_and(|s| s.audio.mic.load(Relaxed));
        st.sound = session
            .as_ref()
            .is_some_and(|s| s.audio.system.load(Relaxed));
        st.phase = if !cfg.active {
            "Paused"
        } else if let Some(c) = &session {
            if c.progress.load(Relaxed) > 0 {
                "Recording"
            } else {
                "Starting"
            }
        } else if waiting {
            "Waiting"
        } else {
            "Retrying"
        };
        st.detail = if let Some(c) = &session {
            if c.birth.elapsed().as_secs() > 3 && cfg.mic && !st.mic_live {
                "Microphone unavailable, retrying".into()
            } else if c.birth.elapsed().as_secs() > 3 && !st.sound {
                "System audio unavailable, retrying".into()
            } else {
                c.source.as_ref().map_or("Test pattern", |x| x.name).into()
            }
        } else if cfg.active {
            reason.clone()
        } else {
            "Unsaved video expires normally".into()
        };
    }
    drop(session);
    ring.sweep(u64::MAX);
    drop(job_tx);
    let _ = worker.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an NVIDIA GPU and ffmpeg"]
    fn simulated_replay() {
        let cfg = Settings {
            active: true,
            root: std::env::temp_dir().join(format!("RustClipper-test-{}", now_ms())),
            height: 1080,
            ffmpeg: std::env::var("RUSTCLIPPER_FFMPEG").unwrap().into(),
            ..Default::default()
        };
        let probe = cfg
            .ffmpeg
            .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
        let (tx, rx) = mpsc::channel();
        let st = Shared::default();
        let shared = st.clone();
        let mut new = cfg.clone();
        let handle = thread::spawn(move || loop_main(cfg, shared, rx, true));
        let wait = |ok: fn(&Status) -> bool| {
            for _ in 0..200 {
                if ok(&st.lock().unwrap()) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            panic!("Timeout: {}", st.lock().unwrap().detail)
        };
        wait(|s| s.seconds >= 6);
        new.mic = false;
        new.minutes = 5;
        tx.send(Action::Apply(new.clone())).unwrap();
        tx.send(Action::Save(4)).unwrap();
        wait(|s| s.last_save.is_some());
        let clip = st.lock().unwrap().last_save.clone().unwrap();
        let media = os::command(&probe)
            .args([
                "-v",
                "error",
                "-count_packets",
                "-show_entries",
                "stream=codec_name,nb_read_packets",
                "-of",
                "json",
            ])
            .arg(&clip)
            .output()
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&media.stdout).unwrap();
        println!("{info}");
        assert_eq!(info["streams"][0]["codec_name"], "av1");
        assert_eq!(info["streams"][0]["nb_read_packets"], "240");
        assert_eq!(info["streams"][1]["codec_name"], "aac");
        tx.send(Action::Fault).unwrap();
        wait(|s| s.phase == "Retrying");
        wait(|s| s.phase == "Recording" && s.seconds >= 10);
        new.fps = 30;
        tx.send(Action::Apply(new.clone())).unwrap();
        wait(|s| s.seconds >= 14);
        new.active = false;
        tx.send(Action::Apply(new.clone())).unwrap();
        wait(|s| s.phase == "Paused" && s.seconds >= 14);
        st.lock().unwrap().last_save = None;
        tx.send(Action::Save(0)).unwrap();
        wait(|s| s.last_save.is_some());
        tx.send(Action::Quit).unwrap();
        handle.join().unwrap();
        let count = fs::read_dir(new.clips()).unwrap().count();
        assert!(count >= 4, "Expected parts from 3 sessions");
        assert_eq!(fs::read_dir(new.root.join("Buffer")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(new.root.join("Jobs")).unwrap().count(), 0);
        println!(
            "Retained original segments, exported {count} files, recovered from encoder fault."
        );
        for f in fs::read_dir(new.clips()).unwrap().flatten() {
            fs::remove_file(f.path()).unwrap()
        }
        for d in ["Clips", "Buffer", "Jobs", ""] {
            fs::remove_dir(new.root.join(d)).unwrap()
        }
    }
}
