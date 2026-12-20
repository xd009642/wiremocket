use bytes::Bytes;
use futures::{stream, SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::connect_async;
use tracing_test::traced_test;
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::frame::Frame;
use tungstenite::Message;
use wiremocket::prelude::*;

/// An unmatched connection can finish without panicking in the server task.
#[tokio::test]
#[traced_test]
async fn can_connect() {
    let server = MockServer::start().await;

    println!("connecting to: {}", server.uri());

    let (stream, _response) = connect_async(server.uri())
        .await
        .expect("connect without mocks");
    drop(stream);

    server.verify().await;
    assert!(!logs_contain("Task panicked"));
}

#[tokio::test]
#[traced_test]
async fn no_matches() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(ValidJsonMatcher).expect(0))
        .await;

    let other_mock = Mock::given(path("/api")).named("path").expect(0);

    server.register(other_mock).await;

    let (stream, _response) = connect_async(server.uri()).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
    assert!(logs_contain("mock[0]"));
    assert!(logs_contain("mock: path"));
}

#[tokio::test]
#[traced_test]
async fn only_json_matcher() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(ValidJsonMatcher).expect(1..))
        .await;

    let (mut stream, _response) = connect_async(server.uri()).await.unwrap();

    let val = json!({"hello": "world"});

    stream.send(Message::text(val.to_string())).await.unwrap();

    let b = Bytes::from(serde_json::to_vec(&val).unwrap());

    stream.send(Message::binary(b)).await.unwrap();
    // Make sure ping doesn't change anything
    stream.send(Message::Ping(vec![].into())).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
#[should_panic]
async fn deny_invalid_json() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(ValidJsonMatcher).expect(1))
        .await;

    let (mut stream, _response) = match connect_async(server.uri()).await {
        Ok(s) => s,
        Err(_) => return, // So we don't accidentally pass
    };

    if stream.send(Message::text("I'm not json")).await.is_err() {
        return;
    }
    // Make sure ping doesn't change anything
    let val = json!({"hello": "world"}).to_string().as_bytes().to_vec();
    if stream.send(Message::Ping(val.into())).await.is_err() {
        return;
    }

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn match_path() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(path("api/stream")).expect(1..))
        .await;

    let (mut stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

/// The leading slash is optional for both root and nested paths.
#[tokio::test]
async fn match_path_with_leading_slash() {
    for url_path in ["/", "/api/stream"] {
        let server = MockServer::start().await;
        server
            .register(
                Mock::given(path(url_path))
                    .add_matcher(path(&url_path[1..]))
                    .expect(1),
            )
            .await;
        let (stream, _) = connect_async(format!("{}{url_path}", server.uri()))
            .await
            .expect("connect to requested path");
        drop(stream);
        server.verify().await;
    }
}

#[tokio::test]
#[traced_test]
async fn header_exists() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(HeaderExistsMatcher::new("api-key")).expect(1..))
        .await;

    let mut request = server.uri().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("api-key", "42".parse().unwrap());

    let (mut stream, _response) = connect_async(request).await.unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
#[should_panic]
async fn header_doesnt_exist() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(HeaderExistsMatcher::new("api-key")).expect(1..))
        .await;

    let (mut stream, _response) = match connect_async(server.uri()).await {
        Ok(s) => s,
        Err(_) => return,
    };

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    if stream.send(Message::text(val.to_string())).await.is_err() {
        return;
    }

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn header_exactly_matches() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(HeaderExactMatcher::new("api-key", vec!["42", "45"])).expect(1..))
        .await;

    let mut request = server.uri().into_client_request().unwrap();
    request
        .headers_mut()
        .append("api-key", "42".parse().unwrap());
    request
        .headers_mut()
        .append("api-key", "45".parse().unwrap());

    let (stream, _response) = connect_async(request).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
#[should_panic]
async fn header_doesnt_match() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(HeaderExactMatcher::new("api-key", vec!["42", "45"])).expect(1..))
        .await;

    let mut request = server.uri().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("api-key", "42".parse().unwrap());

    let (stream, _response) = match connect_async(request).await {
        Ok(s) => s,
        Err(_) => return,
    };

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn query_param_matchers() {
    let server = MockServer::start().await;

    let mock = Mock::given(QueryParamExactMatcher::new("hello", "world"))
        .add_matcher(QueryParamContainsMatcher::new("foo", "ar"))
        .add_matcher(QueryParamIsMissingMatcher::new("not_here"));

    server.register(mock.expect(1..)).await;

    let uri = format!("{}/what?hello=world&foo=bar&not_here=1", server.uri());
    let (stream, _response) = connect_async(uri).await.unwrap();
    std::mem::drop(stream);
    assert!(!server.mocks_pass().await);

    let uri = format!("{}/what?foo=bar", server.uri());
    let (stream, _response) = connect_async(uri).await.unwrap();
    std::mem::drop(stream);
    assert!(!server.mocks_pass().await);

    let uri = format!("{}/what?foo=br&hello=world", server.uri());
    let (stream, _response) = connect_async(uri).await.unwrap();
    std::mem::drop(stream);
    assert!(!server.mocks_pass().await);

    let uri = format!("{}/what?hello=world&foo=bar", server.uri());

    let (stream, _response) = connect_async(uri).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;

    // I shouldn't need the path param
    let uri = format!("{}/what?hello=world&foo=bar", server.uri());

    let (stream, _response) = connect_async(uri).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn combine_request_and_content_matchers() {
    let server = MockServer::start().await;

    server
        .register(
            Mock::given(path("api/stream"))
                .add_matcher(ValidJsonMatcher)
                .expect(1..),
        )
        .await;

    let (mut stream, _response) = connect_async(format!("{}/api", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();
    std::mem::drop(stream);

    assert!(!server.mocks_pass().await);

    let (mut stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

#[tokio::test]
#[traced_test]
async fn echo_response_test() {
    let server = MockServer::start().await;

    let responder = echo_response();

    server
        .register(
            Mock::given(path("api/stream"))
                .add_matcher(ValidJsonMatcher)
                .set_responder(responder)
                .expect(1..),
        )
        .await;

    let (mut stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    let sent_message = Message::text(val.to_string());
    stream.send(sent_message.clone()).await.unwrap();

    let echoed = stream.next().await.unwrap().unwrap();

    assert_eq!(sent_message, echoed);

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

/// A client can send a burst before reading and still receive every echo in order.
#[tokio::test]
async fn echo_burst() {
    let by_path = Mock::given(path("echo")).set_responder(echo_response());
    let by_message = Mock::given(|msg: &Message| {
        matches!(msg, Message::Text(text) if text.as_str() == "512").then_some(true)
    })
    .response_map(|msg| msg);
    for responder in [by_path, by_message] {
        let server = MockServer::start().await;
        server
            .register(Mock::given(CloseFrameReceivedMatcher).expect(0))
            .await;
        server.register(responder.expect(1)).await;
        let (mut stream, _) = connect_async(format!("{}/echo", server.uri()))
            .await
            .expect("connect to echo responder");
        let messages = (0..1024).map(|i| Message::text(i.to_string()));
        for message in messages.clone() {
            stream.send(message).await.expect("send burst");
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for expected in messages {
                let echo = stream
                    .next()
                    .await
                    .expect("stream ended")
                    .expect("read echo");
                assert_eq!(echo, expected);
            }
        })
        .await
        .expect("missing echoes");
        drop(stream);
        server.verify().await;
    }
}

#[tokio::test]
#[traced_test]
async fn map_response_test() {
    let server = MockServer::start().await;

    server
        .register(
            Mock::given(path("scream"))
                .response_map(|msg| {
                    if msg.is_text() {
                        Message::text(msg.to_text().unwrap().to_uppercase())
                    } else {
                        msg
                    }
                })
                .expect(1..),
        )
        .await;

    let (mut stream, _response) = connect_async(format!("{}/scream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let sent_message = Message::text("hello");
    stream.send(sent_message.clone()).await.unwrap();

    let shouting = stream.next().await.unwrap().unwrap();

    assert_eq!(Message::text("HELLO"), shouting);

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

/// A raw ping from a response map reaches the client with its payload intact.
#[tokio::test]
async fn raw_frame_response() {
    let server = MockServer::start().await;
    server
        .register(
            Mock::given(path("frames"))
                .response_map(|_| Message::Frame(Frame::ping(vec![42])))
                .expect(1),
        )
        .await;
    let (mut stream, _) = connect_async(format!("{}/frames", server.uri()))
        .await
        .expect("connect to frame responder");
    stream
        .send(Message::text("ping"))
        .await
        .expect("request a frame");
    let reply = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("frame response timed out")
        .expect("stream ended")
        .expect("read frame");
    assert_eq!(reply, Message::Ping(vec![42].into()));
    drop(stream);
    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn stream_response_test() {
    let server = MockServer::start().await;

    server
        .register(
            Mock::given(path("count"))
                .response_stream(|| {
                    stream::iter(vec![1, 2, 3, 4, 5, 6]).map(|x| Message::text(x.to_string()))
                })
                .expect(1..),
        )
        .await;

    let (mut stream, _response) = connect_async(format!("{}/count", server.uri()))
        .await
        .unwrap();

    for i in 1..7 {
        let val = stream.next().await.unwrap().unwrap();
        assert_eq!(val, Message::text(i.to_string()));
    }

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

#[tokio::test]
#[traced_test]
async fn ensure_close_frame_sent() {
    let server = MockServer::start().await;

    server
        .register(
            Mock::given(path("api/stream"))
                .add_matcher(CloseFrameReceivedMatcher)
                .expect(1..),
        )
        .await;

    let (mut stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();

    std::mem::drop(stream);

    assert!(!server.mocks_pass().await);

    let (mut stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    // Send a message just to show it doesn't change anything.
    let val = json!({"hello": "world"});
    stream.send(Message::text(val.to_string())).await.unwrap();
    stream.send(Message::Close(None)).await.unwrap();

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

#[tokio::test]
#[traced_test]
async fn matcher_priority() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(path("api/stream")).with_priority(1).expect(1))
        .await;

    server
        .register(Mock::given(path("api/stream")).with_priority(2).expect(0))
        .await;

    let (stream, _response) = connect_async(format!("{}/api/stream", server.uri()))
        .await
        .unwrap();

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

#[tokio::test]
#[traced_test]
#[should_panic]
async fn matcher_priority_fails() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(path("api/stream")).with_priority(3).expect(1))
        .await;

    server
        .register(Mock::given(path("api/stream")).with_priority(2).expect(0))
        .await;

    let (stream, _response) = match connect_async(format!("{}/api/stream", server.uri())).await {
        Ok(s) => s,
        Err(_) => return,
    };

    std::mem::drop(stream);

    assert!(server.mocks_pass().await);
}

#[tokio::test]
#[traced_test]
async fn lambda_never_matches() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(|msg: &Message| Some(false)).expect(0))
        .await;

    server
        .register(Mock::given(|msg: &Message| None).expect(0))
        .await;

    let (mut stream, _response) = connect_async(server.uri()).await.unwrap();

    stream.send(Message::text("hello")).await.unwrap();
    stream.send(Message::Close(None)).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}

#[tokio::test]
#[traced_test]
async fn lambda_always_matches() {
    let server = MockServer::start().await;

    server
        .register(Mock::given(|msg: &Message| Some(true)).expect(1))
        .await;

    let (mut stream, _response) = connect_async(server.uri()).await.unwrap();

    stream.send(Message::text("hello")).await.unwrap();
    stream.send(Message::Close(None)).await.unwrap();

    std::mem::drop(stream);

    server.verify().await;
}
