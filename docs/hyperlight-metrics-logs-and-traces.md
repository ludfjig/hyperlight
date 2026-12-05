# Observability

Hyperlight provides the following observability features:

* [Metrics](#metrics) are provided using the [metrics](https://docs.rs/metrics/latest/metrics/index.html) crate, which is a lightweight metrics facade.
* [Logs](#logs) are provided using the Rust [tracing crate](https://docs.rs/tracing/latest/tracing/) with the `log` feature enabled, allowing logs to be consumed by any Rust logger implementation compatible with the [log crate](https://docs.rs/log/latest/log/).
* [Tracing](#tracing) is provided using the Rust [tracing crate](https://docs.rs/tracing/0.1.37/tracing/), and can be consumed by any Rust tracing implementation. In addition, the [log feature](https://docs.rs/tracing/latest/tracing/#crate-feature-flags) is enabled which means that should a hyperlight host application not want to consume tracing events, you can still consume them as logs.

## Metrics

Metrics are provided using the [metrics](https://docs.rs/metrics/latest/metrics/index.html) crate, which is a lightweight metrics facade. When an executable installs a [recorder](https://docs.rs/metrics/latest/metrics/trait.Recorder.html), Hyperlight will emit its metrics to that recorder, which allows library authors to seamless emit their own metrics without knowing or caring which exporter implementation is chosen, or even if one is installed. In case where no recorder is installed, the metrics will be emitted to the default recorder, which is a no-op implementation with minimal overhead.

There are many different implementations of recorders. One example is the [prometheus exporter](https://docs.rs/metrics-exporter-prometheus/latest/metrics_exporter_prometheus/) which can be used to export metrics to a Prometheus server. An example of how to use this is provided in the [examples/metrics](../src/hyperlight_host/examples/metrics) directory.

The following metrics are provided and are enabled by default:

* `guest_errors_total` - Counter that tracks the number of guest errors by error code.
* `guest_cancellations_total` - Counter that tracks the number of guest executions that have been cancelled because the execution time exceeded the time allowed.

The following metrics are provided but are disabled by default:

* `guest_call_duration_seconds` - Histogram that tracks the execution time of guest functions in seconds by function name. The histogram also tracks the number of calls to each function.
* `host_call_duration_seconds` - Histogram that tracks the execution time of host functions in seconds by function name. The histogram also tracks the number of calls to each function.

The rationale for disabling the function call metrics by default is that:
* A Hyperlight host may wish to provide its own metrics for function calls.
* Enabling a trace subscriber will cause the function call metrics to be emitted as trace events, which may be sufficient for some use cases.
* These 2 metrics require string clones for the function names, which may be too expensive for some use cases.
We might consider enabling these metrics by default in the future.

## Logs

Hyperlight provides logs using the Rust [tracing crate](https://docs.rs/tracing/latest/tracing/) with the [`log` feature](https://docs.rs/tracing/latest/tracing/#crate-feature-flags) enabled. This means log events can be consumed by any Rust logger implementation compatible with the [log crate](https://docs.rs/log/latest/log/). To consume logs, the host application must provide a logger implementation either by using the `set_logger` function directly or using a logger implementation that is compatible with the log crate.

Guest tracing output reaches `tracing` subscribers only, not `log` loggers such as `env_logger`. See [Guest tracing output](#guest-tracing-output).

For an example that prints host and guest log messages with `tracing_subscriber::fmt`, see the [examples/logging](../src/hyperlight_host/examples/logging) directory.

Hyperlight also provides tracing capabilities (see below for more details), if no trace subscriber is registered, trace records will be emitted as log records, using the `log` feature of the [tracing crate](https://docs.rs/tracing/latest/tracing/#crate-feature-flags).

## Tracing

Tracing spans are created for any call to a public API and the parent span will be set to the current span in the host if one exists, the level of the span is set to `info`. Guest call methods such as `Sandbox::call` use `trace`. The span will be closed when the call returns. Any Result that contains an error variant will be logged as an error event. In addition to the public APIs, all internal functions are instrumented with trace spans at the `trace` level, therefore in order to see full trace information, the trace level should be enabled.

Hyperlight provides tracing using the Rust [tracing crate](https://docs.rs/tracing/0.1.37/tracing/), and can be consumed by any Rust trace subscriber implementation(see[here](https://docs.rs/tracing/latest/tracing/index.html#related-crates) for some examples). When no tracing subscriber is set, trace events are automatically forwarded to the `log` facade via the `log` feature of the `tracing` crate, so consumers using only a `log` logger will still receive these events.

There are two examples that show how to consume both tracing events and log records as tracing events.

### Using tracing_forest

In the [examples/tracing](../src/hyperlight_host/examples/tracing) directory, there is an example that shows how to capture and output trace and log information using the tracing_forest crate. With this example the following commands can be used to set the verbosity of the trace output to `INFO` and run the example:

#### Linux

```bash
RUST_LOG='none,hyperlight_host=info,tracing=info' cargo run --example tracing
```

#### Windows

```powershell
$env:RUST_LOG='none,hyperlight_host=info,tracing=info'; cargo run --example tracing
```

### Using OTLP exporter and Jaeger

In the [examples/tracing-otlp](../src/hyperlight_host/examples/tracing-otlp) directory, there is an example that shows how to capture and send trace and log information to an otlp_collector using the opentelemetry_otlp crate. With this example the following commands can be used to set the verbosity of the trace output to `INFO` and run the example to generate trace data:

#### Linux

```bash
RUST_LOG='none,hyperlight_host=info,hyperlight_guest=info,tracing=info' cargo run --example tracing-otlp
```

#### Windows

```powershell
$env:RUST_LOG='none,hyperlight_host=info,hyperlight_guest=info,tracing=info';cargo run --example tracing-otlp
```

The sample will run and generate trace data until any key is pressed.

To view the trace data, leave the example running and use the jaegertracing/all-in-one container image with the following command:

```console
 docker run -p 16686:16686 -p 4317:4317 -p 4318:4318 -e COLLECTOR_OTLP_ENABLED=true jaegertracing/all-in-one:latest
```

NOTE: when running this on windows that this is a linux container, so you will need to ensure that docker is configured to run linux containers using WSL2. Alternatively, you can download the Jaeger binaries from [here](https://www.jaegertracing.io/download/). Extract the archive and run the `jaeger-all-in-one` executable as follows:

```powershell
.\jaeger-all-in-one.exe
```

Once the container or the exe is running, the trace output can be viewed in the jaeger UI at [http://localhost:16686/search](http://localhost:16686/search).

## Guest Tracing, Unwinding, and Memory Profiling

Guest tracing output is part of every guest and is controlled at runtime. Memory profiling with stack unwinding needs the `mem_profile` Cargo feature on the host and guest.

### Guest tracing output

Guest tracing output is off by default. Hyperlight does not read `RUST_LOG`. Guest tracing output appears only when both the sandbox tracing level and the embedder's `tracing` subscriber filter allow it.

Enable guest tracing output per sandbox with `LevelFilter`:

* `SandboxBuilder::guest_tracing_level`
* `Sandbox::set_guest_tracing_level`. The level applies to later calls and survives snapshot restore.

Setting `LevelFilter::OFF` turns guest tracing output off.

```rust
use hyperlight_host::SandboxBuilder;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

// Mute guest span close events so `fmt` prints guest events only.
let filter = EnvFilter::new("info,hyperlight_guest::span=off");
tracing_subscriber::fmt().with_env_filter(filter).init();

let mut sandbox = SandboxBuilder::from_file(guest_path)
    .guest_tracing_level(LevelFilter::INFO)
    .build()?;
```

#### Targets and fields

Guest tracing output uses three fixed targets, exported from `hyperlight-host` as `GUEST_EVENT_TARGET`, `GUEST_SPAN_TARGET` and `GUEST_CALL_END_TARGET`:

* `hyperlight_guest`: guest events from guest `tracing` macros, `log` macros, and C `hl_log`.
* `hyperlight_guest::span`: guest span close events, emitted at call end with `parent: None`, parents before children.
* `hyperlight_guest::call_end`: one span with field `call_id` that opens and closes after a call's other guest tracing output, at the most severe level of that output. Exporters such as `hyperlight-otel` release the call on it. `fmt` prints spans only on request.

`EnvFilter` matches targets by prefix. `hyperlight_guest=off` mutes all three targets. `hyperlight_guest::span=off` mutes guest spans while keeping guest events.

While a sandbox tracing level is set, `hyperlight-host` wraps each guest call and initialization in a `TRACE` span named `call-to-guest` with fields `call_id` and `function`. Guest events use `call-to-guest` as their parent when it is enabled, else the span current at guest entry. With neither, guest events are root events and print with no span prefix in `fmt`.

With streams, each progress turn of `Sandbox::block_on` is its own call, with its own `call_id` and no `function`. A guest span open at the end of a turn closes with `incomplete = true`, and a stream task that holds it records later events with no `guest_span_id`. Use spans that end within one poll, or an application field, to follow a task across turns. With `call-to-guest` disabled and the `drive` span of `block_on` enabled, progress turn output parents on `drive`.

Event fields on `hyperlight_guest`:

* `call_id`: process-local ID of the guest call.
* `guest_target`: target reported by guest code.
* `guest_file`, `guest_line`: source location, when present.
* `guest_span_id`: call-local ID of the enclosing guest span, when known and enabled.
* `guest_span`: names of the enclosing guest span and its ancestors, outermost first, such as `"handle:parse"`. A path past 1 KiB ends in `...`. Its format is not stable.
* `unix_ns`: mapped guest timestamp in Unix nanoseconds. The host gets the guest counter rate from the hypervisor on x86_64 and from `CNTFRQ_EL0` on aarch64. If it cannot, it logs one warning and guest times are absent.
* `fields`: JSON object with string values, absent when empty.

Span close fields on `hyperlight_guest::span`:

* `call_id`, `guest_span_id`, `guest_parent_id`.
* `name`, `guest_target`.
* `start_unix_ns`, `end_unix_ns`: mapped guest timestamps in Unix nanoseconds, absent without guest times.
* `fields`: JSON object with string values, absent when empty. The last value for a repeated key wins.
* `incomplete`: `true` when the span was still open at call end.

#### Delivery and buffer size

`GuestTracingDelivery` controls when the guest sends buffered records:

* `GuestTracingDelivery::FlushWhenFull` is the default. The guest buffers records on its heap and flushes with a VM exit when the buffer fills. It also flushes before host function calls, at call end, and on panic, abort, and unhandled exceptions when the guest heap lock is free. A call whose output fits costs no extra VM exit, except before a host call that returns `String`, `VecBytes`, or `ByteChunks`, when the queue cannot hold both the output and the next message, and at the end of initialization.
* `GuestTracingDelivery::DropWhenFull` works like `FlushWhenFull`, but a record that does not fit the buffer is dropped and counted, so a full buffer never costs a VM exit.
* `GuestTracingDelivery::FlushEachEvent` flushes with a VM exit after each guest event, with any span records waiting in the buffer. Set it at build time or at runtime with `Sandbox::set_guest_tracing_delivery` to repeat a failing call. `FlushEachEvent` does not guarantee a crash tail on asynchronous host kill or timeout.

Configure the guest buffer size with `SandboxBuilder::guest_tracing_buffer_size`. The default is 4080 bytes, matching one 4 KiB guest-to-host buffer minus its header. The host clamps the size to the sandbox's guest-to-host buffer geometry.

#### Guest code

Rust guests should use `tracing` macros such as `info!`, `span!`, and `#[instrument]` for events and spans. Libraries that use `log` and C guests that call `hl_log` emit guest events through the same pipeline. `hyperlight-guest-bin` installs the guest subscriber and logger automatically.

#### Limits and trust boundary

Guest tracing output is untrusted. The host enforces the sandbox tracing level on every record, escapes control characters in all guest text including field names and values, and clamps mapped guest timestamps to the host's monotonic call window. Malformed guest tracing output is dropped and the call continues. The host cuts messages and field values at 4 KiB and names at 256 bytes. Per call, it keeps at most 1024 guest spans and 1 MiB of span names, targets and fields, and at most 64 fields per record and per span. The guest records at most 1024 live spans, nested at most 256 deep. Events per call are unbounded. A record larger than the guest buffer is cut to fit and loses its fields. When records are dropped, the host emits at most one event on `hyperlight_guest` per call, at `DEBUG` in `DropWhenFull` when all losses are in the guest, and at `WARN` otherwise.

### Exporting guest spans to OpenTelemetry

The `hyperlight-otel` crate turns guest span close events and guest events into OpenTelemetry spans and span events with mapped guest times, using an explicit `opentelemetry::trace::Tracer`. `hyperlight-host` has no OpenTelemetry in its normal dependencies.

Use `hyperlight_otel::wrap` when combining with `tracing-opentelemetry`. It hides `hyperlight_guest` events from the wrapped layer so each guest event exports once and guest `ERROR` events never mark host spans as failed. Use `hyperlight_otel::layer` only when `tracing-opentelemetry` is absent.

```rust
use opentelemetry::trace::TracerProvider as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

let tracer = provider.tracer("app");
let otel_layer = hyperlight_otel::wrap(
    tracing_opentelemetry::layer().with_tracer(tracer.clone()),
    tracer,
);

tracing_subscriber::registry()
    .with(EnvFilter::new("info,hyperlight_guest=trace"))
    .with(otel_layer)
    .init();
```

OpenTelemetry placement rules:

* Root guest spans nest under `call-to-guest` when enabled, else the span current at guest entry. With neither, each root guest span starts a new trace. When a per-layer filter hides that parent from the layer, its nearest visible ancestor takes its place. For a call with no guest event inside a guest span, the layer uses the span current at call end. A host function that leaves a span entered after it returns changes that span.
* Guest tracing output is skipped while the current OpenTelemetry context suppresses telemetry.
* Guest events attach to their guest span with mapped guest time. Events outside any exported guest span attach to the call parent span. With neither an exported guest span nor a recording call parent, events are not exported.
* The layer must see `hyperlight_guest::span` at the same levels as `hyperlight_guest`. A waiting event whose span close never arrives attaches to the call parent at the `hyperlight_guest::call_end` span, in arrival order. Keep that target enabled at the levels of guest tracing output, even when span closes are filtered. Without it, the event attaches when the call parent closes, or when the thread sends output for a later call after a span close of its call arrived.
* Waiting events are capped at 8 MiB per layer, set with `with_max_pending_bytes`. Past it, other calls' waiting events go to their call parents, ended calls first, then oldest. Those calls keep their state. An event that does not fit beside its own call's waiting events goes to its call parent at once. The layer keeps state for at most 1024 calls. A new call past that releases the oldest ended call, else the oldest call.
* Guest fields export as `hyperlight.guest.field.<key>`. OpenTelemetry SDK span limits apply to guest attributes and events.

### Inspecting Guest memory Trace Files (for mem_profile)

To inspect the trace file generated by the guest, use the `trace_dump` crate. You will need the path to the guest symbols and the trace file. Run the following command:

```bash
cargo run -p trace_dump <path_to_guest_symbols> <trace_file_path> list_frames
```

Replace `<path_to_guest_symbols>` with the path to the guest binary or symbol file, and `<trace_file_path>` with the path to the trace file in the `trace` directory.

This command will list the stack frames and tracing information captured during guest execution, allowing you to analyze guest behavior, stack traces, and memory usage.

#### Example

```bash
cargo run -p trace_dump ./src/tests/rust_guests/bin/debug/simpleguest ./trace/<UUID>.trace list_frames
```

To record a trace file, build the guests with `mem_profile`, then run the host with the same feature:

```bash
just build-rust-guests debug mem_profile
just move-rust-guests debug
```

## System Prerequisites for `trace_dump`

To build and use the `trace_dump` crate and related guest tracing features, you must have the following system libraries and development tools installed on your system:

- **glib-2.0** development files  
  - Fedora/RHEL/CentOS:  
    ```bash
    sudo dnf install glib2-devel pkgconf-pkg-config
    ```
- **cairo** and **cairo-gobject** development files  
  - Fedora/RHEL/CentOS:  
    ```bash
    sudo dnf install cairo-devel cairo-gobject-devel
    ```
- **pango** development files  
  - Fedora/RHEL/CentOS:  
    ```bash
    sudo dnf install pango-devel
    ```

These libraries are required by Rust crates such as `glib-sys`, `cairo-sys-rs`, and `pango-sys`, which are dependencies of the tracing and visualization tools. If you encounter errors about missing `.pc` files (e.g., `glib-2.0.pc`, `cairo.pc`, `pango.pc`), ensure the corresponding `-devel` packages are installed.
