use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use rumqttc::tokio_rustls::rustls::{
    ClientConfig, RootCertStore,
    crypto::ring,
    pki_types::{CertificateDer, pem::PemObject},
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message as RemoteMessage, protocol::WebSocketConfig};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config};
use url::Url;

use super::{
    AUTH_CHECK, Context, MAX_FRAME, OCR_MAX, SEND, control_frame, send_close, stopping, ticker,
};

type Upstream = WebSocketStream<MaybeTlsStream<TcpStream>>;
const OPEN: Duration = Duration::from_secs(8);
const CLOSE: Duration = Duration::from_secs(2);
const INPUT: Duration = Duration::from_secs(1);
const PING_INTERVAL: Duration = Duration::from_secs(20);
const PING_TIMEOUT: Duration = Duration::from_secs(10);

async fn connect(ca: Option<&Path>, target: &str, size: usize) -> Result<Upstream, ()> {
    let ca = ca.ok_or(())?;
    let url = Url::parse(target).map_err(|_| ())?;
    if url.scheme() != "wss" {
        return Err(());
    }
    let host = url.host_str().ok_or(())?.trim_matches(['[', ']']);
    let port = url.port().unwrap_or(443);
    timeout(OPEN, async {
        let mut roots = RootCertStore::empty();
        for certificate in
            CertificateDer::pem_slice_iter(&tokio::fs::read(ca).await.map_err(|_| ())?)
        {
            roots.add(certificate.map_err(|_| ())?).map_err(|_| ())?;
        }
        if roots.is_empty() {
            return Err(());
        }
        let config = ClientConfig::builder_with_provider(ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .map_err(|_| ())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let stream = TcpStream::connect((host, port)).await.map_err(|_| ())?;
        stream.set_nodelay(true).map_err(|_| ())?;
        let websocket = WebSocketConfig::default()
            .write_buffer_size(65536)
            .max_write_buffer_size(size.max(OCR_MAX) + 65536 + 1024)
            .max_message_size(Some(size))
            .max_frame_size(Some(size));
        let connector = Connector::Rustls(Arc::new(config));
        client_async_tls_with_config(target, stream, Some(websocket), Some(connector))
            .await
            .map(|(socket, _)| socket)
            .map_err(|_| ())
    })
    .await
    .map_err(|_| ())?
}

pub(super) async fn ocr(ca: Option<&Path>, target: &str, body: Bytes) -> Result<Bytes, ()> {
    let mut upstream = connect(ca, target, 1024 * 1024).await?;
    timeout(
        Duration::from_secs(5),
        upstream.send(RemoteMessage::Binary(body)),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let payload = timeout(Duration::from_secs(30), async {
        while let Some(Ok(message)) = upstream.next().await {
            match message {
                RemoteMessage::Binary(data) => return Ok(data),
                RemoteMessage::Text(data) => return Ok(Bytes::from(data)),
                RemoteMessage::Ping(_) | RemoteMessage::Pong(_) => {}
                _ => break,
            }
        }
        Err(())
    })
    .await
    .map_err(|_| ())?;
    let _ = timeout(CLOSE, upstream.close(None)).await;
    payload
}

pub(super) async fn binary_probe(
    ca: Option<&Path>,
    target: &str,
    size: usize,
    read_timeout: Duration,
    request: Option<Bytes>,
) -> Result<Bytes, ()> {
    let mut upstream = connect(ca, target, size).await?;
    if let Some(body) = request {
        timeout(SEND, upstream.send(RemoteMessage::Binary(body)))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
    }
    let payload = timeout(read_timeout, async {
        while let Some(Ok(message)) = upstream.next().await {
            match message {
                RemoteMessage::Binary(data) => return Ok(data),
                RemoteMessage::Ping(_) | RemoteMessage::Pong(_) => {}
                _ => break,
            }
        }
        Err(())
    })
    .await
    .map_err(|_| ())?;
    let _ = timeout(CLOSE, upstream.close(None)).await;
    payload
}

pub(super) async fn relay(
    mut socket: WebSocket,
    state: Context,
    cookie: String,
    channel: String,
    target: String,
) {
    let mut shutdown = state.shutdown;
    let connection = tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => {
            send_close(&mut socket, 1001, "platform stopping").await;
            return;
        }
        result = connect(state.config.ca.as_deref(), &target, MAX_FRAME) => result,
    };
    let Ok(upstream) = connection else {
        send_close(&mut socket, 1011, "terminal channel unavailable").await;
        return;
    };
    let (mut sink, mut source) = socket.split();
    let (mut upstream_sink, mut upstream_source) = upstream.split();
    let (pong, mut pongs) = mpsc::channel(1);
    let downstream = async {
        while let Some(message) = upstream_source.next().await {
            match message {
                Ok(RemoteMessage::Binary(data)) => {
                    if !matches!(
                        timeout(SEND, sink.send(Message::Binary(data))).await,
                        Ok(Ok(()))
                    ) {
                        return (1011, "terminal channel unavailable");
                    }
                }
                Ok(RemoteMessage::Pong(data)) => {
                    let _ = pong.try_send(data);
                }
                Ok(RemoteMessage::Ping(_)) => {}
                Ok(RemoteMessage::Close(_)) => break,
                _ => return (1011, "terminal channel unavailable"),
            }
        }
        (1000, "channel closed")
    };
    let upload = async {
        let mut pings = ticker(PING_INTERVAL);
        let mut awaiting_pong = None;
        let mut ping_id = 0_u64;
        loop {
            tokio::select! {
                _ = async {
                    match awaiting_pong {
                        Some((_, deadline)) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => return (1011, "terminal channel unavailable"),
                _ = pings.tick() => {
                    ping_id = ping_id.wrapping_add(1);
                    let payload = Bytes::copy_from_slice(&ping_id.to_be_bytes());
                    if !matches!(timeout(INPUT, upstream_sink.send(RemoteMessage::Ping(payload))).await, Ok(Ok(()))) {
                        return (1011, "terminal channel unavailable");
                    }
                    awaiting_pong = Some((ping_id, tokio::time::Instant::now() + PING_TIMEOUT));
                }
                Some(pong) = pongs.recv() => {
                    if awaiting_pong.is_some_and(|(expected, _)| pong.as_ref() == expected.to_be_bytes()) {
                        awaiting_pong = None;
                    }
                }
                input = source.next() => match input {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                    Some(Ok(Message::Binary(data))) if control_frame(&channel, &data) => {
                        if !matches!(timeout(INPUT, upstream_sink.send(RemoteMessage::Binary(data))).await, Ok(Ok(()))) {
                            return (1011, "terminal channel unavailable");
                        }
                    }
                    Some(Ok(Message::Binary(_) | Message::Text(_))) => return (1008, "channel input rejected"),
                    _ => return (1000, "channel closed"),
                },
            }
        }
    };
    let check_login = async {
        let mut checks = ticker(AUTH_CHECK);
        loop {
            checks.tick().await;
            if !state.admin.valid(&cookie) {
                return (1008, "login expired");
            }
        }
    };
    let (code, reason) = tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => (1001, "platform stopping"),
        expired = check_login => expired,
        result = downstream => result,
        result = upload => result,
    };
    send_close(
        &mut sink.reunite(source).expect("same editor socket"),
        code,
        reason,
    )
    .await;
    let _ = timeout(CLOSE, upstream_sink.close()).await;
}
