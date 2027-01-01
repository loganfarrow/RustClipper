#![cfg_attr(not(test), windows_subsystem = "windows")]
#![allow(unsafe_op_in_unsafe_fn)]

mod engine;
mod replay;
mod ui;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod wasapi;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod win;
// Both systems provide the same functions. The shared code calls them through `os`.
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(windows)]
use win as os;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    active: bool,
    mic: bool,
    minutes: u32,
    height: u32,
    fps: u32,
    quality: u32,
    /// Clips land here. The rolling buffer lives in a subfolder.
    root: PathBuf,
    ffmpeg: PathBuf,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            active: false,
            mic: true,
            minutes: 10,
            height: 2160,
            fps: 60,
            quality: 25,
            root: os::videos().unwrap_or_default().join("RustClipper"),
            ffmpeg: os::ffmpeg(),
        }
    }
}
impl Settings {
    fn file() -> PathBuf {
        state_dir().join("settings.json")
    }
    fn load() -> Result<Self> {
        let s: Self = if Self::file().exists() {
            serde_json::from_slice(&fs::read(Self::file())?)?
        } else {
            Self::default()
        };
        if !matches!(s.fps, 30 | 60)
            || !matches!(s.height, 1080 | 1440 | 2160)
            || !(1..=60).contains(&s.minutes)
            || !(15..=40).contains(&s.quality)
            || !s.root.is_absolute()
            || !(s.ffmpeg.is_absolute() || s.ffmpeg == os::ffmpeg())
        {
            bail!("Invalid settings. Check settings.json.")
        }
        Ok(s)
    }
    fn save(&self) -> Result<()> {
        let tmp = Self::file().with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, Self::file())?;
        Ok(())
    }
    /// Rolling video pieces and unfinished saves. Everything in here belongs to RustClipper.
    fn buffer(&self) -> PathBuf {
        self.root.join(".rustclipper")
    }
    fn screen(&self) -> String {
        format!("{}p  /  {} fps", self.height, self.fps)
    }
}
fn state_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(os::state_dir)
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn log(s: impl AsRef<str>) {
    if cfg!(test) {
        eprintln!("{}", s.as_ref());
        return;
    }
    let path = state_dir().join("RustClipper.log");
    if path.metadata().is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = fs::rename(&path, path.with_extension("old"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}  {}", os::stamp(), s.as_ref());
    }
}
/// The tray shows these names as they are written here.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Phase {
    #[default]
    Starting,
    Recording,
    Retrying,
    Paused,
}
#[derive(Default, Clone)]
struct Status {
    phase: Phase,
    problem: Option<String>,
    seconds: u32,
    bytes: u64,
    mic_live: bool,
    sound: bool,
    notice: Option<(bool, String)>,
    saving: bool,
    /// The user stopped recording from outside the menu, which has to catch up.
    stopped: bool,
}
type Shared = Arc<Mutex<Status>>;
fn notify(shared: &Shared, ok: bool, msg: String) {
    log(&msg);
    shared.lock().unwrap().notice = Some((ok, msg));
}
enum Action {
    Apply(Settings),
    /// Save this many seconds, or everything still buffered.
    Save(Option<u32>),
    Quit,
    #[cfg(test)]
    Fault,
}
fn run() -> Result<()> {
    fs::create_dir_all(state_dir())?;
    #[cfg(windows)]
    win::see_real_pixels();
    let Some(_guard) = os::instance()? else {
        os::open_running();
        return Ok(());
    };
    let settings = Settings::load().context("Loading RustClipper settings")?;
    let status = Shared::default();
    let (tx, rx) = mpsc::channel();
    let (cfg, shared) = (settings.clone(), status.clone());
    let worker = std::thread::spawn(move || engine::run(cfg, shared, rx));
    // Open the menu unless the app was started at sign-in.
    let show = env::args().nth(1).as_deref() != Some("--startup");
    let res = os::run(settings, status, tx.clone(), show);
    let _ = tx.send(Action::Quit);
    let _ = worker.join();
    res
}
fn main() {
    std::panic::set_hook(Box::new(|p| log(format!("Error: {p}"))));
    if let Err(e) = run() {
        log(format!("{e:#}"));
        os::error(&format!("{e:#}"));
    }
}
