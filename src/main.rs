#![cfg_attr(not(test), windows_subsystem = "windows")]
#![allow(unsafe_op_in_unsafe_fn)]

mod audio;
mod engine;
mod replay;
mod ui;
mod win;

use anyhow::{Context, Result, bail};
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
    login: bool,
    mic: bool,
    minutes: u32,
    height: u32,
    fps: u32,
    quality: u32,
    root: PathBuf,
    ffmpeg: PathBuf,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            active: false,
            login: false,
            mic: true,
            minutes: 10,
            height: 2160,
            fps: 60,
            quality: 25,
            root: PathBuf::from(r"D:\ReplayDesk"),
            ffmpeg: env::current_exe()
                .unwrap_or_default()
                .with_file_name("ffmpeg.exe"),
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
            || !s.ffmpeg.is_absolute()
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
    fn clips(&self) -> PathBuf {
        self.root.join("Clips")
    }
    fn screen(&self) -> String {
        format!("{}p  /  {} fps", self.height, self.fps)
    }
}
fn state_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("ReplayDesk")
    })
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
    let path = state_dir().join("replaydesk.log");
    if path.metadata().is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = fs::rename(&path, path.with_extension("old"));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}  {}", win::stamp(), s.as_ref());
    }
}
#[derive(Default, Clone)]
struct Status {
    phase: &'static str,
    detail: String,
    seconds: u32,
    bytes: u64,
    mic_live: bool,
    sound: bool,
    last_save: Option<PathBuf>,
    notice: Option<(bool, String)>,
    saving: bool,
}
type Shared = Arc<Mutex<Status>>;
fn notify(shared: &Shared, ok: bool, msg: String) {
    log(&msg);
    shared.lock().unwrap().notice = Some((ok, msg));
}
enum Action {
    Apply(Settings),
    Save(u32),
    Quit,
    #[cfg(test)]
    Fault,
}
fn run() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let arg = args.first().map(String::as_str).unwrap_or("");
    fs::create_dir_all(state_dir())?;
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let Some(_guard) = win::instance()? else {
        ui::signal(arg);
        return Ok(());
    };
    if matches!(arg, "--quit" | "--pause" | "--save") {
        return Ok(());
    }
    let mut settings = Settings::load().context("Loading Rust Clipper settings")?;
    if arg == "--login" && !settings.login {
        return Ok(());
    }
    if arg == "--start" || arg == "--activate" {
        if arg == "--activate" {
            win::login(true)?;
            settings.login = true;
        }
        settings.active = true;
        settings.save()?;
    }
    let status = Arc::new(Mutex::new(Status {
        phase: if settings.active {
            "Starting"
        } else {
            "Paused"
        },
        ..Default::default()
    }));
    let (tx, rx) = mpsc::channel();
    let engine_settings = settings.clone();
    let shared = status.clone();
    let worker = std::thread::spawn(move || engine::run(engine_settings, shared, rx));
    let res = ui::run(
        settings,
        status,
        tx.clone(),
        arg.is_empty() || arg == "--settings",
    );
    let _ = tx.send(Action::Quit);
    let _ = worker.join();
    res
}
fn main() {
    std::panic::set_hook(Box::new(|p| log(format!("Error: {p}"))));
    if let Err(e) = run() {
        log(format!("{e:#}"));
        win::error(&format!("{e:#}"));
    }
}
