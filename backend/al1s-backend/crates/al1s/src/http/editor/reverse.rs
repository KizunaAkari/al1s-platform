use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    AUTH_CHECK, Context, MAX_FRAME, SEND, authority_expires, control_frame, send_close, stopping,
    terminal_is,
};
use crate::editor::{Session, Status, reverse};

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/android_editor.rs"]
mod editor_hub_tests;

type Key = (Uuid, String);

#[derive(Default)]
pub(super) struct Hub {
    active: Mutex<HashMap<Key, Arc<Link>>>,
}

struct Link {
    terminal: Uuid,
    device: Uuid,
    generation: Uuid,
    browser_owned: AtomicBool,
    closed: watch::Sender<bool>,
    to_terminal: mpsc::Sender<Bytes>,
    to_browser: mpsc::Sender<Bytes>,
    terminal_inbox: AsyncMutex<mpsc::Receiver<Bytes>>,
    browser_inbox: AsyncMutex<mpsc::Receiver<Bytes>>,
}

pub(super) struct Peer {
    hub: Arc<Hub>,
    key: Key,
    link: Arc<Link>,
    browser: bool,
    close_on_drop: bool,
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.close_on_drop {
            let mut active = self.hub.active.lock().expect("reverse editor hub lock");
            self.link.closed.send_replace(true);
            if active
                .get(&self.key)
                .is_some_and(|other| Arc::ptr_eq(other, &self.link))
            {
                active.remove(&self.key);
            }
        }
        if self.browser {
            self.link.browser_owned.store(false, Ordering::Release);
        }
    }
}

impl Hub {
    pub(super) fn open(self: &Arc<Self>, session: &Session, channel: String) -> Option<Peer> {
        let generation = session.instance?;
        let key = (session.session_id, channel);
        let mut active = self.active.lock().expect("reverse editor hub lock");
        if active.contains_key(&key) {
            return None;
        }
        let (to_terminal, terminal_inbox) = mpsc::channel(2);
        let (to_browser, browser_inbox) = mpsc::channel(2);
        let link = Arc::new(Link {
            terminal: session.terminal_id,
            device: session.device_id,
            generation,
            browser_owned: AtomicBool::new(false),
            closed: watch::channel(false).0,
            to_terminal,
            to_browser,
            terminal_inbox: AsyncMutex::new(terminal_inbox),
            browser_inbox: AsyncMutex::new(browser_inbox),
        });
        active.insert(key.clone(), link.clone());
        Some(Peer {
            hub: self.clone(),
            key,
            link,
            browser: false,
            close_on_drop: true,
        })
    }

    pub(super) fn claim(self: &Arc<Self>, session: &Session, channel: &str) -> Option<Peer> {
        let key = (session.session_id, channel.to_owned());
        let active = self.active.lock().expect("reverse editor hub lock");
        let link = active.get(&key)?;
        if link.terminal != session.terminal_id
            || link.device != session.device_id
            || Some(link.generation) != session.instance
            || link
                .browser_owned
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            return None;
        }
        Some(Peer {
            hub: self.clone(),
            key,
            link: link.clone(),
            browser: true,
            close_on_drop: true,
        })
    }

    pub(super) async fn request(
        self: &Arc<Self>,
        session: &Session,
        channel: &str,
        data: Bytes,
    ) -> Result<Bytes, ()> {
        let mut peer = self.claim(session, channel).ok_or(())?;
        let mut closed = peer.link.closed.subscribe();
        let mut inbox = peer.link.browser_inbox.lock().await;
        for _ in 0..inbox.len() {
            let _ = inbox.try_recv();
        }
        let read = async {
            timeout(SEND, peer.link.to_terminal.send(data))
                .await
                .map_err(|_| ())?
                .map_err(|_| ())?;
            timeout(Duration::from_secs(30), inbox.recv())
                .await
                .map_err(|_| ())?
                .ok_or(())
        };
        let response = tokio::select! {
            biased;
            _ = stopping(&mut closed) => Err(()),
            result = read => result,
        };
        drop(inbox);
        if response.is_ok() {
            peer.close_on_drop = false;
        }
        response
    }
}

pub(super) async fn browser(
    socket: WebSocket,
    peer: Peer,
    state: Context,
    cookie: String,
    channel: String,
) {
    if matches!(
        timeout(
            SEND,
            peer.link.to_terminal.send(Bytes::from_static(b"open"))
        )
        .await,
        Ok(Ok(()))
    ) {
        let revoked = authority_expires(AUTH_CHECK, move || {
            std::future::ready(state.admin.valid(&cookie))
        });
        relay(socket, peer, state.shutdown, Some(channel), revoked).await;
    } else {
        let mut socket = socket;
        send_close(&mut socket, 1000, "").await;
    }
}

pub(super) async fn uplink(
    socket: WebSocket,
    peer: Peer,
    state: Context,
    session: Session,
    credential: String,
) {
    let shutdown = state.shutdown.clone();
    let credential: Arc<str> = credential.into();
    let (id, terminal, device, instance) = (
        session.session_id,
        session.terminal_id,
        session.device_id,
        session.instance,
    );
    let revoked = authority_expires(AUTH_CHECK, move || {
        let state = state.clone();
        let credential = credential.clone();
        async move {
            if !terminal_is(&state, &credential, terminal).await {
                return false;
            }
            matches!(state.store.detail(id).await,
                Ok((current, Some(connection))) if current.status == Status::Active
                    && current.terminal_id == terminal && current.device_id == device
                    && current.instance == instance && reverse(&connection))
        }
    });
    relay(socket, peer, shutdown, None, revoked).await;
}

async fn relay(
    socket: WebSocket,
    peer: Peer,
    mut shutdown: watch::Receiver<bool>,
    browser_channel: Option<String>,
    revoked: impl Future<Output = ()> + Send,
) {
    let (inbox, outbox) = if peer.browser {
        (&peer.link.browser_inbox, &peer.link.to_terminal)
    } else {
        (&peer.link.terminal_inbox, &peer.link.to_browser)
    };
    let mut inbox = inbox.lock().await;
    let (mut sink, mut source) = socket.split();
    let mut closed = peer.link.closed.subscribe();
    let send = async {
        while let Some(data) = inbox.recv().await {
            if !matches!(
                timeout(SEND, sink.send(Message::Binary(data))).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };
    let receive = async {
        while let Some(Ok(message)) = source.next().await {
            match message {
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Binary(data)
                    if (1..=MAX_FRAME).contains(&data.len())
                        && browser_channel
                            .as_deref()
                            .is_none_or(|channel| control_frame(channel, &data)) =>
                {
                    if !matches!(timeout(SEND, outbox.send(data)).await, Ok(Ok(()))) {
                        break;
                    }
                }
                _ => break,
            }
        }
    };
    tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => {}
        _ = stopping(&mut closed) => {}
        _ = revoked => {}
        _ = send => {}
        _ = receive => {}
    }
    drop(inbox);
    drop(peer);
    send_close(
        &mut sink.reunite(source).expect("same editor socket"),
        1000,
        "",
    )
    .await;
}
