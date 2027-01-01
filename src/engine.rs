use super::{
    replay::{RESERVE, Ring, STEP},
    *,
};
use std::{
    fmt,
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

/// One run of FFmpeg and whatever feeds it.
pub struct Recording {
    /// When it started, in milliseconds.
    pub id: u64,
    pub ffmpeg: Child,
    /// Width, height and frame rate. Runs that share a format join into one clip.
    pub format: String,
    pub input: Box<dyn Input>,
}
pub trait Input {
    /// Returns whether the microphone and desktop sound are live. An error ends the recording
    /// and starts the next one.
    fn check(&mut self, s: &Settings) -> Result<(bool, bool)>;
    /// Called right before FFmpeg is stopped.
    fn stop(&mut self) {}
}
/// Starts a recording of the screen.
type Source = fn(&Settings) -> Result<Recording>;

/// An error for when there is nothing to record, although nothing failed.
#[derive(Debug)]
pub struct Hold {
    pub why: &'static str,
    /// The user said no, so stay paused. Otherwise keep trying.
    pub pause: bool,
}
impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.why)
    }
}

/// The size to record a screen of this size at. It is never enlarged.
pub fn fit(s: &Settings, (width, height): (u32, u32)) -> (u32, u32) {
    if s.height < height {
        ((width * s.height / height) & !1, s.height)
    } else {
        (width, height)
    }
}
/// FFmpeg with the options every recording shares. `input` has to provide the streams.
pub fn recorder<'a>(
    s: &Settings,
    id: u64,
    format: &str,
    input: impl IntoIterator<Item = &'a str>,
) -> Command {
    let (target, max) = match s.height {
        2160 => (40, 60),
        1440 => (25, 40),
        _ => (15, 24),
    };
    let mut cmd = Command::new(&s.ffmpeg);
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(input)
        .args(["-c:v", "av1_nvenc", "-preset", "p4"])
        .args(["-surfaces", "6", "-delay", "2", "-bf", "0"])
        .args(["-rc", "vbr", "-cq", &s.quality.to_string()])
        .args(["-b:v", &format!("{target}M")])
        .args(["-maxrate", &format!("{max}M")])
        .args(["-bufsize", &format!("{}M", max * 2)])
        .args(["-g", &(s.fps * STEP).to_string(), "-forced-idr", "1"])
        .args(["-force_key_frames", &format!("expr:gte(t,n_forced*{STEP})")])
        .args(["-c:a", "aac", "-b:a", "192k"])
        .args(["-f", "segment", "-segment_time", &STEP.to_string()])
        .args(["-reset_timestamps", "1", "-segment_format", "matroska"])
        // Print the name of each piece once it is finished.
        .args(["-segment_list", "pipe:1", "-segment_list_type", "flat"])
        .arg(format!("RustClipper-{id}-{format}-%08d.mkv"))
        .current_dir(s.buffer())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}
pub fn log_errors(program: &'static str, stderr: impl Read + Send + 'static) {
    thread::spawn(move || {
        let lines = BufReader::new(stderr).lines().map_while(Result::ok);
        for (i, line) in lines.enumerate() {
            if i < 8 {
                log(format!("{program}: {line}"))
            }
        }
    });
}

struct Capture {
    ffmpeg: Child,
    input: Box<dyn Input>,
    /// Whether the microphone and desktop sound are live.
    live: (bool, bool),
    finished: Arc<AtomicU64>,
    dir: PathBuf,
    id: u64,
    format: String,
    /// Pieces already in the buffer. The piece with this number is still being written.
    seq: u64,
    birth: Instant,
    last: Instant,
}
impl Capture {
    fn start(s: &Settings, source: Source) -> Result<Self> {
        let dir = s.buffer();
        fs::create_dir_all(&dir)?;
        ensure!(
            os::free(&dir)? > RESERVE + 500_000_000,
            "Less than 10.5 GB free on the replay drive"
        );
        let Recording {
            id,
            mut ffmpeg,
            format,
            input,
        } = source(s)?;

        let (stdout, stderr) = (ffmpeg.stdout.take().unwrap(), ffmpeg.stderr.take().unwrap());
        let finished = Arc::new(AtomicU64::new(0));
        let count = finished.clone();
        thread::spawn(move || {
            for _ in BufReader::new(stdout).lines().map_while(Result::ok) {
                count.fetch_add(1, Relaxed);
            }
        });
        log_errors("FFmpeg", stderr);
        log(format!("Capture started / {format} / {id}"));
        Ok(Self {
            ffmpeg,
            input,
            live: (false, false),
            finished,
            dir,
            id,
            format,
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
    fn check(&mut self, s: &Settings) -> Result<()> {
        match (self.input.check(s), self.ffmpeg.try_wait()?) {
            // When the user ends the sharing, FFmpeg exits too.
            (Err(e), _) if e.is::<Hold>() => return Err(e),
            (_, Some(exit)) => bail!("FFmpeg exited ({exit})"),
            (live, None) => self.live = live?,
        }
        // On Linux, FFmpeg spends up to 15 seconds compiling the first time it scales the screen.
        let first = cfg!(target_os = "linux") && self.seq == 0;
        let limit = if first { 60 } else { 10 };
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
        self.input.stop();
        let _ = self.ffmpeg.kill();
        let _ = self.ffmpeg.wait();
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
    source: Source,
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
    record(cfg, shared, actions, os::record)
}
fn record(cfg: Settings, shared: Shared, actions: mpsc::Receiver<Action>, source: Source) {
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
                    let _ = c.ffmpeg.kill();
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
            .and_then(|()| c.check(&self.cfg))
        {
            Ok(()) if c.seq > 0 => {
                self.failures = 0;
                self.problem = None;
            }
            Ok(()) => {}
            Err(e) => {
                self.session = None;
                self.fail(e);
            }
        }
    }
    fn fail(&mut self, e: anyhow::Error) {
        if let Some(&Hold { why, pause }) = e.downcast_ref() {
            self.problem = (!pause).then(|| why.into());
            if pause {
                self.cfg.active = false;
                self.shared.lock().unwrap().stopped = true;
                notify(
                    &self.shared,
                    false,
                    format!("{why}, so recording is paused."),
                );
            }
            return;
        }
        let reason = format!("{e:#}");
        log(&reason);
        self.failures += 1;
        if self.failures == 3 {
            let msg = format!("Capture interrupted, retrying automatically. {reason}");
            notify(&self.shared, false, msg);
        }
        self.problem = Some(reason);
        // Windows cuts capture off whenever a full-screen game opens or closes. Start again at once.
        let wait = 500 * (self.failures.min(16) - 1);
        self.retry = Instant::now() + Duration::from_millis(wait as u64);
    }
    fn apply(&mut self, new: Settings) {
        // On Linux, FFmpeg records the microphone itself and has to restart to mute it.
        let mic = |s: &Settings| cfg!(target_os = "linux") && s.mic;
        let video = |s: &Settings| (s.height, s.fps, s.quality, s.root.clone(), mic(s));
        if !new.active || video(&new) != video(&self.cfg) {
            self.session = None;
            self.failures = 0;
            self.problem = None;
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
        match fs::create_dir_all(&dir)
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
        match Capture::start(&self.cfg, self.source) {
            Ok(c) => self.session = Some(c),
            Err(e) => self.fail(e),
        }
    }
    fn publish(&self) {
        let live = self.session.as_ref().map(|c| c.live);
        let settled = self
            .session
            .as_ref()
            .is_some_and(|c| c.birth.elapsed() > Duration::from_secs(3));
        let mut st = self.shared.lock().unwrap();
        (st.seconds, st.bytes) = self.ring.stats();
        (st.mic_live, st.sound) = live.unwrap_or_default();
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
    /// Records a test picture instead of the screen.
    #[cfg(windows)]
    fn pattern(s: &Settings) -> Result<Recording> {
        let size = (s.height * 16 / 9, s.height);
        let picture = format!("testsrc2=size={}x{}:rate={}[v]", size.0, size.1, s.fps);
        win::capture(s, now_ms(), win::qpc(), size, &picture)
    }
    /// Records a test picture and a tone instead of the screen and its sound.
    #[cfg(target_os = "linux")]
    fn pattern(s: &Settings) -> Result<Recording> {
        struct Tone;
        impl Input for Tone {
            fn check(&mut self, _: &Settings) -> Result<(bool, bool)> {
                Ok((false, true))
            }
        }
        let (id, w, h, fps) = (now_ms(), s.height * 16 / 9, s.height, s.fps);
        let format = format!("{w}x{h}x{fps}");
        let input = format!(
            "-filter_complex testsrc2=size={w}x{h}:rate={fps},realtime[v] \
             -filter_complex sine=r=48000,arealtime,{}[a] {}",
            linux::ALIGN,
            linux::OUTPUT
        );
        let ffmpeg = os::spawn(&mut recorder(s, id, &format, input.split_whitespace()))?;
        Ok(Recording {
            id,
            ffmpeg,
            format,
            input: Box::new(Tone),
        })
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
        let probe = format!("ffprobe{}", env::consts::EXE_SUFFIX);
        let probe = cfg.ffmpeg.with_file_name(probe);
        let (tx, rx) = mpsc::channel();
        let st = Shared::default();
        let shared = st.clone();
        let mut new = cfg.clone();
        let handle = thread::spawn(move || record(cfg, shared, rx, pattern));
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
        let streams = |clip: &Path| {
            let media = Command::new(&probe)
                .args(["-v", "error", "-count_packets", "-of", "json"])
                .args([
                    "-show_entries",
                    "stream=codec_name,nb_read_packets,duration",
                ])
                .arg(clip)
                .output()
                .unwrap();
            let info: serde_json::Value = serde_json::from_slice(&media.stdout).unwrap();
            println!("{info}");
            info["streams"].clone()
        };
        let info = streams(&clips(&new.root)[0]);
        assert_eq!(info[0]["codec_name"], "av1");
        assert_eq!(info[0]["nb_read_packets"], "240");
        assert_eq!(info[1]["codec_name"], "aac");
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
        let parts = clips(&new.root);
        assert_eq!(parts.len(), 2);
        // Some players ignore gaps in the sound and would drift away from the picture at each join.
        for part in &parts {
            let sound = &streams(part)[1];
            let number = |key: &str| sound[key].as_str().unwrap().parse::<f64>().unwrap();
            let gaps = number("duration") - number("nb_read_packets") * 1024.0 / 48000.0;
            assert!(gaps.abs() < 0.01, "{gaps} seconds of gaps");
        }
        for root in [&first, &new.root] {
            assert_eq!(fs::read_dir(root.join(".rustclipper")).unwrap().count(), 0);
        }
        fs::remove_dir_all(first).unwrap();
    }
}
