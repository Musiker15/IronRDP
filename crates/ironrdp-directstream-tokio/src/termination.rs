use core::any::Any;
use core::fmt;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_directstream::session;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

use crate::data_channel::DataChannel;

/// Creates the two ends through which signalling reports that the session ended.
pub fn session_termination() -> (SessionTerminator, SessionTermination) {
    let (sender, receiver) = watch::channel(None);
    (
        SessionTerminator(Arc::new(sender)),
        SessionTermination {
            receiver,
            _signalling: None,
        },
    )
}

/// The signalling end of [`session_termination`].
#[derive(Debug, Clone)]
pub struct SessionTerminator(Arc<watch::Sender<Option<u32>>>);

impl SessionTerminator {
    /// Reports that the session ended with the result code `code`, an `HRESULT`.
    ///
    /// Only the first report counts.
    pub fn terminate(&self, code: u32) {
        self.0.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(code);
            true
        });
    }
}

/// Learns the result code of a session the signalling service ended.
///
/// It may keep the signalling connection that reports the end open, so that it can report an end after the data
/// channel opened.
#[derive(Clone)]
pub struct SessionTermination {
    receiver: watch::Receiver<Option<u32>>,
    /// Dropped with the last clone, which lets the signalling connection close.
    _signalling: Option<Arc<dyn Any + Send + Sync>>,
}

impl fmt::Debug for SessionTermination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionTermination")
            .field("code", &*self.receiver.borrow())
            .finish_non_exhaustive()
    }
}

impl SessionTermination {
    /// A termination that never reports an end, for signalling that cannot learn of one.
    pub fn never() -> Self {
        session_termination().1
    }

    /// Keeps `signalling` alive as long as this termination or one of its clones lives.
    pub(crate) fn keeping_alive(mut self, signalling: Arc<impl Any + Send + Sync>) -> Self {
        self._signalling = Some(signalling);
        self
    }

    /// The result code of the session, once it ended.
    pub fn code(&self) -> Option<u32> {
        *self.receiver.borrow()
    }

    /// Completes with the result code once the session ends, or never when it cannot be reported any more.
    pub async fn wait(&mut self) -> u32 {
        if let Ok(code) = self.receiver.wait_for(Option::is_some).await
            && let Some(code) = *code
        {
            return code;
        }
        core::future::pending().await
    }
}

/// The signalling service ended a session whose data channel was open.
///
/// [`SessionChannel`] fails its reads with an [`io::Error`] carrying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTerminated {
    code: u32,
}

impl SessionTerminated {
    /// The termination an error of [`SessionChannel`] carries, if any.
    pub fn from_io_error(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().copied()
    }

    /// The session's result code, an `HRESULT`.
    pub fn code(self) -> u32 {
        self.code
    }

    /// The disconnect reason Windows App reports for this end, from [`session::disconnect_reason`].
    pub fn disconnect_reason(self) -> u32 {
        session::disconnect_reason(self.code)
    }
}

impl fmt::Display for SessionTerminated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "DirectStream session terminated with code {:#010x} (disconnect reason {})",
            self.code,
            self.disconnect_reason()
        )
    }
}

impl core::error::Error for SessionTerminated {}

impl From<SessionTerminated> for io::Error {
    fn from(terminated: SessionTerminated) -> Self {
        Self::new(io::ErrorKind::ConnectionAborted, terminated)
    }
}

/// The data channel of a connection, whose reads fail with [`SessionTerminated`] once signalling reports that the
/// session ended.
///
/// Windows App ends the connection with the mapped disconnect reason when the session terminates after its data
/// channel opened; see `PROTOCOL.md`.
pub struct SessionChannel {
    channel: DataChannel,
    // The mutex only makes the future `Sync`; it is reached through `get_mut`.
    ended: Mutex<Pin<Box<dyn Future<Output = u32> + Send>>>,
    terminated: Option<SessionTerminated>,
}

impl fmt::Debug for SessionChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionChannel")
            .field("channel", &self.channel)
            .field("terminated", &self.terminated)
            .finish_non_exhaustive()
    }
}

impl SessionChannel {
    /// Ends reads from `channel` once `termination` reports an end.
    pub fn new(channel: DataChannel, mut termination: SessionTermination) -> Self {
        Self {
            channel,
            ended: Mutex::new(Box::pin(async move { termination.wait().await })),
            terminated: None,
        }
    }
}

impl AsyncRead for SessionChannel {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.terminated.is_none() {
            let ended = this.ended.get_mut().unwrap_or_else(PoisonError::into_inner);
            if let Poll::Ready(code) = ended.as_mut().poll(cx) {
                this.terminated = Some(SessionTerminated { code });
            }
        }
        if let Some(terminated) = this.terminated {
            return Poll::Ready(Err(terminated.into()));
        }
        Pin::new(&mut this.channel).poll_read(cx, buf)
    }
}

impl AsyncWrite for SessionChannel {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().channel).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().channel).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().channel).poll_shutdown(cx)
    }
}
