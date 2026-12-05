# hyperlight-otel

Exports Hyperlight guest spans and events to OpenTelemetry.

`hyperlight-host` emits guest tracing output as `tracing` events. This crate builds
OpenTelemetry spans from them, with mapped guest times, and attaches each
guest event to its guest span. It takes the embedder's tracer and never uses
`opentelemetry::global`.

```rust,ignore
let tracer = provider.tracer("app");
tracing_subscriber::registry()
    .with(hyperlight_otel::wrap(
        tracing_opentelemetry::layer().with_tracer(tracer.clone()),
        tracer,
    ))
    .init();
```

Use `wrap` with `tracing-opentelemetry`. Use `layer` only without it.
