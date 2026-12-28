use crate::{middleware::get_scope, util::http_url};
use actix_http::{encoding::Decoder, BoxedPayloadStream, Error, Payload};
use actix_web::{
    body::MessageBody,
    http::{
        self,
        header::{HeaderName, HeaderValue},
    },
    web::Bytes,
};
use awc::{
    error::SendRequestError,
    http::header::{CONTENT_LENGTH, USER_AGENT},
    ClientRequest, ClientResponse,
};
use futures_util::{future::TryFutureExt as _, Future, Stream};
use opentelemetry::{
    global,
    propagation::Injector,
    trace::{SpanKind, Status, TraceContextExt, Tracer},
    Context, KeyValue,
};
use opentelemetry_semantic_conventions::{
    attribute::{ERROR_TYPE, HTTP_REQUEST_BODY_SIZE, HTTP_REQUEST_METHOD_ORIGINAL},
    trace::{
        HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS,
        SERVER_PORT, URL_FULL, USER_AGENT_ORIGINAL,
    },
};
use serde::Serialize;
use std::mem;
use std::str::FromStr;
use std::{
    borrow::Cow,
    fmt::{self, Debug},
};

const KNOWN_METHODS_ENV: &str = "OTEL_INSTRUMENTATION_HTTP_KNOWN_METHODS";

const DEFAULT_KNOWN_METHODS: &[&str] = &[
    "CONNECT", "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "QUERY", "TRACE",
];

fn classify_http_method<'a>(
    method: &'a str,
    known_override: Option<&str>,
) -> (Cow<'a, str>, Cow<'a, str>, Option<&'a str>) {
    let is_known = match known_override {
        Some(override_list) => override_list
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .any(|entry| entry == method),
        None => DEFAULT_KNOWN_METHODS.contains(&method),
    };

    if is_known {
        (Cow::Borrowed(method), Cow::Borrowed(method), None)
    } else {
        let original = (method != "_OTHER").then_some(method);
        (Cow::Borrowed("HTTP"), Cow::Borrowed("_OTHER"), original)
    }
}

/// A wrapper for the actix-web [awc::ClientRequest].
pub struct InstrumentedClientRequest {
    cx: Context,
    attrs: Vec<KeyValue>,
    span_namer: Option<fn(&ClientRequest) -> String>,
    request: ClientRequest,
}

impl Debug for InstrumentedClientRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let span_namer = self.span_namer.map(|namer| namer as usize as *const ());
        f.debug_struct("InstrumentedClientRequest")
            .field("cx", &self.cx)
            .field("attrs", &self.attrs)
            .field("span_namer", &span_namer)
            .field("request", &self.request)
            .finish()
    }
}

/// OpenTelemetry extensions for actix-web's [awc::Client].
pub trait ClientExt {
    /// Trace an [awc::Client] request using the current context.
    ///
    /// Example:
    /// ```no_run
    /// use awc::{Client, error::SendRequestError};
    /// use opentelemetry_instrumentation_actix_web::ClientExt;
    ///
    /// async fn execute_request(client: &Client) -> Result<(), SendRequestError> {
    ///     let res = client.get("http://localhost:8080")
    ///         // Add `trace_request` before `send` to any awc request to add instrumentation
    ///         .trace_request()
    ///         .send()
    ///         .await?;
    ///
    ///     println!("Response: {:?}", res);
    ///     Ok(())
    /// }
    /// ```
    fn trace_request(self) -> InstrumentedClientRequest
    where
        Self: Sized,
    {
        self.trace_request_with_context(Context::current())
    }

    /// Trace an [awc::Client] request using the given span context.
    ///
    /// Example:
    /// ```no_run
    /// use awc::{Client, error::SendRequestError};
    /// use opentelemetry::Context;
    /// use opentelemetry_instrumentation_actix_web::ClientExt;
    ///
    /// async fn execute_request(client: &Client) -> Result<(), SendRequestError> {
    ///     let res = client.get("http://localhost:8080")
    ///         // Add `trace_request_with_context` before `send` to any awc request to
    ///         // add instrumentation
    ///         .trace_request_with_context(Context::current())
    ///         .send()
    ///         .await?;
    ///
    ///     println!("Response: {:?}", res);
    ///     Ok(())
    /// }
    /// ```
    fn trace_request_with_context(self, cx: Context) -> InstrumentedClientRequest;
}

impl ClientExt for ClientRequest {
    fn trace_request_with_context(self, cx: Context) -> InstrumentedClientRequest {
        InstrumentedClientRequest {
            cx,
            attrs: Vec::with_capacity(8),
            span_namer: None,
            request: self,
        }
    }
}

type AwcResult = Result<ClientResponse<Decoder<Payload<BoxedPayloadStream>>>, SendRequestError>;

impl InstrumentedClientRequest {
    /// Generate an [`awc::ClientResponse`] from a traced request with an empty body.
    pub async fn send(self) -> AwcResult {
        self.trace_request(|request| request.send()).await
    }

    /// Generate an [awc::ClientResponse] from a traced request with the given body.
    pub async fn send_body<B>(self, body: B) -> AwcResult
    where
        B: MessageBody + 'static,
    {
        self.trace_request(|request| request.send_body(body)).await
    }

    /// Generate an [awc::ClientResponse] from a traced request with the given form
    /// body.
    pub async fn send_form<T: Serialize>(self, value: &T) -> AwcResult {
        self.trace_request(|request| request.send_form(value)).await
    }

    /// Generate an [awc::ClientResponse] from a traced request with the given JSON
    /// body.
    pub async fn send_json<T: Serialize>(self, value: &T) -> AwcResult {
        self.trace_request(|request| request.send_json(value)).await
    }

    /// Generate an [awc::ClientResponse] from a traced request with the given stream
    /// body.
    pub async fn send_stream<S, E>(self, stream: S) -> AwcResult
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + 'static,
        E: std::error::Error + Into<Error> + 'static,
    {
        self.trace_request(|request| request.send_stream(stream))
            .await
    }

    async fn trace_request<F, R>(mut self, f: F) -> AwcResult
    where
        F: FnOnce(ClientRequest) -> R,
        R: Future<Output = AwcResult>,
    {
        let tracer = global::tracer_with_scope(get_scope());
        let known_override = std::env::var(KNOWN_METHODS_ENV).ok();
        let (default_span_name, recorded_method, original_method) = classify_http_method(
            self.request.get_method().as_str(),
            known_override.as_deref(),
        );
        let recorded_method = recorded_method.into_owned();
        let original_method = original_method.map(str::to_owned);
        let span_name = match self.span_namer {
            Some(namer) => namer(&self.request),
            None => default_span_name.into_owned(),
        };

        // Client attributes
        // https://opentelemetry.io/docs/specs/semconv/http/http-spans/#http-client
        self.attrs.extend(
            &mut [
                KeyValue::new(
                    SERVER_ADDRESS,
                    self.request
                        .get_uri()
                        .host()
                        .map(|u| Cow::Owned(u.to_string()))
                        .unwrap_or(Cow::Borrowed("unknown")),
                ),
                KeyValue::new(HTTP_REQUEST_METHOD, recorded_method),
                KeyValue::new(URL_FULL, http_url(self.request.get_uri())),
            ]
            .into_iter(),
        );

        if let Some(original) = original_method {
            self.attrs
                .push(KeyValue::new(HTTP_REQUEST_METHOD_ORIGINAL, original));
        }

        if let Some(peer_port) = self.request.get_uri().port_u16() {
            if peer_port != 80 && peer_port != 443 {
                self.attrs
                    .push(KeyValue::new(SERVER_PORT, peer_port as i64));
            }
        }

        if let Some(user_agent) = self
            .request
            .headers()
            .get(USER_AGENT)
            .and_then(|len| len.to_str().ok())
        {
            self.attrs
                .push(KeyValue::new(USER_AGENT_ORIGINAL, user_agent.to_string()))
        }

        if let Some(content_length) = self.request.headers().get(CONTENT_LENGTH).and_then(|len| {
            len.to_str()
                .ok()
                .and_then(|str_len| str_len.parse::<i64>().ok())
        }) {
            self.attrs
                .push(KeyValue::new(HTTP_REQUEST_BODY_SIZE, content_length))
        }

        let span = tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Client)
            .with_attributes(mem::take(&mut self.attrs))
            .start_with_context(&tracer, &self.cx);
        let cx = self.cx.with_span(span);

        global::get_text_map_propagator(|injector| {
            injector.inject_context(&cx, &mut ActixClientCarrier::new(&mut self.request));
        });

        f(self.request)
            .inspect_ok(|res| record_response(res, &cx))
            .inspect_err(|err| record_err(err, &cx))
            .await
    }

    /// Add additional attributes to the instrumented span for a given request.
    ///
    /// The standard otel attributes will still be tracked.
    ///
    /// Example:
    /// ```
    /// use awc::{Client, error::SendRequestError};
    /// use opentelemetry::KeyValue;
    /// use opentelemetry_instrumentation_actix_web::ClientExt;
    ///
    /// async fn execute_request(client: &Client) -> Result<(), SendRequestError> {
    ///     let attrs = [KeyValue::new("dye-key", "dye-value")];
    ///     let res = client.get("http://localhost:8080")
    ///         // Add `trace_request` before `send` to any awc request to add instrumentation
    ///         .trace_request()
    ///         .with_attributes(attrs)
    ///         .send()
    ///         .await?;
    ///
    ///     println!("Response: {:?}", res);
    ///     Ok(())
    /// }
    /// ```
    pub fn with_attributes(
        mut self,
        attrs: impl IntoIterator<Item = KeyValue>,
    ) -> InstrumentedClientRequest {
        self.attrs.extend(&mut attrs.into_iter());
        self
    }

    /// Customise the Span Name, for example to reduce cardinality
    ///
    /// Example:
    /// ```
    /// use awc::{Client, error::SendRequestError};
    /// use opentelemetry_instrumentation_actix_web::ClientExt;
    ///
    /// async fn execute_request(client: &Client) -> Result<(), SendRequestError> {
    ///     let res = client.get("http://localhost:8080")
    ///         // Add `trace_request` before `send` to any awc request to add instrumentation
    ///         .trace_request()
    ///         .with_span_namer(|r| format!("HTTP {}", r.get_method()))
    ///         .send()
    ///         .await?;
    ///
    ///     println!("Response: {:?}", res);
    ///     Ok(())
    /// }
    /// ```
    pub fn with_span_namer(
        mut self,
        span_namer: fn(&ClientRequest) -> String,
    ) -> InstrumentedClientRequest {
        self.span_namer = Some(span_namer);
        self
    }
}

// convert http status code to span status following the rules described by the spec:
// https://opentelemetry.io/docs/specs/semconv/http/http-spans/#status
fn convert_status(status: http::StatusCode) -> Status {
    match status.as_u16() {
        100..=399 => Status::Unset,
        // since we are the client, we MUST treat 4xx as error
        400..=599 => Status::error("Unexpected status code"),
        code => Status::error(format!("Invalid HTTP status code {code}")),
    }
}

fn record_response<T>(response: &ClientResponse<T>, cx: &Context) {
    let span = cx.span();
    let status_code = response.status().as_u16();
    let status = convert_status(response.status());

    span.set_attribute(KeyValue::new(HTTP_RESPONSE_STATUS_CODE, status_code as i64));
    if let Some(version) = match response.version() {
        http::Version::HTTP_09 => Some("0.9"),
        http::Version::HTTP_10 => Some("1.0"),
        http::Version::HTTP_11 => Some("1.1"),
        http::Version::HTTP_2 => Some("2"),
        http::Version::HTTP_3 => Some("3"),
        _ => None,
    } {
        span.set_attribute(KeyValue::new(NETWORK_PROTOCOL_VERSION, version));
    }

    // Per semconv: set error.type to status code for error responses
    if status_code >= 400 {
        span.set_attribute(KeyValue::new(ERROR_TYPE, status_code.to_string()));
    }

    span.set_status(status);
    span.end();
}

fn record_err<T: fmt::Debug>(err: T, cx: &Context) {
    let span = cx.span();
    let error_msg = format!("{err:?}");
    span.set_attribute(KeyValue::new(ERROR_TYPE, error_msg.clone()));
    span.set_status(Status::error(error_msg));
    span.end();
}

struct ActixClientCarrier<'a> {
    request: &'a mut ClientRequest,
}

impl<'a> ActixClientCarrier<'a> {
    fn new(request: &'a mut ClientRequest) -> Self {
        ActixClientCarrier { request }
    }
}

impl Injector for ActixClientCarrier<'_> {
    fn set(&mut self, key: &str, value: String) {
        let header_name = HeaderName::from_str(key).expect("Must be header name");
        let header_value = HeaderValue::from_str(&value).expect("Must be a header value");
        self.request.headers_mut().insert(header_name, header_value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{web, App, HttpResponse, HttpServer};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use serial_test::serial;
    use std::net::TcpListener;

    fn setup_test_tracer() -> (SdkTracerProvider, InMemorySpanExporter) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        global::set_tracer_provider(provider.clone());
        (provider, exporter)
    }

    async fn start_test_server() -> (
        String,
        actix_web::dev::ServerHandle,
        actix_rt::task::JoinHandle<std::io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = HttpServer::new(|| {
            App::new()
                .route(
                    "/health",
                    web::get().to(|| async { HttpResponse::Ok().body("ok") }),
                )
                .route(
                    "/items",
                    web::post().to(|| async { HttpResponse::Created().body("created") }),
                )
        })
        .workers(1)
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        let task = actix_rt::spawn(server);
        (format!("http://{addr}"), handle, task)
    }

    #[actix_web::test]
    #[serial]
    async fn test_client_span_name_and_protocol_version() {
        if run_in_isolated_env(
            "client::tests::test_client_span_name_and_protocol_version",
            None,
        ) {
            return;
        }
        let (provider, exporter) = setup_test_tracer();
        let (base_url, handle, task) = start_test_server().await;
        let client = awc::Client::new();

        let get_resp = client
            .get(format!("{base_url}/health"))
            .trace_request()
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), http::StatusCode::OK);

        let post_resp = client
            .post(format!("{base_url}/items"))
            .trace_request()
            .send_body("payload")
            .await
            .unwrap();
        assert_eq!(post_resp.status(), http::StatusCode::CREATED);

        handle.stop(true).await;
        task.await.unwrap().unwrap();
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);

        for (span, expected_name) in spans.iter().zip(["GET", "POST"]) {
            assert_eq!(span.name, expected_name);
            assert_eq!(span.span_kind, SpanKind::Client);
            let proto = span
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == "network.protocol.version")
                .map(|kv| kv.value.as_str());
            assert_eq!(proto.as_deref(), Some("1.1"));
        }
    }

    #[actix_web::test]
    #[serial]
    async fn test_client_custom_span_namer_is_preserved() {
        let (provider, exporter) = setup_test_tracer();
        let (base_url, handle, task) = start_test_server().await;
        let client = awc::Client::new();

        let resp = client
            .get(format!("{base_url}/health"))
            .trace_request()
            .with_span_namer(|req| format!("HTTP {}", req.get_method()))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), http::StatusCode::OK);

        handle.stop(true).await;
        task.await.unwrap().unwrap();
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "HTTP GET");
    }

    const ISOLATED_ENV_FLAG: &str = "OTEL_ACTIX_AWC_ISOLATED_TEST";

    fn run_in_isolated_env(test_name: &str, known_methods: Option<&str>) -> bool {
        if std::env::var_os(ISOLATED_ENV_FLAG).is_some() {
            return false;
        }
        let exe = std::env::current_exe().expect("current test binary path");
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["--exact", test_name, "--nocapture"])
            .env(ISOLATED_ENV_FLAG, "1");
        match known_methods {
            Some(value) => {
                cmd.env(KNOWN_METHODS_ENV, value);
            }
            None => {
                cmd.env_remove(KNOWN_METHODS_ENV);
            }
        }
        let output = cmd.output().expect("spawn isolated test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "isolated test {test_name} failed ({})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        true
    }

    fn span_attr<'a>(span: &'a opentelemetry_sdk::trace::SpanData, key: &str) -> Option<&'a str> {
        span.attributes.iter().find_map(|kv| {
            (kv.key.as_str() == key).then_some(match &kv.value {
                opentelemetry::Value::String(s) => s.as_str(),
                _ => "",
            })
        })
    }

    fn start_http10_responder() -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 || buf[..n].starts_with(b"QUIT ") {
                    let _ = stream.write_all(
                        b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                    break;
                }
                let _ = stream.write_all(
                    b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[actix_web::test]
    #[serial]
    async fn test_client_method_classification_and_original_attr() {
        if run_in_isolated_env(
            "client::tests::test_client_method_classification_and_original_attr",
            None,
        ) {
            return;
        }

        let (provider, exporter) = setup_test_tracer();
        let (base_url, handle) = start_http10_responder();
        let client = awc::Client::new();

        let cases: &[(&str, &str, &str, Option<&str>)] = &[
            ("GET", "GET", "GET", None),
            ("PATCH", "PATCH", "PATCH", None),
            ("QUERY", "QUERY", "QUERY", None),
            ("X-AV15", "HTTP", "_OTHER", Some("X-AV15")),
            ("get", "HTTP", "_OTHER", Some("get")),
            ("_OTHER", "HTTP", "_OTHER", None),
        ];

        for &(wire, _, _, _) in cases {
            let method = http::Method::from_bytes(wire.as_bytes()).unwrap();
            let resp = client
                .request(method, format!("{base_url}/test"))
                .trace_request()
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), http::StatusCode::OK);
        }

        // Stop loopback responder cleanly without tracing the shutdown request.
        let _ = client
            .request(
                http::Method::from_bytes(b"QUIT").unwrap(),
                format!("{base_url}/"),
            )
            .send()
            .await;
        handle.join().unwrap();
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), cases.len());
        for (span, &(wire, exp_name, exp_method, exp_orig)) in spans.iter().zip(cases.iter()) {
            assert_eq!(span.name, exp_name, "wire method {wire}");
            assert_eq!(
                span_attr(span, "http.request.method"),
                Some(exp_method),
                "wire method {wire}"
            );
            assert_eq!(
                span_attr(span, "http.request.method_original"),
                exp_orig,
                "wire method {wire}"
            );
            assert_eq!(
                span_attr(span, "network.protocol.version"),
                Some("1.0"),
                "wire method {wire}"
            );
        }
    }

    #[actix_web::test]
    #[serial]
    async fn test_client_known_methods_override_and_custom_namer_on_unknown() {
        if run_in_isolated_env(
            "client::tests::test_client_known_methods_override_and_custom_namer_on_unknown",
            Some(" X-AV15 , "),
        ) {
            return;
        }
        let (provider, exporter) = setup_test_tracer();
        let (base_url, handle) = start_http10_responder();
        let client = awc::Client::new();

        // X-AV15 is recognized by the override; GET is excluded and falls back to HTTP / _OTHER.
        let r1 = client
            .request(
                http::Method::from_bytes(b"X-AV15").unwrap(),
                format!("{base_url}/a"),
            )
            .trace_request()
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), http::StatusCode::OK);

        let r2 = client
            .get(format!("{base_url}/b"))
            .trace_request()
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), http::StatusCode::OK);

        // Custom namer on an unknown verb keeps its exact output while attributes stay classified.
        let r3 = client
            .request(
                http::Method::from_bytes(b"X-CUSTOM").unwrap(),
                format!("{base_url}/c"),
            )
            .trace_request()
            .with_span_namer(|req| format!("custom {}", req.get_method()))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), http::StatusCode::OK);

        let _ = client
            .request(
                http::Method::from_bytes(b"QUIT").unwrap(),
                format!("{base_url}/"),
            )
            .send()
            .await;
        handle.join().unwrap();
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 3);

        assert_eq!(spans[0].name, "X-AV15");
        assert_eq!(span_attr(&spans[0], "http.request.method"), Some("X-AV15"));
        assert_eq!(span_attr(&spans[0], "http.request.method_original"), None);

        assert_eq!(spans[1].name, "HTTP");
        assert_eq!(span_attr(&spans[1], "http.request.method"), Some("_OTHER"));
        assert_eq!(
            span_attr(&spans[1], "http.request.method_original"),
            Some("GET")
        );

        assert_eq!(spans[2].name, "custom X-CUSTOM");
        assert_eq!(span_attr(&spans[2], "http.request.method"), Some("_OTHER"));
        assert_eq!(
            span_attr(&spans[2], "http.request.method_original"),
            Some("X-CUSTOM")
        );
    }
}
