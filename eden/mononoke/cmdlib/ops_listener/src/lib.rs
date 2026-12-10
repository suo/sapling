/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! A plain HTTP listener for operators: metrics, liveness and readiness.
//!
//! It serves `GET /metrics`, `GET /healthz` and `GET /readyz` and nothing
//! else, on its own thread, so that it keeps answering while the server's
//! runtime is busy.
//!
//! The listener has no authentication, so it is built to keep answering
//! health probes whatever else connects to it:
//!
//! * A connection that has not sent a complete request holds nothing but its
//!   socket. It is closed after [`REQUEST_HEAD_TIMEOUT`], or earlier when
//!   [`MAX_CONNECTIONS`] are open and a new one arrives: the oldest such
//!   connection makes room.
//! * The health paths are answered on the listener's thread without waiting
//!   for anything.
//! * Metrics are rendered on other threads, at most [`MAX_SCRAPES`] at a
//!   time; a scrape beyond that is answered `503` at once.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::net::TcpListener as StdTcpListener;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use bytes::Bytes;
use http::Method;
use http::Request;
use http::Response;
use http::StatusCode;
use http::header;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::rt::TokioTimer;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tracing::warn;

/// Connections open at once.
pub const MAX_CONNECTIONS: usize = 256;
/// Scrapes of `/metrics` in progress at once, from rendering until the
/// response is written.
pub const MAX_SCRAPES: usize = 4;
/// How long a client has to send its request line and headers.
pub const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a connection may take in all.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// What `/readyz` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Not serving yet: 503.
    Starting,
    /// Serving: 200.
    Ready,
    /// Shutting down, to be taken out of rotation: 503.
    Stopping,
}

/// What the listener serves.
pub struct Endpoints {
    /// Body of `/metrics`. Called on a thread of its own.
    pub metrics: Box<dyn Fn() -> String + Send + Sync>,
    /// `Content-Type` of `/metrics`.
    pub metrics_content_type: &'static str,
    /// State behind `/readyz`. Called on the listener's thread: it must not
    /// block.
    pub readiness: Box<dyn Fn() -> Readiness + Send + Sync>,
}

/// Resolve a `--metrics-host-port` value: `HOST:PORT`, or a bare `PORT`,
/// which listens on the IPv4 loopback address only.
pub fn resolve_listen_address(spec: &str) -> Result<Vec<SocketAddr>> {
    if let Ok(port) = spec.parse::<u16>() {
        return Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]);
    }
    let addrs: Vec<_> = spec
        .to_socket_addrs()
        .with_context(|| format!("Invalid listen address {spec:?}: expected HOST:PORT or PORT"))?
        .collect();
    if addrs.is_empty() {
        bail!("Listen address {spec:?} resolves to no address");
    }
    Ok(addrs)
}

/// Bind `listen` and serve `endpoints` from a new thread for the rest of the
/// process's life. Returns the bound address.
pub fn spawn(listen: &str, endpoints: Endpoints) -> Result<SocketAddr> {
    let addrs = resolve_listen_address(listen)?;
    let listener = StdTcpListener::bind(addrs.as_slice())
        .with_context(|| format!("Failed to bind the operations listener to {listen}"))?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .max_blocking_threads(MAX_SCRAPES)
        .thread_name("ops_listener_scrape")
        .build()
        .context("Failed to create the operations listener's runtime")?;
    thread::Builder::new()
        .name("ops_listener".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                match TcpListener::from_std(listener) {
                    Ok(listener) => serve(listener, Arc::new(endpoints)).await,
                    Err(e) => warn!("Operations listener failed to start: {:#}", e),
                }
            })
        })
        .context("Failed to spawn the operations listener's thread")?;
    Ok(addr)
}

/// The open connections. One that has not sent its request yet is `waiting`
/// and can be closed to make room; one whose request is being answered is
/// `serving`.
#[derive(Default)]
struct Connections {
    next_id: u64,
    /// By id, so oldest first.
    waiting: BTreeMap<u64, AbortHandle>,
    serving: usize,
}

/// One connection's entry in [`Connections`], removed when its task ends.
struct Slot {
    connections: Arc<Mutex<Connections>>,
    id: u64,
    serving: bool,
}

impl Slot {
    /// The request arrived: the connection can no longer be closed for room.
    fn start_serving(&mut self) {
        let mut connections = self.connections.lock().expect("poisoned lock");
        if connections.waiting.remove(&self.id).is_some() {
            connections.serving += 1;
            self.serving = true;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut connections = self.connections.lock().expect("poisoned lock");
        connections.waiting.remove(&self.id);
        if self.serving {
            connections.serving -= 1;
        }
    }
}

async fn serve(listener: TcpListener, endpoints: Arc<Endpoints>) {
    let connections = Arc::new(Mutex::new(Connections::default()));
    let scrapes = Arc::new(Semaphore::new(MAX_SCRAPES));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Typically out of file descriptors: retry once some are free.
                warn!("Operations listener failed to accept a connection: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // Held until the new task is in `waiting`, so that the task cannot
        // look for its entry before it is there.
        let mut open = connections.lock().expect("poisoned lock");
        if open.waiting.len() + open.serving >= MAX_CONNECTIONS {
            match open.waiting.pop_first() {
                Some((_, oldest)) => oldest.abort(),
                // Every connection is being answered: refuse this one.
                None => continue,
            }
        }
        let id = open.next_id;
        open.next_id += 1;
        let slot = Slot {
            connections: connections.clone(),
            id,
            serving: false,
        };
        let task = tokio::spawn(connection(stream, slot, endpoints.clone(), scrapes.clone()));
        open.waiting.insert(id, task.abort_handle());
    }
}

async fn connection(
    stream: TcpStream,
    slot: Slot,
    endpoints: Arc<Endpoints>,
    scrapes: Arc<Semaphore>,
) {
    let slot = Arc::new(Mutex::new(slot));
    // Held from the start of a scrape until this connection is done, so
    // that a client that does not read its response still counts as one.
    let scrape: Arc<Mutex<Option<OwnedSemaphorePermit>>> = Arc::new(Mutex::new(None));
    let service = service_fn({
        let slot = slot.clone();
        let scrape = scrape.clone();
        move |request: Request<hyper::body::Incoming>| {
            slot.lock().expect("poisoned lock").start_serving();
            let endpoints = endpoints.clone();
            let scrapes = scrapes.clone();
            let scrape = scrape.clone();
            async move {
                let response = match route(&request) {
                    Route::Metrics => match scrapes.try_acquire_owned() {
                        Ok(permit) => {
                            *scrape.lock().expect("poisoned lock") = Some(permit);
                            render_metrics(endpoints).await
                        }
                        Err(_) => busy(),
                    },
                    Route::Fixed(respond) => respond(&endpoints),
                };
                Ok::<_, Infallible>(response)
            }
        }
    });
    // One request per connection, so idle clients hold nothing.
    let serving = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_HEAD_TIMEOUT)
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service);
    let _ = tokio::time::timeout(CONNECTION_TIMEOUT, serving).await;
    drop(scrape);
    drop(slot);
}

const PLAIN: &str = "text/plain; charset=utf-8";

fn text(status: StatusCode, content_type: &'static str, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body)))
        .expect("static headers are valid")
}

fn not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    let mut response = text(
        StatusCode::METHOD_NOT_ALLOWED,
        PLAIN,
        "method not allowed\n".to_owned(),
    );
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(allow));
    response
}

fn busy() -> Response<Full<Bytes>> {
    let mut response = text(
        StatusCode::SERVICE_UNAVAILABLE,
        PLAIN,
        "too many scrapes in progress\n".to_owned(),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}

async fn render_metrics(endpoints: Arc<Endpoints>) -> Response<Full<Bytes>> {
    let content_type = endpoints.metrics_content_type;
    match tokio::task::spawn_blocking(move || (endpoints.metrics)()).await {
        Ok(body) => text(StatusCode::OK, content_type, body),
        Err(_) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            PLAIN,
            "failed to render metrics\n".to_owned(),
        ),
    }
}

enum Route {
    /// Rendered off the listener's thread.
    Metrics,
    /// Answered at once.
    Fixed(fn(&Endpoints) -> Response<Full<Bytes>>),
}

fn route<B>(request: &Request<B>) -> Route {
    let get = request.method() == Method::GET;
    let head = request.method() == Method::HEAD;
    match request.uri().path() {
        // No HEAD: its headers would need the whole body rendered.
        "/metrics" if get => Route::Metrics,
        "/metrics" => Route::Fixed(|_| not_allowed("GET")),
        "/healthz" if get || head => {
            Route::Fixed(|_| text(StatusCode::OK, PLAIN, "ok\n".to_owned()))
        }
        "/readyz" if get || head => Route::Fixed(|endpoints| match (endpoints.readiness)() {
            Readiness::Ready => text(StatusCode::OK, PLAIN, "ready\n".to_owned()),
            Readiness::Starting => text(
                StatusCode::SERVICE_UNAVAILABLE,
                PLAIN,
                "starting\n".to_owned(),
            ),
            Readiness::Stopping => text(
                StatusCode::SERVICE_UNAVAILABLE,
                PLAIN,
                "stopping\n".to_owned(),
            ),
        }),
        "/healthz" | "/readyz" => Route::Fixed(|_| not_allowed("GET, HEAD")),
        _ => Route::Fixed(|_| text(StatusCode::NOT_FOUND, PLAIN, "not found\n".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::Condvar;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use mononoke_macros::mononoke;

    use super::*;

    /// Well under [`REQUEST_HEAD_TIMEOUT`]: an answer this fast did not wait
    /// for another connection to time out.
    const PROMPT: Duration = Duration::from_millis(1000);

    struct Reply {
        status: u16,
        headers: String,
        body: String,
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        stream
    }

    fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = connect(addr);
        stream.write_all(request.as_bytes()).expect("write");
        let mut reply = String::new();
        stream.read_to_string(&mut reply).expect("read");
        reply
    }

    fn request(addr: SocketAddr, method: &str, path: &str) -> Reply {
        let reply = raw(
            addr,
            &format!("{method} {path} HTTP/1.1\r\nHost: test\r\n\r\n"),
        );
        let (head, body) = reply.split_once("\r\n\r\n").expect("header terminator");
        let (status_line, headers) = head.split_once("\r\n").unwrap_or((head, ""));
        let status = status_line
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("bad status line {status_line:?}"));
        Reply {
            status,
            headers: headers.to_ascii_lowercase(),
            body: body.to_owned(),
        }
    }

    /// Whether the server has closed `stream`, waiting up to `wait`.
    fn closed_by_server(stream: &mut TcpStream, wait: Duration) -> bool {
        stream.set_read_timeout(Some(wait)).expect("timeout");
        match stream.read(&mut [0u8; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }

    /// Lets a test hold scrapes inside the metrics callback.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.changed.wait(open).unwrap();
            }
        }

        fn set(&self, open: bool) {
            *self.open.lock().unwrap() = open;
            self.changed.notify_all();
        }
    }

    struct TestListener {
        addr: SocketAddr,
        readiness: Arc<Mutex<Readiness>>,
        scrapes: Arc<AtomicUsize>,
        gate: Arc<Gate>,
    }

    fn listener_with_body(body: Arc<String>) -> TestListener {
        let readiness = Arc::new(Mutex::new(Readiness::Starting));
        let scrapes = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Gate::default());
        gate.set(true);
        let addr = spawn(
            "127.0.0.1:0",
            Endpoints {
                metrics: Box::new({
                    let scrapes = scrapes.clone();
                    let gate = gate.clone();
                    move || {
                        let scrape = scrapes.fetch_add(1, Ordering::SeqCst) + 1;
                        gate.wait();
                        format!("# TYPE scrapes counter\nscrapes {scrape}\n{body}")
                    }
                }),
                metrics_content_type: "text/plain; version=0.0.4; charset=utf-8",
                readiness: Box::new({
                    let readiness = readiness.clone();
                    move || *readiness.lock().unwrap()
                }),
            },
        )
        .expect("listener starts");
        TestListener {
            addr,
            readiness,
            scrapes,
            gate,
        }
    }

    fn listener() -> TestListener {
        listener_with_body(Arc::new(String::new()))
    }

    fn assert_health_is_prompt(addr: SocketAddr) {
        for path in ["/healthz", "/readyz"] {
            let start = Instant::now();
            let reply = request(addr, "GET", path);
            let elapsed = start.elapsed();
            assert!(
                matches!(reply.status, 200 | 503),
                "{path}: {}",
                reply.status
            );
            assert!(elapsed < PROMPT, "{path} took {elapsed:?}");
        }
    }

    #[mononoke::test]
    fn metrics_are_served_as_prometheus_text() {
        let listener = listener();
        let reply = request(listener.addr, "GET", "/metrics");
        assert_eq!(reply.status, 200);
        assert!(
            reply
                .headers
                .contains("content-type: text/plain; version=0.0.4; charset=utf-8"),
            "{}",
            reply.headers
        );
        assert_eq!(reply.body, "# TYPE scrapes counter\nscrapes 1\n");
        // A query string does not change the route; each request renders afresh.
        let reply = request(listener.addr, "GET", "/metrics?name=x");
        assert_eq!(reply.body, "# TYPE scrapes counter\nscrapes 2\n");
    }

    #[mononoke::test]
    fn readiness_follows_the_service_and_liveness_does_not() {
        let listener = listener();
        let ready = request(listener.addr, "GET", "/readyz");
        assert_eq!((ready.status, ready.body.as_str()), (503, "starting\n"));
        assert_eq!(request(listener.addr, "GET", "/healthz").status, 200);

        *listener.readiness.lock().unwrap() = Readiness::Ready;
        let ready = request(listener.addr, "GET", "/readyz");
        assert_eq!((ready.status, ready.body.as_str()), (200, "ready\n"));

        *listener.readiness.lock().unwrap() = Readiness::Stopping;
        let ready = request(listener.addr, "GET", "/readyz");
        assert_eq!((ready.status, ready.body.as_str()), (503, "stopping\n"));
        let live = request(listener.addr, "GET", "/healthz");
        assert_eq!((live.status, live.body.as_str()), (200, "ok\n"));
    }

    #[mononoke::test]
    fn nothing_else_is_served() {
        let listener = listener();
        for path in [
            "/",
            "/metrics/",
            "/metrics/x",
            "/METRICS",
            "/health_check",
            "/debug/pprof",
            "/../metrics",
            "/healthz%2f",
            "//metrics",
        ] {
            assert_eq!(request(listener.addr, "GET", path).status, 404, "{path}");
            assert_eq!(request(listener.addr, "POST", path).status, 404, "{path}");
        }
        for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            for (path, allow) in [
                ("/metrics", "allow: get\r\n"),
                ("/healthz", "allow: get, head\r\n"),
                ("/readyz", "allow: get, head\r\n"),
            ] {
                let reply = request(listener.addr, method, path);
                assert_eq!(reply.status, 405, "{method} {path}");
                assert!(
                    format!("{}\r\n", reply.headers).contains(allow),
                    "{method} {path}: {}",
                    reply.headers
                );
            }
        }
        assert_eq!(request(listener.addr, "HEAD", "/metrics").status, 405);
        assert_eq!(
            listener.scrapes.load(Ordering::SeqCst),
            0,
            "refused requests render no metrics"
        );
        // Not HTTP at all.
        assert!(raw(listener.addr, "garbage\r\n\r\n").starts_with("HTTP/1.1 400"));
    }

    #[mononoke::test]
    fn head_has_headers_only() {
        let listener = listener();
        for (path, length) in [("/healthz", 3), ("/readyz", 9)] {
            let reply = request(listener.addr, "HEAD", path);
            assert_eq!(reply.body, "", "{path}");
            assert!(
                reply.headers.contains(&format!("content-length: {length}")),
                "{path}: {}",
                reply.headers
            );
        }
    }

    #[mononoke::test]
    fn connections_close_after_one_request() {
        let listener = listener();
        // Two pipelined requests: only the first is answered.
        let reply = raw(
            listener.addr,
            "GET /healthz HTTP/1.1\r\nHost: t\r\n\r\nGET /healthz HTTP/1.1\r\nHost: t\r\n\r\n",
        );
        assert_eq!(reply.matches("HTTP/1.1 200").count(), 1, "{reply}");
        assert!(
            reply.to_ascii_lowercase().contains("connection: close"),
            "{reply}"
        );
    }

    #[mononoke::test]
    fn silent_connections_do_not_delay_health_checks() {
        let listener = listener();
        // Twice as many silent connections as the listener keeps open.
        let mut silent: Vec<_> = (0..2 * MAX_CONNECTIONS)
            .map(|_| connect(listener.addr))
            .collect();
        assert_health_is_prompt(listener.addr);
        // The oldest made room for the newest rather than the other way round.
        assert!(closed_by_server(&mut silent[0], Duration::from_secs(5)));
        let newest = silent.last_mut().expect("connections");
        assert!(!closed_by_server(newest, Duration::from_millis(50)));
        // A scrape is not delayed either.
        assert_eq!(request(listener.addr, "GET", "/metrics").status, 200);
    }

    #[mononoke::test]
    fn half_sent_requests_do_not_delay_health_checks() {
        let listener = listener();
        let _stalled: Vec<_> = (0..2 * MAX_CONNECTIONS)
            .map(|_| {
                let mut stream = connect(listener.addr);
                stream
                    .write_all(b"GET /healthz HTTP/1.1\r\nHost: t")
                    .expect("write");
                stream
            })
            .collect();
        assert_health_is_prompt(listener.addr);
    }

    #[mononoke::test]
    fn a_connection_that_sends_nothing_is_closed() {
        let listener = listener();
        let mut silent = connect(listener.addr);
        let start = Instant::now();
        assert!(closed_by_server(
            &mut silent,
            REQUEST_HEAD_TIMEOUT + Duration::from_secs(10)
        ));
        assert!(start.elapsed() >= REQUEST_HEAD_TIMEOUT - Duration::from_millis(200));
    }

    #[mononoke::test]
    fn health_checks_do_not_wait_for_scrapes() {
        let listener = listener();
        listener.gate.set(false);
        // As many scrapes as may run at once, all held in the metrics callback.
        let held: Vec<_> = (0..MAX_SCRAPES)
            .map(|_| {
                let mut stream = connect(listener.addr);
                stream
                    .write_all(b"GET /metrics HTTP/1.1\r\nHost: t\r\n\r\n")
                    .expect("write");
                stream
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(20);
        while listener.scrapes.load(Ordering::SeqCst) < MAX_SCRAPES {
            assert!(Instant::now() < deadline, "scrapes did not start");
            thread::sleep(Duration::from_millis(10));
        }

        assert_health_is_prompt(listener.addr);
        // One scrape more is turned away at once instead of queueing.
        let start = Instant::now();
        let extra = request(listener.addr, "GET", "/metrics");
        assert_eq!(extra.status, 503);
        assert!(
            extra.headers.contains("retry-after: 1"),
            "{}",
            extra.headers
        );
        assert!(start.elapsed() < PROMPT);
        assert_eq!(listener.scrapes.load(Ordering::SeqCst), MAX_SCRAPES);

        listener.gate.set(true);
        for mut stream in held {
            let mut reply = String::new();
            stream.read_to_string(&mut reply).expect("read");
            assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        }
        assert_eq!(request(listener.addr, "GET", "/metrics").status, 200);
    }

    #[mononoke::test]
    fn scrapers_that_do_not_read_hold_only_their_own_slots() {
        // Larger than both socket buffers can grow, so that writing it
        // needs a reader.
        let listener = listener_with_body(Arc::new("x".repeat(64 << 20)));
        let stalled: Vec<_> = (0..MAX_SCRAPES)
            .map(|_| {
                let mut stream = connect(listener.addr);
                stream
                    .write_all(b"GET /metrics HTTP/1.1\r\nHost: t\r\n\r\n")
                    .expect("write");
                stream
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(20);
        while listener.scrapes.load(Ordering::SeqCst) < MAX_SCRAPES {
            assert!(Instant::now() < deadline, "scrapes did not start");
            thread::sleep(Duration::from_millis(10));
        }
        // Rendering is over; the responses cannot be written.
        thread::sleep(Duration::from_millis(200));

        assert_health_is_prompt(listener.addr);
        assert_eq!(request(listener.addr, "GET", "/metrics").status, 503);
        assert_eq!(
            listener.scrapes.load(Ordering::SeqCst),
            MAX_SCRAPES,
            "a refused scrape renders nothing"
        );

        // Once they go away, scraping works again.
        drop(stalled);
        let deadline = Instant::now() + Duration::from_secs(20);
        while request(listener.addr, "GET", "/metrics").status != 200 {
            assert!(Instant::now() < deadline, "scrape slots were not freed");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[mononoke::test]
    fn concurrent_scrapes_are_all_answered() {
        let listener = listener();
        let threads: Vec<_> = (0..MAX_SCRAPES)
            .map(|_| {
                let addr = listener.addr;
                thread::spawn(move || {
                    (0..50)
                        .filter(|_| request(addr, "GET", "/metrics").status == 200)
                        .count()
                })
            })
            .collect();
        let answered: usize = threads
            .into_iter()
            .map(|thread| thread.join().expect("client thread"))
            .sum();
        // No more clients than scrape slots; a slot is freed just after its
        // response, so a few may still be turned away.
        assert!(answered >= 50 * MAX_SCRAPES / 2, "{answered}");
        assert_eq!(listener.scrapes.load(Ordering::SeqCst), answered);
    }

    #[mononoke::test]
    fn listen_address_defaults_to_loopback() {
        assert_eq!(
            resolve_listen_address("9090").unwrap(),
            vec!["127.0.0.1:9090".parse().unwrap()]
        );
        assert_eq!(
            resolve_listen_address("0.0.0.0:9090").unwrap(),
            vec!["0.0.0.0:9090".parse().unwrap()]
        );
        assert_eq!(
            resolve_listen_address("[::1]:0").unwrap(),
            vec!["[::1]:0".parse().unwrap()]
        );
        assert!(
            resolve_listen_address("localhost:9090")
                .unwrap()
                .iter()
                .all(|addr| addr.ip().is_loopback())
        );
        for bad in ["", ":9090", "host", "1.2.3.4", "99999", "1.2.3.4:99999"] {
            assert!(resolve_listen_address(bad).is_err(), "{bad:?}");
        }
    }

    #[mononoke::test]
    fn bind_failure_is_reported() {
        let listener = listener();
        let endpoints = Endpoints {
            metrics: Box::new(String::new),
            metrics_content_type: "text/plain",
            readiness: Box::new(|| Readiness::Ready),
        };
        let error = spawn(&listener.addr.to_string(), endpoints).unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to bind the operations listener"),
            "{error:#}"
        );
    }
}
