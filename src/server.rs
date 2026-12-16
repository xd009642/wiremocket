//! Code related to starting, running and interacting with the mock websocket server.
use crate::responder::Responder;
use crate::*;
use axum::{
    extract::{
        ws::{CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade},
        Path, Query,
    },
    http::header::HeaderMap,
    response::Response,
    routing::any,
    Extension, Router,
};
use futures::stream::StreamExt;
use std::collections::HashMap;
use std::future::IntoFuture;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, watch, Mutex};
use tracing::{debug, error, Instrument};
use tungstenite::{
    protocol::{
        frame::{
            coding::{CloseCode, Control, Data, OpCode},
            Frame, Utf8Bytes,
        },
        CloseFrame,
    },
    Message,
};

/// A builder providing a fluent API to setup the [`MockServer`] step-by-step.
#[derive(Default)]
pub struct MockServerBuilder {
    listener: Option<TcpListener>,
}

/// Server here we'd apply our mock servers and ability to verify requests. Based off of
/// <https://docs.rs/wiremock/latest/wiremock/struct.MockServer.html>
pub struct MockServer {
    addr: String,
    shutdown: Option<oneshot::Sender<()>>,
    mocks: MockList,
    active_requests: Mutex<watch::Receiver<usize>>,
}

/// Discard rejections and keep potential mocks in registration order until
/// there is positive evidence for at least one candidate.
fn select_mock(
    candidates: &mut Vec<Mock>,
    mut check: impl FnMut(&Mock) -> (MatchStatus, MatchMask),
) -> Option<(Mock, MatchMask)> {
    let mut best: Option<(Mock, MatchStatus, MatchMask)> = None;
    candidates.retain(|mock| {
        let (status, mask) = check(mock);
        debug!("Mock status: {:?}", status);
        match status {
            MatchStatus::Mismatch => false,
            MatchStatus::Potential => true,
            MatchStatus::Partial | MatchStatus::Full => {
                if best.as_ref().is_none_or(|(current, previous, _)| {
                    status > *previous || (status == *previous && mock.priority < current.priority)
                }) {
                    best = Some((mock.clone(), status, mask));
                }
                false
            }
        }
    });
    best.map(|(mock, _, mask)| (mock, mask))
}

async fn ws_handler_pathless(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    params: Query<HashMap<String, String>>,
    mocks: Extension<MockList>,
    request_counter: Extension<watch::Sender<usize>>,
) -> Response {
    ws_handler(
        ws,
        Path(String::new()),
        headers,
        params,
        mocks,
        request_counter,
    )
    .await
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    Path(path): Path<String>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    mocks: Extension<MockList>,
    request_counter: Extension<watch::Sender<usize>>,
) -> Response {
    request_counter.send_modify(|x| *x += 1);
    let mut candidates = mocks.read().await.clone();
    let mut selected = select_mock(&mut candidates, |mock| {
        mock.check_request(&path, &headers, &params)
    });
    // A sole candidate can start a server-initiated stream before any client input.
    if selected.is_none() && candidates.len() == 1 {
        selected = candidates.pop().map(|mock| (mock, 0));
    }
    debug!("about to upgrade websocket connection");
    ws.on_upgrade(move |socket| async move {
        let res = tokio::task::spawn(handle_socket(socket, candidates, selected)).await;
        if let Err(res) = res {
            error!("Task panicked: {}", res);
        }
        request_counter.send_modify(|x| *x -= 1);
    })
}

fn convert_message(msg: AxumMessage) -> Message {
    match msg {
        AxumMessage::Text(t) => Message::Text(Utf8Bytes::from(t.as_str())),
        AxumMessage::Binary(b) => Message::Binary(b),
        AxumMessage::Ping(p) => Message::Ping(p),
        AxumMessage::Pong(p) => Message::Pong(p),
        AxumMessage::Close(cf) => Message::Close(cf.map(|cf| CloseFrame {
            code: cf.code.into(),
            reason: Utf8Bytes::from(cf.reason.as_str()),
        })),
    }
}

fn unconvert_message(msg: Message) -> AxumMessage {
    match msg {
        Message::Text(t) => AxumMessage::Text(t.as_str().into()),
        Message::Binary(b) => AxumMessage::Binary(b),
        Message::Ping(p) => AxumMessage::Ping(p),
        Message::Pong(p) => AxumMessage::Pong(p),
        Message::Close(cf) => AxumMessage::Close(cf.map(|cf| AxumCloseFrame {
            code: cf.code.into(),
            reason: cf.reason.as_str().into(),
        })),
        Message::Frame(frame) => convert_frame(frame).unwrap_or_else(|| {
            AxumMessage::Close(Some(AxumCloseFrame {
                code: axum::extract::ws::close_code::ERROR,
                reason: "Unsupported responder frame".into(),
            }))
        }),
    }
}

// Axum can send only complete messages. Reject frames that would lose
// fragmentation or extension information when converted.
fn convert_frame(frame: Frame) -> Option<AxumMessage> {
    let header = frame.header();
    if !header.is_final || header.rsv1 || header.rsv2 || header.rsv3 || header.mask.is_some() {
        return None;
    }
    let opcode = header.opcode;
    let payload = frame.into_payload();
    match opcode {
        OpCode::Data(Data::Text) => Some(AxumMessage::Text(payload.try_into().ok()?)),
        OpCode::Data(Data::Binary) => Some(AxumMessage::Binary(payload)),
        OpCode::Control(_) if payload.len() > 125 => None,
        OpCode::Control(Control::Ping) => Some(AxumMessage::Ping(payload)),
        OpCode::Control(Control::Pong) => Some(AxumMessage::Pong(payload)),
        OpCode::Control(Control::Close) if payload.is_empty() => Some(AxumMessage::Close(None)),
        OpCode::Control(Control::Close) => {
            let [hi, lo, reason @ ..] = &payload[..] else {
                return None;
            };
            let code = u16::from_be_bytes([*hi, *lo]);
            if !CloseCode::from(code).is_allowed() {
                return None;
            }
            Some(AxumMessage::Close(Some(AxumCloseFrame {
                code,
                reason: std::str::from_utf8(reason).ok()?.into(),
            })))
        }
        _ => None,
    }
}

async fn handle_socket(
    socket: WebSocket,
    mut candidates: Vec<Mock>,
    mut selected: Option<(Mock, MatchMask)>,
) {
    let (sender, mut receiver) = socket.split();
    let (tx, rx) = broadcast::channel(128);
    let mut pending = Vec::new();
    let mut state = MatchState::new();
    let (active, mut mask) = loop {
        if let Some(active) = selected {
            break active;
        }
        if candidates.is_empty() {
            drop(pending);
            while let Some(Ok(_)) = receiver.next().await {}
            return;
        }
        let Some(Ok(msg)) = receiver.next().await else {
            return;
        };
        state.evict();
        let msg = convert_message(msg);
        // The identifying message may arrive after the broadcast history has
        // rolled over. Only a possible one-to-one responder needs a full replay.
        let _ = tx.send(msg.clone());
        if candidates
            .iter()
            .any(|mock| matches!(mock.responder, Responder::Map(_)))
        {
            pending.push(msg.clone());
        } else {
            pending.clear();
        }
        state.push_message(msg);
        selected = select_mock(&mut candidates, |mock| mock.check_message(&mut state));
    };
    drop(candidates);
    let (input, stream) = active.responder.start(pending, tx, rx);
    let sender_task = tokio::task::spawn(async move {
        stream
            .map(|x| Ok(unconvert_message(x)))
            .forward(sender)
            .await
    });

    let mut no_mismatch = true;
    while let Some(Ok(msg)) = receiver.next().await {
        state.evict();
        let msg = convert_message(msg);
        input.send(msg.clone()).await;
        state.push_message(msg);
        let (status, message_mask) = active.check_message(&mut state);
        mask |= message_mask;
        if status == MatchStatus::Mismatch {
            no_mismatch = false;
        }
    }

    if mask == active.expected_mask() && no_mismatch {
        active.register_hit();
    }
    sender_task.abort();
}

impl MockServerBuilder {
    /// Explicitly set the listener for the [`MockServer`] for when you don't want the IP randomly
    /// assigned.
    pub fn listener(mut self, listener: TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    /// Builds the [`MockServer`] with the given configuration.
    pub async fn build(self) -> MockServer {
        match self.listener {
            Some(l) => MockServer::start_with_listener(l),
            None => MockServer::start().await,
        }
    }
}

impl MockServer {
    /// You can use `MockServer::builder` if you need to apply configuration outside of the
    /// default. If this is not within your usecase just use [`MockServer::start`].
    pub fn builder() -> MockServerBuilder {
        Default::default()
    }

    /// Start a new instance of a MockServer listening on a random port.
    ///
    /// Each instance of MockServer is fully isolated: start takes care of
    /// finding a random port available on your local machine which is assigned
    /// to the new MockServer.
    ///
    /// You should use one instance of MockServer for each REST API that your
    /// application interacts with and needs mocking for testing purposes.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        Self::start_with_listener(listener)
    }

    fn start_with_listener(listener: TcpListener) -> Self {
        let mocks: MockList = Default::default();

        let (tx, active_requests) = watch::channel(0);

        let router = Router::new()
            .route("/{*path}", any(ws_handler))
            .route("/", any(ws_handler_pathless))
            .layer(Extension(mocks.clone()))
            .layer(Extension(tx));

        let addr = format!("ws://{}", listener.local_addr().unwrap());

        debug!("axum listening on: {}", addr);

        let (tx, rx) = oneshot::channel();
        let listening_server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = rx.await;
        });

        tokio::task::spawn(listening_server.into_future().in_current_span());

        Self {
            addr,
            shutdown: Some(tx),
            mocks,
            active_requests: Mutex::new(active_requests),
        }
    }

    /// Register a mock on an instance of the mock server.
    pub async fn register(&self, mock: Mock) {
        self.mocks.write().await.push(mock);
    }

    /// Return the base uri of this running instance of MockServer, e.g.
    /// ws://127.0.0.1:4372.
    ///
    /// Use this method to compose uris when interacting with this instance of
    /// MockServer via a websocket client.
    pub fn uri(&self) -> String {
        self.addr.clone()
    }

    /// Asserts on [`MockServer::mocks_pass`]
    pub async fn verify(&self) {
        assert!(self.mocks_pass().await);
    }

    /// Returns true if all mocks pass. This method will wait for all on-going websocket
    /// connections to close before responding as match status is updated at the end of a request.
    /// If a connection is open then this method can deadlock.
    pub async fn mocks_pass(&self) -> bool {
        let mut active_requests = self.active_requests.lock().await;
        // If there's no more senders then in
        if let Err(_) = active_requests
            .wait_for(|x| {
                debug!("Current active requests: {}", x);
                *x == 0
            })
            .await
        {
            unreachable!("There should always be a sender while the server is running");
        }
        let mut res = true;
        for (index, mock) in self.mocks.read().await.iter().enumerate() {
            let mock_res = mock.verify();
            match &mock.name {
                None => debug!("Checking mock[{}]", index),
                Some(name) => debug!("Checking mock: {}", name),
            }
            debug!(
                "Expected {:?} Actual {:?}: {}",
                mock.expected_calls, mock.calls, mock_res
            );
            res &= mock_res;
        }
        res
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let tx = self.shutdown.take().unwrap();
        let _ = tx.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A close frame must preserve the reason and status code.
    #[test]
    fn raw_close_frame() {
        let close = CloseFrame {
            code: CloseCode::Normal,
            reason: "done".into(),
        };
        let response = unconvert_message(Message::Frame(Frame::close(Some(close.clone()))));
        assert_eq!(convert_message(response), Message::Close(Some(close)));
    }

    /// Sending only a fragment as a whole message would corrupt the response.
    #[test]
    fn incomplete_frame_closes_connection() {
        let frame = Frame::message(vec![1], OpCode::Data(Data::Binary), false);
        let response = unconvert_message(Message::Frame(frame));
        assert!(matches!(response, AxumMessage::Close(Some(_))));
    }

    #[tokio::test]
    async fn supply_own_listener() {
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = MockServer::builder().listener(listener).build().await;
        assert!(server.uri().contains(&addr.to_string()));
    }
}
