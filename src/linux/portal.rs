//! Screen sharing permission on Wayland.
use super::{capture::View, wait};
use crate::{Result, log, state_dir};
use anyhow::{Context, bail};
use ashpd::{
    Error,
    desktop::{
        PersistMode, ResponseError, Session,
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    },
};
use futures_util::{FutureExt, StreamExt};
use std::{
    fs,
    future::poll_fn,
    io::Write,
    os::{fd::OwnedFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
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

type Closed = Pin<Box<dyn Future<Output = ()> + Send>>;
struct Cast {
    proxy: Screencast,
    session: Arc<Session<Screencast>>,
    /// Finishes when the desktop ends the session.
    closed: Closed,
    node: u32,
    size: Option<(u32, u32)>,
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
    pub fn poll(&mut self) -> View {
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
            State::Live(_) => View::Ready,
            State::Failed(why, _) => View::Waiting(why.clone()),
            State::Stopped(why) => View::Waiting((*why).into()),
            _ => View::Waiting("Choose a screen in the desktop's sharing dialog".into()),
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
    pub fn stream(&self) -> Result<(u32, Option<(u32, u32)>)> {
        let State::Live(cast) = &self.0 else {
            bail!("No shared screen")
        };
        Ok((cast.node, cast.size))
    }
    /// Each recording session opens its own connection to the shared screen.
    pub fn remote(&self) -> Result<OwnedFd> {
        let State::Live(cast) = &self.0 else {
            bail!("No shared screen")
        };
        wait(
            LIMIT,
            cast.proxy
                .open_pipe_wire_remote(&cast.session, Default::default()),
        )?
        .context("Connecting to the shared screen")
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
        size: stream
            .size()
            .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
            .filter(|&(w, h)| w > 0 && h > 0),
        proxy,
        session,
        closed,
    })))
}
