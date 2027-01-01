//! Dialogs that belong to the desktop: screen sharing on Wayland and the folder picker.
use super::{APP_ID, wait};
use crate::{Result, log, state_dir};
use anyhow::{Context, bail};
use ashpd::{
    Error,
    desktop::{
        PersistMode, ResponseError, Session,
        file_chooser::SelectedFiles,
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    },
};
use futures_util::{FutureExt, StreamExt};
use std::{
    ffi::OsString,
    fs,
    future::poll_fn,
    io::Write,
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStringExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    task::Poll,
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(5);
/// Long enough to find the dialog. Nothing else in the recorder waits on it.
const ANSWER: Duration = Duration::from_secs(60 * 60);

/// Tell the portal which app this is. Call it before any other request.
pub fn register() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        // Older portals have no registry and identify the app on their own, so failure is fine.
        let app = async { ashpd::register_host_app(APP_ID.try_into()?).await };
        let _ = wait(Duration::from_secs(3), app);
    });
}
/// Show the desktop's folder picker. Returns None if it was cancelled.
pub fn pick_folder(current: &Path) -> Result<Option<PathBuf>> {
    register();
    let answer = wait(ANSWER, async {
        SelectedFiles::open_file()
            .title("Choose where RustClipper saves clips")
            .directory(true)
            .current_folder(current)?
            .send()
            .await?
            .response()
    })?;
    let files = match answer {
        Err(Error::Response(ResponseError::Cancelled)) => return Ok(None),
        answer => answer.context("Opening the folder picker")?,
    };
    let uri = files.uris().first().context("No folder was chosen")?;
    Ok(Some(local_path(uri.as_str())?))
}
fn local_path(uri: &str) -> Result<PathBuf> {
    let path = uri.strip_prefix("file://").context("Not a local folder")?;
    let mut bytes = vec![];
    let mut rest = path.bytes();
    while let Some(b) = rest.next() {
        bytes.push(match b {
            b'%' => {
                let hex = [rest.next(), rest.next()].map(|d| d.unwrap_or_default());
                u8::from_str_radix(std::str::from_utf8(&hex)?, 16)?
            }
            b => b,
        });
    }
    Ok(OsString::from_vec(bytes).into())
}

type Closed = Pin<Box<dyn Future<Output = ()> + Send>>;
struct Cast {
    proxy: Screencast,
    session: Arc<Session<Screencast>>,
    /// Finishes when the desktop ends the session.
    closed: Closed,
    node: u32,
}
impl Cast {
    fn close(self) {
        let _ = wait(LIMIT, self.session.close());
    }
}
enum Outcome {
    Shared(Box<Cast>),
    Declined,
}
#[derive(Default)]
enum State {
    #[default]
    Idle,
    Asking(mpsc::Receiver<Result<Outcome>>),
    Live(Box<Cast>),
    /// Ask again after a technical failure.
    Failed(String, Instant),
    /// The user said no. Ask again only after they resume recording.
    Stopped(&'static str),
}
#[derive(Default)]
pub struct Portal(State);
impl Portal {
    /// Why there is no screen to record, or None once one is shared.
    pub fn poll(&mut self) -> Option<String> {
        match &mut self.0 {
            State::Idle => self.ask(),
            State::Asking(rx) => match rx.try_recv() {
                Ok(Ok(Outcome::Shared(cast))) => self.0 = State::Live(cast),
                Ok(Ok(Outcome::Declined)) => {
                    self.0 = State::Stopped("Screen sharing declined. Pause, then resume to ask")
                }
                Ok(Err(e)) => self.fail(format!("{e:#}")),
                Err(mpsc::TryRecvError::Disconnected) => self.fail("Portal request failed".into()),
                Err(mpsc::TryRecvError::Empty) => {}
            },
            State::Live(cast) => {
                if cast.closed.as_mut().now_or_never().is_some() {
                    log("Screen sharing was stopped from the desktop");
                    self.0 = State::Stopped("Screen sharing stopped. Pause, then resume to ask");
                }
            }
            State::Failed(_, at) if at.elapsed() > Duration::from_secs(10) => self.ask(),
            State::Failed(..) | State::Stopped(_) => {}
        }
        match &self.0 {
            State::Live(_) => None,
            State::Failed(why, _) => Some(why.clone()),
            State::Stopped(why) => Some((*why).into()),
            _ => Some("Choose a screen in the desktop's sharing dialog".into()),
        }
    }
    fn fail(&mut self, why: String) {
        log(format!("Screen sharing: {why}"));
        self.0 = State::Failed(why, Instant::now());
    }
    /// The dialog can stay open for a while, so ask from another thread.
    fn ask(&mut self) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            register();
            let answer = wait(ANSWER, request()).and_then(|r| r);
            // Recording was paused before the answer arrived.
            if let Err(mpsc::SendError(Ok(Outcome::Shared(cast)))) = tx.send(answer) {
                cast.close();
            }
        });
        self.0 = State::Asking(rx);
    }
    pub fn release(&mut self) {
        if let State::Live(cast) = std::mem::take(&mut self.0) {
            cast.close();
        }
    }
    /// Open a new connection to the shared screen. Also returns its PipeWire node.
    pub fn stream(&mut self) -> Result<(OwnedFd, u32)> {
        let State::Live(cast) = &self.0 else {
            bail!("No shared screen")
        };
        let request = cast
            .proxy
            .open_pipe_wire_remote(&cast.session, Default::default());
        match wait(LIMIT, request).and_then(|r| Ok(r?)) {
            Ok(remote) => Ok((remote, cast.node)),
            Err(e) => {
                // The desktop forgot this session. Ask for the screen again.
                self.release();
                Err(e).context("Connecting to the shared screen")
            }
        }
    }
}
fn token_file() -> PathBuf {
    state_dir().join("screen-token")
}
fn store_token(token: Option<&str>) -> std::io::Result<()> {
    let Some(token) = token else {
        return match fs::remove_file(token_file()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    let tmp = token_file().with_extension("tmp");
    fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(token.as_bytes())?;
    fs::rename(tmp, token_file())
}
/// Returns once the desktop has confirmed the subscription, so no signal is missed.
async fn watch(session: Arc<Session<Screencast>>) -> Closed {
    let ready = Arc::new(AtomicBool::new(false));
    let subscribed = ready.clone();
    let mut closed: Closed = Box::pin(async move {
        if let Ok(mut signals) = session.receive_closed().await {
            subscribed.store(true, Relaxed);
            signals.next().await;
        }
    });
    poll_fn(|cx| {
        if closed.as_mut().poll(cx).is_ready() {
            closed = Box::pin(std::future::ready(()));
            return Poll::Ready(());
        }
        if ready.load(Relaxed) {
            return Poll::Ready(());
        }
        Poll::Pending
    })
    .await;
    closed
}
async fn request() -> Result<Outcome> {
    let proxy = Screencast::new()
        .await
        .context("This desktop has no screen sharing portal")?;
    let session = Arc::new(proxy.create_session(Default::default()).await?);
    let closed = watch(session.clone()).await;
    let cursor = match proxy.available_cursor_modes().await {
        Ok(modes) if !modes.contains(CursorMode::EMBEDDED) => CursorMode::HIDDEN,
        _ => CursorMode::EMBEDDED,
    };
    let token = fs::read_to_string(token_file()).ok();
    let answer = async {
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(SourceType::MONITOR)
                    .set_cursor_mode(cursor)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref()),
            )
            .await?
            .response()?;
        proxy
            .start(&session, None, Default::default())
            .await?
            .response()
    }
    .await;
    let streams = match answer {
        Ok(s) => s,
        Err(Error::Response(ResponseError::Cancelled)) => return Ok(Outcome::Declined),
        Err(e) => return Err(e).context("The desktop could not share the screen"),
    };
    // Each token works once. Keep the replacement so later launches skip the dialog.
    if let Err(e) = store_token(streams.restore_token()) {
        log(format!("Saving screen choice: {e}"));
    }
    let stream = streams.streams().first().context("No screen was shared")?;
    Ok(Outcome::Shared(Box::new(Cast {
        node: stream.pipe_wire_node_id(),
        proxy,
        session,
        closed,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chosen_folders_can_have_any_name() {
        let path = local_path("file:///mnt/My%20Clips/%C3%A9t%C3%A9").unwrap();
        assert_eq!(path, Path::new("/mnt/My Clips/été"));
        assert!(local_path("smb://nas/clips").is_err());
        assert!(local_path("file:///bad%2").is_err());
    }
}
