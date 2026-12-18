//! [OpenTelemetry] instrumentation middleware for [Tower]-compatible HTTP servers
//! (Axum, Hyper, Tonic, etc.).
//!
//! The middleware produces both metrics and distributed tracing for incoming HTTP
//! requests, following the OpenTelemetry [HTTP semantic conventions].
//!
//! # Layout
//!
//! - [`http::server`] — instruments incoming requests (`SpanKind::Server`) and
//!   extracts the trace context from request headers.
//! - [`http::extractors`] — pluggable route and attribute extractors used by the
//!   server layer.
//!
//! # Metrics
//!
//! - `http.server.request.duration` — duration of HTTP server requests.
//! - `http.server.active_requests` — number of in-flight HTTP server requests.
//! - `http.server.request.body.size` — size of HTTP server request bodies.
//! - `http.server.response.body.size` — size of HTTP server response bodies.
//!
//! # Tracing
//!
//! A server span (`SpanKind::Server`) is created per request, with attributes such
//! as `http.request.method`, `url.scheme`, `url.path`, `url.query`,
//! `user_agent.original`, `network.protocol.version`, `http.route`,
//! `http.response.status_code`, `error.type`, `client.address`,
//! `server.address`, and `server.port`.
//!
//! The value of a query parameter that can carry a credential, such as `sig`, is
//! replaced with `REDACTED`. Use
//! [`http::server::LayerBuilder::with_sensitive_query_parameters`] to name the
//! keys yourself.
//!
//! `client.address` holds the client of the request. By default the layer
//! reports the socket address of the immediate peer when the
//! `axum-connect-info` feature is enabled. Use
//! [`http::server::LayerBuilder::with_client_address_extractor`] to read the
//! forwarded headers or to apply your own trusted-proxy policy; see the crate
//! [README] for the details.
//!
//! `server.address` and `server.port` hold the server that the client
//! addressed. By default the layer reads them from the request target when it
//! is in absolute form, and from the `Host` header otherwise. HTTP/2 and HTTP/3
//! carry the `:authority` pseudo-header in the request target. Use
//! [`http::server::LayerBuilder::with_server_address_extractor`] to read the
//! forwarded headers of a trusted proxy; see the crate [README] for the
//! details.
//!
//! The server span carries `error.type` when a request ends with an error. A 5xx
//! response sets `error.type` to the status code number as a string, for example
//! `"500"`. An error from the inner service, returned before a status code
//! exists, sets `error.type` to that error's Rust type name. The middleware
//! wraps an arbitrary [Tower] `Service` and has no knowledge of your
//! application's error types, so these are the two classifications it can
//! produce on its own, with the status code taking precedence whenever one
//! exists; see the crate [README] for how to report a domain-specific error.
//!
//! [README]: https://github.com/open-telemetry/opentelemetry-rust-contrib/blob/main/opentelemetry-instrumentation-tower/README.md
//!
//! # Quick start
//!
//! With the default `axum` feature enabled, applying the middleware is a single
//! [`http::server::Layer::new`] call:
//!
//! ```ignore
//! use axum::{routing::get, Router};
//! use opentelemetry_instrumentation_tower::http;
//!
//! # async fn root() -> &'static str { "hello" }
//! # fn run() {
//! let app: Router = Router::new()
//!     .route("/", get(root))
//!     // Apply the OTel layer *after* the routes so that
//!     // `AxumMatchedPathExtractor` can read the matched route template.
//!     .layer(http::server::Layer::new());
//! # let _ = app;
//! # }
//! ```
//!
//! The layer reads the global [`TracerProvider`] and [`MeterProvider`], so configure
//! those before constructing the layer.
//!
//! # Customization
//!
//! Use [`http::server::LayerBuilder`] to plug in custom extractors:
//!
//! - [`http::extractors::RouteExtractor`] decides how the `http.route` attribute
//!   (and span name) is produced. Built-in choices:
//!   [`http::extractors::NoRouteExtractor`], [`http::extractors::PathExtractor`],
//!   [`http::extractors::AxumMatchedPathExtractor`] (requires the `axum` feature),
//!   or [`http::extractors::FnRouteExtractor`].
//! - [`http::extractors::RequestAttributeExtractor`] /
//!   [`http::extractors::ResponseAttributeExtractor`] let you attach additional
//!   attributes to spans and metrics. The default is
//!   [`http::extractors::NoOpExtractor`].
//! - [`http::extractors::ClientAddressExtractor`] decides where `client.address`
//!   and `client.port` come from. Built-in choices:
//!   [`http::extractors::SocketAddressExtractor`] (the default),
//!   [`http::extractors::ForwardedHeadersExtractor`], or
//!   [`http::extractors::FnClientAddressExtractor`].
//! - [`http::extractors::ServerAddressExtractor`] decides where `server.address`
//!   and `server.port` come from. Built-in choices:
//!   [`http::extractors::AuthorityExtractor`] (the default),
//!   [`http::extractors::ForwardedHostExtractor`], or
//!   [`http::extractors::FnServerAddressExtractor`].
//!
//! See [`http::extractors::RouteExtractor`] for cardinality guidance — picking the
//! wrong extractor can blow up the cardinality of your metrics.
//!
//! # Cargo features
//!
//! - `axum` *(default-off)* — enables
//!   [`http::extractors::AxumMatchedPathExtractor`] and makes it the default route
//!   extractor. Without this feature the default extractor is
//!   [`http::extractors::NoRouteExtractor`] (method-only span names, no
//!   `http.route` attribute).
//!
//! # Examples
//!
//! Runnable end-to-end examples live in the [`examples/`] directory of the
//! `opentelemetry-rust-contrib` repository.
//!
//! [OpenTelemetry]: https://opentelemetry.io
//! [Tower]: https://docs.rs/tower
//! [HTTP semantic conventions]: https://opentelemetry.io/docs/specs/semconv/http/
//! [`TracerProvider`]: opentelemetry::trace::TracerProvider
//! [`MeterProvider`]: opentelemetry::metrics::MeterProvider
//! [`examples/`]: https://github.com/open-telemetry/opentelemetry-rust-contrib/tree/main/opentelemetry-instrumentation-tower/examples

use std::fmt;

mod common;
pub mod http;

/// Instrumentation scope name reported on emitted spans and metrics.
pub(crate) const INSTRUMENTATION_NAME: &str = "opentelemetry-instrumentation-tower";

/// Error type for `opentelemetry_instrumentation_tower`.
pub struct Error {
    #[allow(dead_code)]
    inner: ErrorKind,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.inner {
            ErrorKind::Other(ref s) => write!(f, "{s}"),
            ErrorKind::Config(ref s) => write!(f, "config error: {s}"),
        }
    }
}

impl std::error::Error for Error {}

/// `Result` typedef to use with the [`Error`] type.
pub type Result<T> = std::result::Result<T, Error>;

enum ErrorKind {
    #[allow(dead_code)]
    /// Uncategorized
    Other(String),
    #[allow(dead_code)]
    /// Invalid configuration
    Config(String),
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("opentelemetry_instrumentation_tower::Error")
            .finish()
    }
}
