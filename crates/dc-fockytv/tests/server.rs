//! The two announcements against a server in this process: one TCP listener that answers each path as FockyTV's
//! live-api would, and writes down what it was asked.

use std::sync::Arc;
use std::time::Duration;

use dc_fockytv::{Announcement, Error, Quality, announce, set_quality};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// One request as the server read it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    method: String,
    target: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: Value,
}

/// What the server answers the next request with.
#[derive(Clone, Copy, Debug)]
struct Answer {
    status: u16,
    reason: &'static str,
    body: &'static str,
}

impl Default for Answer {
    fn default() -> Self {
        Self {
            status: 204,
            reason: "No Content",
            body: "",
        }
    }
}

#[derive(Default)]
struct Server {
    requests: Vec<Request>,
    answer: Answer,
}

/// A server that answers every request with what it was last told.
async fn serve(listener: TcpListener, server: Arc<Mutex<Server>>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let request = read_request(&mut stream).await;
        let mut server = server.lock().await;
        let Some(request) = request else { continue };
        let answer = server.answer;
        server.requests.push(request);
        let body = answer.body;
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            answer.status,
            answer.reason,
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
    }
}

/// One request: the head, then as many bytes of body as it announces.
async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Request> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let lines: Vec<&str> = head.lines().collect();
    let header = |name: &str| {
        lines.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let length: usize = header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while bytes.len() < head_end + length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let mut first = lines.first()?.split_whitespace();
    Some(Request {
        method: first.next()?.to_owned(),
        target: first.next()?.to_owned(),
        authorization: header("authorization"),
        content_type: header("content-type"),
        body: serde_json::from_slice(&bytes[head_end..]).unwrap_or(Value::Null),
    })
}

/// A server on `127.0.0.1` whose session is `/api/livekit/whip/abc`. It answers until the test's runtime ends.
struct Live {
    url: String,
    server: Arc<Mutex<Server>>,
}

impl Live {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/api/livekit/whip/abc",
            listener.local_addr().unwrap()
        );
        let server = Arc::new(Mutex::new(Server::default()));
        tokio::spawn(serve(listener, server.clone()));
        Self { url, server }
    }

    async fn answer(&self, answer: Answer) {
        self.server.lock().await.answer = answer;
    }

    async fn taken(&self) -> Vec<Request> {
        self.server.lock().await.requests.clone()
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn announcement() -> Announcement {
    Announcement {
        channel: 123_456_789_012_345_678,
        title: "Live de alice".to_owned(),
        detail: "🎮 A game".to_owned(),
        thumbnail: Some(vec![0xFF, 0xD8, 0xFF, 0xE0]),
    }
}

#[tokio::test]
async fn an_announcement_is_posted_to_its_session_with_the_key() {
    let live = Live::start().await;
    announce(&client(), &live.url, "alice", &announcement())
        .await
        .unwrap();

    let requests = live.taken().await;
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/api/livekit/whip/abc/announce")
    );
    assert_eq!(request.authorization.as_deref(), Some("Bearer alice"));
    assert_eq!(request.content_type.as_deref(), Some("application/json"));
    assert_eq!(
        request.body,
        serde_json::json!({
            "channel": "123456789012345678",
            "title": "Live de alice",
            "detail": "🎮 A game",
            "thumbnail": "/9j/4A==",
        })
    );
}

#[tokio::test]
async fn the_announcement_is_taken_by_its_statuses() {
    let live = Live::start().await;
    let (client, url, announcement) = (client(), live.url.clone(), announcement());

    live.answer(Answer::default()).await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Ok(())
    );
    live.answer(Answer {
        status: 200,
        reason: "OK",
        body: "",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Ok(())
    );
    // The bot is off on the server: still a 204, and nothing to do about it.
    live.answer(Answer {
        status: 204,
        reason: "No Content",
        body: "",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Ok(())
    );

    live.answer(Answer {
        status: 400,
        reason: "Bad Request",
        body: "Aviso inválido",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Err(Error::Invalid)
    );
    live.answer(Answer {
        status: 403,
        reason: "Forbidden",
        body: "Canal não permitido",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Err(Error::Forbidden)
    );
    live.answer(Answer {
        status: 502,
        reason: "Bad Gateway",
        body: "Discord indisponível",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Err(Error::Unavailable)
    );
    live.answer(Answer {
        status: 404,
        reason: "Not Found",
        body: "session not found",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Err(Error::Gone)
    );
    // Anything else keeps the status and the reason.
    live.answer(Answer {
        status: 409,
        reason: "Conflict",
        body: "Já existe uma transmissão nesta sala",
    })
    .await;
    assert_eq!(
        announce(&client, &url, "alice", &announcement).await,
        Err(Error::Status(
            409,
            "Já existe uma transmissão nesta sala".to_owned()
        ))
    );
    assert_eq!(live.taken().await.len(), 8);
}

#[tokio::test]
async fn a_quality_is_posted_to_its_session_with_the_key() {
    let live = Live::start().await;
    let quality = Quality {
        resolution: 1080,
        fps: 60,
        style: "rainbow",
    };
    set_quality(&client(), &live.url, "alice", quality)
        .await
        .unwrap();

    let requests = live.taken().await;
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/api/livekit/whip/abc/quality")
    );
    assert_eq!(request.authorization.as_deref(), Some("Bearer alice"));
    assert_eq!(request.content_type.as_deref(), Some("application/json"));
    assert_eq!(
        request.body,
        serde_json::json!({ "resolution": 1080, "fps": 60, "style": "rainbow" })
    );

    live.answer(Answer {
        status: 400,
        reason: "Bad Request",
        body: "Qualidade inválida",
    })
    .await;
    assert_eq!(
        set_quality(
            &client(),
            &live.url,
            "alice",
            Quality {
                resolution: 5000,
                fps: 60,
                style: ""
            }
        )
        .await,
        Err(Error::Invalid)
    );
}

#[tokio::test]
async fn a_server_that_cannot_be_reached_is_a_failed_request() {
    // A port nothing listens on: one that has just stopped listening.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let url = format!("http://127.0.0.1:{port}/api/livekit/whip/abc");
    assert!(matches!(
        announce(&client(), &url, "alice", &announcement()).await,
        Err(Error::Send(_))
    ));
}

#[tokio::test]
async fn a_server_that_never_answers_is_a_failed_request_in_time() {
    // A listener that accepts and says nothing.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/api/livekit/whip/abc",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move {
        // Each connection is held open, and nothing is ever said on it.
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(stream);
            });
        }
    });

    let waited = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(25),
        announce(&client(), &url, "alice", &announcement()),
    )
    .await;
    assert!(matches!(outcome, Ok(Err(Error::Send(_)))), "{outcome:?}");
    assert!(
        waited.elapsed() >= dc_fockytv::HTTP_TIMEOUT,
        "the call had its full time"
    );
}
