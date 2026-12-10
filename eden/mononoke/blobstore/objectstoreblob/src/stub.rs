/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! A small HTTP/1.1 server for tests. It answers each request with what a
//! closure returns and records what it was asked. `StubBucket` is such a
//! closure that behaves like one bucket of a service reached with `s3://`.

use std::collections::BTreeMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub method: String,
    /// Path and query, as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    pub fn query(&self, name: &str) -> Option<String> {
        let (_, query) = self.target.split_once('?')?;
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| percent_decode(value))
    }
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A way for an answer to go wrong on its way to the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The connection is closed and nothing is sent.
    Closed,
    /// The same, with a TCP reset.
    Reset,
    /// The answer stops half way through its body, or through its head if
    /// it has no body, although its length was announced.
    Cut,
    /// The same for a body sent in chunks: the last chunk never comes.
    CutChunked,
    /// Half the body, with no length announced, and the connection is
    /// closed: an answer that looks whole to an HTTP client.
    CutUnannounced,
}

#[derive(Clone, Debug)]
pub(crate) struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Wait this long before answering.
    delay: Duration,
    /// Send the body in pieces of this size, pausing before each.
    drip: Option<(usize, Duration)>,
    fault: Option<Fault>,
}

impl Reply {
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            delay: Duration::ZERO,
            drip: None,
            fault: None,
        }
    }

    pub fn broken(mut self, fault: Fault) -> Self {
        self.fault = Some(fault);
        self
    }

    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn dripped(mut self, piece: usize, pause: Duration) -> Self {
        self.drip = Some((piece, pause));
        self
    }
}

pub(crate) struct Stub {
    port: u16,
    connections: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Stub {
    pub fn start(respond: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().expect("local address").port();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond = Arc::new(respond);
        {
            let (connections, requests) = (connections.clone(), requests.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let (respond, requests) = (respond.clone(), requests.clone());
                    std::thread::spawn(move || serve(stream, &*respond, &requests));
                }
            });
        }
        Self {
            port,
            connections,
            requests,
        }
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Connections accepted so far.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("lock poisoned").clone()
    }

    /// Requests with this method seen so far.
    pub fn count(&self, method: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.method == method)
            .count()
    }
}

fn serve(
    mut stream: TcpStream,
    respond: &(dyn Fn(&Request) -> Reply + Send + Sync),
    requests: &Mutex<Vec<Request>>,
) {
    let Ok(mut input) = stream.try_clone() else {
        return;
    };
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 65536];
    // Read until `pending` holds `wanted(pending)` bytes; false at end of input.
    let mut fill = |pending: &mut Vec<u8>, wanted: &dyn Fn(&[u8]) -> Option<usize>| loop {
        if wanted(pending).is_some_and(|wanted| pending.len() >= wanted) {
            return true;
        }
        match input.read(&mut chunk) {
            Ok(0) | Err(_) => return false,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
        }
    };
    let head_end = |data: &[u8]| {
        data.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|at| at + 4)
    };
    loop {
        if !fill(&mut pending, &head_end) {
            return;
        }
        let head_len = head_end(&pending).expect("head is complete");
        let head = String::from_utf8_lossy(&pending[..head_len]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let method = first.next().unwrap_or("").to_string();
        let target = first.next().unwrap_or("").to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
            .collect();
        let mut request = Request {
            method,
            target,
            headers,
            body: Vec::new(),
        };
        let body_len = request
            .header("content-length")
            .and_then(|length| length.parse::<usize>().ok())
            .unwrap_or(0);
        if !fill(&mut pending, &|_| Some(head_len + body_len)) {
            return;
        }
        request.body = pending[head_len..head_len + body_len].to_vec();
        pending.drain(..head_len + body_len);

        let reply = respond(&request);
        let is_head = request.method == "HEAD";
        requests.lock().expect("lock poisoned").push(request);

        let mut head = format!("HTTP/1.1 {} Stub\r\n", reply.status);
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        std::thread::sleep(reply.delay);
        if let Some(fault) = reply.fault {
            let body = if is_head { &[][..] } else { &reply.body[..] };
            return break_off(stream, fault, head, body);
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", reply.body.len()));
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        if !is_head {
            let (piece, pause) = reply.drip.unwrap_or((usize::MAX, Duration::ZERO));
            for part in reply.body.chunks(piece.max(1)) {
                std::thread::sleep(pause);
                if stream
                    .write_all(part)
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

/// Send what `fault` lets through of an answer, and close the connection.
fn break_off(mut stream: TcpStream, fault: Fault, mut head: String, body: &[u8]) {
    let half = &body[..body.len() / 2];
    let sent = match fault {
        Fault::Closed => Ok(()),
        Fault::Reset => {
            // Closing a socket that does not linger resets the connection.
            let socket = tokio::net::TcpSocket::from_std_stream(stream);
            let _ = socket.set_zero_linger();
            return;
        }
        Fault::Cut | Fault::CutChunked | Fault::CutUnannounced if body.is_empty() => {
            head.push_str("Content-Length: 0\r\n\r\n");
            stream.write_all(&head.as_bytes()[..head.len() / 2])
        }
        Fault::Cut => {
            head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
            stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(half))
        }
        Fault::CutChunked => {
            head.push_str("Transfer-Encoding: chunked\r\n\r\n");
            head.push_str(&format!("{:x}\r\n", half.len()));
            stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(half))
                .and_then(|()| stream.write_all(b"\r\n"))
        }
        Fault::CutUnannounced => {
            head.push_str("Connection: close\r\n\r\n");
            stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(half))
        }
    };
    let _ = sent.and_then(|()| stream.flush());
}

/// One bucket of a service reached with `s3://`, held in memory.
#[derive(Clone)]
pub(crate) struct StubBucket {
    name: &'static str,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// False for a bucket that does not exist.
    pub exists: bool,
    /// False for a service that ignores `If-None-Match` on uploads.
    pub honours_create_if_absent: bool,
}

impl StubBucket {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            objects: Arc::new(Mutex::new(BTreeMap::new())),
            exists: true,
            honours_create_if_absent: true,
        }
    }

    /// Object keys, as the service knows them.
    pub fn keys(&self) -> Vec<String> {
        let objects = self.objects.lock().expect("lock poisoned");
        objects.keys().cloned().collect()
    }

    pub fn insert(&self, key: &str, value: &[u8]) {
        let mut objects = self.objects.lock().expect("lock poisoned");
        objects.insert(key.to_string(), value.to_vec());
    }

    /// The object stored under `key`, as the service knows it.
    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        let objects = self.objects.lock().expect("lock poisoned");
        objects.get(key).cloned()
    }

    pub fn serve(&self) -> Stub {
        let bucket = self.clone();
        Stub::start(move |request| bucket.respond(request))
    }

    fn error(status: u16, code: &str) -> Reply {
        Reply::status(status)
            .header("Content-Type", "application/xml")
            .body(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{code}</Message></Error>"
            ))
    }

    pub fn respond(&self, request: &Request) -> Reply {
        const MODIFIED: &str = "Thu, 01 Jan 2026 00:00:00 GMT";
        let root = format!("/{}", self.name);
        let path = request.path();
        let key = path
            .strip_prefix(&root)
            .map(|rest| percent_decode(rest.trim_start_matches('/')));
        let Some(key) = key else {
            return Self::error(400, "InvalidRequest");
        };
        let mut objects = self.objects.lock().expect("lock poisoned");
        let found = |body: &Vec<u8>| {
            Reply::status(200)
                .header("Last-Modified", MODIFIED)
                .header("ETag", "\"stub\"")
                .body(body.clone())
        };
        match request.method.as_str() {
            "GET" if key.is_empty() => {
                if !self.exists {
                    return Self::error(404, "NoSuchBucket");
                }
                let prefix = request.query("prefix").unwrap_or_default();
                let contents: String = objects
                    .iter()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, value)| {
                        format!(
                            "<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-01-01T00:00:00.000Z</LastModified><ETag>\"stub\"</ETag></Contents>",
                            value.len()
                        )
                    })
                    .collect();
                Reply::status(200)
                    .header("Content-Type", "application/xml")
                    .body(format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>{}</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>",
                        self.name
                    ))
            }
            "GET" | "HEAD" => match objects.get(&key) {
                Some(body) => found(body),
                None if !self.exists && request.method == "GET" => Self::error(404, "NoSuchBucket"),
                None => Self::error(404, "NoSuchKey"),
            },
            "PUT" => {
                if !self.exists {
                    return Self::error(404, "NoSuchBucket");
                }
                let create_only = request.header("if-none-match") == Some("*");
                if create_only && self.honours_create_if_absent && objects.contains_key(&key) {
                    return Self::error(412, "PreconditionFailed");
                }
                objects.insert(key, request.body.clone());
                Reply::status(200).header("ETag", "\"stub\"")
            }
            "DELETE" => {
                objects.remove(&key);
                Reply::status(204)
            }
            _ => Self::error(405, "MethodNotAllowed"),
        }
    }
}
