//! Linux calls, X11 and sound capture, and the tray. See wayland.rs for Wayland.
use crate::{
    engine::{Input, Recording, fit, recorder},
    ui::{self, Command, Controls, Row},
    *,
};
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use ksni::{
    blocking::TrayMethods,
    menu::{CheckmarkItem, MenuItem, StandardItem, Submenu},
};
use rustix::process::{Signal, set_parent_process_death_signal};
use signal_hook::{consts::*, iterator::Signals};
use std::{
    ffi::OsStr,
    os::unix::process::CommandExt,
    process::{self, Child, Stdio},
    sync::mpsc::Sender,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection, protocol::randr::ConnectionExt, rust_connection::RustConnection,
};

/// The name of the launcher and icon that build.sh installs. Desktops remember permissions by it.
pub const APP_ID: &str = "io.github.loganfarrow.RustClipper";

fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_default()
}
/// Settings and log.
pub fn state_dir() -> PathBuf {
    config_dir().join("RustClipper")
}
pub fn videos() -> Result<PathBuf> {
    dirs::video_dir()
        .or_else(|| Some(dirs::home_dir()?.join("Videos")))
        .context("No home folder")
}
/// Whichever one the PATH finds first.
pub fn ffmpeg() -> PathBuf {
    "ffmpeg".into()
}
pub fn stamp() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%d %H-%M-%S-%3f")
        .to_string()
}
pub fn free(path: &Path) -> Result<u64> {
    let disk = rustix::fs::statvfs(path)
        .with_context(|| format!("Checking free space on {}", path.display()))?;
    Ok(disk.f_bavail * disk.f_frsize)
}
/// Returns None when RustClipper is already running.
pub fn instance() -> Result<Option<fs::File>> {
    let lock = fs::File::create(state_dir().join("lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}
/// Start a process that cannot outlive the app, even in a crash.
pub fn spawn(cmd: &mut process::Command) -> Result<Child> {
    let bind = || Ok(set_parent_process_death_signal(Some(Signal::KILL))?);
    unsafe { cmd.pre_exec(bind) }
        .spawn()
        .with_context(|| format!("Starting {}", cmd.get_program().display()))
}
/// What a program prints. The recorder waits for it, so it gets five seconds at most.
pub fn query(program: impl AsRef<OsStr>, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = process::Command::new("timeout");
    Ok(cmd.arg("5").arg(program).args(args).output()?.stdout)
}
/// Run one of the desktop's own tools.
fn tool(mut cmd: process::Command) {
    if let Err(e) = cmd.status() {
        log(format!("{}: {e}", cmd.get_program().display()))
    }
}
pub fn open(path: &Path) {
    let mut cmd = process::Command::new("xdg-open");
    cmd.arg(path);
    thread::spawn(|| tool(cmd));
}
fn message(ok: bool, msg: &str) -> process::Command {
    let icon = if ok { APP_ID } else { "dialog-warning" };
    let mut cmd = process::Command::new("notify-send");
    cmd.args(["-a", "RustClipper", "-i", icon, "RustClipper", msg]);
    cmd
}
fn toast(ok: bool, msg: &str) {
    let cmd = message(ok, msg);
    thread::spawn(|| tool(cmd));
}
pub fn error(msg: &str) {
    eprintln!("{msg}");
    tool(message(false, msg));
}
/// Desktops do not let an app open its own tray menu.
pub fn open_running() {
    tool(message(true, "Already running. Use the icon in the tray."));
}
/// Show the desktop's folder picker. Returns None if it was cancelled.
pub fn pick_folder(current: &Path) -> Result<Option<PathBuf>> {
    Ok(rfd::FileDialog::new()
        .set_title("Choose where RustClipper saves clips")
        .set_directory(current)
        .pick_folder())
}

/// What the menu calls this setting.
pub const AUTOSTART: &str = "Start at sign-in";
fn autostart() -> PathBuf {
    config_dir().join(format!("autostart/{APP_ID}.desktop"))
}
pub fn starts_at_sign_in() -> bool {
    autostart().is_file()
}
pub fn start_at_sign_in(on: bool) -> Result<()> {
    let file = autostart();
    if on {
        let exe = env::current_exe()?;
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=RustClipper\nIcon={APP_ID}\nExec=\"{}\" --startup\n",
            exe.display()
        );
        fs::create_dir_all(config_dir().join("autostart"))?;
        fs::write(file, entry)?;
    } else {
        fs::remove_file(file)?;
    }
    Ok(())
}

/// Sound cards keep their own time. This stretches the sound by up to 0.04% to stay with the video.
/// AAC starts with an empty packet of 1024 samples, and FFmpeg 6.1 can only join recordings when
/// the sound starts as much later.
pub const ALIGN: &str = "aresample=async=20:first_pts=1024:flags=res";
/// The length in a file counts that packet twice. Without one, the next recording joins right where
/// the sound ends.
pub const OUTPUT: &str = "-map [v] -map [a] -segment_format_options live=1";

/// Desktop sound and the microphone. FFmpeg reads both from PipeWire or PulseAudio, which move it
/// to the right device when the user picks another.
pub struct Sound {
    mic: bool,
    /// When the recording started, by the wall clock and by one that never jumps.
    pub id: u64,
    clock: Instant,
    looked: Instant,
}
impl Sound {
    pub fn new(s: &Settings) -> Self {
        let mic = s.mic && has_mic(s) == Some(true);
        Self {
            mic,
            id: now_ms(),
            clock: Instant::now(),
            looked: Instant::now(),
        }
    }
    /// Start FFmpeg on this sound and a screen. `video` is the filter that puts pictures on the GPU.
    pub fn record(
        &self,
        s: &Settings,
        (w, h): (u32, u32),
        screen: &str,
        video: &str,
        stdin: Stdio,
    ) -> Result<(Child, String)> {
        // Every input keeps its real start time, which lines up sound and video. Smaller fragments
        // make PipeWire work harder for every app, and larger ones make FFmpeg 6.1 stutter.
        const PULSE: &str =
            "-probesize 32 -analyzeduration 0 -isync 0 -fragment_size 4096 -f pulse -i";
        let (mic, mix) = if self.mic {
            (
                format!("{PULSE} default"),
                format!("[1]{ALIGN}[d];[2]{ALIGN}[m];[d][m]amix=normalize=0,alimiter=level=0[a]"),
            )
        } else {
            (String::new(), format!("[1]{ALIGN}[a]"))
        };
        // In one graph, video would wait for sound and drop frames.
        let input = format!(
            "-xerror {screen} {PULSE} @DEFAULT_MONITOR@ {mic} \
             -filter_complex {video} -filter_complex {mix} {OUTPUT}"
        );
        let format = format!("{w}x{h}x{}", s.fps);
        let mut cmd = recorder(s, self.id, &format, input.split_whitespace());
        Ok((spawn(cmd.stdin(stdin))?, format))
    }
    pub fn check(&mut self, s: &Settings) -> Result<(bool, bool)> {
        // FFmpeg times everything by the wall clock.
        let id = now_ms().saturating_sub(self.clock.elapsed().as_millis() as u64);
        ensure!(
            id.abs_diff(self.id) < 1000,
            "The PC slept or its clock changed"
        );
        if s.mic && self.looked.elapsed() > Duration::from_secs(10) {
            let changed = has_mic(s) == Some(!self.mic);
            ensure!(!changed, "The microphone changed");
            self.looked = Instant::now();
        }
        Ok((self.mic, true))
    }
}
/// Without a microphone, the default input is the desktop sound again, named after its output.
/// Returns None when there is no answer.
fn has_mic(s: &Settings) -> Option<bool> {
    let list = query(&s.ffmpeg, &["-v", "error", "-sources", "pulse"]).ok()?;
    let list = String::from_utf8_lossy(&list);
    // A line like `* alsa_input.usb-Mic.analog-stereo [Mic Analog Stereo] (none)`.
    let default = list.lines().find(|line| line.starts_with("* "))?;
    Some(!default.contains(".monitor ["))
}

fn on_wayland() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some()
}
/// The primary display, which FFmpeg captures by itself on X11.
pub fn record(s: &Settings) -> Result<Recording> {
    if on_wayland() {
        return wayland::record(s);
    }
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let area = primary(&conn, root)?;
    let (x, y, w, h) = area;
    // The encoder needs even sizes.
    let full = (w as u32 & !1, h as u32 & !1);
    let size = fit(s, full);
    let scale = if size == full {
        String::new()
    } else {
        format!(",scale_cuda={}:{}", size.0, size.1)
    };
    let fps = s.fps;
    let screen = format!(
        "-probesize 32 -analyzeduration 0 -f x11grab -framerate {fps} -video_size {}x{} -i {}+{x},{y}",
        full.0,
        full.1,
        env::var("DISPLAY")?
    );
    let video = format!("[0]fps={fps}:start_time=0,hwupload_cuda{scale}[v]");
    let sound = Sound::new(s);
    let (ffmpeg, format) = sound.record(s, size, &screen, &video, Stdio::null())?;
    Ok(Recording {
        id: sound.id,
        ffmpeg,
        format,
        input: Box::new(Monitor {
            conn,
            root,
            area,
            sound,
        }),
    })
}
type Area = (i16, i16, u16, u16);
fn primary(conn: &RustConnection, root: u32) -> Result<Area> {
    let monitors = conn.randr_get_monitors(root, true)?.reply()?.monitors;
    let primary = monitors.iter().find(|m| m.primary);
    let m = primary.or(monitors.first()).context("No display found")?;
    Ok((m.x, m.y, m.width, m.height))
}
struct Monitor {
    conn: RustConnection,
    root: u32,
    area: Area,
    sound: Sound,
}
impl Input for Monitor {
    fn check(&mut self, s: &Settings) -> Result<(bool, bool)> {
        ensure!(
            primary(&self.conn, self.root)? == self.area,
            "The display changed"
        );
        self.sound.check(s)
    }
}

pub enum Event {
    Run(Command),
    /// What the desktop calls the shortcut that saves a clip. Empty without one.
    Key(String),
}
/// Alt+F10 on X11.
fn shortcut(events: &Sender<Event>) -> Result<()> {
    let manager = GlobalHotKeyManager::new()?;
    manager.register(HotKey::new(Some(Modifiers::ALT), Code::F10))?;
    events.send(Event::Key("Alt+F10".into()))?;
    for event in GlobalHotKeyEvent::receiver() {
        if event.state == HotKeyState::Pressed {
            events.send(Event::Run(Command::SaveReplay))?;
        }
    }
    Ok(())
}

/// In the order of `ui::icon`.
const ICONS: [&[u8]; 3] = [
    include_bytes!("../assets/tray-recording.ico"),
    include_bytes!("../assets/tray-paused.ico"),
    include_bytes!("../assets/tray-waiting.ico"),
];
/// An icon file ends with its largest picture. It stores rows from the bottom up and colors as
/// BGRA, while trays expect rows from the top down and ARGB.
fn pixels(ico: &[u8]) -> ksni::Icon {
    const SIZE: usize = 48;
    let pixels = ico[ico.len() - SIZE * SIZE * 4..].as_chunks::<4>().0;
    let rows = pixels.chunks(SIZE).rev().flatten();
    ksni::Icon {
        width: SIZE as i32,
        height: SIZE as i32,
        data: rows.flat_map(|&[b, g, r, a]| [a, r, g, b]).collect(),
    }
}
struct Tray {
    cfg: Settings,
    st: Status,
    key: String,
    events: Sender<Event>,
}
impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;
    fn id(&self) -> String {
        "RustClipper".into()
    }
    fn title(&self) -> String {
        "RustClipper".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![pixels(ICONS[ui::icon(&self.st)])]
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let tip = ui::tip(&self.cfg, &self.st);
        let (title, description) = tip.split_once('\n').unwrap_or_default();
        ksni::ToolTip {
            title: title.into(),
            description: description.into(),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        items(ui::menu(&self.cfg, &self.st, &self.key))
    }
}
/// These menus have no column for the text after a tab, and an underscore marks a shortcut.
fn label(text: &str) -> String {
    let text = text.replace('_', "__");
    match text.split_once('\t') {
        Some((text, hint)) => format!("{text}  ({hint})"),
        None => text,
    }
}
fn items(rows: Vec<Row>) -> Vec<MenuItem<Tray>> {
    let run = |command: Command| -> Box<dyn Fn(&mut Tray, _) + Send> {
        Box::new(move |tray, _| {
            let _ = tray.events.send(Event::Run(command.clone()));
        })
    };
    rows.into_iter()
        .map(|row| match row {
            Row::Divider => MenuItem::Separator,
            Row::Note(text) => StandardItem {
                label: label(&text),
                enabled: false,
                ..Default::default()
            }
            .into(),
            Row::Item(text, command) => StandardItem {
                label: label(&text),
                activate: run(command),
                ..Default::default()
            }
            .into(),
            Row::Check(text, checked, command) => CheckmarkItem {
                label: label(&text),
                checked,
                activate: run(command),
                ..Default::default()
            }
            .into(),
            Row::Submenu(text, rows) => Submenu {
                label: label(&text),
                submenu: items(rows),
                ..Default::default()
            }
            .into(),
        })
        .collect()
}
fn greeting(s: &Settings, key: &str) -> String {
    let state = match (s.active, s.mic) {
        (false, _) => "Recording is paused",
        (true, true) => "Desktop capture enabled, microphone on",
        (true, false) => "Desktop capture enabled, microphone muted",
    };
    if key.is_empty() {
        format!("{state}. Shortcuts unavailable. Use the tray icon to save a clip.")
    } else {
        format!("{state}. {key} saves a clip. Open controls from the tray.")
    }
}

pub fn run(cfg: Settings, shared: Shared, tx: mpsc::Sender<Action>, show: bool) -> Result<()> {
    let (events, inbox) = mpsc::channel();
    let mut controls = Controls::new(cfg, shared, tx);
    let tray = Tray {
        cfg: controls.cfg.clone(),
        st: controls.status(),
        key: String::new(),
        events: events.clone(),
    };
    // At sign-in, the desktop may still be loading its tray.
    let tray = tray
        .assume_sni_available(!show)
        .spawn()
        .context("This desktop has no tray. GNOME needs the AppIndicator extension")?;

    // Logging out quits cleanly. `pkill -USR1 RustClipper` saves a clip.
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGUSR1])?;
    let sender = events.clone();
    thread::spawn(move || {
        for signal in signals.forever() {
            let save = signal == SIGUSR1;
            let command = if save {
                Command::SaveReplay
            } else {
                Command::Quit
            };
            let _ = sender.send(Event::Run(command));
        }
    });
    thread::spawn(move || {
        let listen = if on_wayland() {
            wayland::shortcut
        } else {
            shortcut
        };
        if let Err(e) = listen(&events) {
            log(format!("No shortcut: {e:#}"));
            let _ = events.send(Event::Key(String::new()));
        }
    });

    loop {
        match controls.take_folder() {
            Ok(Some(msg)) => toast(true, &msg),
            Ok(None) => {}
            Err(e) => toast(false, &format!("{e:#}")),
        }
        if let Some((ok, msg)) = controls.notice() {
            toast(ok, &msg)
        }
        tray.update(|t| (t.cfg, t.st) = (controls.cfg.clone(), controls.status()));
        match inbox.recv_timeout(Duration::from_millis(500)) {
            Ok(Event::Run(command)) => match controls.dispatch(command) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => toast(false, &format!("{e:#}")),
            },
            Ok(Event::Key(key)) => {
                if show || controls.cfg.active {
                    toast(true, &greeting(&controls.cfg, &key))
                }
                tray.update(|t| t.key = key);
            }
            Err(_) => {}
        }
    }
    tray.shutdown().wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tray_icons_keep_their_colors() {
        let middle = ICONS.map(|ico| {
            let icon = pixels(ico);
            assert_eq!(icon.data[..4], [0; 4], "The corner is transparent");
            let i = (24 * 48 + 24) * 4;
            [1, 2, 3].map(|c| icon.data[i + c] as i32)
        });
        let [[r, g, b], gray, amber] = middle;
        assert!(g > r + 50 && g > b + 50, "Recording is green");
        assert!(gray[0].abs_diff(gray[2]) < 50, "Paused is gray");
        assert!(amber[0] > amber[2] + 50, "Waiting is amber");
    }
    #[test]
    fn menu_text_survives_the_desktop() {
        assert_eq!(label("Mute microphone\tLive"), "Mute microphone  (Live)");
        assert_eq!(label("Folder\t/my_clips"), "Folder  (/my__clips)");
    }
}
