use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use opentelemetry::{
    global::BoxedTracer,
    trace::{
        mark_span_as_active, noop::NoopTracer, SpanBuilder, SpanContext, SpanId,
        TraceContextExt as _, TraceFlags, TraceId, TraceState, Tracer as _, TracerProvider as _,
    },
    Context, ContextGuard,
};
use opentelemetry_contrib::trace::{
    new_span_if_parent_sampled, new_span_if_recording, TracerSource,
};
use opentelemetry_sdk::{
    error::OTelSdkResult,
    trace::{Sampler, SdkTracerProvider},
    trace::{SpanData, SpanExporter},
};
use std::fmt::Display;

fn criterion_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("new_span");
    group.throughput(Throughput::Elements(1));
    for env in [
        Environment::InContext,
        Environment::NoContext,
        Environment::NoSdk,
    ] {
        let (_provider, tracer, _guard) = env.setup();

        for api in [Api::Alt, Api::Spec] {
            let param = format!("{env}/{api}");
            group.bench_function(
                BenchmarkId::new("if_parent_sampled", param.clone()),
                // m2max, in-cx/alt: 530ns
                // m2max, no-cx/alt: 5.9ns
                // m2max, no-sdk/alt: 5.9ns
                // m2max, in-cx/spec: 505ns
                // m2max, no-cx/spec: 255ns
                // m2max, no-sdk/spec: 170ns
                |b| match api {
                    Api::Alt => b.iter(|| {
                        new_span_if_parent_sampled(
                            || SpanBuilder::from_name("new_span"),
                            TracerSource::borrowed(&tracer),
                        )
                        .map(|cx| cx.attach())
                    }),
                    Api::Spec => b.iter(|| mark_span_as_active(tracer.start("new_span"))),
                },
            );
            group.bench_function(
                BenchmarkId::new("if_recording", param.clone()),
                // m2max, in-cx/alt: 8ns
                // m2max, no-cx/alt: 5.9ns
                // m2max, no-sdk/alt: 5.9ns
                // m2max, in-cx/spec: 31ns
                // m2max, no-cx/spec: 5.8ns
                // m2max, no-sdk/spec: 5.7ns
                |b| match api {
                    Api::Alt => b.iter(|| {
                        new_span_if_recording(
                            || SpanBuilder::from_name("new_span"),
                            TracerSource::borrowed(&tracer),
                        )
                        .map(|cx| cx.attach())
                    }),
                    Api::Spec => b.iter(|| {
                        Context::current()
                            .span()
                            .is_recording()
                            .then(|| mark_span_as_active(tracer.start("new_span")))
                    }),
                },
            );
        }
    }
}

#[derive(Copy, Clone)]
enum Api {
    /// An alternative way which may be faster than what the spec recommends.
    Alt,
    /// The recommended way as proposed by the current opentelemetry specification.
    Spec,
}

impl Api {
    const fn as_str(self) -> &'static str {
        match self {
            Api::Alt => "alt",
            Api::Spec => "spec",
        }
    }
}

impl Display for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Copy, Clone)]
enum Environment {
    /// There is an active span being sampled in the current context.
    InContext,
    /// There is no span in context (or there is not context).
    NoContext,
    /// An SDK has not been configured, so instrumentation should be noop.
    NoSdk,
}

impl Environment {
    const fn as_str(self) -> &'static str {
        match self {
            Environment::InContext => "in-cx",
            Environment::NoContext => "no-cx",
            Environment::NoSdk => "no-sdk",
        }
    }

    fn setup(&self) -> (Option<SdkTracerProvider>, BoxedTracer, Option<ContextGuard>) {
        match self {
            Environment::InContext => {
                let guard = Context::current()
                    .with_remote_span_context(SpanContext::new(
                        TraceId::from(0x09251969),
                        SpanId::from(0x08171969),
                        TraceFlags::SAMPLED,
                        true,
                        TraceState::default(),
                    ))
                    .attach();
                let (provider, tracer) = parent_sampled_tracer(Sampler::AlwaysOff);
                (Some(provider), tracer, Some(guard))
            }
            Environment::NoContext => {
                let (provider, tracer) = parent_sampled_tracer(Sampler::AlwaysOff);
                (Some(provider), tracer, None)
            }
            Environment::NoSdk => (None, BoxedTracer::new(Box::new(NoopTracer::new())), None),
        }
    }
}

impl Display for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

fn parent_sampled_tracer(inner_sampler: Sampler) -> (SdkTracerProvider, BoxedTracer) {
    let provider = SdkTracerProvider::builder()
        .with_sampler(Sampler::ParentBased(Box::new(inner_sampler)))
        .with_simple_exporter(NoopExporter)
        .build();
    let tracer = provider.tracer(module_path!());
    (provider, BoxedTracer::new(Box::new(tracer)))
}

#[derive(Debug)]
struct NoopExporter;

impl SpanExporter for NoopExporter {
    async fn export(&self, _spans: Vec<SpanData>) -> OTelSdkResult {
        Ok(())
    }
}

// pprof 0.15's built-in profiler implements Criterion 0.5's trait, not 0.8's.
#[cfg(not(target_os = "windows"))]
mod profiling {
    use criterion::profiler::Profiler;
    use pprof::ProfilerGuard;
    use std::{fs, path::Path};

    #[derive(Default)]
    pub struct PProfProfiler {
        guard: Option<ProfilerGuard<'static>>,
    }

    impl Profiler for PProfProfiler {
        fn start_profiling(&mut self, _benchmark_id: &str, _benchmark_dir: &Path) {
            self.guard = Some(ProfilerGuard::new(100).expect("Failed to start CPU profiling"));
        }

        fn stop_profiling(&mut self, _benchmark_id: &str, benchmark_dir: &Path) {
            let guard = self.guard.take().expect("CPU profiling was not started");
            let report = guard.report().build().expect("Failed to build CPU profile");
            fs::create_dir_all(benchmark_dir).expect("Failed to create profiling directory");
            let file = fs::File::create(benchmark_dir.join("flamegraph.svg"))
                .expect("Failed to create flamegraph.svg");
            report.flamegraph(file).expect("Failed to write flamegraph");
        }
    }
}

fn criterion_config() -> Criterion {
    let config = Criterion::default();
    #[cfg(not(target_os = "windows"))]
    let config = config.with_profiler(profiling::PProfProfiler::default());
    config
}

criterion_group! {
    name = benches;
    config = criterion_config();
    targets = criterion_benchmark
}
criterion_main!(benches);
