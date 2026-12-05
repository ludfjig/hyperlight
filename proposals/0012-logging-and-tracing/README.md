# HIP 0012 - Logging and tracing

<!-- toc -->
* [Summary](#summary)
* [Motivation](#motivation)
* [Proposal](#proposal)
* [Design Details](#design-details)
* [Drawbacks](#drawbacks)
* [Alternatives](#alternatives)
<!-- /toc -->

## Summary

Guest code logs and traces with the `log` and `tracing` crates. This HIP
covers how the host forwards that output to the embedder. Terms used below:

* Log record, or `tracing` event: a message from one point in time, with a
  level and fields.
* Span: a piece of work with a start and an end time. Spans nest, and events
  inside a span belong to it.
* Trace: the tree of spans for one request, with the events inside them.
* Embedder: the application that runs sandboxes with `hyperlight-host`.
* `tracing` subscriber: the embedder's component that filters, prints or
  exports `tracing` output.
* Target: a string on each `tracing` event or span, normally its module path.
  Filters select output by target.
* OpenTelemetry: a standard for exporting traces to tracing tools.
* Guest tracing output: the guest's `log` records, `tracing` events and
  spans.
* `hyperlight-guest-bin`: the runtime crate most guests build on.
* VM exit: the guest stops so the host can run. Each one costs time.

Today guest tracing output takes two paths:

* Guest `log` records reach the embedder's `tracing` subscriber as events.
  Each record costs a VM exit.
* Guest `tracing` events and spans are dropped, unless host and guest both
  enable the `trace_guest` Cargo feature. Then guest spans, with the events
  inside them, go to OpenTelemetry through the global tracer, and never to
  the subscriber.

This HIP sends guest `tracing` events and spans to the subscriber too, on the
same path as guest `log` records. It also changes three things:

* Guest tracing output is off until the embedder sets a level on the sandbox.
* The guest batches its output and sends it at VM exits that happen anyway,
  not one exit per record.
* The `trace_guest` features go away. With guest tracing output off, calls
  cost no more than today.

The guest cannot reach the host-side `tracing` subscriber, so the host emits
guest tracing output on its behalf, as it does for `log` records today. Each
guest event becomes one host `tracing` event. A guest span is harder, since
`tracing` cannot start a span in the past. At call end, the host emits each
guest span as one span close event, with its guest start and end times when
known. OpenTelemetry can create spans with past times. A new crate,
`hyperlight-otel`, uses this to export guest spans to OpenTelemetry as spans.
It replaces the export that `trace_guest` does today.

## Motivation

* Guest `tracing` events and spans are lost by default. With `trace_guest`
  they reach only OpenTelemetry, and a mismatched `opentelemetry` version
  drops guest spans with no error.
* Untrusted code logs by default. Unless the embedder sets a guest log level,
  the host reads `RUST_LOG` itself and forwards guest `log` records at that
  level, or else `ERROR`. A record costs its VM exit even when the
  subscriber's filter drops it.
* `trace_guest` is fragile and slow. Host and guest must enable it together
  or calls fail, see
  [#1863](https://github.com/hyperlight-dev/hyperlight/issues/1863). Without
  a subscriber, it adds 1 to 1.5 µs to every guest call, even with no spans.
* Guest span times are unreliable. `trace_guest` estimates the TSC rate on
  every call from a host clock and TSC reading at call start and another
  when it handles the first guest records. A pause between a clock read and
  its TSC read skews the estimate, more so on short calls. It assumes the
  guest TSC runs at the host rate, and works only on x86_64.
* Guest authors have no clear API. The docs do not say whether to use `log`
  or `tracing`.

Non-goals: metrics, memory profiling, and exact span timestamps.

## Proposal

### Turning it on

Guest tracing output needs two settings:

* A sandbox level, a `LevelFilter` the embedder sets per sandbox. Unset or
  `OFF` means no guest tracing output.
* The subscriber's filter, such as `EnvFilter`. The host emits on the thread
  that called the sandbox, so that thread's subscriber applies.

```rust
tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::new("info"))
    .init();

let mut sandbox = SandboxBuilder::from_file(path)
    .guest_tracing_level(LevelFilter::DEBUG)
    .build()?;
```

With the sandbox level at `DEBUG`:

| Subscriber filter | Guest events | Guest spans |
|---|---|---|
| `info` | `ERROR` to `INFO` | `ERROR` to `INFO` |
| `info,hyperlight_guest::span=off` | `ERROR` to `INFO` | Off |
| `info,hyperlight_guest=off` | Off | Off |
| `debug` | `ERROR` to `DEBUG` | `ERROR` to `DEBUG` |

`SandboxBuilder` sets the level, the delivery and the guest buffer size with
`guest_tracing_level`, `guest_tracing_delivery` and `guest_tracing_buffer_size`.
`Sandbox::set_guest_tracing_level` and `set_guest_tracing_delivery` change the
first two from the next call. Both survive snapshot `restore`.

### What the subscriber receives

Guest code in module `simpleguest`, where `#[instrument]` creates a span
named `handle`:

```rust
#[instrument]
fn handle(user: u32) {
    info!("handling request");
}
```

The host calls `handle(42)`. With the `info` filter above,
`tracing_subscriber::fmt` prints two lines. The formatter's own timestamps
are omitted.

```text
INFO hyperlight_guest: handling request call_id=7 guest_target="simpleguest" guest_file="src/main.rs" guest_line=12 guest_span_id=1 guest_span="handle" unix_ns=1795029435153100000
INFO hyperlight_guest::span: call_id=7 guest_span_id=1 name="handle" guest_target="simpleguest" start_unix_ns=1795029435153000000 end_unix_ns=1795029435153200000 fields="{\"user\":\"42\"}" incomplete=false
```

The first line is a guest event. The second is the span close event for
`handle`.

Guest tracing output uses fixed targets, so filters do not depend on guest
module names. `hyperlight-host` exports them as `GUEST_EVENT_TARGET`,
`GUEST_SPAN_TARGET` and `GUEST_CALL_END_TARGET`:

* `hyperlight_guest`: guest events, at their guest level. Guest `log` records
  use this target today.
* `hyperlight_guest::span`: span close events, at the guest span's level.
* `hyperlight_guest::call_end`: one zero-length span after a call that
  emitted a guest event or span close event, at the most severe level of
  that output. It carries `call_id` and tells exporters the call ended. `fmt`
  does not print it by default.

While the sandbox level is above `OFF`, the host wraps each guest call and
the guest's initialization in a `TRACE` span, `call-to-guest`, with `call_id`
and `function`. Today it exists only with `trace_guest`, at `INFO`. Its
target starts with `hyperlight_host`. `function` is absent for initialization
and [stream](#streams) turns. The call parent is `call-to-guest` when the
filter enables it. Otherwise it is the span that was current when the
embedder called the sandbox, if any. Guest events are children of the call
parent. Span close events have no parent.

### Fields

A guest event carries the guest message and:

* `call_id`: process-unique ID of the guest call.
* `guest_target`, `guest_file` and `guest_line`.
* `guest_span_id`: the ID of the enclosing guest span. Absent outside a span,
  when the host dropped that span, or when its close event is disabled.
* `guest_span`: the names of the enclosing guest span and its ancestors,
  joined by `:`, cut at 1 KiB.
* `unix_ns`: the guest time.
* `fields`: guest fields as a string holding a JSON object with string
  values, such as `{"user":"42"}`.

A span close event carries:

* `call_id`, `guest_span_id`, and `guest_parent_id` for a nested span.
* `name` and `guest_target`.
* `start_unix_ns` and `end_unix_ns`.
* `fields`, as for events. A later value for a name replaces an earlier one.
* `incomplete`: `true` if the span was open at call end. Its `end_unix_ns`,
  when guest times are known, is then the call's end.

Unknown source locations and guest times are absent, and so is an empty
`fields`. Guest span IDs are unique within a `call_id`. A consumer treats a
missing or filtered `guest_parent_id` as a root. A guest span's times include
the time the guest was stopped for host function calls.

The targets, these field names and the `fields` format are stable API. The
`guest_span` text format is not.

### When output arrives

The `GuestTracingDelivery` setting picks when the guest sends output. It is
`#[non_exhaustive]`.

* `FlushWhenFull`, the default. The guest sends output before a host
  function call and at call end. When its buffer fills, it sends at once,
  with an extra VM exit. Nothing is dropped to save an exit.
* `DropWhenFull`. Like `FlushWhenFull`, but a record that does not fit the
  buffer is dropped and counted. A full buffer never costs a VM exit.
* `FlushEachEvent`. The guest sends each event at once, with any span records
  waiting in the buffer. Each event costs one VM exit. Use it to see output
  before a failure or hang.

The default guest buffer is 4080 bytes, one 4 KiB guest-to-host message
buffer less its header. `guest_tracing_buffer_size` is clamped to 128 bytes
through 64 KiB, and to the sandbox's guest-to-host message buffer size less
its header.

Guest events keep the order the guest recorded them. With
`hyperlight-guest-bin`, output from before a host function call comes before
anything the host function emits. The raw `GuestContext::call_host_function`
does not send buffered output first. All output arrives before the call
returns. The order has two exceptions:

* Span close events come after later guest events.
* Hyperlight's own output at a VM exit can come before guest tracing output
  still in the guest buffer.

If the guest or the host drops records, one guest event at call end reports
the count, when its level is enabled. It is `DEBUG` in `DropWhenFull` when
all losses are in the guest, and `WARN` otherwise. Cut text is not counted.

### Limits

Guest tracing output comes from untrusted code, so the host and guest limit it:

* Messages and field values are cut at 4 KiB and names at 256 bytes. Control
  characters are escaped.
* An event or new span larger than the guest buffer loses its fields. The
  guest shortens its text as needed to fit. Shortened text ends in `...`. A
  span can record more fields after it opens. Such an update larger than the
  buffer is dropped.
* Per call, the host keeps at most 1024 spans and 1 MiB of span names,
  targets and fields. Each record and span keeps at most 64 fields. Events
  per call are not limited.
* The guest records at most 1024 live spans, nested at most 256 deep.
* The host reads at most 64 KiB per batch.
* Decoding stops at the first malformed record. Earlier records are kept,
  the loss is counted, and the call continues. A malformed record does not
  fail the call. Broken guest-to-host message framing does.
* Output the guest fails to send is dropped and counted.

### OpenTelemetry

Today `trace_guest` exports guest spans through `opentelemetry::global`,
inside `hyperlight-host`. This HIP moves that export into `hyperlight-otel`,
a separate crate, so `hyperlight-host` drops `opentelemetry` from its normal
dependencies.

`hyperlight-otel` is a `tracing` layer. It turns span close events into
OpenTelemetry spans with the guest times, and attaches each guest event to
its guest span. Embedders that export host spans with `tracing-opentelemetry`
wrap its layer with `hyperlight_otel::wrap`:

```rust
tracing_subscriber::registry()
    .with(hyperlight_otel::wrap(
        tracing_opentelemetry::layer().with_tracer(tracer.clone()),
        tracer,
    ))
    .with(EnvFilter::new("info"))
    .init();
```

* `wrap` hides guest tracing output from `tracing-opentelemetry`, so guest
  events export once and a guest `ERROR` never marks a host span failed.
  `hyperlight_otel::layer` works without `tracing-opentelemetry`.
* A root guest span goes under the call parent, or starts a new trace.
* An event inside a guest span waits for that span to close. If the close is
  filtered, the event goes to the call parent at `hyperlight_guest::call_end`.
  Keep `hyperlight_guest::call_end` enabled at the levels of guest tracing
  output.
* An event outside any guest span goes to the call parent at once. If the
  call parent is not exported, for example because it is filtered or not
  sampled, the event is not exported either.
* Waiting events are capped at 8 MiB per layer, set with
  `with_max_pending_bytes`. Past the cap, events go to their call parents
  early. The layer keeps state for at most 1024 calls.
* `tracing-opentelemetry`'s `OpenTelemetrySpanExt` still works on host
  spans.
* The embedder passes the tracer, the object that creates OpenTelemetry
  spans. The layer never uses the global tracer. A tracer from another
  `opentelemetry` version fails to compile.

Exported attributes:

* Spans: `level`, `hyperlight.guest`, `hyperlight.call_id`,
  `hyperlight.guest_span_id`, `hyperlight.guest.target` and
  `hyperlight.guest.incomplete`.
* Events: `level`, `code.file.path`, `code.line.number`,
  `hyperlight.guest.target` and `hyperlight.call_id`.
* Both carry guest fields as `hyperlight.guest.field.<name>`, after
  Hyperlight's attributes, so span limits drop guest fields first.
* Without guest times, spans and events use the time the host received them
  and carry `hyperlight.guest.reception_time = true`.

### Guest code

Use the `tracing` macros, such as `info!` and `#[instrument]`. Only `tracing`
makes guest spans. `log` records, for example from `wasmtime`, and the C
API's `hl_log` become guest events.

### Streams

With the `streams` feature, `Sandbox::block_on` enters the guest in separate
turns to run async guest tasks. Each turn is its own call, with its own
`call_id` and no `function`. A guest span open at the
end of a turn closes as incomplete. Later events cannot name a span from an
earlier turn.

### What changes for users

Embedders:

* Guest tracing output is off until a sandbox level is set. `hyperlight-host`
  never reads `RUST_LOG`. A sandbox from a snapshot uses its own level, not
  the level captured in the snapshot. Unset means off.
* Guest tracing output reaches `tracing` subscribers only. `log` loggers
  such as `env_logger` no longer receive it through `tracing`'s `log`
  feature.
* Guest events are children of the call parent, not of whatever host span
  was current at the VM exit.
* Guest events drop `guest_module`. Unknown `guest_file` and `guest_line`
  are absent, not `"Unknown"` and `0`.
* Guest spans are span close events, not OpenTelemetry spans through
  `opentelemetry::global`. Use `hyperlight-otel` to export them.
* Guest spans and guest times also work on aarch64.
* Guest tracing output is cut, capped and escaped. Malformed output no longer
  fails the call.
* The spans on `Sandbox::call` and the other guest call methods move from
  `INFO` to `TRACE`. `call-to-guest` is `TRACE` and also wraps
  initialization. `call-to-host` is removed.
* `guest_log_level`, `get_guest_log_level` and `Sandbox::log_level` are
  renamed `guest_tracing_level`, `get_guest_tracing_level` and
  `Sandbox::set_guest_tracing_level`. `set_max_guest_log_level` is removed
  from the deprecated `SandboxConfiguration` and `UninitializedSandbox`.
  Use `SandboxBuilder::guest_tracing_level` or
  `Sandbox::set_guest_tracing_level`.
* `hyperlight-host` drops `opentelemetry` and `tracing-opentelemetry` from
  its normal dependencies.
* Snapshots move to ABI 13. Rebuild guests and recreate snapshots.

Guest authors:

* `hyperlight-guest-bin` always installs a global `tracing` subscriber, so
  guest code cannot install its own. It removes the `guest_logger` module and
  `log_message`.
* `hl_log` messages drop their `LEVEL: ` prefix.
* A failed send drops output. A failed `log` send used to panic the guest.
* The guest `call_guest_function` span moves from `INFO` to `TRACE`. The
  `generic_init` and `internal_dispatch_function` spans are removed.
* The `trace_guest` features of `hyperlight-host`, `hyperlight-guest`,
  `hyperlight-guest-bin` and `hyperlight-common` are removed. Drop them from
  feature lists.

Lower-level crates:

* `MsgKind::Log` becomes `MsgKind::Tracing`. `GuestContext::emit_log` becomes
  `send_tracing`, which takes a batch of records and a `deferred` flag.
  `hyperlight_guest::transport::try_with_ctx` is added.
* `hyperlight_common::trace` holds the records, `GuestTracingConfig`
  and `GuestTracingDelivery`. The `guest_log_data`, `guest_log_level` and
  `guest_trace_data` modules and `OutBAction::TraceBatch` are removed.
* The host passes `GuestTracingConfig` at guest entry and updates it in the
  scratch slot that held the guest log level. Replace
  `SCRATCH_TOP_GUEST_LOG_LEVEL_OFFSET` with
  `SCRATCH_TOP_GUEST_TRACING_CONFIG_OFFSET`, `guest_log_level_gva` with
  `guest_tracing_config_gva`, and `GUEST_LOG_FILTER_UPDATE_PENDING` with
  `GuestTracingConfig::UPDATE_PENDING`.
* `hyperlight-guest-tracing` removes its `trace` feature and its
  `invariant_tsc` module. Start the recorder with `init`, and each call with
  `call_start`. `flush` sends with a VM exit, and `flush_deferred` lets the
  host read at the next exit. The send hook takes a `deferred` flag.

## Design Details

### Pipeline

* The guest's `tracing` subscriber and `log` logger write records into one
  buffer, in program order. This recorder is always compiled in, so host and
  guest have no feature to match.
* At each call, the host checks which levels the subscriber may enable on
  the guest tracing targets. It passes the guest an event level, a span
  level, the delivery and the buffer size.
* The guest's levels are a hint. The host checks every guest event and span
  against the sandbox level.
* The host decodes each batch before the guest runs again. It emits guest
  events as it decodes them. At call end it emits span close events, parents
  first, then the `call_end` span.
* Span state belongs to one call. At call start the guest forgets earlier
  spans and any records it did not send.
* Guest times are counter readings, the TSC on x86_64 and `CNTVCT_EL0` on
  aarch64. The host gets the counter rate from the hypervisor on x86_64 and
  from `CNTFRQ_EL0` on aarch64, once per VM on its first traced call. It
  maps times to Unix time from one host clock sample at call start, and
  clamps them to the call. If the host cannot get the rate, it logs one
  warning with the reason and records have no guest times.

### Untrusted input and failures

* The host treats guest tracing output as data. It never turns guest strings
  into `tracing` metadata. [Limits](#limits) lists its caps.
* A span parent must be a known span with a lower ID, so parents form no
  cycles.
* On a panic, abort or unhandled exception, the guest tries to send its
  buffer first, unless its heap lock is held, since sending can allocate.
* After a failed or cancelled call, the host emits the batches the guest
  already sent. Output still in the guest buffer is lost.

### Performance

Measured against `main` on MSHV and KVM, release builds:

| Case | Change |
|---|---|
| Guest calls, guest tracing output off | None measured |
| `LogMessageN`, 1 to 100 guest `log` records | 74 to 95% less time |
| Span recording on, including calls with no guest spans, against `trace_guest` | 12 to 63% less time |
| Hash-verified snapshot loads | 1.3 to 1.7% slower |

The span runs use `trace_guest` on host and guest and the default global
OpenTelemetry tracer on `main`. This change uses a discarding subscriber.
Release guests grow by 24 to 31 KB.

### Test plan

* End to end with real guests: levels, filters, all three delivery modes,
  snapshots, and output order around host calls.
* Failures: panic, abort, exception, cancel, small queues, and streams.
* Untrusted input: malformed batches, limits and clamped times, plus fuzzing
  of the decoder.
* OpenTelemetry: export with an in-memory tracer, filtered span closes and
  parents on other threads.
* Benchmarks against `main` with output off, events on and spans on.

## Drawbacks

* Guest tracing output, including `ERROR` events, is off until the embedder
  sets a level. Wrappers such as `hyperlight-wasm` must pass it through.
* Under `info`, `fmt` prints one line per guest span, unless the filter turns
  off `hyperlight_guest::span`.
* All guest events share one target, so a filter cannot select one guest
  module.
* In `fmt`, guest events are not nested in guest spans. They name their span
  in `guest_span`.
* Guest spans appear at call end, not while they run.
* Host function spans are not nested under the guest span that made the
  call.
* `hyperlight-otel` holds guest events in memory until their span closes.
* The guest's level hint cannot express span or field filters, so a guest can
  send output the subscriber then drops.
* The targets, field names and `fields` format become stable API.
* In `DropWhenFull`, a burst can fill the buffer and lose later records,
  including errors. A lost span open leaves events without a guest span. A
  lost span close marks the span incomplete.

## Alternatives

* Separate sandbox levels for events and spans. That adds a second setting.
  The subscriber can already filter events and spans by target.
* A typed sink on `SandboxBuilder`. It would be configured apart from the
  subscriber that already filters host output.
* An OpenTelemetry tracer on `SandboxBuilder`. It puts `opentelemetry` 0.x
  into the `hyperlight-host` API.
* Replaying guest spans as host `tracing` spans. They would carry the host's
  decode times, not guest times. Emitting them as they open still needs a
  close record for exporters.
* Marking call end with an event. `fmt` would print a line for each marker
  it accepts.
* A separate `log` path. One recorder keeps `log` and `tracing` output in one
  ordered stream.
* Keeping `call-to-host` under the active guest span. The host would need
  the guest span before the host span opens, and OpenTelemetry cannot
  reparent a started span. It can be added later.
* A fixed memory region the host reads after a cancel. It adds a second
  transport.
* A host budget of events or bytes per call. It bounds output in every mode
  and can be added later.
* Measuring the TSC rate on the host, once per process on a background
  thread. It needs a hidden thread that busy waits. Calls before it ends
  have no guest times, and a pause between a clock read and its TSC read
  skews the rate. The hypervisor already knows the guest rate.
