//! What the menu says and what each choice does. Each system draws it in its own way.
use super::*;
use std::thread::{self, JoinHandle};

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    SaveReplay,
    /// This many seconds, or everything still buffered.
    Save(Option<u32>),
    Apply(Settings),
    OpenClips,
    ChooseFolder,
    StartAtSignIn(bool),
    OpenLog,
    Quit,
}
/// One line of the menu. Text after a tab is a shortcut or the current value.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Note(String),
    Divider,
    Item(String, Command),
    Check(String, bool, Command),
    Submenu(String, Vec<Row>),
}

fn clock(seconds: u32) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}
fn mic(s: &Settings, st: &Status) -> &'static str {
    if !s.mic {
        "Muted"
    } else if !s.active {
        "Enabled"
    } else if st.mic_live {
        "Live"
    } else {
        "Connecting"
    }
}
/// The position of the tray icon in this list: recording, paused, waiting.
pub fn icon(st: &Status) -> usize {
    match st.phase {
        Phase::Recording if st.problem.is_none() => 0,
        Phase::Paused => 1,
        _ => 2,
    }
}
pub fn tip(s: &Settings, st: &Status) -> String {
    let mut tip = format!(
        "RustClipper  •  {:?}  •  {}\nMic {}  •  Desktop audio {}",
        st.phase,
        clock(st.seconds.min(s.minutes * 60)),
        mic(s, st),
        if st.sound { "live" } else { "off" },
    );
    if st.saving {
        tip += "\nSaving clip…";
    } else if let Some(problem) = &st.problem {
        tip += &format!("\n{problem}");
    }
    tip
}
/// `save_key` is empty when no shortcut is available.
pub fn menu(s: &Settings, st: &Status, save_key: &str) -> Vec<Row> {
    let length = clock(st.seconds.min(s.minutes * 60));
    let size = st.bytes as f64 / 1e9;
    let mut rows = vec![
        Row::Note(format!("RustClipper    •    {:?}    {length}", st.phase)),
        Row::Note(format!("AV1    {}    {size:.2} GB buffered", s.screen())),
    ];
    if let Some(problem) = &st.problem {
        rows.push(Row::Note(problem.chars().take(78).collect()));
    }

    let mut recent = vec![];
    for n in [30, 60, 120, 300, 600] {
        if n <= s.minutes * 60 {
            let text = if n < 60 {
                format!("Last {n} seconds")
            } else {
                format!("Last {} min", n / 60)
            };
            recent.push(Row::Item(text, Command::Save(Some(n))));
        }
    }
    recent.push(Row::Item(
        "Everything still buffered".into(),
        Command::Save(None),
    ));
    let tab = if save_key.is_empty() { "" } else { "\t" };
    rows.extend([
        Row::Divider,
        Row::Item(
            format!("Save last {} min{tab}{save_key}", s.minutes),
            Command::SaveReplay,
        ),
        Row::Submenu("Save a different length".into(), recent),
        Row::Item("Open clips folder".into(), Command::OpenClips),
        Row::Item(
            format!("Change clips folder…\t{}", s.root.display()),
            Command::ChooseFolder,
        ),
        Row::Divider,
    ]);

    let toggle = if s.mic { "Mute" } else { "Unmute" };
    let mut next = s.clone();
    next.mic = !s.mic;
    rows.push(Row::Item(
        format!("{toggle} microphone\t{}", mic(s, st)),
        Command::Apply(next),
    ));
    let toggle = if s.active { "Pause" } else { "Resume" };
    let mut next = s.clone();
    next.active = !s.active;
    rows.push(Row::Item(
        format!("{toggle} recording"),
        Command::Apply(next),
    ));
    rows.push(Row::Divider);

    let mut choices = |title: &str,
                       options: &[u32],
                       field: fn(&mut Settings) -> &mut u32,
                       label: fn(u32) -> String| {
        let option = |&v| {
            let mut next = s.clone();
            *field(&mut next) = v;
            Row::Check(label(v), next == *s, Command::Apply(next))
        };
        rows.push(Row::Submenu(
            title.into(),
            options.iter().map(option).collect(),
        ));
    };
    choices(
        &format!("Replay length\t{} min", s.minutes),
        &[1, 2, 5, 10, 15, 20, 30, 60],
        |s| &mut s.minutes,
        |v| format!("{v} min"),
    );
    choices(
        &format!("Resolution\t{}p", s.height),
        &[1080, 1440, 2160],
        |s| &mut s.height,
        |v| format!("{v}p"),
    );
    choices(
        &format!("Frame rate\t{} fps", s.fps),
        &[30, 60],
        |s| &mut s.fps,
        |v| format!("{v} fps"),
    );
    choices(
        "Video quality",
        &[30, 25, 21],
        |s| &mut s.quality,
        |v| match v {
            30 => "Smaller files".into(),
            25 => "Balanced".into(),
            _ => "More detail".into(),
        },
    );
    let on = os::starts_at_sign_in();
    rows.extend([
        Row::Check(os::AUTOSTART.into(), on, Command::StartAtSignIn(!on)),
        Row::Divider,
        Row::Item("Open recorder log".into(), Command::OpenLog),
        Row::Item("Quit and discard unsaved replay".into(), Command::Quit),
    ]);
    rows
}

pub struct Controls {
    pub cfg: Settings,
    shared: Shared,
    tx: mpsc::Sender<Action>,
    picker: Option<JoinHandle<Result<Option<PathBuf>>>>,
}
impl Controls {
    pub fn new(cfg: Settings, shared: Shared, tx: mpsc::Sender<Action>) -> Self {
        Self {
            cfg,
            shared,
            tx,
            picker: None,
        }
    }
    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().clone()
    }
    /// Catch up with the recorder. Returns its latest message, to show once.
    pub fn notice(&mut self) -> Option<(bool, String)> {
        let mut st = self.shared.lock().unwrap();
        let (notice, stopped) = (st.notice.take(), std::mem::take(&mut st.stopped));
        drop(st);
        if stopped {
            let _ = self.apply(Settings {
                active: false,
                ..self.cfg.clone()
            });
        }
        notice
    }
    /// Returns false when the app should close.
    pub fn dispatch(&mut self, command: Command) -> Result<bool> {
        match command {
            Command::SaveReplay => {
                let seconds = self.cfg.minutes * 60;
                self.tx.send(Action::Save(Some(seconds)))?;
            }
            Command::Save(seconds) => self.tx.send(Action::Save(seconds))?,
            Command::Apply(next) => self.apply(next)?,
            Command::OpenClips => {
                fs::create_dir_all(&self.cfg.root)?;
                os::open(&self.cfg.root);
            }
            Command::ChooseFolder => {
                // The dialog gets its own thread so that shortcuts keep working while it is open.
                if self.picker.is_none() {
                    let current = self.cfg.root.clone();
                    self.picker = Some(thread::spawn(move || os::pick_folder(&current)));
                }
            }
            Command::StartAtSignIn(on) => os::start_at_sign_in(on)?,
            Command::OpenLog => os::open(&state_dir().join("RustClipper.log")),
            Command::Quit => return Ok(false),
        }
        Ok(true)
    }
    fn apply(&mut self, next: Settings) -> Result<()> {
        if next == self.cfg {
            return Ok(());
        }
        next.save()?;
        self.tx.send(Action::Apply(next.clone()))?;
        self.cfg = next;
        log(format!(
            "Settings / {} / {} min / mic {} / active {} / {}",
            self.cfg.screen(),
            self.cfg.minutes,
            self.cfg.mic,
            self.cfg.active,
            self.cfg.root.display()
        ));
        Ok(())
    }
    /// Move to the folder from the picker, once it has closed. Returns a message to show.
    pub fn take_folder(&mut self) -> Result<Option<String>> {
        let Some(picker) = self.picker.take_if(|p| p.is_finished()) else {
            return Ok(None);
        };
        let Some(root) = picker.join().unwrap_or(Ok(None))? else {
            return Ok(None);
        };
        let next = Settings {
            root,
            ..self.cfg.clone()
        };
        fs::create_dir_all(next.buffer())
            .with_context(|| format!("Cannot save clips in {}", next.root.display()))?;
        self.apply(next)?;
        let root = self.cfg.root.display();
        Ok(Some(format!("New clips will go to {root}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menu_marks_current_settings_and_hides_longer_saves() {
        let s = Settings {
            minutes: 2,
            height: 1440,
            ..Default::default()
        };
        let rows = menu(&s, &Status::default(), "Alt+F10");
        let save = Row::Item("Save last 2 min\tAlt+F10".into(), Command::SaveReplay);
        assert!(rows.contains(&save));
        let save = Row::Item("Save last 2 min".into(), Command::SaveReplay);
        assert!(menu(&s, &Status::default(), "").contains(&save));
        let submenus: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Submenu(_, rows) => Some(rows),
                _ => None,
            })
            .collect();
        assert_eq!(
            submenus[0].len(),
            4,
            "30 s, 1 min, 2 min and everything buffered"
        );
        let picked: Vec<_> = submenus[1..]
            .iter()
            .flat_map(|rows| rows.iter())
            .filter_map(|r| match r {
                Row::Check(text, true, command) => {
                    assert_eq!(*command, Command::Apply(s.clone()));
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(picked, ["2 min", "1440p", "60 fps", "Balanced"]);
    }
}
