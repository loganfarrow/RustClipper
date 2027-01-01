//! The tray icon and notifications over D-Bus, plus a socket for command-line control.
use super::{APP_ID, runtime_dir, shortcuts, wait};
use crate::{
    ui::{self, Command, Controls, Row},
    *,
};
use ksni::{
    blocking::TrayMethods,
    menu::{CheckmarkItem, MenuItem, StandardItem, Submenu},
};
use std::{
    collections::HashMap,
    io::Read,
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};
use zbus::wire::Variant;

pub enum Event {
    Run(Command),
    /// A command-line flag, or nothing when the app was opened again.
    Flag(String),
}

fn flag() -> String {
    env::args().nth(1).unwrap_or_default()
}
/// These flags control a running recorder and never start one.
pub fn only_controls() -> bool {
    matches!(flag().as_str(), "--save" | "--pause" | "--quit")
}
fn socket() -> PathBuf {
    runtime_dir().join("RustClipper.sock")
}
/// Pass this copy's flag to the one that is already running.
pub fn open_running() {
    // The other copy may have started moments ago.
    for _ in 0..20 {
        if let Ok(mut s) = UnixStream::connect(socket()) {
            let _ = s.write_all(flag().as_bytes());
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!("RustClipper is not running");
}
fn listen(events: Sender<Event>) -> Result<()> {
    // This process holds the instance lock, so any existing socket is left over.
    let _ = fs::remove_file(socket());
    let listener = UnixListener::bind(socket()).context("Opening the control socket")?;
    thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let mut flag = String::new();
            if s.take(64).read_to_string(&mut flag).is_ok()
                && events.send(Event::Flag(flag)).is_err()
            {
                break;
            }
        }
    });
    Ok(())
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Relaxed);
}
/// Logging out or pressing Ctrl+C quits cleanly and finishes pending saves.
pub fn catch_signals() {
    let handler = stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(s, handler) };
    }
}

#[derive(Default)]
pub struct Notifier {
    bus: Option<zbus::Connection>,
    last: u32,
}
impl Notifier {
    pub fn show(&mut self, ok: bool, msg: &str) {
        if let Err(e) = self.send(ok, msg) {
            log(format!("Notification: {e:#}"));
            self.bus = None;
        }
    }
    fn send(&mut self, ok: bool, msg: &str) -> Result<()> {
        const LIMIT: Duration = Duration::from_secs(2);
        let bus = match &self.bus {
            Some(b) => b,
            None => self.bus.insert(wait(LIMIT, zbus::Connection::session())??),
        };
        let hints = HashMap::from([
            ("desktop-entry", Variant::from(APP_ID)),
            ("urgency", Variant::from(if ok { 1_u8 } else { 2 })),
        ]);
        let actions: &[&str] = &[];
        let reply = wait(
            LIMIT,
            bus.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                // Replace our previous message instead of stacking them.
                &(
                    "RustClipper",
                    self.last,
                    APP_ID,
                    "RustClipper",
                    msg,
                    actions,
                    hints,
                    if ok { 5000_i32 } else { 10000 },
                ),
            ),
        )??;
        self.last = reply.body().deserialize()?;
        Ok(())
    }
}

/// The same artwork as the Windows tray, in the order of `ui::icon`.
const ICONS: [&[u8]; 3] = [
    include_bytes!("../../assets/tray-recording.ico"),
    include_bytes!("../../assets/tray-paused.ico"),
    include_bytes!("../../assets/tray-waiting.ico"),
];
/// Read every size from an icon file of plain 32-bit bitmaps.
fn sizes(ico: &[u8]) -> Vec<ksni::Icon> {
    let entries = ico[6..].as_chunks::<16>().0.iter().take(ico[4].into());
    entries
        .map(|entry| {
            let size = entry[0] as usize;
            // The pixels follow a 40-byte header.
            let start = u32::from_le_bytes(*entry.last_chunk().unwrap()) as usize + 40;
            let pixels = &ico[start..start + size * size * 4];
            // Bitmaps run from the bottom up in BGRA. Trays read from the top down in ARGB.
            let data = pixels.as_chunks::<4>().0.chunks(size).rev().flatten();
            ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: data.flat_map(|&[b, g, r, a]| [a, r, g, b]).collect(),
            }
        })
        .collect()
}
/// What the tray shows. The main loop replaces it when something changes.
#[derive(Clone, PartialEq)]
struct View {
    icon: usize,
    tip: String,
    rows: Vec<Row>,
}
struct Tray {
    view: View,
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
        sizes(ICONS[self.view.icon])
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let (title, description) = self.view.tip.split_once('\n').unwrap_or_default();
        ksni::ToolTip {
            title: title.into(),
            description: description.into(),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.view.rows.iter().map(item).collect()
    }
}
/// D-Bus menus have no column for the text after a tab, and treat an underscore as an accelerator.
fn label(text: &str) -> String {
    let text = text.replace('_', "__");
    match text.split_once('\t') {
        Some((text, hint)) => format!("{text}  ({hint})"),
        None => text,
    }
}
type OnClick = Box<dyn Fn(&mut Tray, Option<String>) + Send>;
fn run_on_click(command: &Command) -> OnClick {
    let command = command.clone();
    Box::new(move |t, _| {
        let _ = t.events.send(Event::Run(command.clone()));
    })
}
fn item(row: &Row) -> MenuItem<Tray> {
    match row {
        Row::Divider => MenuItem::Separator,
        Row::Note(text) => StandardItem {
            label: label(text),
            enabled: false,
            ..Default::default()
        }
        .into(),
        Row::Item(text, command) => StandardItem {
            label: label(text),
            activate: run_on_click(command),
            ..Default::default()
        }
        .into(),
        Row::Check(text, checked, command) => CheckmarkItem {
            label: label(text),
            checked: *checked,
            activate: run_on_click(command),
            ..Default::default()
        }
        .into(),
        Row::Submenu(text, rows) => Submenu {
            label: label(text),
            submenu: rows.iter().map(item).collect(),
            ..Default::default()
        }
        .into(),
    }
}
fn summary(s: &Settings, key: &str, tray: bool) -> String {
    let state = if !s.active {
        "Recording is paused."
    } else if s.mic {
        "Desktop capture enabled, microphone on."
    } else {
        "Desktop capture enabled, microphone muted."
    };
    let save = if key.is_empty() {
        "Bind a key to “RustClipper --save” in your desktop settings.".into()
    } else {
        format!("{key} saves a clip.")
    };
    let controls = if tray {
        "Open controls from the tray."
    } else {
        "No tray found. Use RustClipper --start, --pause, --save or --quit."
    };
    format!("{state} {save} {controls}")
}
pub fn run(cfg: Settings, shared: Shared, tx: mpsc::Sender<Action>, show: bool) -> Result<()> {
    let (events, inbox) = mpsc::channel();
    listen(events.clone())?;
    let key = shortcuts::start(events.clone());
    let mut controls = Controls::new(cfg, shared, tx);
    let mut notifier = Notifier::default();
    let view = |controls: &Controls, key: &str| {
        let st = controls.status();
        View {
            icon: ui::icon(&st),
            tip: ui::tip(&controls.cfg, &st),
            rows: ui::menu(&controls.cfg, &st, key),
        }
    };
    let mut drawn = view(&controls, "");
    let tray = Tray {
        view: drawn.clone(),
        events: events.clone(),
    };
    // At sign-in the desktop may still be loading its tray. Otherwise a missing tray stays missing,
    // and the shortcut and command line still work.
    let (tray, mut visible) = match tray.assume_sni_available(!show).spawn() {
        Ok(t) => (Some(t), true),
        Err(e) => {
            log(format!("Tray unavailable: {e}"));
            (None, false)
        }
    };
    log(format!("Tray added={}", tray.is_some()));
    if flag() == "--start" {
        let _ = events.send(Event::Flag(flag()));
    }
    // Give the shortcut a moment to register so the greeting can name it.
    for _ in 0..20 {
        if !key.lock().unwrap().is_empty() || STOP.load(Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if show || controls.cfg.active {
        notifier.show(true, &summary(&controls.cfg, &key.lock().unwrap(), visible));
    }
    loop {
        match controls.take_folder() {
            Ok(Some(msg)) => notifier.show(true, &msg),
            Ok(None) => {}
            Err(e) => notifier.show(false, &format!("{e:#}")),
        }
        if let Some((ok, msg)) = controls.notice() {
            notifier.show(ok, &msg);
        }
        let next = view(&controls, &key.lock().unwrap());
        if let Some(tray) = &tray
            && next != drawn
        {
            drawn = next.clone();
            visible = tray.update(|t| t.view = next).is_some();
        }
        let event = match inbox.recv_timeout(Duration::from_millis(500)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) if !STOP.load(Relaxed) => continue,
            Err(_) => Event::Run(Command::Quit),
        };
        let record = |active| {
            let cfg = controls.cfg.clone();
            Command::Apply(Settings { active, ..cfg })
        };
        let command = match event {
            Event::Run(command) => command,
            Event::Flag(flag) => match flag.as_str() {
                "--save" => Command::SaveReplay,
                "--start" => record(true),
                "--pause" => record(false),
                "--quit" => Command::Quit,
                _ => {
                    let key = key.lock().unwrap().clone();
                    notifier.show(true, &summary(&controls.cfg, &key, visible));
                    continue;
                }
            },
        };
        match controls.dispatch(command) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => notifier.show(false, &format!("{e:#}")),
        }
    }
    if let Some(tray) = tray {
        tray.shutdown().wait();
    }
    let _ = fs::remove_file(socket());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tray_icons_match_windows() {
        let colors = ICONS.map(|ico| {
            let sizes = sizes(ico);
            assert_eq!(
                sizes.iter().map(|i| i.width).collect::<Vec<_>>(),
                [16, 20, 24, 32, 40, 48]
            );
            let icon = &sizes[3];
            assert_eq!(icon.data[0], 0, "The corner is transparent");
            let middle = (16 * 32 + 16) * 4;
            <[u8; 4]>::try_from(&icon.data[middle..middle + 4]).unwrap()
        });
        assert!(colors.iter().all(|c| c[0] == 255), "{colors:?}");
        let [_, r, g, b] = colors[0];
        assert!(g > r && g > b, "Recording is green: {colors:?}");
        let [_, r, _, b] = colors[2];
        assert!(r > b, "Waiting is amber: {colors:?}");
    }
    #[test]
    fn menu_text_survives_dbus() {
        assert_eq!(label("Mute microphone\tLive"), "Mute microphone  (Live)");
        assert_eq!(label("Folder\t/my_clips"), "Folder  (/my__clips)");
    }
}
