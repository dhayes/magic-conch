use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::sync::CancellationToken;

pub(crate) struct CancelOnEof<R> {
    reader: R,
    disconnected: CancellationToken,
}

impl<R> CancelOnEof<R> {
    pub(crate) fn new(reader: R, disconnected: CancellationToken) -> Self {
        Self {
            reader,
            disconnected,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CancelOnEof<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let remaining = buf.remaining();
        let result = Pin::new(&mut self.reader).poll_read(cx, buf);
        // Request cancellation must precede the SDK's reply drain. A zero-capacity
        // read is allowed to succeed before EOF and says nothing about the peer.
        match &result {
            Poll::Ready(Ok(())) if remaining > 0 && buf.remaining() == remaining => {
                self.disconnected.cancel();
            }
            Poll::Ready(Err(error)) if error.kind() != io::ErrorKind::Interrupted => {
                self.disconnected.cancel();
            }
            _ => {}
        }
        result
    }
}
