# Changelog

## vNext

### Fixed

* **Breaking:** `network.protocol.version` now uses the values of the semantic
  conventions. HTTP/2 reports `2` instead of `2.0`, and HTTP/3 reports `3`
  instead of `3.0`. Update dashboards and alerts that filter on the old values.
  An unknown HTTP version no longer sets the attribute to an empty string. The
  layer leaves the attribute out instead.
  [#919](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/919)
* `http.server.active_requests` no longer leaks when a request is dropped
  before the response is produced, for example when the client disconnects.
  Dropped requests record duration and end the span, with `error.type` set to
  `cancelled` or `panic` during unwinding.
  [#839](https://github.com/open-telemetry/opentelemetry-rust-contrib/issues/839)
* Failed requests retain route and custom request attributes on duration metrics.
  Spans end on completion even when the application retains their context.
* The inner service's `call` now runs in the context of the server span. A
  span or log that the inner service starts in `call`, before it returns its
  future, was a root span or had no trace before.

### Added

* The server span now carries `server.address` and `server.port`. The new
  `ServerAddressExtractor` decides the source, and
  `LayerBuilder::with_server_address_extractor` sets it. The default
  `AuthorityExtractor` reads the request target when it is in absolute form,
  and the `Host` header otherwise. Hyper puts the HTTP/2 and HTTP/3
  `:authority` pseudo-header into the request target. The opt-in
  `ForwardedHostExtractor` reads `Forwarded` and `X-Forwarded-Host`, and
  `FnServerAddressExtractor` runs your own trusted-proxy policy.
  `server.port` is left out when the source has no port.
  [#920](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/920)
* HTTP client instrumentation layer (`http::client::Layer`) producing a
  `SpanKind::Client` span and the standard `http.client.*` metrics, and
  injecting the current trace context into outgoing request headers.
  Tracing and metrics can be toggled per layer via `with_tracing(bool)` and
  `with_metrics(bool)` (both enabled by default).
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* Cargo features to select which layers are compiled: `http-server` and
  `http-client` (both enabled by default).
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* The **client** layer always defaults to `NoRouteExtractor` (method-only span
  names); the `axum` matched-path extractor only applies to server routing.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* `hyper-http-client` and `reqwest-http-client` examples demonstrating the
  client layer with Hyper and reqwest clients via `tower-reqwest`, with OTLP
  export.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* The client span redacts `url.full`: the user information becomes
  `REDACTED:REDACTED`, and the value of a sensitive query parameter becomes
  `REDACTED`.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* `http::client::LayerBuilder::with_sensitive_query_parameters` to name the
  query parameter keys whose values the client layer redacts in `url.full`.
  The default list is the same as the one of the server layer.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* The client instrumentation scope carries the OpenTelemetry semantic
  conventions schema URL, the same as the server scope.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* The client span, and the `http.client.request.duration`,
  `http.client.request.body.size` and `http.client.response.body.size` metrics,
  carry `error.type` when a request ends with an error. A 4xx or 5xx response
  sets `error.type` to the status code number as a string. An error from the
  inner service, returned before a status code exists, sets `error.type` to
  that error's Rust type name. The span status of an error response or of an
  error from the inner service carries no description. The description of an
  inner-service error could hold the unredacted URL.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)
* The server span now carries `network.protocol.version`. Before, only the
  metrics carried it.
  [#919](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/919)
* The server span now carries `client.address` when a source for the client
  address is available. The new `ClientAddressExtractor` decides the source,
  and `LayerBuilder::with_client_address_extractor` sets it. The default
  `SocketAddressExtractor` reports the socket address of the immediate peer
  and requires the new `axum-connect-info` feature. The opt-in
  `ForwardedHeadersExtractor` reads `X-Forwarded-For` and `Forwarded`, and
  `FnClientAddressExtractor` runs your own trusted-proxy policy. The new
  `LayerBuilder::with_client_port` switch adds the `Opt-In` `client.port`
  attribute with the port of the same source.
  [#848](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/848)
* The server span, and the `http.server.request.duration`,
  `http.server.request.body.size` and `http.server.response.body.size` metrics,
  now carry `error.type` when a request ends with an error. A 5xx response sets
  `error.type` to the status code number as a string. An error from the inner
  service, returned before a status code exists, sets `error.type` to that
  error's Rust type name.
  [#801](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/801)

### Changed

* Bump OpenTelemetry dependencies to 0.33.1.
* The span status of a 5xx response no longer carries an `HTTP {code}`
  description. The reader can derive the reason from
  `http.response.status_code`.
  [#801](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/801)
* `http::extractors` now serves the `http::server` and the `http::client`
  layers.
  [#700](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/700)

## v0.19.0

Released 2026-Sep-21

### Added

* `http::server::LayerBuilder::with_tracing(bool)` and
  `http::server::LayerBuilder::with_metrics(bool)` to enable or disable each
  signal for a layer (both default to enabled). Disabling tracing does not stop
  context propagation: incoming trace headers are still extracted and the
  current context still flows to the inner service.
  [#679](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/679)
* The instrumentation scope now carries the OpenTelemetry semantic conventions
  schema URL.
  [#679](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/679)
* The server span now carries `url.query` when the request target has a query
  component. The HTTP server span requires the attribute in that case. The value
  of a query parameter that can carry a credential is replaced with `REDACTED`:
  `X-Amz-Signature`, `X-Amz-Credential`, `X-Amz-Security-Token`,
  `AWSAccessKeyId`, `Signature`, `sig`, and `X-Goog-Signature`.
  [#789](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/789)
* `http::server::LayerBuilder::with_sensitive_query_parameters` to name the query
  parameter keys whose values the layer redacts. The list replaces the default
  one, and an empty list disables redaction.
  [#789](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/789)

### Changed

* Bump OpenTelemetry dependencies to 0.33.
* **BREAKING**: The server span no longer carries `url.full`. The attribute
  belongs to the HTTP client span, a server receives a request target that is no
  absolute URL, and the value repeated the query string, which would need the
  same redaction. `url.path` and `url.query` describe the target instead.
  [#789](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/789)

* **BREAKING**: Reorganized the public API into an `http::server` module with
  unprefixed `Layer`, `LayerBuilder`, `Service`, and `ResponseFuture` types, and
  moved the extractors into `http::extractors`. The `HTTPLayer` / `HTTPService` /
  `HTTPLayerBuilder` / `ResponseFuture` types introduced in v0.18.0 are replaced
  by `http::server::{Layer, Service, ResponseFuture, LayerBuilder}`.
  [#717](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/717)

### Migration Guide

#### Type and module changes

The former flat, `HTTP*`-prefixed types now live under `http::server`:

- `HTTPLayer` → `http::server::Layer`
- `HTTPLayerBuilder` → `http::server::LayerBuilder`
- `HTTPService` → `http::server::Service`
- `ResponseFuture` → `http::server::ResponseFuture`

Route and attribute extractors moved to `http::extractors`.

Before:

```rust
use opentelemetry_instrumentation_tower::HTTPLayerBuilder;

let layer = HTTPLayerBuilder::builder().build().unwrap();
```

After:

```rust
use opentelemetry_instrumentation_tower::http::server;

let layer = server::Layer::new();
```

#### Route extraction configuration

```rust
use opentelemetry_instrumentation_tower::http::{
    extractors::{NoRouteExtractor, PathExtractor},
    server::LayerBuilder,
};

// No route (default without axum feature) - span name: "GET"
let layer = LayerBuilder::builder()
    .with_route_extractor(NoRouteExtractor)
    .build()
    .unwrap();

// Path (strips query params) - span name: "GET /users/123"
let layer = LayerBuilder::builder()
    .with_route_extractor(PathExtractor)
    .build()
    .unwrap();

// Custom function - return Some(route) or None for method-only
let layer = LayerBuilder::builder()
    .with_route_extractor_fn(|req: &http::Request<_>| {
        Some(req.uri().path().to_owned())
    })
    .build()
    .unwrap();
```

## v0.18.0

Released 2026-Jul-28

### Added

* Added OpenTelemetry trace support
  [#431](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/431)
* Configurable route extraction with built-in extractors:
  [#528](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/528)
  - `NoRouteExtractor` - No route, safest for cardinality
  - `PathExtractor` - Uses the URL path without query params (e.g., `/users/123`)
  - `AxumMatchedPathExtractor` - Uses Axum's `MatchedPath` for route templates (requires `axum` feature)
  - `FnRouteExtractor` - Custom function-based extraction via `with_route_extractor_fn()`
* Default route extractor depends on features:
  - With `axum` feature: Uses `AxumMatchedPathExtractor` (route templates, low cardinality)
  - Without `axum` feature: Uses `NoRouteExtractor` (safest)
* If a route is extracted, the same value is used for both the `http.route` attribute and the tracing span name. If no route is extracted, the span name is the HTTP method only, per semantic conventions.

### Changed

* **BREAKING**: Removed public `with_meter()` method. The middleware now uses global meter and tracer providers by
  default via `opentelemetry::global::meter()` and `opentelemetry::global::tracer()`. The `with_meter()` method is
  retained as a non-public test utility to allow injecting custom meters without relying on global state.
  [#431](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/431)
* **BREAKING**: Renamed types. Use the new names:
    - `HTTPMetricsLayer` → `HTTPLayer`
    - `HTTPMetricsService` → `HTTPService`
    - `HTTPMetricsResponseFuture` → `ResponseFuture`
    - `HTTPMetricsLayerBuilder` → `HTTPLayerBuilder`
  [#431](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/431)
  [#714](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/714)
* **BREAKING**: Update default  `http.server.request.duration` histogram boundaries to OTel semantic conventions.
  [#525](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/525)
* **BREAKING**: Remove `with_request_duration_bounds` builder method.
  Alternate histogram bucket boundaries can be applied with the standard OpenTelemetry Views; see `examples` directory in crate for usage.
  [#525](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/525)

### Migration Guide

#### Route Extraction Configuration

```rust
use opentelemetry_instrumentation_tower::{
    HTTPLayerBuilder,
    NoRouteExtractor,
    PathExtractor,
};

// No route (default without axum feature) - span name: "GET"
let layer = HTTPLayerBuilder::builder()
    .with_route_extractor(NoRouteExtractor)
    .build()
    .unwrap();

// Path (strips query params) - span name: "GET /users/123"
let layer = HTTPLayerBuilder::builder()
    .with_route_extractor(PathExtractor)
    .build()
    .unwrap();

// Custom function - return Some(route) or None for method-only
let layer = HTTPLayerBuilder::builder()
    .with_route_extractor_fn(|req: &http::Request<_>| {
        Some(req.uri().path().to_owned())
    })
    .build()
    .unwrap();
```

#### API Changes

Before:

```rust
use opentelemetry_instrumentation_tower::HTTPMetricsLayerBuilder;

let layer = HTTPMetricsLayerBuilder::builder()
.with_meter(meter)
.build()
.unwrap();
```

After:

```rust
use opentelemetry_instrumentation_tower::HTTPLayer;

// Set global providers
global::set_meter_provider(meter_provider);
global::set_tracer_provider(tracer_provider); // for tracing support

// Then create the layer - simple API using global providers
let layer = HTTPLayer::new();
```

#### Type Name Changes

- Replace `HTTPMetricsLayerBuilder` with `HTTPLayerBuilder`
- Replace `HTTPMetricsLayer` with `HTTPLayer`
- Replace `HTTPMetricsService` with `HTTPService`
- Replace `HTTPMetricsResponseFuture` with `ResponseFuture`

## v0.17.0

### Changed

* Update to OpenTelemetry v0.31
  [#456](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/456)
* Migrate to use `opentelemetry-semantic-conventions` package for metric names and attribute keys instead of hardcoded
  strings
  [#435](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/435)
* Add dependency on otel semantic conventions crate and use constants from it instead of hardcoded attribute names. The
  values are unchanged
    - `HTTP_SERVER_ACTIVE_REQUESTS_METRIC` now uses `semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS`
    - `HTTP_SERVER_REQUEST_BODY_SIZE_METRIC` now uses `semconv::metric::HTTP_SERVER_REQUEST_BODY_SIZE`
    - `HTTP_SERVER_RESPONSE_BODY_SIZE_METRIC` now uses `semconv::metric::HTTP_SERVER_RESPONSE_BODY_SIZE`
    - `HTTP_SERVER_DURATION_METRIC` now uses `semconv::metric::HTTP_SERVER_REQUEST_DURATION`
* Update attribute keys to use semantic conventions constants:
    - `NETWORK_PROTOCOL_NAME_LABEL` now uses `semconv::attribute::NETWORK_PROTOCOL_NAME`
    - `HTTP_REQUEST_METHOD_LABEL` now uses `semconv::attribute::HTTP_REQUEST_METHOD`
    - `HTTP_ROUTE_LABEL` now uses `semconv::attribute::HTTP_ROUTE`
    - `HTTP_RESPONSE_STATUS_CODE_LABEL` now uses `semconv::attribute::HTTP_RESPONSE_STATUS_CODE`

### Added

* Add comprehensive test coverage for all HTTP server metrics with attribute validation
  [#435](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/435)

## v0.16.0

Initial release of OpenTelemetry Tower instrumentation middleware for HTTP metrics collection.
[#248](https://github.com/open-telemetry/opentelemetry-rust-contrib/pull/248)

### Added

* HTTP server metrics middleware for Tower-compatible services
* Support for Axum framework via `axum` feature flag
* Metrics collection for:
    - `http.server.request.duration` - Request duration histogram
    - `http.server.active_requests` - Active requests counter
    - `http.server.request.body.size` - Request body size histogram
    - `http.server.response.body.size` - Response body size histogram
* Configurable request duration histogram boundaries
* Custom request and response attribute extractors
* Automatic protocol version, HTTP method, URL scheme, and status code labeling
* Route extraction for Axum applications
