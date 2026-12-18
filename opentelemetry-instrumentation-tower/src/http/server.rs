//! HTTP server instrumentation layer.
//!
//! Produces a `SpanKind::Server` span and the standard HTTP server metrics for
//! every incoming request, extracting the parent context from request headers.

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use opentelemetry::global::{self, BoxedTracer};
use opentelemetry::metrics::{Histogram, Meter, MeterProvider, NoopMeterProvider, UpDownCounter};
use opentelemetry::trace::noop::NoopTracerProvider;
use opentelemetry::trace::{SpanKind, Status, TraceContextExt, Tracer, TracerProvider};
use opentelemetry::Context as OtelContext;
use opentelemetry::InstrumentationScope;
use opentelemetry::KeyValue;
use opentelemetry_http::HeaderExtractor;
use opentelemetry_semantic_conventions as semconv;
use opentelemetry_semantic_conventions::attribute::{
    CLIENT_ADDRESS, CLIENT_PORT, ERROR_TYPE, SERVER_ADDRESS, SERVER_PORT,
};
use pin_project_lite::pin_project;
use tower_layer::Layer as TowerLayer;
use tower_service::Service as TowerService;

use crate::common::attributes::{
    error_type_kv, method_kv, redact_query, split_and_format_protocol_version, url_scheme_kv,
    DEFAULT_SENSITIVE_QUERY_PARAMETERS,
};
use crate::http::extractors::{
    AuthorityExtractor, ClientAddress, ClientAddressExtractor, DefaultRouteExtractor,
    FnClientAddressExtractor, FnServerAddressExtractor, NoOpExtractor, RequestAttributeExtractor,
    ResponseAttributeExtractor, RouteExtractor, ServerAddress, ServerAddressExtractor,
    SocketAddressExtractor,
};
use crate::Result;

const HTTP_SERVER_DURATION_UNIT: &str = "s";

const OTEL_DEFAULT_HTTP_SERVER_DURATION_BOUNDS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

const HTTP_SERVER_ACTIVE_REQUESTS_UNIT: &str = "{request}";

const HTTP_SERVER_REQUEST_BODY_SIZE_UNIT: &str = "By";

const HTTP_SERVER_RESPONSE_BODY_SIZE_UNIT: &str = "By";

/// State scoped to the entire middleware [`Layer`].
struct LayerState {
    server_request_duration: Histogram<f64>,
    server_active_requests: UpDownCounter<i64>,
    server_request_body_size: Histogram<u64>,
    server_response_body_size: Histogram<u64>,
    sensitive_query_parameters: Box<[Cow<'static, str>]>,
    client_port_enabled: bool,
}

#[derive(Clone)]
/// [`tower_service::Service`] produced by [`Layer`].
pub struct Service<
    S,
    RouteExt = DefaultRouteExtractor,
    ReqExt = NoOpExtractor,
    ResExt = NoOpExtractor,
    ClientExt = SocketAddressExtractor,
    ServerExt = AuthorityExtractor,
> {
    state: Arc<LayerState>,
    route_extractor: RouteExt,
    request_extractor: ReqExt,
    response_extractor: ResExt,
    client_address_extractor: ClientExt,
    server_address_extractor: ServerExt,
    inner_service: S,
    tracer: Arc<BoxedTracer>,
}

#[derive(Clone)]
/// [`tower_layer::Layer`] which applies OpenTelemetry HTTP server metrics and tracing.
pub struct Layer<
    RouteExt = DefaultRouteExtractor,
    ReqExt = NoOpExtractor,
    ResExt = NoOpExtractor,
    ClientExt = SocketAddressExtractor,
    ServerExt = AuthorityExtractor,
> {
    state: Arc<LayerState>,
    route_extractor: RouteExt,
    request_extractor: ReqExt,
    response_extractor: ResExt,
    client_address_extractor: ClientExt,
    server_address_extractor: ServerExt,
    tracer: Arc<BoxedTracer>,
}

impl Layer {
    /// Create a new HTTP server layer with default configuration using global providers.
    pub fn new() -> Self {
        LayerBuilder::builder().build().unwrap()
    }
}

impl Default for Layer {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for the HTTP server [`Layer`].
pub struct LayerBuilder<
    RouteExt = DefaultRouteExtractor,
    ReqExt = NoOpExtractor,
    ResExt = NoOpExtractor,
    ClientExt = SocketAddressExtractor,
    ServerExt = AuthorityExtractor,
> {
    tracer: Option<Arc<BoxedTracer>>,
    meter: Option<Meter>,
    tracing_enabled: bool,
    metrics_enabled: bool,
    req_dur_bounds: Option<Vec<f64>>,
    sensitive_query_parameters: Option<Vec<Cow<'static, str>>>,
    client_port_enabled: bool,
    route_extractor: RouteExt,
    request_extractor: ReqExt,
    response_extractor: ResExt,
    client_address_extractor: ClientExt,
    server_address_extractor: ServerExt,
}

impl LayerBuilder {
    pub fn builder() -> Self {
        LayerBuilder {
            tracer: None,
            meter: None,
            tracing_enabled: true,
            metrics_enabled: true,
            req_dur_bounds: Some(Vec::from(OTEL_DEFAULT_HTTP_SERVER_DURATION_BOUNDS)),
            sensitive_query_parameters: None,
            client_port_enabled: false,
            route_extractor: DefaultRouteExtractor::default(),
            request_extractor: NoOpExtractor,
            response_extractor: NoOpExtractor,
            client_address_extractor: SocketAddressExtractor,
            server_address_extractor: AuthorityExtractor,
        }
    }
}

impl<RouteExt, ReqExt, ResExt, ClientExt, ServerExt>
    LayerBuilder<RouteExt, ReqExt, ResExt, ClientExt, ServerExt>
{
    /// Set a custom route extractor.
    ///
    /// The route extractor determines how the route is extracted from requests.
    /// The extracted route is used for:
    /// - Span names: `"{method} {route}"` or just `"{method}"` if no route
    /// - The `http.route` metric attribute
    ///
    /// See [`RouteExtractor`] for details on implementing custom extractors.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_route_extractor(PathExtractor)
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_route_extractor<NewRoute>(
        self,
        extractor: NewRoute,
    ) -> LayerBuilder<NewRoute, ReqExt, ResExt, ClientExt, ServerExt> {
        LayerBuilder {
            tracer: self.tracer,
            meter: self.meter,
            tracing_enabled: self.tracing_enabled,
            metrics_enabled: self.metrics_enabled,
            req_dur_bounds: self.req_dur_bounds,
            sensitive_query_parameters: self.sensitive_query_parameters,
            client_port_enabled: self.client_port_enabled,
            route_extractor: extractor,
            request_extractor: self.request_extractor,
            response_extractor: self.response_extractor,
            client_address_extractor: self.client_address_extractor,
            server_address_extractor: self.server_address_extractor,
        }
    }

    /// Convenience method to set a function-based route extractor.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_route_extractor_fn(|req: &http::Request<_>| {
    ///         // Return Some(route) or None for method-only
    ///         Some(req.uri().path().to_owned())
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_route_extractor_fn<F, B>(
        self,
        f: F,
    ) -> LayerBuilder<
        crate::http::extractors::FnRouteExtractor<F>,
        ReqExt,
        ResExt,
        ClientExt,
        ServerExt,
    >
    where
        F: Fn(&http::Request<B>) -> Option<String> + Clone + Send + Sync + 'static,
    {
        self.with_route_extractor(crate::http::extractors::FnRouteExtractor::new(f))
    }

    /// Set a request attribute extractor.
    pub fn with_request_extractor<NewReqExt, B>(
        self,
        extractor: NewReqExt,
    ) -> LayerBuilder<RouteExt, NewReqExt, ResExt, ClientExt, ServerExt>
    where
        NewReqExt: RequestAttributeExtractor<B>,
    {
        LayerBuilder {
            tracer: self.tracer,
            meter: self.meter,
            tracing_enabled: self.tracing_enabled,
            metrics_enabled: self.metrics_enabled,
            req_dur_bounds: self.req_dur_bounds,
            sensitive_query_parameters: self.sensitive_query_parameters,
            client_port_enabled: self.client_port_enabled,
            route_extractor: self.route_extractor,
            request_extractor: extractor,
            response_extractor: self.response_extractor,
            client_address_extractor: self.client_address_extractor,
            server_address_extractor: self.server_address_extractor,
        }
    }

    /// Set a response attribute extractor.
    pub fn with_response_extractor<NewResExt, B>(
        self,
        extractor: NewResExt,
    ) -> LayerBuilder<RouteExt, ReqExt, NewResExt, ClientExt, ServerExt>
    where
        NewResExt: ResponseAttributeExtractor<B>,
    {
        LayerBuilder {
            tracer: self.tracer,
            meter: self.meter,
            tracing_enabled: self.tracing_enabled,
            metrics_enabled: self.metrics_enabled,
            req_dur_bounds: self.req_dur_bounds,
            sensitive_query_parameters: self.sensitive_query_parameters,
            client_port_enabled: self.client_port_enabled,
            route_extractor: self.route_extractor,
            request_extractor: self.request_extractor,
            response_extractor: extractor,
            client_address_extractor: self.client_address_extractor,
            server_address_extractor: self.server_address_extractor,
        }
    }

    /// Convenience method to set a function-based request extractor.
    pub fn with_request_extractor_fn<F, B>(
        self,
        f: F,
    ) -> LayerBuilder<
        RouteExt,
        crate::http::extractors::FnRequestExtractor<F>,
        ResExt,
        ClientExt,
        ServerExt,
    >
    where
        F: Fn(&http::Request<B>) -> Vec<KeyValue> + Clone + Send + Sync + 'static,
    {
        self.with_request_extractor(crate::http::extractors::FnRequestExtractor::new(f))
    }

    /// Convenience method to set a function-based response extractor.
    pub fn with_response_extractor_fn<F, B>(
        self,
        f: F,
    ) -> LayerBuilder<
        RouteExt,
        ReqExt,
        crate::http::extractors::FnResponseExtractor<F>,
        ClientExt,
        ServerExt,
    >
    where
        F: Fn(&http::Response<B>) -> Vec<KeyValue> + Clone + Send + Sync + 'static,
    {
        self.with_response_extractor(crate::http::extractors::FnResponseExtractor::new(f))
    }

    /// Set the client address extractor.
    ///
    /// The extractor decides where the `client.address` and `client.port`
    /// attributes come from. The default is [`SocketAddressExtractor`], which
    /// reports the immediate peer. See [`ClientAddressExtractor`] for the other
    /// choices.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_client_address_extractor(ForwardedHeadersExtractor)
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_client_address_extractor<NewClientExt>(
        self,
        extractor: NewClientExt,
    ) -> LayerBuilder<RouteExt, ReqExt, ResExt, NewClientExt, ServerExt> {
        LayerBuilder {
            tracer: self.tracer,
            meter: self.meter,
            tracing_enabled: self.tracing_enabled,
            metrics_enabled: self.metrics_enabled,
            req_dur_bounds: self.req_dur_bounds,
            sensitive_query_parameters: self.sensitive_query_parameters,
            client_port_enabled: self.client_port_enabled,
            route_extractor: self.route_extractor,
            request_extractor: self.request_extractor,
            response_extractor: self.response_extractor,
            client_address_extractor: extractor,
            server_address_extractor: self.server_address_extractor,
        }
    }

    /// Convenience method to set a function-based client address extractor.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_client_address_extractor_fn(|req: &http::Request<_>| {
    ///         // Apply your trusted-proxy policy here.
    ///         my_trusted_client_address(req)
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_client_address_extractor_fn<F, B>(
        self,
        f: F,
    ) -> LayerBuilder<RouteExt, ReqExt, ResExt, FnClientAddressExtractor<F>, ServerExt>
    where
        F: Fn(&http::Request<B>) -> Option<ClientAddress> + Clone + Send + Sync + 'static,
    {
        self.with_client_address_extractor(FnClientAddressExtractor::new(f))
    }

    /// Set the server address extractor.
    ///
    /// The extractor decides where the `server.address` and `server.port`
    /// attributes come from. The default is [`AuthorityExtractor`], which reads
    /// the request target and the `Host` header. See [`ServerAddressExtractor`]
    /// for the other choices.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_server_address_extractor(ForwardedHostExtractor)
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_server_address_extractor<NewServerExt>(
        self,
        extractor: NewServerExt,
    ) -> LayerBuilder<RouteExt, ReqExt, ResExt, ClientExt, NewServerExt> {
        LayerBuilder {
            tracer: self.tracer,
            meter: self.meter,
            tracing_enabled: self.tracing_enabled,
            metrics_enabled: self.metrics_enabled,
            req_dur_bounds: self.req_dur_bounds,
            sensitive_query_parameters: self.sensitive_query_parameters,
            client_port_enabled: self.client_port_enabled,
            route_extractor: self.route_extractor,
            request_extractor: self.request_extractor,
            response_extractor: self.response_extractor,
            client_address_extractor: self.client_address_extractor,
            server_address_extractor: extractor,
        }
    }

    /// Convenience method to set a function-based server address extractor.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_server_address_extractor_fn(|req: &http::Request<_>| {
    ///         // Apply your trusted-proxy policy here.
    ///         my_trusted_server_address(req)
    ///     })
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_server_address_extractor_fn<F, B>(
        self,
        f: F,
    ) -> LayerBuilder<RouteExt, ReqExt, ResExt, ClientExt, FnServerAddressExtractor<F>>
    where
        F: Fn(&http::Request<B>) -> Option<ServerAddress> + Clone + Send + Sync + 'static,
    {
        self.with_server_address_extractor(FnServerAddressExtractor::new(f))
    }

    pub fn build(self) -> Result<Layer<RouteExt, ReqExt, ResExt, ClientExt, ServerExt>> {
        let req_dur_bounds = self
            .req_dur_bounds
            .unwrap_or_else(|| Vec::from(OTEL_DEFAULT_HTTP_SERVER_DURATION_BOUNDS));

        let tracer = if self.tracing_enabled {
            self.tracer
                .unwrap_or_else(|| Arc::new(global::tracer_with_scope(instrumentation_scope())))
        } else {
            Arc::new(BoxedTracer::new(Box::new(
                NoopTracerProvider::new().tracer_with_scope(instrumentation_scope()),
            )))
        };

        let meter: Meter = if self.metrics_enabled {
            self.meter
                .unwrap_or_else(|| global::meter_with_scope(instrumentation_scope()))
        } else {
            NoopMeterProvider::new().meter_with_scope(instrumentation_scope())
        };

        let sensitive_query_parameters: Box<[Cow<'static, str>]> =
            match self.sensitive_query_parameters {
                Some(parameters) => parameters.into(),
                None => DEFAULT_SENSITIVE_QUERY_PARAMETERS
                    .iter()
                    .map(|parameter| Cow::Borrowed(*parameter))
                    .collect(),
            };

        Ok(Layer {
            state: Arc::from(make_state(
                meter,
                req_dur_bounds,
                sensitive_query_parameters,
                self.client_port_enabled,
            )),
            route_extractor: self.route_extractor,
            request_extractor: self.request_extractor,
            response_extractor: self.response_extractor,
            client_address_extractor: self.client_address_extractor,
            server_address_extractor: self.server_address_extractor,
            tracer,
        })
    }

    /// Set the query parameter keys whose values the layer redacts in
    /// `url.query`.
    ///
    /// The list replaces the default one, which holds the keys that the
    /// semantic conventions name. It does not extend it. An empty list disables
    /// redaction. Keys are matched case-sensitively.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let layer = LayerBuilder::builder()
    ///     .with_sensitive_query_parameters(["sig", "token"])
    ///     .build()
    ///     .unwrap();
    /// ```
    pub fn with_sensitive_query_parameters<I, P>(mut self, parameters: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<str>,
    {
        self.sensitive_query_parameters = Some(
            parameters
                .into_iter()
                .map(|parameter| Cow::Owned(parameter.as_ref().to_owned()))
                .collect(),
        );
        self
    }

    /// Enable or disable the `client.port` attribute on the server span.
    ///
    /// The attribute is disabled by default, because the HTTP span conventions
    /// mark it as `Opt-In`. The port comes from the same source as
    /// `client.address`. When that source has no port, the span carries no
    /// `client.port`.
    pub fn with_client_port(mut self, enabled: bool) -> Self {
        self.client_port_enabled = enabled;
        self
    }

    /// Enable or disable trace collection for this layer.
    ///
    /// Tracing is enabled by default. When disabled, the layer records no
    /// spans, but context propagation is unaffected: incoming trace headers
    /// are still extracted and the current context still flows to the inner
    /// service.
    pub fn with_tracing(mut self, enabled: bool) -> Self {
        self.tracing_enabled = enabled;
        self
    }

    /// Enable or disable metrics collection for this layer.
    ///
    /// Metrics are enabled by default. When disabled, the layer records no
    /// HTTP server metrics.
    pub fn with_metrics(mut self, enabled: bool) -> Self {
        self.metrics_enabled = enabled;
        self
    }

    #[cfg(test)]
    fn with_tracer_provider<P>(mut self, tracer_provider: P) -> Self
    where
        P: TracerProvider,
        P::Tracer: opentelemetry::global::ObjectSafeTracer + Send + Sync + 'static,
    {
        self.tracer = Some(Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer_with_scope(instrumentation_scope()),
        ))));
        self
    }

    #[cfg(test)]
    fn with_meter_provider(mut self, meter_provider: impl MeterProvider) -> Self {
        self.meter = Some(meter_provider.meter_with_scope(instrumentation_scope()));
        self
    }
}

fn instrumentation_scope() -> InstrumentationScope {
    InstrumentationScope::builder(crate::INSTRUMENTATION_NAME)
        .with_version(env!("CARGO_PKG_VERSION"))
        .with_schema_url(opentelemetry_semantic_conventions::SCHEMA_URL)
        .build()
}

fn make_state(
    meter: Meter,
    req_dur_bounds: Vec<f64>,
    sensitive_query_parameters: Box<[Cow<'static, str>]>,
    client_port_enabled: bool,
) -> LayerState {
    LayerState {
        server_request_duration: meter
            .f64_histogram(Cow::from(semconv::metric::HTTP_SERVER_REQUEST_DURATION))
            .with_description("Duration of HTTP server requests.")
            .with_unit(Cow::from(HTTP_SERVER_DURATION_UNIT))
            .with_boundaries(req_dur_bounds)
            .build(),
        server_active_requests: meter
            .i64_up_down_counter(Cow::from(semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS))
            .with_description("Number of active HTTP server requests.")
            .with_unit(Cow::from(HTTP_SERVER_ACTIVE_REQUESTS_UNIT))
            .build(),
        server_request_body_size: meter
            .u64_histogram(semconv::metric::HTTP_SERVER_REQUEST_BODY_SIZE)
            .with_description("Size of HTTP server request bodies.")
            .with_unit(HTTP_SERVER_REQUEST_BODY_SIZE_UNIT)
            .build(),
        server_response_body_size: meter
            .u64_histogram(semconv::metric::HTTP_SERVER_RESPONSE_BODY_SIZE)
            .with_description("Size of HTTP server response bodies.")
            .with_unit(HTTP_SERVER_RESPONSE_BODY_SIZE_UNIT)
            .build(),
        sensitive_query_parameters,
        client_port_enabled,
    }
}

impl<S, RouteExt, ReqExt, ResExt, ClientExt, ServerExt> TowerLayer<S>
    for Layer<RouteExt, ReqExt, ResExt, ClientExt, ServerExt>
where
    RouteExt: Clone,
    ReqExt: Clone,
    ResExt: Clone,
    ClientExt: Clone,
    ServerExt: Clone,
{
    type Service = Service<S, RouteExt, ReqExt, ResExt, ClientExt, ServerExt>;

    fn layer(&self, service: S) -> Self::Service {
        Service {
            state: self.state.clone(),
            route_extractor: self.route_extractor.clone(),
            request_extractor: self.request_extractor.clone(),
            response_extractor: self.response_extractor.clone(),
            client_address_extractor: self.client_address_extractor.clone(),
            server_address_extractor: self.server_address_extractor.clone(),
            inner_service: service,
            tracer: self.tracer.clone(),
        }
    }
}

/// Request data extracted before the inner service call.
/// This data is needed for metrics and span finalization after the response is received.
struct RequestData {
    duration_start: Instant,
    req_body_size: Option<u64>,

    protocol_name_kv: KeyValue,
    protocol_version_kv: Option<KeyValue>,
    url_scheme_kv: KeyValue,
    method_kv: KeyValue,
    route_kv_opt: Option<KeyValue>,

    custom_request_attributes: Vec<KeyValue>,
}

/// Counts a request in `http.server.active_requests` for as long as it is alive.
///
/// The decrement runs on drop, so it also happens when the response future is
/// cancelled or finalization panics.
///
/// Also ends the span on drop. If finalization did not complete, records the
/// request duration with the request attributes and `error.type`.
struct RequestGuard {
    layer_state: Arc<LayerState>,
    attributes: [KeyValue; 2],
    otel_cx: OtelContext,
    duration_start: Instant,
    duration_attributes: Vec<KeyValue>,
    completed: bool,
}

impl RequestGuard {
    fn new(layer_state: Arc<LayerState>, otel_cx: OtelContext, data: &RequestData) -> Self {
        let attributes = [data.url_scheme_kv.clone(), data.method_kv.clone()];
        let mut duration_attributes = Vec::with_capacity(
            3 + data.protocol_version_kv.is_some() as usize
                + data.route_kv_opt.is_some() as usize
                + data.custom_request_attributes.len(),
        );
        duration_attributes.push(data.protocol_name_kv.clone());
        duration_attributes.push(data.url_scheme_kv.clone());
        duration_attributes.push(data.method_kv.clone());
        duration_attributes.extend(data.protocol_version_kv.clone());
        duration_attributes.extend(data.route_kv_opt.clone());
        duration_attributes.extend(data.custom_request_attributes.clone());
        layer_state.server_active_requests.add(1, &attributes);
        Self {
            layer_state,
            attributes,
            otel_cx,
            duration_start: data.duration_start,
            duration_attributes,
            completed: false,
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.layer_state
            .server_active_requests
            .add(-1, &self.attributes);
        let span = self.otel_cx.span();
        if !self.completed {
            let error_type = if std::thread::panicking() {
                "panic"
            } else {
                "cancelled"
            };
            let error = KeyValue::new(ERROR_TYPE, error_type);
            span.set_attribute(error.clone());
            span.set_status(Status::error(error_type));
            self.duration_attributes.push(error);
            let _guard = self.otel_cx.clone().attach();
            self.layer_state.server_request_duration.record(
                self.duration_start.elapsed().as_secs_f64(),
                &self.duration_attributes,
            );
        }
        span.end();
    }
}

struct RequestFinalization<ResExt> {
    request_data: RequestData,
    layer_state: Arc<LayerState>,
    response_extractor: ResExt,
    active_request_guard: RequestGuard,
}

pin_project! {
    /// Future returned by the server [`Service`].
    ///
    /// This is a concrete future that avoids heap allocation by embedding the
    /// inner service future directly, rather than using `Pin<Box<dyn Future>>`.
    pub struct ResponseFuture<F, ResExt> {
        #[pin]
        inner: F,
        otel_cx: OtelContext,
        finalization: Option<RequestFinalization<ResExt>>,
    }
}

impl<F, ResBody, E, ResExt> Future for ResponseFuture<F, ResExt>
where
    F: Future<Output = std::result::Result<http::Response<ResBody>, E>>,
    E: std::fmt::Debug,
    ResBody: http_body::Body,
    ResExt: ResponseAttributeExtractor<ResBody>,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let _guard = this.otel_cx.clone().attach();
        let result = std::task::ready!(this.inner.poll(cx));
        if let Some(RequestFinalization {
            request_data,
            layer_state,
            response_extractor,
            mut active_request_guard,
        }) = this.finalization.take()
        {
            finalize_request(&result, request_data, &layer_state, &response_extractor);
            active_request_guard.completed = true;
        }
        Poll::Ready(result)
    }
}

impl<S, ReqBody, ResBody, RouteExt, ReqExt, ResExt, ClientExt, ServerExt>
    TowerService<http::Request<ReqBody>>
    for Service<S, RouteExt, ReqExt, ResExt, ClientExt, ServerExt>
where
    S: TowerService<http::Request<ReqBody>, Response = http::Response<ResBody>>,
    S::Future: Send,
    S::Error: std::fmt::Debug,
    ResBody: http_body::Body,
    RouteExt: RouteExtractor<ReqBody>,
    ReqExt: RequestAttributeExtractor<ReqBody>,
    ResExt: ResponseAttributeExtractor<ResBody>,
    ClientExt: ClientAddressExtractor<ReqBody>,
    ServerExt: ServerAddressExtractor<ReqBody>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future, ResExt>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        self.inner_service.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<ReqBody>) -> Self::Future {
        let duration_start = Instant::now();

        let headers = req.headers();
        let content_length = headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());

        let (protocol, version) = split_and_format_protocol_version(req.version());
        let protocol_name_kv = KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_NAME, protocol);
        let protocol_version_kv =
            version.map(|v| KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, v));

        let url_scheme_kv = url_scheme_kv(req.uri());

        let method = req.method().as_str().to_owned();
        let method_kv = method_kv(req.method());

        // Extract route using the configured extractor
        let route = self.route_extractor.extract_route(&req);
        let route_kv_opt = route
            .as_ref()
            .map(|r| KeyValue::new(semconv::attribute::HTTP_ROUTE, r.clone()));

        // Build span name: "{method} {route}" or just "{method}"
        let span_name = match &route {
            Some(r) => format!("{} {}", method, r),
            None => method.clone(),
        };

        // Extract custom request attributes
        let custom_request_attributes = self.request_extractor.extract_attributes(&req);

        // Extract the context from the incoming request headers
        let parent_cx = global::get_text_map_propagator(|propagator| {
            propagator.extract(&HeaderExtractor(req.headers()))
        });

        let mut span_attributes = vec![
            KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, method.clone()),
            url_scheme_kv.clone(),
            KeyValue::new(semconv::attribute::URL_PATH, req.uri().path().to_string()),
        ];
        span_attributes.extend(protocol_version_kv.clone());

        if let Some(query) = req.uri().query() {
            span_attributes.push(KeyValue::new(
                semconv::attribute::URL_QUERY,
                redact_query(query, &self.state.sensitive_query_parameters).into_owned(),
            ));
        }

        if let Some(user_agent) = req
            .headers()
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
        {
            span_attributes.push(KeyValue::new(
                semconv::attribute::USER_AGENT_ORIGINAL,
                user_agent.to_string(),
            ));
        }

        // From the semantic convention: `client.address` SHOULD represent the
        // client address behind any intermediaries, for example proxies, if it's
        // available. Only the application knows which intermediaries it can
        // trust, so the client address extractor decides the source.
        if let Some(client) = self.client_address_extractor.extract_client_address(&req) {
            span_attributes.push(KeyValue::new(CLIENT_ADDRESS, client.address));
            // From the semantic convention: `client.port` is Opt-In, and it is
            // "the port of whichever client was captured in `client.address`".
            if let Some(port) = client.port.filter(|_| self.state.client_port_enabled) {
                span_attributes.push(KeyValue::new(CLIENT_PORT, i64::from(port)));
            }
        }

        // From the semantic convention: `server.address` and `server.port`
        // capture the original host and port. Only the application knows
        // whether a proxy in front of it rewrites the `Host` header, so the
        // server address extractor decides the source.
        if let Some(server) = self.server_address_extractor.extract_server_address(&req) {
            span_attributes.push(KeyValue::new(SERVER_ADDRESS, server.address));
            if let Some(port) = server.port {
                span_attributes.push(KeyValue::new(SERVER_PORT, i64::from(port)));
            }
        }

        if let Some(r) = &route {
            span_attributes.push(KeyValue::new(semconv::attribute::HTTP_ROUTE, r.clone()));
        }

        span_attributes.extend(custom_request_attributes.clone());

        let span = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Server)
            .with_attributes(span_attributes)
            .start_with_context(self.tracer.as_ref(), &parent_cx);

        let cx = parent_cx.with_span(span);

        let request_data = RequestData {
            duration_start,
            req_body_size: content_length,
            protocol_name_kv,
            protocol_version_kv,
            url_scheme_kv,
            method_kv,
            route_kv_opt,
            custom_request_attributes,
        };
        let active_request_guard = RequestGuard::new(self.state.clone(), cx.clone(), &request_data);

        let layer_state = self.state.clone();
        let response_extractor = self.response_extractor.clone();

        // The inner service can do work in `call` before it returns its future,
        // for example a middleware that logs or starts a span. That work belongs
        // to the request, so it runs in the request context.
        let inner_future = {
            let _guard = cx.clone().attach();
            self.inner_service.call(req)
        };

        ResponseFuture {
            inner: inner_future,
            otel_cx: cx,
            finalization: Some(RequestFinalization {
                request_data,
                layer_state,
                response_extractor,
                active_request_guard,
            }),
        }
    }
}

/// Finalizes the request by updating the span and recording metrics after the response is received.
fn finalize_request<ResBody, E, ResExt>(
    result: &std::result::Result<http::Response<ResBody>, E>,
    request_data: RequestData,
    layer_state: &Arc<LayerState>,
    response_extractor: &ResExt,
) where
    ResBody: http_body::Body,
    ResExt: ResponseAttributeExtractor<ResBody>,
    E: std::fmt::Debug,
{
    let RequestData {
        duration_start,
        req_body_size,
        protocol_name_kv,
        protocol_version_kv,
        url_scheme_kv,
        method_kv,
        route_kv_opt,
        custom_request_attributes,
    } = request_data;

    let cx = OtelContext::current();
    let span = cx.span();

    match result {
        Ok(response) => {
            let http_status = response.status();
            let status_code_kv = KeyValue::new(
                semconv::attribute::HTTP_RESPONSE_STATUS_CODE,
                i64::from(http_status.as_u16()),
            );

            // Extract custom response attributes (empty/non-allocating for NoOp).
            let custom_response_attributes = response_extractor.extract_attributes(response);

            // Update span
            span.set_attribute(status_code_kv.clone());
            for attr in &custom_response_attributes {
                span.set_attribute(attr.clone());
            }

            // From the semantic convention: For HTTP status codes in the 4xx range
            // span status MUST be left unset in case of SpanKind.SERVER and SHOULD
            // be set to Error in case of SpanKind.CLIENT.
            // For HTTP status codes in the 5xx range, as well as any other code the
            // client failed to interpret, span status SHOULD be set to Error.
            let error_type_kv = if http_status.is_server_error() {
                let error_type_kv = error_type_kv(http_status);
                span.set_attribute(error_type_kv.clone());
                // From the semantic convention:
                // Don’t set the span status description if the reason can be
                // inferred from http.response.status_code.
                span.set_status(Status::error(""));
                Some(error_type_kv)
            } else {
                None
            };

            // Build label superset by moving owned values where possible.
            let cap = 5
                + error_type_kv.is_some() as usize
                + route_kv_opt.is_some() as usize
                + custom_request_attributes.len()
                + custom_response_attributes.len();
            let mut label_superset = Vec::with_capacity(cap);
            label_superset.push(protocol_name_kv);
            label_superset.extend(protocol_version_kv);
            label_superset.push(url_scheme_kv);
            label_superset.push(method_kv);
            label_superset.push(status_code_kv);
            if let Some(route_kv) = route_kv_opt {
                label_superset.push(route_kv);
            }
            if let Some(error_type_kv) = error_type_kv {
                label_superset.push(error_type_kv);
            }
            // Move (not clone) the custom attribute Vecs into the label set.
            label_superset.extend(custom_request_attributes);
            label_superset.extend(custom_response_attributes);

            layer_state
                .server_request_duration
                .record(duration_start.elapsed().as_secs_f64(), &label_superset);

            if let Some(req_content_length) = req_body_size {
                layer_state
                    .server_request_body_size
                    .record(req_content_length, &label_superset);
            }

            if let Some(resp_content_length) = response.body().size_hint().exact() {
                layer_state
                    .server_response_body_size
                    .record(resp_content_length, &label_superset);
            }
        }
        Err(error) => {
            // From the semantic convention: If the request fails with an error
            // before response status code was sent or received, error.type
            // SHOULD be set to exception type (its fully-qualified class name,
            // if applicable) or a component-specific low cardinality error identifier.
            let error_type_kv = KeyValue::new(ERROR_TYPE, std::any::type_name::<E>());

            // Mark span as error
            span.set_attribute(error_type_kv.clone());
            span.set_status(Status::error(format!("{:?}", error)));

            // Still record duration metric (without status code).
            let mut label_superset = Vec::with_capacity(
                4 + protocol_version_kv.is_some() as usize
                    + route_kv_opt.is_some() as usize
                    + custom_request_attributes.len(),
            );
            label_superset.push(protocol_name_kv);
            label_superset.push(url_scheme_kv);
            label_superset.push(method_kv);
            label_superset.push(error_type_kv);
            label_superset.extend(protocol_version_kv);
            label_superset.extend(route_kv_opt);
            label_superset.extend(custom_request_attributes);

            layer_state
                .server_request_duration
                .record(duration_start.elapsed().as_secs_f64(), &label_superset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::http::extractors::{
        ForwardedHeadersExtractor, ForwardedHostExtractor, NoRouteExtractor, PathExtractor,
    };
    use crate::Error;
    #[cfg(feature = "axum-connect-info")]
    use axum::extract::connect_info::ConnectInfo;
    #[cfg(feature = "axum-connect-info")]
    use std::net::SocketAddr;

    use http::{Request, Response, StatusCode};
    use opentelemetry::global::BoxedTracer;
    use opentelemetry::trace::Span;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry::trace::{FutureExt, TraceContextExt, Tracer};
    use opentelemetry_http::HeaderInjector;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::metrics::{
        data::{AggregatedMetrics, MetricData},
        InMemoryMetricExporter, PeriodicReader,
    };
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use opentelemetry_sdk::trace::{InMemorySpanExporterBuilder, SdkTracerProvider};
    use std::result::Result;
    use std::sync::Mutex;
    use std::time::Duration;
    use tower::{ServiceBuilder, ServiceExt};

    #[cfg(feature = "axum")]
    use crate::http::extractors::AxumMatchedPathExtractor;
    use opentelemetry_semantic_conventions::attribute::{CLIENT_ADDRESS, CLIENT_PORT};

    #[tokio::test(flavor = "current_thread")]
    async fn test_tracing_with_in_memory_tracer() {
        #[derive(Debug, Clone, Copy)]
        struct TestError;

        struct Header {
            name: &'static str,
            value: &'static str,
        }

        const USER_AGENT: Header = Header {
            name: "User-Agent",
            value: "tower-test-client/1.0",
        };

        struct TestCase {
            name: &'static str,
            target: &'static str,
            client_port_enabled: bool,
            version: http::Version,
            headers: &'static [Header],
            outcome: Result<StatusCode, TestError>,
            expected_span_name: &'static str,
            expected_attributes: Vec<KeyValue>,
            expected_span_status: Status,
        }

        let test_cases = [
            TestCase {
                name: "request target in absolute form",
                target: "http://example.com/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "http".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(SERVER_ADDRESS, "example.com"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "an HTTP/2 request carries its protocol version",
                target: "http://example.com/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_2,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "http".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "2"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(SERVER_ADDRESS, "example.com"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "a Host header names the server",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "Host",
                        value: "example.com:8080",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(SERVER_ADDRESS, "example.com"),
                    KeyValue::new(SERVER_PORT, 8080),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "an X-Forwarded-Host header names the original server",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "Host",
                        value: "proxy.internal:8080",
                    },
                    Header {
                        name: "X-Forwarded-Host",
                        value: "example.com:8443",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(SERVER_ADDRESS, "example.com"),
                    KeyValue::new(SERVER_PORT, 8443),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "request target in origin form",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "request target with a query component",
                target: "/api/users/123?fields=name&verbose=true",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::URL_QUERY,
                        "fields=name&verbose=true".to_string(),
                    ),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "request target with a sensitive query parameter",
                target: "/api/users/123?fields=name&sig=secret-signature",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::URL_QUERY,
                        "fields=name&sig=REDACTED".to_string(),
                    ),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "request target with an empty query component",
                target: "/api/users/123?",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(semconv::attribute::URL_QUERY, "".to_string()),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "a server error response carries error.type",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::INTERNAL_SERVER_ERROR),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 500),
                    KeyValue::new(ERROR_TYPE, "500"),
                ],
                expected_span_status: Status::error(""),
            },
            TestCase {
                name: "a client error response carries no error.type",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::NOT_FOUND),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 404),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "an uncommon server error response carries error.type",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Ok(StatusCode::from_u16(599).unwrap()),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 599),
                    KeyValue::new(ERROR_TYPE, "599"),
                ],
                expected_span_status: Status::error(""),
            },
            TestCase {
                name: "an inner-service error carries the error type name",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[USER_AGENT],
                outcome: Err(TestError),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(ERROR_TYPE, std::any::type_name::<TestError>()),
                ],
                expected_span_status: Status::error(format!("{:?}", TestError)),
            },
            TestCase {
                name: "an X-Forwarded-For header names the original client",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "X-Forwarded-For",
                        value: "203.0.113.195, 70.41.3.18",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(CLIENT_ADDRESS, "203.0.113.195"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "a Forwarded header names the original client",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "Forwarded",
                        value: "for=192.0.2.43;by=203.0.113.60",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(CLIENT_ADDRESS, "192.0.2.43"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "X-Forwarded-For wins over the Forwarded header",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "X-Forwarded-For",
                        value: "203.0.113.195",
                    },
                    Header {
                        name: "Forwarded",
                        value: "for=192.0.2.43",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(CLIENT_ADDRESS, "203.0.113.195"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "client.port is opt-in, so the default emits only client.address",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "X-Forwarded-For",
                        value: "203.0.113.195:4711",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(CLIENT_ADDRESS, "203.0.113.195"),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "an enabled client.port carries the port of the client address",
                target: "/api/users/123",
                client_port_enabled: true,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "X-Forwarded-For",
                        value: "203.0.113.195:4711",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(CLIENT_ADDRESS, "203.0.113.195"),
                    KeyValue::new(CLIENT_PORT, 4711),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
            TestCase {
                name: "an empty X-Forwarded-For header emits no client.address",
                target: "/api/users/123",
                client_port_enabled: false,
                version: http::Version::HTTP_11,
                headers: &[
                    USER_AGENT,
                    Header {
                        name: "X-Forwarded-For",
                        value: "",
                    },
                ],
                outcome: Ok(StatusCode::OK),
                expected_span_name: "GET /api/users/123",
                expected_attributes: vec![
                    KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET".to_string()),
                    KeyValue::new(semconv::attribute::URL_SCHEME, "".to_string()),
                    KeyValue::new(semconv::attribute::URL_PATH, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                    KeyValue::new(
                        semconv::attribute::USER_AGENT_ORIGINAL,
                        "tower-test-client/1.0".to_string(),
                    ),
                    KeyValue::new(semconv::attribute::HTTP_ROUTE, "/api/users/123".to_string()),
                    KeyValue::new(semconv::attribute::HTTP_RESPONSE_STATUS_CODE, 200),
                ],
                expected_span_status: Status::Unset,
            },
        ];

        for test_case in test_cases {
            let trace_exporter = InMemorySpanExporterBuilder::new().build();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(trace_exporter.clone())
                .build();

            let tracer = Arc::new(BoxedTracer::new(Box::new(
                tracer_provider.tracer("test_tracer"),
            )));

            let layer = LayerBuilder::builder()
                .with_route_extractor(PathExtractor)
                .with_client_address_extractor(ForwardedHeadersExtractor)
                .with_server_address_extractor(ForwardedHostExtractor)
                .with_client_port(test_case.client_port_enabled)
                .with_tracer_provider(tracer_provider.clone())
                .build()
                .unwrap();

            let outcome = test_case.outcome;
            let mut service = ServiceBuilder::new()
                .layer(layer)
                .service(tower::service_fn(
                    move |req: http::Request<String>| async move {
                        outcome.map(|status| {
                            http::Response::builder()
                                .status(status)
                                .body(req.into_body())
                                .unwrap()
                        })
                    },
                ));

            // Create a parent span and set it as the current context
            let parent_span = tracer.start("parent_operation");
            let cx = OtelContext::current_with_span(parent_span);

            let request_body = "test".to_string();
            let mut request_builder = http::Request::builder()
                .uri(test_case.target)
                .version(test_case.version);
            for header in test_case.headers {
                request_builder = request_builder.header(header.name, header.value);
            }
            let request = request_builder
                .header("Content-Length", request_body.len().to_string())
                .body(request_body)
                .unwrap();

            // Execute the service call within the parent span context
            let _response = async { service.ready().await.unwrap().call(request).await }
                .with_context(cx)
                .await;

            tracer_provider.force_flush().unwrap();

            let spans = trace_exporter.get_finished_spans().unwrap();
            assert_eq!(
                spans.len(),
                2,
                "{}: expected exactly two spans (parent + HTTP)",
                test_case.name
            );

            let http_span = spans
                .iter()
                .find(|span| span.name == test_case.expected_span_name)
                .expect("Should find HTTP span");
            let parent_span = spans
                .iter()
                .find(|span| span.name == "parent_operation")
                .expect("Should find parent span");

            assert_eq!(
                (
                    http_span.name.as_ref(),
                    http_span.parent_span_id,
                    http_span.span_context.trace_id(),
                    http_span.attributes.clone(),
                    http_span.status.clone()
                ),
                (
                    test_case.expected_span_name,
                    parent_span.span_context.span_id(),
                    parent_span.span_context.trace_id(),
                    test_case.expected_attributes,
                    test_case.expected_span_status
                ),
                "{}",
                test_case.name
            );
        }
    }

    async fn echo(req: http::Request<String>) -> Result<http::Response<String>, Error> {
        Ok(http::Response::new(req.into_body()))
    }

    #[cfg(feature = "axum-connect-info")]
    #[tokio::test(flavor = "current_thread")]
    async fn the_socket_address_of_the_immediate_peer_is_the_client_address_fallback() {
        struct TestCase {
            name: &'static str,
            connect_info: Option<SocketAddr>,
            expected_client_address: Option<&'static str>,
        }

        let test_cases = [
            TestCase {
                name: "a socket address contributes its host",
                connect_info: Some(SocketAddr::from(([10, 1, 2, 80], 65123))),
                expected_client_address: Some("10.1.2.80"),
            },
            TestCase {
                name: "an IPv6 socket address contributes its host without brackets",
                connect_info: Some("[2001:db8::1]:443".parse().unwrap()),
                expected_client_address: Some("2001:db8::1"),
            },
            TestCase {
                name: "a missing socket address emits no client.address",
                connect_info: None,
                expected_client_address: None,
            },
        ];

        for test_case in test_cases {
            let trace_exporter = InMemorySpanExporterBuilder::new().build();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(trace_exporter.clone())
                .build();

            let layer = LayerBuilder::builder()
                .with_route_extractor(NoRouteExtractor)
                .with_tracer_provider(tracer_provider.clone())
                .build()
                .unwrap();

            let mut service = ServiceBuilder::new()
                .layer(layer)
                .service(tower::service_fn(echo));

            let mut request = Request::builder()
                .method("GET")
                .uri("/api/users/123")
                .body(String::from("body"))
                .unwrap();
            if let Some(connect_info) = test_case.connect_info {
                request
                    .extensions_mut()
                    .insert(ConnectInfo::<SocketAddr>(connect_info));
            }
            let _response = service.call(request).await.unwrap();

            tracer_provider.force_flush().unwrap();
            let spans = trace_exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1, "{}", test_case.name);

            let result = spans[0]
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == CLIENT_ADDRESS)
                .map(|kv| kv.value.as_str().to_string());

            assert_eq!(
                result.as_deref(),
                test_case.expected_client_address,
                "{}",
                test_case.name
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn with_sensitive_query_parameters_replaces_the_default_list() {
        struct TestCase {
            name: &'static str,
            sensitive: Option<Vec<&'static str>>,
            expected_query: &'static str,
        }

        let test_cases = [
            TestCase {
                name: "the default list redacts the keys of the conventions",
                sensitive: None,
                expected_query: "token=abc&sig=REDACTED",
            },
            TestCase {
                name: "a custom list replaces the default one",
                sensitive: Some(vec!["token"]),
                expected_query: "token=REDACTED&sig=abc",
            },
            TestCase {
                name: "an empty list disables redaction",
                sensitive: Some(Vec::new()),
                expected_query: "token=abc&sig=abc",
            },
        ];

        for test_case in test_cases {
            let trace_exporter = InMemorySpanExporterBuilder::new().build();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(trace_exporter.clone())
                .build();
            let builder = LayerBuilder::builder()
                .with_route_extractor(NoRouteExtractor)
                .with_tracer_provider(tracer_provider.clone());
            let builder = match test_case.sensitive {
                Some(sensitive) => builder.with_sensitive_query_parameters(sensitive),
                None => builder,
            };
            let mut service = builder.build().unwrap().layer(tower::service_fn(echo));

            let request = Request::builder()
                .method("GET")
                .uri("/api/users/123?token=abc&sig=abc")
                .body(String::from("body"))
                .unwrap();
            let _response = service.call(request).await.unwrap();

            tracer_provider.force_flush().unwrap();
            let spans = trace_exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1, "{}", test_case.name);

            let result = spans[0]
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::URL_QUERY)
                .expect("url.query should be present")
                .clone();

            assert_eq!(
                result,
                KeyValue::new(
                    semconv::attribute::URL_QUERY,
                    test_case.expected_query.to_string()
                ),
                "{}",
                test_case.name
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_metrics_labels() {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_millis(100))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();

        let layer = LayerBuilder::builder()
            .with_meter_provider(meter_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("Hello, World!"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body("test body".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        meter_provider.force_flush().unwrap();

        let metrics = exporter.get_finished_metrics().unwrap();
        assert!(!metrics.is_empty());

        let resource_metrics = &metrics[0];
        let scope_metrics = resource_metrics
            .scope_metrics()
            .next()
            .expect("Should have scope metrics");

        let duration_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_REQUEST_DURATION)
            .expect("Duration metric should exist");

        if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = duration_metric.data() {
            let data_point = histogram
                .data_points()
                .next()
                .expect("Should have data point");
            let attributes: Vec<_> = data_point.attributes().collect();

            // Duration metric should have 5 attributes: protocol_name, protocol_version, url_scheme, method, status_code
            assert_eq!(
                attributes.len(),
                5,
                "Duration metric should have exactly 5 attributes"
            );

            let protocol_name = attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::NETWORK_PROTOCOL_NAME)
                .expect("Protocol name should be present");
            assert_eq!(protocol_name.value.as_str(), "http");

            let protocol_version = attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::NETWORK_PROTOCOL_VERSION)
                .expect("Protocol version should be present");
            assert_eq!(protocol_version.value.as_str(), "1.1");

            let url_scheme = attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::URL_SCHEME)
                .expect("URL scheme should be present");
            assert_eq!(url_scheme.value.as_str(), "https");

            let method = attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::HTTP_REQUEST_METHOD)
                .expect("HTTP method should be present");
            assert_eq!(method.value.as_str(), "GET");

            let status_code = attributes
                .iter()
                .find(|kv| kv.key.as_str() == semconv::attribute::HTTP_RESPONSE_STATUS_CODE)
                .expect("Status code should be present");
            if let opentelemetry::Value::I64(code) = &status_code.value {
                assert_eq!(*code, 200);
            } else {
                panic!("Expected i64 status code");
            }
        } else {
            panic!("Expected histogram data for duration metric");
        }

        let request_body_size_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_REQUEST_BODY_SIZE);

        if let Some(metric) = request_body_size_metric {
            if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() {
                let data_point = histogram
                    .data_points()
                    .next()
                    .expect("Should have data point");
                let attributes: Vec<_> = data_point.attributes().collect();

                assert_eq!(
                    attributes.len(),
                    5,
                    "Request body size metric should have exactly 5 attributes"
                );

                let method = attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == semconv::attribute::HTTP_REQUEST_METHOD)
                    .expect("HTTP method should be present in request body size");
                assert_eq!(method.value.as_str(), "GET");
            }
        }

        // Test response body size metric
        let response_body_size_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_RESPONSE_BODY_SIZE);

        if let Some(metric) = response_body_size_metric {
            if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() {
                let data_point = histogram
                    .data_points()
                    .next()
                    .expect("Should have data point");
                let attributes: Vec<_> = data_point.attributes().collect();

                assert_eq!(
                    attributes.len(),
                    5,
                    "Response body size metric should have exactly 5 attributes"
                );

                let method = attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == semconv::attribute::HTTP_REQUEST_METHOD)
                    .expect("HTTP method should be present in response body size");
                assert_eq!(method.value.as_str(), "GET");
            }
        }

        // Test active requests metric
        let active_requests_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS);

        if let Some(metric) = active_requests_metric {
            if let AggregatedMetrics::I64(MetricData::Sum(sum)) = metric.data() {
                let data_point = sum.data_points().next().expect("Should have data point");
                let attributes: Vec<_> = data_point.attributes().collect();

                assert_eq!(
                    attributes.len(),
                    2,
                    "Active requests metric should have exactly 2 attributes"
                );

                let method = attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == semconv::attribute::HTTP_REQUEST_METHOD)
                    .expect("HTTP method should be present in active requests");
                assert_eq!(method.value.as_str(), "GET");

                let url_scheme = attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == semconv::attribute::URL_SCHEME)
                    .expect("URL scheme should be present in active requests");
                assert_eq!(url_scheme.value.as_str(), "https");
            }
        }

        // A 5xx response adds `error.type` to the duration metric, but the
        // active-requests decrement keeps its fixed two-element label set.
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_millis(100))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();

        let layer = LayerBuilder::builder()
            .with_meter_provider(meter_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(String::from("Internal Server Error"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body("test body".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        meter_provider.force_flush().unwrap();

        let metrics = exporter.get_finished_metrics().unwrap();
        assert!(!metrics.is_empty());

        let resource_metrics = &metrics[0];
        let scope_metrics = resource_metrics
            .scope_metrics()
            .next()
            .expect("Should have scope metrics");

        let duration_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_REQUEST_DURATION)
            .expect("Duration metric should exist");

        if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = duration_metric.data() {
            let data_point = histogram
                .data_points()
                .next()
                .expect("Should have data point");
            let attributes: Vec<_> = data_point.attributes().collect();

            assert_eq!(
                attributes.len(),
                6,
                "Duration metric should have exactly 6 attributes for a 5xx response"
            );

            let error_type = attributes
                .iter()
                .find(|kv| kv.key.as_str() == ERROR_TYPE)
                .expect("error.type should be present");
            assert_eq!(error_type.value.as_str(), "500");
        } else {
            panic!("Expected histogram data for duration metric");
        }

        let active_requests_metric = scope_metrics
            .metrics()
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS)
            .expect("Active requests metric should exist");

        if let AggregatedMetrics::I64(MetricData::Sum(sum)) = active_requests_metric.data() {
            let data_point = sum.data_points().next().expect("Should have data point");
            let attributes: Vec<_> = data_point.attributes().collect();

            assert_eq!(
                attributes.len(),
                2,
                "Active requests metric should have exactly 2 attributes for a 5xx response"
            );
        } else {
            panic!("Expected sum data for active requests metric");
        }
    }

    fn active_requests_total(exporter: &InMemoryMetricExporter) -> i64 {
        let metrics = exporter.get_finished_metrics().unwrap();
        let active_requests = metrics
            .iter()
            .flat_map(|resource_metrics| resource_metrics.scope_metrics())
            .flat_map(|scope_metrics| scope_metrics.metrics())
            .find(|m| m.name() == semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS)
            .expect("Active requests metric should exist");

        if let AggregatedMetrics::I64(MetricData::Sum(sum)) = active_requests.data() {
            sum.data_points().map(|dp| dp.value()).sum()
        } else {
            panic!("Expected sum data for active requests metric");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_request_finalization_records_duration_and_ends_span() {
        for outcome in ["unpolled", "cancelled", "service_error", "success", "panic"] {
            let exporter = InMemoryMetricExporter::default();
            let meter_provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            let trace_exporter = InMemorySpanExporterBuilder::new().build();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(trace_exporter.clone())
                .build();
            let layer = LayerBuilder::builder()
                .with_meter_provider(meter_provider.clone())
                .with_tracer_provider(tracer_provider.clone())
                .with_route_extractor(PathExtractor)
                .with_request_extractor_fn(|_req: &Request<String>| {
                    vec![KeyValue::new("custom.request", "value")]
                })
                .with_response_extractor_fn(move |_res: &Response<String>| {
                    assert_ne!(outcome, "panic", "response extractor panicked");
                    Vec::new()
                })
                .build()
                .unwrap();
            let mut service =
                layer.layer(tower::service_fn(move |_req: Request<String>| async move {
                    if outcome == "cancelled" {
                        std::future::pending::<()>().await;
                    }
                    if outcome == "service_error" {
                        Err("service failed")
                    } else {
                        Ok(Response::new(String::new()))
                    }
                }));
            let mut future = Box::pin(
                service.call(
                    Request::builder()
                        .method("GET")
                        .uri("https://example.com/test")
                        .body(String::new())
                        .unwrap(),
                ),
            );
            // Keep a span reference alive to prove finalization explicitly ends it.
            let retained_context = future.otel_cx.clone();
            match outcome {
                "unpolled" => drop(future),
                "cancelled" => {
                    assert!(tokio::time::timeout(Duration::from_millis(10), future)
                        .await
                        .is_err());
                }
                "panic" => {
                    assert!(tokio::spawn(future).await.unwrap_err().is_panic());
                }
                _ => {
                    let result = future.as_mut().await;
                    assert_eq!(result.is_err(), outcome == "service_error");
                    // A completed future can also retain the context until it is dropped.
                    assert!(!retained_context.span().is_recording(), "{outcome}");
                }
            }
            meter_provider.force_flush().unwrap();
            tracer_provider.force_flush().unwrap();
            let spans = trace_exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1, "{outcome}");
            assert_eq!(active_requests_total(&exporter), 0, "{outcome}");

            let expected_error = match outcome {
                "unpolled" | "cancelled" => Some("cancelled"),
                "panic" => Some("panic"),
                "service_error" => Some(std::any::type_name::<&str>()),
                _ => None,
            };
            let metrics = exporter.get_finished_metrics().unwrap();
            let active_requests = metrics
                .iter()
                .flat_map(|rm| rm.scope_metrics())
                .flat_map(|sm| sm.metrics())
                .find(|m| m.name() == semconv::metric::HTTP_SERVER_ACTIVE_REQUESTS)
                .unwrap();
            let AggregatedMetrics::I64(MetricData::Sum(sum)) = active_requests.data() else {
                panic!("Expected active requests sum");
            };
            for point in sum.data_points() {
                assert_eq!(point.value(), 0, "{outcome}");
                let attributes: Vec<_> = point.attributes().cloned().collect();
                assert_eq!(attributes.len(), 2, "{outcome}");
                assert!(attributes.contains(&KeyValue::new(
                    semconv::attribute::HTTP_REQUEST_METHOD,
                    "GET"
                )));
                assert!(
                    attributes.contains(&KeyValue::new(semconv::attribute::URL_SCHEME, "https"))
                );
            }
            let duration = metrics
                .iter()
                .flat_map(|rm| rm.scope_metrics())
                .flat_map(|sm| sm.metrics())
                .find(|m| m.name() == semconv::metric::HTTP_SERVER_REQUEST_DURATION)
                .expect("duration should be recorded for every outcome");
            let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = duration.data() else {
                panic!("Expected duration histogram");
            };
            let points: Vec<_> = histogram.data_points().collect();
            assert_eq!(points.len(), 1, "{outcome}");
            assert_eq!(points[0].count(), 1, "{outcome}");
            assert!(points[0].sum() > 0.0, "{outcome}");
            let attributes: Vec<_> = points[0].attributes().cloned().collect();
            for attribute in [
                KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, "GET"),
                KeyValue::new(semconv::attribute::URL_SCHEME, "https"),
                KeyValue::new(semconv::attribute::HTTP_ROUTE, "/test"),
                KeyValue::new(semconv::attribute::NETWORK_PROTOCOL_VERSION, "1.1"),
                KeyValue::new("custom.request", "value"),
            ] {
                assert!(attributes.contains(&attribute), "{outcome}: {attribute:?}");
            }
            assert_eq!(
                attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == semconv::attribute::HTTP_RESPONSE_STATUS_CODE),
                outcome == "success"
            );
            if let Some(error) = expected_error {
                let error = KeyValue::new(ERROR_TYPE, error);
                assert!(attributes.contains(&error), "{outcome}");
                assert!(spans[0].attributes.contains(&error), "{outcome}");
                assert!(matches!(spans[0].status, Status::Error { .. }), "{outcome}");
            } else {
                assert!(!attributes.iter().any(|kv| kv.key.as_str() == ERROR_TYPE));
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_dropped_request_releases_active_requests() {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_millis(100))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();

        let layer = LayerBuilder::builder()
            .with_meter_provider(meter_provider.clone())
            .with_tracing(false)
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            std::future::pending::<Result<Response<String>, std::convert::Infallible>>().await
        });
        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body(String::new())
            .unwrap();

        let _ = tokio::time::timeout(Duration::from_millis(10), service.call(request)).await;

        meter_provider.force_flush().unwrap();

        assert_eq!(
            active_requests_total(&exporter),
            0,
            "dropped request must not leak active_requests"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_panicking_response_extractor_releases_active_requests() {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_millis(100))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();

        let layer = LayerBuilder::builder()
            .with_meter_provider(meter_provider.clone())
            .with_tracing(false)
            .with_response_extractor_fn(|_res: &Response<String>| -> Vec<KeyValue> {
                panic!("response extractor panicked")
            })
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(Response::new(String::new()))
        });
        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body(String::new())
            .unwrap();

        let result = tokio::spawn(async move { service.call(request).await }).await;
        assert!(result.unwrap_err().is_panic());

        meter_provider.force_flush().unwrap();

        assert_eq!(
            active_requests_total(&exporter),
            0,
            "panicking extractor must not leak active_requests"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_context_available_in_handler() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let _tracer = Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer("test_tracer"),
        )));

        let layer = LayerBuilder::builder()
            .with_route_extractor(PathExtractor)
            .with_tracer_provider(tracer_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            let cx = OtelContext::current();
            let span = cx.span();

            let span_context = span.span_context();
            assert!(span_context.is_valid(), "Span context should be valid");

            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("http://example.com/test")
            .body("test".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        let spans = trace_exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "Expected one HTTP span");
        assert_eq!(spans[0].name, "GET /test");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_method_only_span_name() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let _tracer = Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer("test_tracer"),
        )));

        let layer = LayerBuilder::builder()
            .with_route_extractor(NoRouteExtractor)
            .with_tracer_provider(tracer_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("POST")
            .uri("http://example.com/users/123/orders?include=items")
            .body("test".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        let spans = trace_exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "Expected one HTTP span");
        assert_eq!(spans[0].name, "POST");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_custom_span_name_extractor() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let _tracer = Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer("test_tracer"),
        )));

        let layer = LayerBuilder::builder()
            .with_route_extractor_fn(|req: &Request<String>| {
                let path = req.uri().path();
                let normalized = path
                    .split('/')
                    .map(|segment| {
                        if segment.parse::<u64>().is_ok() {
                            "{id}"
                        } else {
                            segment
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                Some(normalized)
            })
            .with_tracer_provider(tracer_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("http://example.com/users/12345/orders/67890")
            .body("test".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        let spans = trace_exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "Expected one HTTP span");
        assert_eq!(spans[0].name, "GET /users/{id}/orders/{id}");
    }

    #[cfg(feature = "axum")]
    #[tokio::test(flavor = "current_thread")]
    async fn test_axum_matched_path_extractor_fallback() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let _tracer = Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer("test_tracer"),
        )));

        let layer = LayerBuilder::builder()
            .with_route_extractor(AxumMatchedPathExtractor)
            .with_tracer_provider(tracer_provider.clone())
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("http://example.com/users/123")
            .body("test".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        let spans = trace_exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1, "Expected one HTTP span");
        assert_eq!(spans[0].name, "GET");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_with_tracing_false_produces_no_spans() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let layer = LayerBuilder::builder()
            .with_route_extractor(PathExtractor)
            .with_tracer_provider(tracer_provider.clone())
            .with_tracing(false)
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("http://example.com/test")
            .body("test".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        let spans = trace_exporter.get_finished_spans().unwrap();
        assert!(
            spans.is_empty(),
            "Expected no spans when tracing is disabled"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_with_metrics_false_produces_no_metrics() {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_millis(100))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();

        let layer = LayerBuilder::builder()
            .with_meter_provider(meter_provider.clone())
            .with_metrics(false)
            .build()
            .unwrap();

        let service = tower::service_fn(|_req: Request<String>| async {
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let request = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body("test body".to_string())
            .unwrap();

        let _response = service.call(request).await.unwrap();

        meter_provider.force_flush().unwrap();

        let metrics = exporter.get_finished_metrics().unwrap();
        assert!(
            metrics.is_empty(),
            "Expected no metrics when metrics is disabled"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn test_with_tracing_false_still_propagates_context() {
        let trace_exporter = InMemorySpanExporterBuilder::new().build();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(trace_exporter.clone())
            .build();

        let tracer = Arc::new(BoxedTracer::new(Box::new(
            tracer_provider.tracer("test_tracer"),
        )));

        // Set a real global propagator so the layer can extract context from headers.
        global::set_text_map_propagator(TraceContextPropagator::new());

        let layer = LayerBuilder::builder()
            .with_route_extractor(PathExtractor)
            .with_tracer_provider(tracer_provider.clone())
            .with_tracing(false)
            .build()
            .unwrap();

        // Create a parent span and inject its context into the request headers.
        let parent_span = tracer.start("parent_operation");
        let parent_span_id = parent_span.span_context().span_id();
        let parent_cx = OtelContext::current_with_span(parent_span);

        let mut request = http::Request::builder()
            .method("GET")
            .uri("http://example.com/test")
            .body("test".to_string())
            .unwrap();
        global::get_text_map_propagator(|propagator| {
            propagator.inject_context(&parent_cx, &mut HeaderInjector(request.headers_mut()));
        });

        let expected_span_id = Arc::new(Mutex::new(parent_span_id));
        let expected_span_id_clone = expected_span_id.clone();

        let service = tower::service_fn(|_req: Request<String>| async {
            // Even with tracing disabled, the extracted parent context must
            // be available as the current context inside the handler.
            let cx = OtelContext::current();
            let span = cx.span();
            let span_context = span.span_context();
            assert_eq!(
                span_context.span_id(),
                *expected_span_id_clone.lock().unwrap(),
                "Handler should see the same parent span ID"
            );

            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(String::from("OK"))
                    .unwrap(),
            )
        });

        let mut service = layer.layer(service);

        let _response = service.call(request).await.unwrap();

        tracer_provider.force_flush().unwrap();

        // No spans should be recorded by the layer (tracing disabled).
        let spans = trace_exporter.get_finished_spans().unwrap();
        assert!(
            spans.is_empty(),
            "Expected no spans when tracing is disabled"
        );
    }

    /// A span that the inner service starts must be a child of the server span,
    /// both when the inner service starts it in `call` and when it starts it in
    /// the returned future.
    #[tokio::test(flavor = "current_thread")]
    async fn test_inner_service_span_is_child_of_server_span() {
        struct TestCase {
            name: &'static str,
            start_child_in_call: bool,
        }

        let cases = [
            TestCase {
                name: "span started in the response future",
                start_child_in_call: false,
            },
            TestCase {
                name: "span started in call",
                start_child_in_call: true,
            },
        ];

        for case in cases {
            let trace_exporter = InMemorySpanExporterBuilder::new().build();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(trace_exporter.clone())
                .build();
            let layer = LayerBuilder::builder()
                .with_route_extractor(PathExtractor)
                .with_tracer_provider(tracer_provider.clone())
                .build()
                .unwrap();

            let tracer = tracer_provider.tracer("inner_service");
            let start_child_in_call = case.start_child_in_call;
            // `service_fn` runs the closure in `call`, and the async block when the
            // response future is polled.
            let service = tower::service_fn(move |_req: Request<String>| {
                if start_child_in_call {
                    tracer.start("child").end();
                }
                let tracer = tracer.clone();
                async move {
                    if !start_child_in_call {
                        tracer.start("child").end();
                    }
                    Ok::<_, std::convert::Infallible>(Response::new(String::new()))
                }
            });

            let request = http::Request::builder()
                .method("GET")
                .uri("http://example.com/test")
                .body("test".to_string())
                .unwrap();
            layer.layer(service).oneshot(request).await.unwrap();

            tracer_provider.force_flush().unwrap();
            let spans = trace_exporter.get_finished_spans().unwrap();
            let span = |name: &str| {
                spans
                    .iter()
                    .find(|span| span.name == name)
                    .unwrap_or_else(|| panic!("{}: no span named {name}", case.name))
            };
            assert_eq!(
                span("child").parent_span_id,
                span("GET /test").span_context.span_id(),
                "{}",
                case.name
            );
        }
    }
}
