use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

use tiny_http::{Header, Request, Response, Server, StatusCode};

use super::StreamChunk;

pub struct MockHttpResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl MockHttpResponse {
    pub fn sse(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/event-stream".into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl CapturedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json_body(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("captured body should be valid json")
    }
}

/// Serve a fixed sequence of HTTP responses and return `(base_url, captured_requests)`.
pub fn spawn_sequence_server(
    responses: Vec<MockHttpResponse>,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
) {
    let server = Server::http("127.0.0.1:0").expect("start mock sequence server");
    let base_url = match server.server_addr() {
        tiny_http::ListenAddr::IP(addr) => format!("http://{addr}"),
        other => panic!("unsupported listen addr: {other:?}"),
    };
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_bg = std::sync::Arc::clone(&captured);

    thread::spawn(move || {
        for mock in responses {
            let Ok(mut request) = server.recv() else {
                break;
            };
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let headers: Vec<(String, String)> = request
                .headers()
                .iter()
                .map(|h| (h.field.as_str().to_string(), h.value.as_str().to_string()))
                .collect();
            let record = CapturedRequest {
                method: request.method().as_str().to_string(),
                url: request.url().to_string(),
                headers,
                body,
            };
            captured_bg.lock().expect("lock captured").push(record);

            let mut resp = Response::from_string(mock.body)
                .with_status_code(StatusCode(mock.status))
                .with_header(
                    Header::from_bytes("Content-Type", mock.content_type.as_bytes())
                        .expect("content-type header"),
                );
            for (k, v) in mock.headers {
                resp = resp.with_header(
                    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("mock header"),
                );
            }
            let _ = request.respond(resp);
        }
    });

    (base_url, captured)
}

pub fn spawn_sse_server<F>(body: String, status: u16, assert_request: F) -> String
where
    F: FnOnce(&Request) + Send + 'static,
{
    let server = Server::http("127.0.0.1:0").expect("start mock server");
    let base_url = match server.server_addr() {
        tiny_http::ListenAddr::IP(addr) => format!("http://{addr}"),
        other => panic!("unsupported listen addr: {other:?}"),
    };

    thread::spawn(move || {
        let request = server.recv().expect("receive request");
        assert_request(&request);
        let response = Response::from_string(body)
            .with_status_code(StatusCode(status))
            .with_header(
                Header::from_bytes("Content-Type", "text/event-stream")
                    .expect("content type header"),
            );
        request.respond(response).expect("send response");
    });

    base_url
}

/// Client for talking to a mock server. Ignores proxy settings, which could reroute 127.0.0.1
/// traffic and cost seconds of system proxy lookups on macOS.
pub fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build test client")
}

/// Write `response` verbatim (a complete raw HTTP response) to the first connection, then close it.
/// Unlike `spawn_sse_server` this controls headers and can send a response that ends early.
pub fn spawn_raw_http_server(response: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("start mock server");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("mock server addr")
    );

    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");

        // Read the whole request first; closing with unread bytes would reset the connection.
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).expect("read request head");
            if read == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().expect("request content length");
            }
        }
        let mut request_body = vec![0u8; content_length];
        reader
            .read_exact(&mut request_body)
            .expect("read request body");

        stream
            .write_all(response.as_bytes())
            .expect("write response");
        stream.flush().expect("flush response");
    });

    base_url
}

/// Serve a 200 event stream that promises more bytes than it sends, then close the connection.
/// A client reads `partial_body` and then hits a body read error, like a dropped connection.
pub fn spawn_truncated_sse_server(partial_body: String) -> String {
    spawn_raw_http_server(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{partial_body}",
        partial_body.len() + 4096
    ))
}

pub async fn collect_chunks(mut rx: tokio::sync::mpsc::Receiver<StreamChunk>) -> Vec<StreamChunk> {
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        let done = matches!(chunk, StreamChunk::Done);
        chunks.push(chunk);
        if done {
            break;
        }
    }
    chunks
}

/// Variant names in order, for asserting the shape of a stream without matching payloads.
pub fn chunk_kinds(chunks: &[StreamChunk]) -> Vec<&'static str> {
    chunks
        .iter()
        .map(|chunk| match chunk {
            StreamChunk::TextDelta(_) => "text",
            StreamChunk::ReasoningDelta(_) => "reasoning",
            StreamChunk::ToolUse(_) => "tool_use",
            StreamChunk::InvalidToolUse { .. } => "invalid_tool_use",
            StreamChunk::Usage { .. } => "usage",
            StreamChunk::UsageMeta { .. } => "usage_meta",
            StreamChunk::Finish { .. } => "finish",
            StreamChunk::Failed(_) => "failed",
            StreamChunk::Done => "done",
        })
        .collect()
}
