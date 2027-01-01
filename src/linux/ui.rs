//! D-Bus tray icon and notifications, plus a socket for command-line control.
use super::{APP_ID, runtime_dir, shortcuts, wait};
use crate::{
    ui::{COLORS, Controls, OPEN, QUIT, Row, color, command, menu, pixel, tip},
    *,
};
use ksni::{
    blocking::TrayMethods,
    menu::{MenuItem, RadioGroup, RadioItem, StandardItem, Submenu},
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

fn socket() -> PathBuf {
    runtime_dir().join("RustClipper.sock")
}
/// Pass a command to the running recorder.
pub fn signal(arg: &str) {
    // The other process may have taken the lock moments ago.
    for _ in 0..20 {
        if let Ok(mut s) = UnixStream::connect(socket()) {
            let _ = s.write_all(arg.as_bytes());
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!("RustClipper is running but did not answer");
}
fn listen(commands: Sender<usize>) -> Result<()> {
    // This process holds the instance lock, so any existing socket is left over.
    let _ = fs::remove_file(socket());
    let listener = UnixListener::bind(socket()).context("Opening the control socket")?;
    thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let mut arg = String::new();
            if s.take(64).read_to_string(&mut arg).is_ok() && commands.send(command(&arg)).is_err()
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
fn catch_signals() {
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

/// What the tray shows. The main loop replaces it when something changes.
struct Tray {
    settings: Settings,
    status: Status,
    save_key: String,
    commands: Sender<usize>,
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
        let rgb = COLORS[color(&self.settings, &self.status)];
        let data = (0..32 * 32)
            .flat_map(|i| match pixel(i % 32, i / 32, rgb) {
                Some([r, g, b]) => [255, r, g, b],
                None => [0; 4],
            })
            .collect();
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data,
        }]
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let text = tip(&self.settings, &self.status);
        let (title, description) = text.split_once('\n').unwrap_or((&text, ""));
        ksni::ToolTip {
            title: title.into(),
            description: description.into(),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        rows(menu(&self.settings, &self.status, &self.save_key))
    }
}
/// D-Bus menus treat an underscore as a keyboard accelerator.
fn label(text: &str, hint: &str) -> String {
    let text = text.replace('_', "__");
    if hint.is_empty() {
        text
    } else {
        format!("{text}  ({})", hint.replace('_', "__"))
    }
}
fn rows(rows: Vec<Row>) -> Vec<MenuItem<Tray>> {
    rows.into_iter().map(row).collect()
}
fn row(row: Row) -> MenuItem<Tray> {
    match row {
        Row::Line => MenuItem::Separator,
        Row::Note(text) => StandardItem {
            label: label(&text, ""),
            enabled: false,
            ..Default::default()
        }
        .into(),
        Row::Item {
            id,
            label: text,
            hint,
        } => StandardItem {
            label: label(&text, &hint),
            activate: Box::new(move |t: &mut Tray, _| {
                let _ = t.commands.send(id);
            }),
            ..Default::default()
        }
        .into(),
        Row::Choices {
            base,
            label: text,
            hint,
            current,
            options,
        } => Submenu {
            label: label(&text, &hint),
            submenu: vec![
                RadioGroup {
                    selected: current.unwrap_or(usize::MAX),
                    select: Box::new(move |t: &mut Tray, i, _| {
                        let _ = t.commands.send(base + i);
                    }),
                    options: options
                        .iter()
                        .map(|o| RadioItem {
                            label: label(o, ""),
                            ..Default::default()
                        })
                        .collect(),
                }
                .into(),
            ],
            ..Default::default()
        }
        .into(),
        Row::Group {
            label: text,
            rows: children,
        } => Submenu {
            label: label(&text, ""),
            submenu: rows(children),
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
    catch_signals();
    let (commands, inbox) = mpsc::channel();
    listen(commands.clone())?;
    let key = shortcuts::start(commands.clone());
    let mut controls = Controls { cfg, shared, tx };
    let mut notifier = Notifier::default();
    let tray = Tray {
        settings: controls.cfg.clone(),
        status: controls.status().0,
        save_key: String::new(),
        commands: commands.clone(),
    };
    // Desktops without a tray still have the shortcut and command line.
    let (tray, mut visible) = match tray.spawn() {
        Ok(t) => (Some(t), true),
        Err(e) => {
            log(format!("Tray unavailable: {e}"));
            (None, false)
        }
    };
    if tray.is_some() {
        log("Tray added");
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
    let mut drawn = String::new();
    loop {
        let (status, notice) = controls.status();
        if let Some((ok, msg)) = notice {
            notifier.show(ok, &msg);
        }
        let save_key = key.lock().unwrap().clone();
        let rows = menu(&controls.cfg, &status, &save_key);
        let next = format!("{}{rows:?}", tip(&controls.cfg, &status));
        if let Some(tray) = &tray
            && next != drawn
        {
            let settings = controls.cfg.clone();
            visible = tray
                .update(|t| {
                    t.settings = settings;
                    t.status = status;
                    t.save_key = save_key;
                })
                .is_some();
            drawn = next;
        }
        let id = match inbox.recv_timeout(Duration::from_millis(500)) {
            Ok(id) => id,
            Err(RecvTimeoutError::Timeout) if !STOP.load(Relaxed) => continue,
            Err(_) => QUIT,
        };
        if id == OPEN {
            let text = summary(&controls.cfg, &key.lock().unwrap(), visible);
            notifier.show(true, &text);
            continue;
        }
        match controls.dispatch(id) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => notifier.show(false, &e.to_string()),
        }
    }
    if let Some(tray) = tray {
        tray.shutdown().wait();
    }
    let _ = fs::remove_file(socket());
    Ok(())
}
