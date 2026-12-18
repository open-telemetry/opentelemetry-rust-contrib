# Tower OpenTelemetry HTTP Instrumentation Middleware

![OpenTelemetry — An observability framework for cloud-native software.][splash]

[splash]: https://raw.githubusercontent.com/open-telemetry/opentelemetry-rust/main/assets/logo-text.png

| Status    |                                              |
|-----------|----------------------------------------------|
| Stability | alpha                                        |
| Owners    | [Franco Posa](https://github.com/francoposa), [Jan Steinke](https://github.com/jan-xyz) |

[![Crates.io](https://img.shields.io/crates/v/opentelemetry-instrumentation-tower.svg)](https://crates.io/crates/opentelemetry-instrumentation-tower)
[![Documentation](https://docs.rs/opentelemetry-instrumentation-tower/badge.svg)](https://docs.rs/opentelemetry-instrumentation-tower)
[![License](https://img.shields.io/crates/l/opentelemetry-instrumentation-tower)](./LICENSE)
[![Slack](https://img.shields.io/badge/slack-@cncf/otel/rust-brightgreen.svg?logo=slack)](https://cloud-native.slack.com/archives/C03GDP0H023)

[OpenTelemetry](https://opentelemetry.io/) HTTP metrics and tracing middleware
for [Tower](https://docs.rs/tower)-compatible Rust HTTP servers and clients
(Axum, Hyper, reqwest, etc.). The middleware emits the standard `http.server.*`
and `http.client.*` metrics, which follow the
[HTTP metrics](https://opentelemetry.io/docs/specs/semconv/http/http-metrics/)
conventions, and a server or client span per request, which follows the
[HTTP spans](https://opentelemetry.io/docs/specs/semconv/http/http-spans/)
conventions. The goal is every `Required`, `Conditionally Required`, and
`Recommended` attribute that a Tower service can read. `Opt-In` attributes, such
as `http.request.header.<key>`, are not emitted by default. `client.port` has a
server builder switch, see [Client address](#client-address). Add the other
ones with `with_request_extractor` on the server or the client `LayerBuilder`.

## Query string redaction

The `url.query` attribute of the server span and the `url.full` attribute of the
client span hold the query string of the request, which can carry a credential.
The middleware therefore replaces the value of every query parameter that the
conventions name with `REDACTED`, and keeps the key: `fields=name&sig=REDACTED`.

The default keys are the ones that the
[`url.query` conventions](https://opentelemetry.io/docs/specs/semconv/registry/attributes/url/#url-query)
list:

- `X-Amz-Signature`
- `X-Amz-Credential`
- `X-Amz-Security-Token`
- `AWSAccessKeyId`
- `Signature`
- `sig`
- `X-Goog-Signature`

The client layer also replaces the user information of `url.full` with
`REDACTED:REDACTED`.

Use `with_sensitive_query_parameters` on the server or the client
`LayerBuilder` to name the keys yourself. The list replaces the default one, it
does not extend it, and an empty list disables redaction. Keys are matched
case-sensitively.

## Reported errors

The server and the client span carry `error.type` when a request ends with an
error. The duration and body size metrics carry the same `error.type`.

- On the server, a 5xx response sets `error.type` to the status code number as
  a string, for example `"500"`. A 2xx, 3xx or 4xx response carries no
  `error.type`. Per the HTTP span status rules, a 4xx is not a server error.
- On the client, a 4xx or 5xx response sets `error.type` to the status code
  number as a string, for example `"404"`. Per the HTTP span status rules, a
  4xx is an error for the client.
- An error from the inner service, returned before a status code exists, sets
  `error.type` to the Rust type name of that error, for example
  `"my_crate::MyError"`, obtained with `std::any::type_name`. On the client,
  the inner service is the transport, so a connection error is reported this
  way.

The middleware wraps an arbitrary Tower `Service` and has no knowledge of your
application's error types, so it can only report the two classifications it
can produce on its own: the HTTP status code once one exists, or the error's
Rust type name before one does. A status code always wins when one is
available, and it never substitutes exception detail for a status code that 
is already present.

To report a domain-specific error, for example `"payment_declined"`, add your
own attribute with `with_response_extractor` on the server or the client
`LayerBuilder`. Do not reuse the `error.type` key: on an error response, the
layer sets `error.type` to the status code after extractors run, so it
overwrites any `error.type` an extractor sets, instead use `myapp.error.type`.

## Client address

The server span carries `client.address`. The conventions define it as the
original client address behind all proxies, if it is known, and as the
immediate peer otherwise. Only your application knows which proxies it can
trust, so you pick the source with
`http::server::LayerBuilder::with_client_address_extractor`:

- `SocketAddressExtractor` is the default. It reports the host of the socket
  address of the immediate peer, which a client cannot spoof. A Tower `Service`
  does not see the socket, so the service in front must expose the peer
  address. With Axum, build the router with
  `Router::into_make_service_with_connect_info::<SocketAddr>()` and enable the
  `axum-connect-info` feature of this crate. Without the feature, or without a
  socket address in the request extensions, the attribute is not emitted.
- `ForwardedHeadersExtractor` reads the forwarded headers. It reports the first
  entry of `X-Forwarded-For`, then the first `for` directive of `Forwarded`,
  and falls back to the socket address. A chain of proxies appends one address
  per hop, so `X-Forwarded-For: 203.0.113.195, 70.41.3.18` reports
  `203.0.113.195`. The extractor removes the port and the IPv6 brackets, so
  `Forwarded: for="[2001:db8::1]:4711"` reports `2001:db8::1`.
- `with_client_address_extractor_fn` runs your own function. Use it to apply
  your trusted-proxy policy, for example with
  [`axum-client-ip`](https://docs.rs/axum-client-ip).

A client can send its own `X-Forwarded-For` and `Forwarded` values, and
`ForwardedHeadersExtractor` cannot tell a proxy-added entry from a spoofed one.
The extractor reports the first entry, which is the entry that the client
controls. Use it only when the proxy in front of your service meets all of
these conditions:

- The proxy removes the incoming values and writes its own value. A proxy that
  only appends its entry keeps the client's entry in the first place.
- The proxy does this for both `X-Forwarded-For` and `Forwarded`. The extractor
  reads `X-Forwarded-For` first, so a spoofed `X-Forwarded-For` wins over a
  clean `Forwarded`.
- The proxy removes every line of a repeated header. Several lines of one
  header form a single list, and the first line holds the first entry.
- Clients cannot reach your service without the proxy.

When your deployment keeps the incoming chains, use
`with_client_address_extractor_fn` with your own trusted-proxy policy, for
example one that walks the list from the right and skips your trusted proxies.
The
[MDN security notes for `X-Forwarded-For`](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/X-Forwarded-For#security_and_privacy_concerns)
and [RFC 7239, section 8.1](https://www.rfc-editor.org/rfc/rfc7239#section-8.1)
explain the background.

```rust
use opentelemetry_instrumentation_tower::http::extractors::ForwardedHeadersExtractor;
use opentelemetry_instrumentation_tower::http::server::LayerBuilder;

let layer = LayerBuilder::builder()
    .with_client_address_extractor(ForwardedHeadersExtractor)
    .build()
    .unwrap();
```

The
[HTTP server span conventions](https://opentelemetry.io/docs/specs/semconv/http/http-spans/#http-server-span)
mark `client.port` as `Opt-In`. Enable it with
`http::server::LayerBuilder::with_client_port(true)`. The port comes from the
same source as `client.address`, so `X-Forwarded-For: 203.0.113.195:4711`
reports `4711` with `ForwardedHeadersExtractor`. When that source has no port,
the span carries no `client.port`, even when the socket address has one.

## Server address

The server span carries `server.address` and `server.port`. The conventions
define them as the original host and port that the client addressed, so that
the client and the server report the same values. A reverse proxy can rewrite
the `Host` header and pass the original host in a forwarded header. Only your
application knows whether such a proxy is in front of it, so you pick the
source with `http::server::LayerBuilder::with_server_address_extractor`:

- `AuthorityExtractor` is the default. It reads the host and port of the
  request target when it is in absolute form, and of the `Host` header
  otherwise. Hyper puts the HTTP/2 and HTTP/3 `:authority` pseudo-header into
  the request target, so this covers all HTTP versions.
- `ForwardedHostExtractor` reads the forwarded headers. It reports the first
  `host` directive of `Forwarded`, then the first entry of `X-Forwarded-Host`,
  and falls back to `AuthorityExtractor`. This is the order of the
  conventions. The extractor removes the IPv6 brackets, so
  `X-Forwarded-Host: [2001:db8::1]:8443` reports `2001:db8::1` and port `8443`.
- `with_server_address_extractor_fn` runs your own function. Use it to apply
  your trusted-proxy policy.

A client can send its own `Forwarded` and `X-Forwarded-Host` values, and
`ForwardedHostExtractor` cannot tell a proxy-added value from a spoofed one.
Use it only when the proxy in front of your service meets the same conditions
as for `ForwardedHeadersExtractor` in [Client address](#client-address), for
both `Forwarded` and `X-Forwarded-Host`.

```rust
use opentelemetry_instrumentation_tower::http::extractors::ForwardedHostExtractor;
use opentelemetry_instrumentation_tower::http::server::LayerBuilder;

let layer = LayerBuilder::builder()
    .with_server_address_extractor(ForwardedHostExtractor)
    .build()
    .unwrap();
```

When the source has no port, the span carries no `server.port`.

## Quick start

With the default `axum` feature, applying the server middleware is a single
layer call:

```rust
use axum::{routing::get, Router};
use opentelemetry_instrumentation_tower::http;

let app: Router = Router::new()
    .route("/", get(|| async { "hello" }))
    // Apply *after* the routes so the matched route template is available.
    .layer(http::server::Layer::new());
```

Instrument an outgoing client stack:

```rust
use opentelemetry_instrumentation_tower::http;
use tower::ServiceBuilder;

let client = ServiceBuilder::new()
    .layer(http::client::Layer::new())
    .service(inner_client);
```

See the [API documentation](https://docs.rs/opentelemetry-instrumentation-tower)
for emitted metrics, span attributes, customization via the layer builders, and
cardinality guidance.

## Examples

Runnable examples (Axum server, Hyper server, Hyper client, reqwest client,
custom route extractor) live in the [`examples/`](./examples) directory. They
pin specific OpenTelemetry crate versions and may need adjustments when those
versions change.

## Changelog

See [CHANGELOG.md](./CHANGELOG.md) for release history.
