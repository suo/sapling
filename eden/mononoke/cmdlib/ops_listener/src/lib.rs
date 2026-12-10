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

use std::convert::Infallible;
use std::net::SocketAddr;
use std::net::TcpListener as StdTcpListener;
use std::net::ToSocketAddrs;
use std::sync::Arc;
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
use tokio::sync::Semaphore;
use tracing::warn;

/// Connections served at once; more wait in the accept queue.
const MAX_CONNECTIONS: usize = 64;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);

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
    /// Body of `/metrics`.
    pub metrics: Box<dyn Fn() -> String + Send + Sync>,
    /// `Content-Type` of `/metrics`.
    pub metrics_content_type: &'static str,
    /// State behind `/readyz`.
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

async fn serve(listener: TcpListener, endpoints: Arc<Endpoints>) {
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = connections.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Typically out of file descriptors: retry once some are free.
                warn!("Operations listener failed to accept a connection: {}", e);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let endpoints = endpoints.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let response = respond(&endpoints, &request);
                async move { Ok::<_, Infallible>(response) }
            });
            // One request per connection, so idle clients hold nothing.
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service);
            let _ = tokio::time::timeout(CONNECTION_TIMEOUT, connection).await;
            drop(permit);
        });
    }
}

fn text(status: StatusCode, content_type: &'static str, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body)))
        .expect("static headers are valid")
}

fn respond<B>(endpoints: &Endpoints, request: &Request<B>) -> Response<Full<Bytes>> {
    const PLAIN: &str = "text/plain; charset=utf-8";
    let known = matches!(request.uri().path(), "/metrics" | "/healthz" | "/readyz");
    if !known {
        return text(StatusCode::NOT_FOUND, PLAIN, "not found\n".to_owned());
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        let mut response = text(
            StatusCode::METHOD_NOT_ALLOWED,
            PLAIN,
            "method not allowed\n".to_owned(),
        );
        response
            .headers_mut()
            .insert(header::ALLOW, header::HeaderValue::from_static("GET, HEAD"));
        return response;
    }
    match request.uri().path() {
        "/metrics" => text(
            StatusCode::OK,
            endpoints.metrics_content_type,
            (endpoints.metrics)(),
        ),
        "/healthz" => text(StatusCode::OK, PLAIN, "ok\n".to_owned()),
        _ => match (endpoints.readiness)() {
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
        },
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use mononoke_macros::mononoke;

    use super::*;

    struct Reply {
        status: u16,
        headers: String,
        body: String,
    }

    fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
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

    struct TestListener {
        addr: SocketAddr,
        readiness: Arc<Mutex<Readiness>>,
        scrapes: Arc<AtomicUsize>,
    }

    fn listener() -> TestListener {
        let readiness = Arc::new(Mutex::new(Readiness::Starting));
        let scrapes = Arc::new(AtomicUsize::new(0));
        let addr = spawn(
            "127.0.0.1:0",
            Endpoints {
                metrics: Box::new({
                    let scrapes = scrapes.clone();
                    move || {
                        let scrape = scrapes.fetch_add(1, Ordering::SeqCst) + 1;
                        format!("# TYPE scrapes counter\nscrapes {scrape}\n")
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
            for path in ["/metrics", "/healthz", "/readyz"] {
                let reply = request(listener.addr, method, path);
                assert_eq!(reply.status, 405, "{method} {path}");
                assert!(
                    reply.headers.contains("allow: get, head"),
                    "{}",
                    reply.headers
                );
            }
        }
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
        let reply = request(listener.addr, "HEAD", "/healthz");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, "");
        assert!(
            reply.headers.contains("content-length: 3"),
            "{}",
            reply.headers
        );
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
    fn idle_and_concurrent_clients_do_not_block_scrapes() {
        let listener = listener();
        // More idle connections than the listener serves at once.
        let idle: Vec<_> = (0..MAX_CONNECTIONS / 2)
            .map(|_| TcpStream::connect(listener.addr).expect("connect"))
            .collect();
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let addr = listener.addr;
                thread::spawn(move || {
                    for _ in 0..20 {
                        assert_eq!(request(addr, "GET", "/metrics").status, 200);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("client thread");
        }
        assert_eq!(listener.scrapes.load(Ordering::SeqCst), 320);
        drop(idle);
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
