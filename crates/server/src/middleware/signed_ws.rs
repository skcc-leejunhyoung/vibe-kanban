use std::{
    borrow::Cow,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    extract::{
        FromRef, FromRequestParts,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::request::Parts,
    response::IntoResponse,
};
use deployment::Deployment;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use relay_control::signing::{RelaySigningService, RequestSignature};
use relay_ws::{SignedAxumSocket, signed_axum_websocket};

use crate::{DeploymentImpl, middleware::RelayRequestSignatureContext};

struct RelaySigningContext {
    request_signature: RequestSignature,
    signing: RelaySigningService,
}

enum SigningMode {
    LocalPlain,
    RelaySigned(RelaySigningContext),
    RelayMissingSession,
}

pub struct SignedWsUpgrade {
    ws: WebSocketUpgrade,
    signing_mode: SigningMode,
}

impl<S> FromRequestParts<S> for SignedWsUpgrade
where
    S: Send + Sync,
    DeploymentImpl: FromRef<S>,
{
    type Rejection = axum::extract::ws::rejection::WebSocketUpgradeRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let ws = WebSocketUpgrade::from_request_parts(parts, state).await?;
        let deployment = DeploymentImpl::from_ref(state);
        let relay_ctx = parts
            .extensions
            .get::<RelayRequestSignatureContext>()
            .cloned();

        let signing_mode = if let Some(ctx) = relay_ctx {
            let peer_verify_key = deployment
                .relay_signing()
                .get_session_peer_key(ctx.signing_session_id)
                .await;
            if peer_verify_key.is_some() {
                SigningMode::RelaySigned(RelaySigningContext {
                    request_signature: ctx,
                    signing: deployment.relay_signing().clone(),
                })
            } else {
                SigningMode::RelayMissingSession
            }
        } else {
            SigningMode::LocalPlain
        };

        Ok(Self { ws, signing_mode })
    }
}

enum WebSocketInner {
    Plain(Box<WebSocket>),
    Signed(Box<SignedAxumSocket>),
}

impl SignedWsUpgrade {
    pub fn protocols<I>(mut self, protocols: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<Cow<'static, str>>,
    {
        self.ws = self.ws.protocols(protocols);
        self
    }

    pub fn on_upgrade<F, Fut>(self, callback: F) -> impl IntoResponse
    where
        F: FnOnce(MaybeSignedWebSocket) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let relay_signing = match self.signing_mode {
            SigningMode::RelaySigned(params) => Some(params),
            SigningMode::LocalPlain => None,
            SigningMode::RelayMissingSession => {
                tracing::warn!(
                    "Rejecting relayed WebSocket upgrade: signing session expired or missing"
                );
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
        };

        self.ws.on_upgrade(move |socket| async move {
            let cancelled = relay_signing
                .as_ref()
                .and_then(|ctx| {
                    ctx.signing
                        .account_sessions
                        .get(ctx.request_signature.signing_session_id)
                })
                .map(|s| s.cancelled);
            let inner = match relay_signing {
                Some(ctx) => {
                    match signed_axum_websocket(&ctx.signing, &ctx.request_signature, socket).await
                    {
                        Ok(signed) => WebSocketInner::Signed(Box::new(signed)),
                        Err(e) => {
                            tracing::warn!(
                                session_id = %ctx.request_signature.signing_session_id,
                                error = %e,
                                "Failed to create signed WebSocket"
                            );
                            return;
                        }
                    }
                }
                None => WebSocketInner::Plain(Box::new(socket)),
            };
            let callback = callback(MaybeSignedWebSocket { inner });
            if let Some(cancelled) = cancelled {
                tokio::select! {_=cancelled.cancelled()=>{},_=callback=>{}}
            } else {
                callback.await;
            }
        })
    }
}

pub struct MaybeSignedWebSocket {
    inner: WebSocketInner,
}

impl MaybeSignedWebSocket {
    pub async fn send(&mut self, message: Message) -> anyhow::Result<()> {
        match &mut self.inner {
            WebSocketInner::Plain(ws) => SinkExt::send(ws, message)
                .await
                .map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => ws.send(message).await,
        }
    }

    pub async fn recv(&mut self) -> anyhow::Result<Option<Message>> {
        let received = match &mut self.inner {
            WebSocketInner::Plain(ws) => match ws.next().await {
                Some(Ok(msg)) => Ok(Some(msg)),
                Some(Err(e)) => Err(anyhow::Error::from(e)),
                None => Ok(None),
            },
            WebSocketInner::Signed(ws) => ws.recv().await,
        }?;
        if matches!(received, Some(Message::Close(_)) | None) {
            // Tungstenite queues the reply when reading a peer Close. A stream
            // handler may return immediately, so flush it before dropping the
            // socket. A signed socket reports a native Close as end-of-stream.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), self.flush()).await;
        }
        Ok(received)
    }

    pub async fn send_close_and_wait(
        &mut self,
        code: u16,
        reason: &'static str,
    ) -> anyhow::Result<()> {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        match &mut self.inner {
            WebSocketInner::Plain(ws) => ws.send(Message::Close(Some(frame))).await?,
            WebSocketInner::Signed(ws) => ws.send_close_frame(frame).await?,
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(Some(message)) = self.recv().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
        Ok(())
    }

    pub async fn close(&mut self) -> anyhow::Result<()> {
        match &mut self.inner {
            WebSocketInner::Plain(ws) => SinkExt::close(ws).await.map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => ws.close().await,
        }
    }
}

impl Stream for MaybeSignedWebSocket {
    type Item = Result<Message, anyhow::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws)
                .poll_next(cx)
                .map(|opt| opt.map(|r| r.map_err(anyhow::Error::from))),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_next(cx),
        }
    }
}

impl Sink<Message> for MaybeSignedWebSocket {
    type Error = anyhow::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_ready(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_ready(cx),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).start_send(item).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).start_send(item),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_flush(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_close(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_close(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::get};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ed25519_dalek::SigningKey;
    use relay_control::account_sessions::LeaseRequestTime;
    use tokio_tungstenite::{connect_async, tungstenite::Message as WireMessage};
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn normal_close_follows_application_data_on_plain_and_signed_transports() {
        for transport in ["plain", "paired", "account"] {
            check_close(transport, false).await;
        }
    }

    #[tokio::test]
    async fn retired_subscriptions_receive_the_peer_close_acknowledgement() {
        for transport in ["plain", "paired", "account"] {
            check_close(transport, true).await;
        }
    }

    async fn check_close(transport: &str, peer_closes: bool) {
        let signed = transport != "plain";
        let browser = RelaySigningService::new(SigningKey::generate(&mut rand::thread_rng()));
        let signing = RelaySigningService::new(SigningKey::generate(&mut rand::thread_rng()));
        let peer = browser.server_public_key();
        let session_id = if transport == "account" {
            signing.lock_account_mode().await;
            let id = Uuid::new_v4();
            let lease = relay_types::HostConnectionLease {
                connection_id: id,
                user_id: Uuid::new_v4(),
                auth_session_id: Uuid::new_v4(),
                public_key_b64: STANDARD.encode(peer.as_bytes()),
                host_generation: 1,
                grant_version: 1,
                remaining_seconds: 60,
            };
            signing
                .register_account_session(lease, LeaseRequestTime::now())
                .await
                .unwrap();
            id
        } else {
            signing.create_session(peer).await
        };
        let request = browser.sign_request(session_id, "GET", "/", b"");
        if signed {
            signing
                .verify_request(&request, "GET", "/", b"")
                .await
                .unwrap();
        }
        let app = Router::new().route(
            "/",
            get(move |upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |raw| async move {
                    let inner = if signed {
                        WebSocketInner::Signed(Box::new(
                            signed_axum_websocket(&signing, &request, raw)
                                .await
                                .unwrap(),
                        ))
                    } else {
                        WebSocketInner::Plain(Box::new(raw))
                    };
                    let mut socket = MaybeSignedWebSocket { inner };
                    if peer_closes {
                        let closed = socket.recv().await.unwrap();
                        assert!(matches!(closed, Some(Message::Close(_)) | None));
                        return;
                    }
                    socket
                        .send(utils::log_msg::LogMsg::Finished.to_ws_message_unchecked())
                        .await
                        .unwrap();
                    socket
                        .send_close_and_wait(axum::extract::ws::close_code::NORMAL, "finished")
                        .await
                        .unwrap();
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut peer, _) = connect_async(format!("ws://{addr}/")).await.unwrap();
        if peer_closes {
            use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
            peer.send(WireMessage::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "retired".into(),
            })))
            .await
            .unwrap();
        } else {
            let data = peer.next().await.unwrap().unwrap();
            if signed {
                let envelope: serde_json::Value =
                    serde_json::from_slice(&data.into_data()).unwrap();
                assert_eq!(envelope["msg_type"], "text");
                assert_eq!(
                    STANDARD
                        .decode(envelope["payload_b64"].as_str().unwrap())
                        .unwrap(),
                    br#"{"finished":true}"#
                );
            } else {
                assert_eq!(data.into_text().unwrap(), r#"{"finished":true}"#);
            }
        }
        let WireMessage::Close(Some(frame)) = peer.next().await.unwrap().unwrap() else {
            panic!("expected a protocol close frame");
        };
        assert_eq!(u16::from(frame.code), 1000);
        peer.flush().await.unwrap();
        server.abort();
    }
}
