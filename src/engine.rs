use super::{
    audio::AudioState,
    os::capture::{ENCODER, Screen},
    replay::{RESERVE, Ring, STEP},
    *,
};
use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStderr, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

/// What to record. Each system provides its screen. The tests use a pattern.
pub trait Source {
    /// Why capture cannot start right now, such as a locked screen.
    fn blocked(&mut self) -> Option<String> {
        None
    }
    /// Prepare a capture that starts at `epoch`, in milliseconds.
    fn open(&mut self, s: &Settings, epoch: u64) -> Result<Video>;
    /// Called during capture. An error starts a new one.
    fn check(&mut self) -> Result<()> {
        Ok(())
    }
    /// Captures have failed this many times in a row without finishing a piece.
    fn failed(&mut self, _times: u32) {}
    /// Recording was paused.
    fn release(&mut self) {}
}
pub struct Video {
    /// FFmpeg arguments to place before and after the audio input.
    pub options: Vec<String>,
    pub input: Vec<String>,
    /// The FFmpeg filter that produces the picture.
    pub filter: String,
    /// Width and height. Runs that share them and the frame rate join into one clip.
    pub size: (u32, u32),
    /// Seconds allowed before the first piece is finished.
    pub patience: u64,
}
/// The screen's own size, or smaller to match the chosen height.
pub fn fit(s: &Settings, (width, height): (u32, u32)) -> (u32, u32) {
    if s.height < height {
        ((width * s.height / height) & !1, s.height)
    } else {
        (width, height)
    }
}
pub fn args<const N: usize>(list: [&str; N]) -> Vec<String> {
    list.map(String::from).into()
}
/// Keep the first few complaints from a media process in the recorder log.
pub fn log_errors(name: &'static str, stderr: ChildStderr) {
    thread::spawn(move || {
        let lines = BufReader::new(stderr).lines().map_while(Result::ok);
        for (i, line) in lines.enumerate() {
            if i < 8 {
                log(format!("{name}: {line}"))
            }
        }
    });
}
fn recorder(s: &Settings, video: &Video) -> Command {
    let (target, max) = match s.height {
        2160 => (40, 60),
        1440 => (25, 40),
        _ => (15, 24),
    };
    let mut cmd = Command::new(&s.ffmpeg);
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(&video.options)
        .args(["-probesize", "32", "-analyzeduration", "0"])
        .args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
        .args(&video.input)
        .args(["-filter_complex", &video.filter])
        .args(["-map", "[v]", "-map", "0:a", "-c:v", "av1_nvenc"])
        .args(["-preset", "p4"])
        .args(ENCODER)
        .args(["-bf", "0"])
        .args(["-rc", "vbr", "-cq", &s.quality.to_string()])
        .args([
            "-b:v",
            &format!("{target}M"),
            "-maxrate",
            &format!("{max}M"),
        ])
        .args(["-bufsize", &format!("{}M", max * 2)])
        .args(["-g", &(s.fps * STEP).to_string(), "-forced-idr", "1"])
        .args(["-force_key_frames", &format!("expr:gte(t,n_forced*{STEP})")])
        .args(["-c:a", "aac", "-b:a", "192k"])
        .args(["-f", "segment", "-segment_time", &STEP.to_string()])
        .args(["-reset_timestamps", "1", "-segment_format", "matroska"])
        // Print the name of each piece once it is finished.
        .args(["-segment_list", "pipe:1", "-segment_list_type", "flat"]);
    cmd
}

struct Capture {
    child: Child,
    audio: Arc<AudioState>,
    pump: Option<thread::JoinHandle<()>>,
    finished: Arc<AtomicU64>,
    dir: PathBuf,
    id: u64,
    format: String,
    patience: u64,
    /// Pieces already in the buffer. The piece with this number is still being written.
    seq: u64,
    birth: Instant,
    last: Instant,
}
impl Capture {
    fn start(s: &Settings, source: &mut dyn Source) -> Result<Self> {
        let dir = s.buffer();
        os::create_dir(&dir)?;
        ensure!(
            os::free(&dir)? > RESERVE + 500_000_000,
            "Less than 10.5 GB free on the replay drive"
        );
        let id = now_ms();
        let start = os::ticks();
        let video = source.open(s, id)?;
        let format = format!("{}x{}x{}", video.size.0, video.size.1, s.fps);
        let mut child = os::spawn(
            recorder(s, &video)
                .arg(format!("RustClipper-{id}-{format}-%08d.mkv"))
                .current_dir(&dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;

        let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let finished = Arc::new(AtomicU64::new(0));
        let count = finished.clone();
        thread::spawn(move || {
            for _ in BufReader::new(stdout).lines().map_while(Result::ok) {
                count.fetch_add(1, Relaxed);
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
        log(format!("Capture started / {format} / {id}"));
        Ok(Self {
            child,
            audio,
            pump,
            finished,
            dir,
            id,
            format,
            patience: video.patience,
            seq: 0,
            birth: Instant::now(),
            last: Instant::now(),
        })
    }
    fn path(&self, n: u64) -> PathBuf {
        let name = format!("RustClipper-{}-{}-{n:08}.mkv", self.id, self.format);
        self.dir.join(name)
    }
    /// Move finished pieces into the buffer.
    fn collect(&mut self, ring: &mut Ring, minutes: u32) -> Result<()> {
        while self.seq < self.finished.load(Relaxed) {
            ring.add(self.path(self.seq), minutes)?;
            self.seq += 1;
            self.last = Instant::now();
        }
        Ok(())
    }
    fn check(&mut self) -> Result<()> {
        if let Some(exit) = self.child.try_wait()? {
            bail!("FFmpeg exited ({exit})")
        }
        if self.pump.as_ref().is_some_and(|h| h.is_finished()) {
            bail!("Audio input disconnected")
        }
        let limit = if self.seq == 0 { self.patience } else { 10 };
        if self.last.elapsed() > Duration::from_secs(limit) {
            bail!("No new segment for {limit} seconds")
        }
        if os::free(&self.dir)? < RESERVE {
            bail!("Paused to protect the last 10 GB of disk space")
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

/// A pinned save and the folder its clip goes in.
struct Job {
    dir: PathBuf,
    clips: PathBuf,
}
fn saver(ffmpeg: PathBuf, shared: Shared, jobs: mpsc::Receiver<Job>) {
    for job in jobs {
        shared.lock().unwrap().saving = true;
        match replay::export(&ffmpeg, &job.clips, &job.dir) {
            Ok(files) => {
                let msg = match &files[..] {
                    [file] => format!("Saved {}", file.file_name().unwrap_or_default().display()),
                    parts => format!("Saved {} parts across video changes", parts.len()),
                };
                notify(&shared, true, msg);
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

struct Engine {
    cfg: Settings,
    shared: Shared,
    source: Box<dyn Source>,
    jobs: mpsc::Sender<Job>,
    ring: Ring,
    session: Option<Capture>,
    /// The length and time of a save that is waiting for its last piece.
    wanted: Option<(Option<u32>, u64)>,
    last_save: u64,
    recovered: bool,
    retry: Instant,
    failures: u32,
    problem: Option<String>,
}
pub fn run(cfg: Settings, shared: Shared, actions: mpsc::Receiver<Action>) {
    record(cfg, shared, actions, Box::new(Screen::new()))
}
fn record(cfg: Settings, shared: Shared, actions: mpsc::Receiver<Action>, source: Box<dyn Source>) {
    let (jobs, queue) = mpsc::channel();
    let (ffmpeg, status) = (cfg.ffmpeg.clone(), shared.clone());
    let worker = thread::spawn(move || saver(ffmpeg, status, queue));
    let mut engine = Engine {
        cfg,
        shared,
        source,
        jobs,
        ring: Ring::default(),
        session: None,
        wanted: None,
        last_save: 0,
        recovered: false,
        retry: Instant::now(),
        failures: 0,
        problem: None,
    };
    loop {
        let action = actions.recv_timeout(Duration::from_millis(150));
        engine.watch();
        match action {
            Ok(Action::Apply(new)) => engine.apply(new),
            Ok(Action::Save(seconds)) => engine.request(seconds),
            #[cfg(test)]
            Ok(Action::Fault) => {
                if let Some(c) = &mut engine.session {
                    let _ = c.child.kill();
                }
            }
            Ok(Action::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        engine.recover();
        engine.pin_when_ready();
        engine.ring.sweep(now_ms());
        engine.start();
        engine.publish();
    }
    engine.session = None;
    engine.pin_when_ready();
    engine.ring.sweep(u64::MAX);
    drop(engine);
    let _ = worker.join();
}
impl Engine {
    /// Collect finished pieces and stop a capture that has failed.
    fn watch(&mut self) {
        let Some(c) = &mut self.session else { return };
        match c
            .collect(&mut self.ring, self.cfg.minutes)
            .and_then(|()| c.check())
            .and_then(|()| self.source.check())
        {
            Ok(()) if c.seq > 0 => {
                self.failures = 0;
                self.problem = None;
            }
            Ok(()) => {}
            Err(e) => {
                self.session = None;
                self.fail(e);
                self.source.failed(self.failures);
            }
        }
    }
    fn fail(&mut self, e: anyhow::Error) {
        let reason = format!("{e:#}");
        log(&reason);
        self.failures += 1;
        if self.failures == 3 {
            let msg = format!("Capture interrupted, retrying automatically. {reason}");
            notify(&self.shared, false, msg);
        }
        self.problem = Some(reason);
        // Windows cuts capture off whenever a full-screen game opens or closes, and a display can
        // change size on any system. Start again at once.
        let wait = 500 * (self.failures.min(16) - 1);
        self.retry = Instant::now() + Duration::from_millis(wait as u64);
    }
    fn apply(&mut self, new: Settings) {
        let video = |s: &Settings| (s.height, s.fps, s.quality, s.root.clone());
        if !new.active || video(&new) != video(&self.cfg) {
            self.session = None;
            self.failures = 0;
            self.problem = None;
        }
        if !new.active {
            self.source.release();
        }
        if let Some(c) = &self.session {
            c.audio.mic_on.store(new.mic, Relaxed);
        }
        if new.minutes != self.cfg.minutes {
            self.ring.extend(new.minutes);
        }
        self.cfg = new;
        self.retry = Instant::now();
    }
    fn request(&mut self, seconds: Option<u32>) {
        let at = now_ms();
        if self.wanted.is_none() && at.saturating_sub(self.last_save) > 1200 {
            self.wanted = Some((seconds, at));
            self.last_save = at;
        }
    }
    /// Pin a requested save once the buffer reaches the key press, or once it cannot.
    fn pin_when_ready(&mut self) {
        let Some((seconds, at)) = self.wanted else {
            return;
        };
        let late = now_ms().saturating_sub(at) > 4200;
        if self.ring.end() < at && self.session.is_some() && !late {
            return;
        }
        self.wanted = None;
        match self.ring.pin(&self.cfg.buffer(), seconds, at) {
            Ok(dir) => self.export(dir),
            Err(e) => notify(&self.shared, false, format!("{e:#}")),
        }
    }
    fn export(&self, dir: PathBuf) {
        let clips = self.cfg.root.clone();
        let _ = self.jobs.send(Job { dir, clips });
    }
    /// Once per launch, when the clips folder is available.
    fn recover(&mut self) {
        if self.recovered || Instant::now() < self.retry {
            return;
        }
        let dir = self.cfg.buffer();
        match os::create_dir(&dir)
            .map_err(Into::into)
            .and_then(|()| replay::recover(&dir, &mut self.ring, self.cfg.minutes))
        {
            Ok(jobs) => {
                self.recovered = true;
                jobs.into_iter().for_each(|job| self.export(job));
            }
            Err(e) => self.fail(e.context("Clips folder unavailable")),
        }
    }
    fn start(&mut self) {
        if !self.recovered
            || !self.cfg.active
            || self.session.is_some()
            || Instant::now() < self.retry
        {
            return;
        }
        if let Some(reason) = self.source.blocked() {
            self.problem = Some(reason);
            return;
        }
        match Capture::start(&self.cfg, self.source.as_mut()) {
            Ok(c) => self.session = Some(c),
            Err(e) => self.fail(e),
        }
    }
    fn publish(&self) {
        let live = |flag: fn(&AudioState) -> &AtomicBool| {
            self.session
                .as_ref()
                .is_some_and(|c| flag(&c.audio).load(Relaxed))
        };
        let settled = self
            .session
            .as_ref()
            .is_some_and(|c| c.birth.elapsed() > Duration::from_secs(3));
        let mut st = self.shared.lock().unwrap();
        (st.seconds, st.bytes) = self.ring.stats();
        st.mic_live = live(|a| &a.mic);
        st.sound = live(|a| &a.system);
        st.phase = match &self.session {
            _ if !self.cfg.active => Phase::Paused,
            None => Phase::Retrying,
            Some(c) if c.seq == 0 => Phase::Starting,
            Some(_) => Phase::Recording,
        };
        st.problem = if settled && self.cfg.mic && !st.mic_live {
            Some("Microphone unavailable, retrying".into())
        } else if settled && !st.sound {
            Some("System audio unavailable, retrying".into())
        } else {
            self.problem.clone()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Pattern;
    impl Source for Pattern {
        fn open(&mut self, s: &Settings, _: u64) -> Result<Video> {
            let (w, h) = (s.height * 16 / 9, s.height);
            Ok(Video {
                options: vec![],
                input: vec![],
                filter: format!("testsrc2=size={w}x{h}:rate={}[v]", s.fps),
                size: (w, h),
                patience: 10,
            })
        }
    }
    fn clips(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "mp4"))
            .collect();
        files.sort();
        files
    }
    #[test]
    #[ignore = "requires an NVIDIA GPU and ffmpeg"]
    fn simulated_replay() {
        let cfg = Settings {
            active: true,
            mic: false,
            root: env::temp_dir().join(format!("RustClipper-test-{}", now_ms())),
            height: 1080,
            ffmpeg: env::var("RUSTCLIPPER_FFMPEG").unwrap().into(),
            ..Default::default()
        };
        let probe = cfg
            .ffmpeg
            .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
        let (tx, rx) = mpsc::channel();
        let st = Shared::default();
        let shared = st.clone();
        let mut new = cfg.clone();
        let handle = thread::spawn(move || record(cfg, shared, rx, Box::new(Pattern)));
        let wait = |ok: &dyn Fn(&Status) -> bool| {
            for _ in 0..200 {
                if ok(&st.lock().unwrap()) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            panic!("Timeout: {:?}", st.lock().unwrap().problem)
        };
        let saved = |s: &Status| s.notice.as_ref().is_some_and(|(ok, _)| *ok);
        wait(&|s| s.seconds >= 6);
        new.minutes = 5;
        tx.send(Action::Apply(new.clone())).unwrap();
        tx.send(Action::Save(Some(4))).unwrap();
        wait(&saved);
        let media = Command::new(&probe)
            .args(["-v", "error", "-count_packets", "-of", "json"])
            .args(["-show_entries", "stream=codec_name,nb_read_packets"])
            .arg(&clips(&new.root)[0])
            .output()
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&media.stdout).unwrap();
        println!("{info}");
        assert_eq!(info["streams"][0]["codec_name"], "av1");
        assert_eq!(info["streams"][0]["nb_read_packets"], "240");
        assert_eq!(info["streams"][1]["codec_name"], "aac");
        tx.send(Action::Fault).unwrap();
        wait(&|s| s.phase == Phase::Starting);
        wait(&|s| s.phase == Phase::Recording && s.seconds >= 10);
        new.fps = 30;
        tx.send(Action::Apply(new.clone())).unwrap();
        wait(&|s| s.seconds >= 14);
        // Moving to another folder keeps the footage already buffered in the first one.
        let first = new.root.clone();
        new.root = first.join("moved");
        tx.send(Action::Apply(new.clone())).unwrap();
        wait(&|s| s.phase == Phase::Recording && s.seconds >= 18);
        new.active = false;
        tx.send(Action::Apply(new.clone())).unwrap();
        wait(&|s| s.phase == Phase::Paused && s.seconds >= 18);
        st.lock().unwrap().notice = None;
        tx.send(Action::Save(None)).unwrap();
        wait(&saved);
        tx.send(Action::Quit).unwrap();
        handle.join().unwrap();
        assert_eq!(clips(&first).len(), 1);
        // Four captures ran. Only the change from 60 to 30 fps needs a second file.
        assert_eq!(clips(&new.root).len(), 2);
        for root in [&first, &new.root] {
            assert_eq!(fs::read_dir(root.join(".rustclipper")).unwrap().count(), 0);
        }
        fs::remove_dir_all(first).unwrap();
    }
}
