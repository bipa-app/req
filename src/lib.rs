mod multipart;

pub use common_multipart_rfc7578::client::multipart::Form;
pub use hyper::{Method, StatusCode, Uri, body::Bytes};
use hyper_util::client::legacy::ResponseFuture;
pub use mime;
pub use opentelemetry::{
    Context, KeyValue,
    trace::{Span, Tracer},
};

use http_body_util::BodyExt;
use hyper::Request;
use hyper_rustls::ConfigBuilderExt;
use opentelemetry::{
    global::BoxedSpan,
    trace::{FutureExt, TraceContextExt},
};
use opentelemetry_semantic_conventions::{
    resource::SERVICE_NAME,
    trace::{HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE},
};
use rustls::ClientConfig;
use serde::Serialize;
use std::future::Future;

/// Default per-phase timeout: the most time spent awaiting the response
/// headers, and the longest gap allowed between two response-body chunks.
/// Bounds a stalled peer without capping the total time of a legitimately
/// large download. Override per client with [`Client::with_timeout`]; bound the
/// whole exchange with [`Client::with_timeout_total`].
const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone)]
pub struct Client {
    pub uri: Uri,
    pub name: &'static str,
    timeout: std::time::Duration,
    timeout_total: Option<std::time::Duration>,
    body_bytes_max: Option<usize>,
    hyper: hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        http_body_util::combinators::BoxBody<Bytes, BodyError>,
    >,
    duration: opentelemetry::metrics::Histogram<u64>,
    pub tracer: std::sync::Arc<opentelemetry::global::BoxedTracer>,
    #[doc(hidden)]
    pub redact_url: bool,
}

impl Client {
    /// Sets the per-phase timeout: the longest the request may wait for the
    /// response headers, and the longest gap allowed between response-body
    /// chunks. Bounds a stalled peer without capping total download time.
    /// Defaults to 10 seconds.
    #[must_use]
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Bounds the whole exchange: the longest from the request's first poll to
    /// its response body's last byte. A peer that keeps every gap under the
    /// per-phase timeout can hold a request this long and no longer; past it the
    /// request fails with [`Error::Timeout`], as on a stall, and its span gets a
    /// `timeout_total elapsed` event: the total timeout, not a per-phase one,
    /// ended the request. Unbounded by default.
    #[must_use]
    pub fn with_timeout_total(mut self, timeout_total: std::time::Duration) -> Self {
        self.timeout_total = Some(timeout_total);
        self
    }

    /// Bounds the response body: one longer than `bytes_max` fails with
    /// [`Error::BodyTooLarge`] at the chunk that crosses the limit, so the
    /// buffer holds at most `bytes_max` of body, though growing it may reserve
    /// up to about twice that, and the chunk that crossed is dropped. Unbounded
    /// by default.
    #[must_use]
    pub fn with_body_bytes_max(mut self, bytes_max: usize) -> Self {
        self.body_bytes_max = Some(bytes_max);
        self
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Body could not be bodied")]
pub struct BodyError;

#[must_use]
pub fn client(name: &'static str, uri: Uri) -> Client {
    let config = ClientConfig::builder()
        .with_webpki_roots()
        .with_no_client_auth();

    let tls = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();

    let hyper = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build(tls);

    let duration = opentelemetry::global::meter(name)
        .u64_histogram("http.client.request.duration")
        .with_description("How much time does it take to make the request?")
        .with_unit("ms")
        .build();

    let tracer = std::sync::Arc::new(opentelemetry::global::tracer(name));

    Client {
        uri,
        name,
        timeout: DEFAULT_TIMEOUT,
        timeout_total: None,
        body_bytes_max: None,
        hyper,
        duration,
        tracer,
        redact_url: false,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("prepare: {0:?}")]
    Prepare(hyper::http::Error),
    #[error("encode json: {0:?}")]
    EncodeJson(serde_json::Error),
    #[error("encode form: {0:?}")]
    EncodeForm(serde_urlencoded::ser::Error),
    #[error("encode network: {0:?}")]
    Network(hyper_util::client::legacy::Error),
    #[error("read: {0:?}")]
    Read(hyper::Error),
    #[error("timeout")]
    Timeout,
    /// The body passed the client's limit after the head arrived with `status`.
    #[error("body over {bytes_max} bytes (status {status})")]
    BodyTooLarge {
        status: StatusCode,
        bytes_max: usize,
    },
}

fn res_process(
    c: &Client,
    span: BoxedSpan,
    target: &'static str,
    method: Method,
    request: Result<ResponseFuture, Error>,
) -> impl Future<Output = Result<(StatusCode, Bytes), Error>> + use<> {
    let service_name = c.name;
    let duration = c.duration.clone();
    let timeout = c.timeout;
    let timeout_total = c.timeout_total;
    let body_bytes_max = c.body_bytes_max;
    let instant = std::time::Instant::now();

    async move {
        let ctx = opentelemetry::Context::current();
        let span = ctx.span();

        // `status` is captured the moment the headers arrive, so telemetry can
        // attribute even a failed or timed-out body read to its response code.
        let mut status = None;
        let drained = drain(&mut status, timeout, body_bytes_max, request);
        let result = match timeout_total {
            Some(timeout_total) => match tokio::time::timeout(timeout_total, drained).await {
                Ok(result) => result,
                Err(_elapsed) => {
                    // The caller gets the same `Timeout` as on a stall; the
                    // event says the total timeout, not a per-phase one, ended
                    // the request.
                    span.add_event("timeout_total elapsed", Vec::new());
                    Err(Error::Timeout)
                }
            },
            None => drained.await,
        };

        match &result {
            Ok(_) => span.set_status(opentelemetry::trace::Status::Ok),
            Err(e) => span.set_status(opentelemetry::trace::Status::Error {
                description: e.to_string().into(),
            }),
        }

        let code = status.map(|status| status.as_u16().to_string());
        if let Some(code) = &code {
            span.set_attribute(KeyValue::new(HTTP_RESPONSE_STATUS_CODE, code.clone()));
        }

        let mut attributes = vec![
            KeyValue::new(SERVICE_NAME, service_name),
            KeyValue::new(HTTP_REQUEST_METHOD, method.as_str().to_string()),
            KeyValue::new(HTTP_ROUTE, target),
        ];
        if let Some(code) = code {
            attributes.push(KeyValue::new(HTTP_RESPONSE_STATUS_CODE, code));
        }
        duration.record(
            u64::try_from(instant.elapsed().as_millis()).unwrap_or(u64::MAX),
            &attributes,
        );

        result
    }
    .with_context(opentelemetry::Context::current_with_span(span))
}

// Resolves the response and drains the body, bounding each phase by `timeout`:
// the wait for the headers, and every gap between body chunks. Refuses a body
// past `body_bytes_max` at the chunk that crosses it. Reports the response status
// through `status` as soon as the headers arrive, so a slow, stalled or
// refused body is still attributable to its status code.
async fn drain(
    status: &mut Option<StatusCode>,
    timeout: std::time::Duration,
    body_bytes_max: Option<usize>,
    request: Result<ResponseFuture, Error>,
) -> Result<(StatusCode, Bytes), Error> {
    let response = match tokio::time::timeout(timeout, request?).await {
        Ok(response) => response.map_err(Error::Network)?,
        Err(_elapsed) => return Err(Error::Timeout),
    };

    let code = response.status();
    *status = Some(code);

    let mut body = response.into_body();
    let mut buf = bytes::BytesMut::new();
    loop {
        match tokio::time::timeout(timeout, body.frame()).await {
            Ok(Some(frame)) => {
                if let Ok(data) = frame.map_err(Error::Read)?.into_data() {
                    if let Some(bytes_max) = body_bytes_max
                        && buf.len().saturating_add(data.len()) > bytes_max
                    {
                        return Err(Error::BodyTooLarge {
                            status: code,
                            bytes_max,
                        });
                    }
                    buf.extend_from_slice(&data);
                }
            }
            Ok(None) => break,
            Err(_elapsed) => return Err(Error::Timeout),
        }
    }

    Ok((code, buf.freeze()))
}

pub fn req(
    c: &Client,
    span: BoxedSpan,
    target: &'static str,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> impl Future<Output = Result<(StatusCode, Bytes), Error>> + use<> {
    let mut request = Request::builder();

    for &(hn, hv) in headers {
        request = request.header(hn, hv);
    }

    let body = match body {
        None => http_body_util::Empty::new().map_err(|_| BodyError).boxed(),
        Some(body) => http_body_util::Full::from(body)
            .map_err(|_| BodyError)
            .boxed(),
    };

    let request = request
        .method(&method)
        .uri(uri)
        .body(body)
        .map_err(Error::Prepare)
        .map(|request| c.hyper.request(request));

    res_process(c, span, target, method, request)
}

pub fn req_json<T: Serialize>(
    c: &Client,
    span: BoxedSpan,
    target: &'static str,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: T,
) -> impl Future<Output = Result<(StatusCode, Bytes), Error>> + use<T> {
    let request = serde_json::to_vec(&body)
        .map_err(Error::EncodeJson)
        .and_then(|body| {
            let mut request = Request::builder();
            request = request.header(hyper::header::CONTENT_TYPE, "application/json");

            for &(hn, hv) in headers {
                request = request.header(hn, hv);
            }

            request
                .method(&method)
                .uri(uri)
                .body(
                    http_body_util::Full::from(body)
                        .map_err(|_| BodyError)
                        .boxed(),
                )
                .map_err(Error::Prepare)
                .map(|request| c.hyper.request(request))
        });

    res_process(c, span, target, method, request)
}

pub fn req_form_urlencoded<T: Serialize>(
    c: &Client,
    span: BoxedSpan,
    target: &'static str,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: T,
) -> impl Future<Output = Result<(StatusCode, Bytes), Error>> + use<T> {
    let request = serde_urlencoded::to_string(body)
        .map_err(Error::EncodeForm)
        .and_then(|body| {
            let mut request = Request::builder();
            request = request.header(
                hyper::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );

            for &(hn, hv) in headers {
                request = request.header(hn, hv);
            }

            request
                .method(&method)
                .uri(uri)
                .body(body.map_err(|_| BodyError).boxed())
                .map_err(Error::Prepare)
                .map(|request| c.hyper.request(request))
        });

    res_process(c, span, target, method, request)
}

pub fn req_form_multipart(
    c: &Client,
    span: BoxedSpan,
    target: &'static str,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    form: Form<'static>,
) -> impl Future<Output = Result<(StatusCode, Bytes), Error>> + use<> {
    let mut request = Request::builder();
    request = request.header(hyper::header::CONTENT_TYPE, form.content_type());

    for &(hn, hv) in headers {
        request = request.header(hn, hv);
    }

    let body = multipart::Body::from(common_multipart_rfc7578::client::multipart::Body::from(
        form,
    ));

    let request = request
        .method(&method)
        .uri(uri)
        .body(body.map_err(|_| BodyError).boxed())
        .map_err(Error::Prepare)
        .map(|request| c.hyper.request(request));

    res_process(c, span, target, method, request)
}

#[macro_export]
macro_rules! req {
    (
        $client:expr;
        $method:ident, $path:literal, redacted $(, $arg:expr)*;
        $($rest:tt)*
    ) => {{
        let mut client = $client.clone();
        client.redact_url = true;
        $crate::req!(client; $method, $path, $($arg),*; $($rest)*)
    }};
    (
        $client:expr;
        $method:ident, $path:literal, $($arg:expr),*;
        $($hn:expr=>$hv:expr),*
    ) => {{
        let (span, target, url) = $crate::span!($client; $method, $path, $($arg),*);
        $crate::req(&$client, span, target, $crate::Method::$method, &url, &[$(($hn, $hv)),*], None)
    }};
    (
        $client:expr;
        $method:ident, $path:literal, $($arg:expr),*;
        $($hn:expr=>$hv:expr),*;
        $body:expr
    ) => {{
        let (span, target, url) = $crate::span!($client; $method, $path, $($arg),*);
        $crate::req(&$client, span, target, $crate::Method::$method, &url, &[$(($hn, $hv)),*], $body)
    }};
    (
        $client:expr;
        $method:ident, $path:literal, $($arg:expr),*;
        $($hn:expr=>$hv:expr),*;
        json: $body:expr
    ) => {{
        let (span, target, url) = $crate::span!($client; $method, $path, $($arg),*);
        $crate::req_json(&$client, span, target, $crate::Method::$method, &url, &[$(($hn, $hv)),*], $body)
    }};
    (
        $client:expr;
        $method:ident, $path:literal, $($arg:expr),*;
        $($hn:expr=>$hv:expr),*;
        form/multipart: $body:expr
    ) => {{
        let (span, target, url) = $crate::span!($client; $method, $path, $($arg),*);
        $crate::req_form_multipart(&$client, span, target, $crate::Method::$method, &url, &[$(($hn, $hv)),*], $body)
    }};
    (
        $client:expr;
        $method:ident, $path:literal, $($arg:expr),*;
        $($hn:expr=>$hv:expr),*;
        form/urlencoded: $body:expr
    ) => {{
        let (span, target, url) = $crate::span!($client; $method, $path, $($arg),*);
        $crate::req_form_urlencoded(&$client, span, target, $crate::Method::$method, &url, &[$(($hn, $hv)),*], $body)
    }};
}

#[macro_export]
macro_rules! span {
    ($client:expr; $method:ident, $target:literal, $($arg:expr),*) => {{
        use $crate::{Tracer, Span};

        let url = format!("{}{}", $client.uri, format!($target, $($arg),*));
        let mut span = $client.tracer.start(concat!(stringify!($method), " ", $target));

        span.set_attributes([
            $crate::KeyValue::new("peer.service", $client.name),
            $crate::KeyValue::new("url.full", if $client.redact_url {
                format!("{}{}", $client.uri, $target)
            } else {
                url.clone()
            }),
            $crate::KeyValue::new("http.route", $target),
            $crate::KeyValue::new("http.request.method", stringify!($method)),
        ]);

        (span, $target, url)
    }};
}

#[cfg(test)]
mod test {
    use super::{Client, DEFAULT_TIMEOUT, Error, StatusCode, client};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[test]
    fn macro_signatures() {
        use super::Form;

        let client = client("test", hyper::Uri::from_static("/uri"));

        // no body
        drop(req!(client; GET, "/oi/{}", "blz"; "auth" => "yo"));

        // bare body
        drop(
            req!(client; GET, "/oi/{}", "blz"; "auth" => "yo"; Some("body".as_bytes().to_owned())),
        );

        // json
        drop(req!(client; POST, "/oi/{}", "blz"; "auth" => "yo"; json: "serializable"));

        // form multipart
        drop(req!(client; PUT, "/oi/{}", "blz"; "auth" => "yo"; form/multipart: Form::default()));

        // form urlencoded
        drop(req!(client; PATCH, "/oi/{}", "blz"; "auth" => "yo"; form/urlencoded: ("oi", "blz")));
    }

    #[test]
    fn redacted_request_records_the_route_template() {
        let (client, spans) = traced(client("test", hyper::Uri::from_static("/uri")));

        drop(req!(client; GET, "/oi/{}", "blz";));
        drop(req!(client; GET, "/oi/{}", redacted, "blz"; "auth" => "yo"));

        let urls = spans
            .get_finished_spans()
            .expect("finished spans")
            .iter()
            .flat_map(|span| &span.attributes)
            .filter(|kv| kv.key.as_str() == "url.full")
            .map(|kv| kv.value.to_string())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["/uri/oi/blz", "/uri/oi/{}"]);
    }

    #[test]
    fn with_timeout_overrides_default() {
        let client = client("test", hyper::Uri::from_static("/uri"));
        assert_eq!(client.timeout, DEFAULT_TIMEOUT);

        let client = client.with_timeout(Duration::from_secs(120));
        assert_eq!(client.timeout, Duration::from_secs(120));
    }

    // `client` with its spans kept in memory, for the tests that read them.
    fn traced(mut client: Client) -> (Client, opentelemetry_sdk::trace::InMemorySpanExporter) {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        client.tracer = std::sync::Arc::new(opentelemetry::global::BoxedTracer::new(Box::new(
            provider.tracer("test"),
        )));
        (client, exporter)
    }

    // The names of the events on the spans `spans` holds.
    fn span_events(spans: &opentelemetry_sdk::trace::InMemorySpanExporter) -> Vec<String> {
        spans
            .get_finished_spans()
            .expect("finished spans")
            .iter()
            .flat_map(|span| span.events.iter())
            .map(|event| event.name.to_string())
            .collect()
    }

    // Serves `handler` on the first connection and returns the base URI.
    async fn spawn_server<Fut>(
        handler: impl FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
    ) -> hyper::Uri
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            handler(sock).await;
        });
        format!("http://{addr}").parse().expect("uri")
    }

    #[tokio::test]
    async fn times_out_when_headers_never_arrive() {
        let uri = spawn_server(|sock| async move {
            // Accept the connection but never send a response.
            std::future::pending::<()>().await;
            drop(sock);
        })
        .await;

        let client = client("test", uri).with_timeout(Duration::from_millis(100));
        let result = req!(client; GET, "/",;).await;
        assert!(matches!(&result, Err(Error::Timeout)), "got {result:?}");
    }

    #[tokio::test]
    async fn times_out_when_body_stalls_between_chunks() {
        let uri = spawn_server(|mut sock| async move {
            sock.read_exact(&mut [0u8; 1]).await.expect("read request");
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n")
                .await
                .expect("write headers");
            sock.write_all(&[0u8; 16]).await.expect("write chunk");
            sock.flush().await.expect("flush");
            // Stall mid-body without closing the connection.
            std::future::pending::<()>().await;
        })
        .await;

        // The total timeout is far off: the per-phase timeout ends the stall,
        // and its span has no total timeout's event.
        let (client, spans) = traced(
            client("test", uri)
                .with_timeout(Duration::from_millis(100))
                .with_timeout_total(Duration::from_secs(10)),
        );
        let result = req!(client; GET, "/",;).await;
        assert!(matches!(&result, Err(Error::Timeout)), "got {result:?}");
        assert_eq!(span_events(&spans), Vec::<String>::new());
    }

    // Serves one response: `head`, then `body` in one write, then holds the
    // connection open.
    async fn serve_once(head: &'static str, body: Vec<u8>) -> hyper::Uri {
        spawn_server(move |mut sock| async move {
            sock.read_exact(&mut [0u8; 1]).await.expect("read request");
            sock.write_all(head.as_bytes())
                .await
                .expect("write headers");
            sock.write_all(&body).await.expect("write body");
            sock.flush().await.expect("flush");
            std::future::pending::<()>().await;
        })
        .await
    }

    #[tokio::test]
    async fn refuses_a_body_past_its_limit() {
        let uri = serve_once(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 101\r\n\r\n",
            vec![b'a'; 101],
        )
        .await;

        let client = client("test", uri).with_body_bytes_max(100);
        let result = req!(client; GET, "/",;).await;
        // The error keeps the head's status, a 429 here.
        assert!(
            matches!(
                &result,
                Err(Error::BodyTooLarge { status, bytes_max: 100 })
                    if *status == StatusCode::TOO_MANY_REQUESTS
            ),
            "got {result:?}"
        );
    }

    // Each chunk is under the limit, and together they pass it: the limit
    // counts the body read so far, not each chunk. Chunked framing makes hyper
    // yield each chunk as its own frame.
    #[tokio::test]
    async fn refuses_a_body_whose_chunks_pass_its_limit_together() {
        let body = [
            b"3c\r\n".as_slice(),
            &[b'a'; 60],
            b"\r\n29\r\n",
            &[b'a'; 41],
            b"\r\n0\r\n\r\n",
        ]
        .concat();
        let uri = serve_once(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            body,
        )
        .await;

        let client = client("test", uri).with_body_bytes_max(100);
        let result = req!(client; GET, "/",;).await;
        assert!(
            matches!(
                &result,
                Err(Error::BodyTooLarge { status, bytes_max: 100 }) if *status == StatusCode::OK
            ),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn takes_a_body_at_its_limit() {
        let uri = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n",
            vec![b'a'; 100],
        )
        .await;

        let client = client("test", uri).with_body_bytes_max(100);
        let (status, body) = req!(client; GET, "/",;).await.expect("a body at its limit");
        assert_eq!((status, body.len()), (StatusCode::OK, 100));
    }

    #[tokio::test]
    async fn the_total_timeout_bounds_a_trickling_body() {
        let uri = spawn_server(|mut sock| async move {
            sock.read_exact(&mut [0u8; 1]).await.expect("read request");
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n")
                .await
                .expect("write headers");
            // A byte every 50 ms: every gap well under the per-phase timeout, 2 s
            // in all.
            for _ in 0..40 {
                if sock.write_all(b"a").await.is_err() || sock.flush().await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;

        let (client, spans) = traced(
            client("test", uri)
                .with_timeout(Duration::from_secs(1))
                .with_timeout_total(Duration::from_millis(300)),
        );
        let result = req!(client; GET, "/",;).await;
        assert!(matches!(&result, Err(Error::Timeout)), "got {result:?}");
        assert_eq!(span_events(&spans), ["timeout_total elapsed"]);
    }
}
