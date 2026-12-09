use std::{
    io,
    marker::PhantomData,
    pin::Pin,
    task::{Context, Poll, ready},
};

use axum::extract::ws::{Message as AxumWsMessage, WebSocket as AxumWebSocket};
use bytes::BytesMut;
use futures::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::tungstenite;

pub enum WsIoReadMessage {
    Data(Vec<u8>),
    Skip,
    Eof,
}

/// Adapts a WebSocket message stream into an AsyncRead/AsyncWrite byte stream.
pub struct WsMessageStreamIo<S, M, FRead, FWrite> {
    ws: S,
    read_buf: BytesMut,
    /// Length of a buffer already sent whose flush is still pending.
    in_flight: Option<usize>,
    read_message: FRead,
    write_message: FWrite,
    _message: PhantomData<fn() -> M>,
}

impl<S, M, FRead, FWrite> WsMessageStreamIo<S, M, FRead, FWrite> {
    pub fn new(ws: S, read_message: FRead, write_message: FWrite) -> Self {
        Self {
            ws,
            read_buf: BytesMut::new(),
            in_flight: None,
            read_message,
            write_message,
            _message: PhantomData,
        }
    }
}

impl<S, M, E, FRead, FWrite> AsyncRead for WsMessageStreamIo<S, M, FRead, FWrite>
where
    S: Stream<Item = Result<M, E>> + Unpin,
    E: std::fmt::Display,
    FRead: Fn(M) -> WsIoReadMessage + Unpin,
    FWrite: Fn(Vec<u8>) -> M + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let this = self.as_mut().get_mut();

            if !this.read_buf.is_empty() {
                let n = buf.remaining().min(this.read_buf.len());
                buf.put_slice(&this.read_buf.split_to(n));
                return Poll::Ready(Ok(()));
            }

            let message = match ready!(Pin::new(&mut this.ws).poll_next(cx)) {
                Some(Ok(message)) => message,
                Some(Err(error)) => return Poll::Ready(Err(io::Error::other(error.to_string()))),
                None => return Poll::Ready(Ok(())),
            };

            match (this.read_message)(message) {
                WsIoReadMessage::Data(data) => this.read_buf.extend_from_slice(&data),
                WsIoReadMessage::Skip => continue,
                WsIoReadMessage::Eof => return Poll::Ready(Ok(())),
            }
        }
    }
}

impl<S, M, E, FRead, FWrite> AsyncWrite for WsMessageStreamIo<S, M, FRead, FWrite>
where
    S: Sink<M, Error = E> + Unpin,
    E: std::fmt::Display,
    FRead: Fn(M) -> WsIoReadMessage + Unpin,
    FWrite: Fn(Vec<u8>) -> M + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // A retry after Pending may pass a longer buffer (Framed appends the
        // next yamux frames), so report only the bytes already sent. Reporting
        // the retry's length dropped the appended bytes, desynced the yamux
        // stream and stalled relay responses on slow links.
        let this = self.as_mut().get_mut();
        if this.in_flight.is_none() {
            ready!(Pin::new(&mut this.ws).poll_ready(cx))
                .map_err(|error| io::Error::other(error.to_string()))?;
            Pin::new(&mut this.ws)
                .start_send((this.write_message)(buf.to_vec()))
                .map_err(|error| io::Error::other(error.to_string()))?;
            this.in_flight = Some(buf.len());
        }

        ready!(Pin::new(&mut this.ws).poll_flush(cx))
            .map_err(|error| io::Error::other(error.to_string()))?;
        Poll::Ready(Ok(this.in_flight.take().unwrap_or_default()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        ready!(Pin::new(&mut this.ws).poll_flush(cx))
            .map_err(|error| io::Error::other(error.to_string()))?;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        ready!(Pin::new(&mut this.ws).poll_close(cx))
            .map_err(|error| io::Error::other(error.to_string()))?;
        Poll::Ready(Ok(()))
    }
}

pub type AxumWsStreamIo<S = AxumWebSocket> = WsMessageStreamIo<
    S,
    AxumWsMessage,
    fn(AxumWsMessage) -> WsIoReadMessage,
    fn(Vec<u8>) -> AxumWsMessage,
>;

pub fn axum_ws_stream_io<S>(ws: S) -> AxumWsStreamIo<S> {
    WsMessageStreamIo::new(ws, read_axum_message, write_axum_message)
}

fn read_axum_message(message: AxumWsMessage) -> WsIoReadMessage {
    match message {
        AxumWsMessage::Binary(data) => WsIoReadMessage::Data(data.to_vec()),
        AxumWsMessage::Text(text) => WsIoReadMessage::Data(text.as_bytes().to_vec()),
        AxumWsMessage::Close(_) => WsIoReadMessage::Eof,
        _ => WsIoReadMessage::Skip,
    }
}

fn write_axum_message(bytes: Vec<u8>) -> AxumWsMessage {
    AxumWsMessage::Binary(bytes.into())
}

pub type TungsteniteWsStreamIo<S> = WsMessageStreamIo<
    S,
    tungstenite::Message,
    fn(tungstenite::Message) -> WsIoReadMessage,
    fn(Vec<u8>) -> tungstenite::Message,
>;

pub fn tungstenite_ws_stream_io<S>(ws: S) -> TungsteniteWsStreamIo<S> {
    WsMessageStreamIo::new(ws, read_tungstenite_message, write_tungstenite_message)
}

fn read_tungstenite_message(message: tungstenite::Message) -> WsIoReadMessage {
    match message {
        tungstenite::Message::Binary(data) => WsIoReadMessage::Data(data.to_vec()),
        tungstenite::Message::Text(text) => WsIoReadMessage::Data(text.as_bytes().to_vec()),
        tungstenite::Message::Close(_) => WsIoReadMessage::Eof,
        _ => WsIoReadMessage::Skip,
    }
}

fn write_tungstenite_message(bytes: Vec<u8>) -> tungstenite::Message {
    tungstenite::Message::Binary(bytes.into())
}

/// Convert an axum WS message to a tungstenite WS message, preserving
/// the message type (text, binary, ping, pong, close).
pub fn axum_to_tungstenite(msg: AxumWsMessage) -> tungstenite::Message {
    match msg {
        AxumWsMessage::Text(text) => tungstenite::Message::Text(text.to_string().into()),
        AxumWsMessage::Binary(bytes) => tungstenite::Message::Binary(bytes.to_vec().into()),
        AxumWsMessage::Ping(bytes) => tungstenite::Message::Ping(bytes.to_vec().into()),
        AxumWsMessage::Pong(bytes) => tungstenite::Message::Pong(bytes.to_vec().into()),
        AxumWsMessage::Close(frame) => {
            tungstenite::Message::Close(frame.map(|cf| tungstenite::protocol::CloseFrame {
                code: tungstenite::protocol::frame::coding::CloseCode::from(cf.code),
                reason: cf.reason.to_string().into(),
            }))
        }
    }
}

/// Convert a tungstenite WS message to an axum WS message, preserving
/// the message type (text, binary, ping, pong, close).
pub fn tungstenite_to_axum(msg: tungstenite::Message) -> AxumWsMessage {
    match msg {
        tungstenite::Message::Text(text) => AxumWsMessage::Text(text.to_string().into()),
        tungstenite::Message::Binary(bytes) => AxumWsMessage::Binary(bytes.to_vec().into()),
        tungstenite::Message::Ping(bytes) => AxumWsMessage::Ping(bytes.to_vec().into()),
        tungstenite::Message::Pong(bytes) => AxumWsMessage::Pong(bytes.to_vec().into()),
        tungstenite::Message::Close(frame) => {
            AxumWsMessage::Close(frame.map(|cf| axum::extract::ws::CloseFrame {
                code: cf.code.into(),
                reason: cf.reason.to_string().into(),
            }))
        }
        tungstenite::Message::Frame(_) => AxumWsMessage::Binary(vec![].into()),
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use tokio::io::AsyncWrite;

    use super::*;

    /// A message sink whose first flush is still in progress.
    #[derive(Default)]
    struct SlowSink {
        sent: Vec<u8>,
        flushes: usize,
    }

    impl Sink<Vec<u8>> for SlowSink {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> io::Result<()> {
            self.sent.extend(item);
            Ok(())
        }
        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes += 1;
            if self.flushes == 1 {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for SlowSink {
        type Item = io::Result<Vec<u8>>;
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    /// A writer may hand back a longer buffer after Pending (tokio-util's
    /// Framed appends the next yamux frames); every reported byte must be sent.
    #[test]
    fn bytes_reported_written_are_all_sent_across_a_slow_flush() {
        let mut io = WsMessageStreamIo::new(
            SlowSink::default(),
            WsIoReadMessage::Data as fn(Vec<u8>) -> WsIoReadMessage,
            std::convert::identity as fn(Vec<u8>) -> Vec<u8>,
        );
        let mut cx = Context::from_waker(Waker::noop());
        let mut written = 0;
        let data = b"frame-one|frame-two";
        for len in [10, data.len()] {
            loop {
                match Pin::new(&mut io).poll_write(&mut cx, &data[written..len]) {
                    Poll::Ready(Ok(n)) => {
                        written += n;
                        break;
                    }
                    Poll::Ready(Err(error)) => panic!("{error}"),
                    Poll::Pending if len == 10 => break,
                    Poll::Pending => {}
                }
            }
        }
        while written < data.len() {
            if let Poll::Ready(n) = Pin::new(&mut io).poll_write(&mut cx, &data[written..]) {
                written += n.unwrap();
            }
        }
        while Pin::new(&mut io).poll_flush(&mut cx).is_pending() {}
        assert_eq!(io.ws.sent, data);
    }
}
