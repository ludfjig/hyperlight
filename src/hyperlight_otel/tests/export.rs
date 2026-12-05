// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

mod common;

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::SystemTime;

use common::*;
use opentelemetry::trace::{SpanId, Status};
use opentelemetry_sdk::trace::{SdkTracer, SpanData};
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing_subscriber::layer::SubscriberExt;

fn wrapped(tracer: SdkTracer, context_activation: bool) -> Dispatch {
    let bridge = tracing_opentelemetry::layer()
        .with_tracer(tracer.clone())
        .with_context_activation(context_activation);
    Dispatch::new(tracing_subscriber::registry().with(hyperlight_otel::wrap(bridge, tracer)))
}

fn call_span(spans: &[SpanData], call_id: u64) -> &SpanData {
    let mut found = spans.iter().filter(|span| {
        span.name == "call-to-guest" && attribute(span, "call_id") == Some(call_id.to_string())
    });
    let span = found.next().expect("no call-to-guest span");
    assert!(found.next().is_none());
    span
}

fn check_nesting(context_activation: bool) {
    let (exporter, _provider, tracer) = otel();
    let dispatch = wrapped(tracer, context_activation);
    with_default(&dispatch, || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        let call = call_to_guest(call_id);
        let _call = call.enter();
        guest_event(call.id(), call_id, Some(1), BASE_NS + 100, "in handle");
        guest_event(call.id(), call_id, Some(2), BASE_NS + 200, "in parse");
        guest_event(call.id(), call_id, None, BASE_NS + 300, "outside spans");
        span_close(call_id, 1, None, "handle", BASE_NS + 50, BASE_NS + 500);
        span_close(call_id, 2, Some(1), "parse", BASE_NS + 150, BASE_NS + 250);
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 4);
    let app = find(&spans, "app");
    let call = find(&spans, "call-to-guest");
    let handle = find(&spans, "handle");
    let parse = find(&spans, "parse");

    assert_eq!(call.parent_span_id, span_id(app));
    assert_eq!(handle.parent_span_id, span_id(call));
    assert_eq!(parse.parent_span_id, span_id(handle));
    assert_eq!(parse.span_context.trace_id(), app.span_context.trace_id());

    assert_eq!(handle.start_time, at(BASE_NS + 50));
    assert_eq!(handle.end_time, at(BASE_NS + 500));
    assert_eq!(parse.start_time, at(BASE_NS + 150));
    assert_eq!(parse.end_time, at(BASE_NS + 250));

    assert_eq!(event_names(handle), ["in handle"]);
    assert_eq!(handle.events[0].timestamp, at(BASE_NS + 100));
    assert_eq!(event_names(parse), ["in parse"]);
    assert_eq!(parse.events[0].timestamp, at(BASE_NS + 200));
    assert_eq!(event_names(call), ["outside spans"]);
    assert_eq!(call.events[0].timestamp, at(BASE_NS + 300));
    assert!(app.events.is_empty());

    assert_eq!(
        attribute(handle, "hyperlight.guest").as_deref(),
        Some("true")
    );
    assert_eq!(
        attribute(handle, "hyperlight.guest_span_id").as_deref(),
        Some("1")
    );
    assert_eq!(
        attribute(handle, "hyperlight.guest.field.k").as_deref(),
        Some("v")
    );
    assert_eq!(
        attribute(handle, "hyperlight.guest.incomplete").as_deref(),
        Some("false")
    );
    let user = handle.events[0]
        .attributes
        .iter()
        .find(|kv| kv.key.as_str() == "hyperlight.guest.field.user")
        .map(|kv| kv.value.as_str().into_owned());
    assert_eq!(user.as_deref(), Some("42"));
}

#[test]
fn guest_spans_nest_under_call_to_guest() {
    check_nesting(true);
}

#[test]
fn guest_spans_nest_with_context_activation_off() {
    check_nesting(false);
}

#[test]
fn root_guest_spans_go_under_embedder_span() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_event(app.id(), call_id, Some(1), BASE_NS + 100, "in handle");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 200);
    });

    let spans = finished(&exporter);
    let app = find(&spans, "app");
    let handle = find(&spans, "handle");
    assert_eq!(handle.parent_span_id, span_id(app));
    assert_eq!(event_names(handle), ["in handle"]);
    assert!(app.events.is_empty());
}

#[test]
fn guest_spans_start_a_new_trace_without_call_parent() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let call_id = next_call_id();
        guest_event(None, call_id, Some(1), BASE_NS + 100, "in handle");
        guest_event(None, call_id, None, BASE_NS + 150, "nowhere to go");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 200);
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    let handle = find(&spans, "handle");
    assert_eq!(handle.parent_span_id, SpanId::INVALID);
    assert_eq!(event_names(handle), ["in handle"]);
}

#[test]
fn zero_span_call_exports_each_event_once() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_event(app.id(), call_id, None, BASE_NS + 1, "first");
        guest_event(app.id(), call_id, None, BASE_NS + 2, "second");
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    let app = find(&spans, "app");
    assert_eq!(event_names(app), ["first", "second"]);
    assert_eq!(app.events[1].timestamp, at(BASE_NS + 2));
}

#[test]
fn guest_error_does_not_set_host_status() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_error(app.id(), call_id, None, BASE_NS + 1, "outside");
        guest_error(app.id(), call_id, Some(1), BASE_NS + 2, "inside");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 10);
    });

    let spans = finished(&exporter);
    let app = find(&spans, "app");
    let handle = find(&spans, "handle");
    assert_eq!(app.status, Status::Unset);
    assert_eq!(handle.status, Status::Unset);
    assert_eq!(event_names(app), ["outside"]);
    assert_eq!(event_names(handle), ["inside"]);
}

#[test]
fn nested_calls_on_one_thread() {
    let (exporter, _provider, tracer) = otel();
    let (outer_id, inner_id) = (next_call_id(), next_call_id());
    with_default(&wrapped(tracer, true), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let outer = call_to_guest(outer_id);
        let _outer = outer.enter();
        guest_event(outer.id(), outer_id, Some(1), BASE_NS + 10, "a1");
        {
            let host_fn = tracing::info_span!("host_fn");
            let _host_fn = host_fn.enter();
            let inner = call_to_guest(inner_id);
            let _inner = inner.enter();
            guest_event(inner.id(), inner_id, Some(1), BASE_NS + 20, "b1");
            span_close(inner_id, 1, None, "inner", BASE_NS + 15, BASE_NS + 25);
        }
        guest_event(outer.id(), outer_id, Some(1), BASE_NS + 30, "a2");
        span_close(outer_id, 1, None, "outer", BASE_NS + 5, BASE_NS + 40);
    });

    let spans = finished(&exporter);
    let outer = find(&spans, "outer");
    let inner = find(&spans, "inner");
    assert_eq!(event_names(outer), ["a1", "a2"]);
    assert_eq!(event_names(inner), ["b1"]);
    assert_eq!(outer.parent_span_id, span_id(call_span(&spans, outer_id)));
    assert_eq!(inner.parent_span_id, span_id(call_span(&spans, inner_id)));
}

#[test]
fn calls_on_two_threads() {
    let (exporter, _provider, tracer) = otel();
    let dispatch = wrapped(tracer, true);
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|i| {
            let dispatch = dispatch.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                with_default(&dispatch, || {
                    let app = tracing::info_span!("app", thread = i);
                    let _app = app.enter();
                    let call_id = next_call_id();
                    guest_event(app.id(), call_id, Some(1), BASE_NS + i, &format!("e{i}"));
                    barrier.wait();
                    span_close(
                        call_id,
                        1,
                        None,
                        &format!("guest{i}"),
                        BASE_NS,
                        BASE_NS + 10,
                    );
                });
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }

    let spans = finished(&exporter);
    for i in 0..2 {
        let guest = find(&spans, &format!("guest{i}"));
        assert_eq!(event_names(guest), [format!("e{i}")]);
        let app = spans
            .iter()
            .find(|span| span.name == "app" && attribute(span, "thread") == Some(i.to_string()))
            .unwrap();
        assert_eq!(guest.parent_span_id, span_id(app));
    }
}

#[test]
fn event_inside_host_span_binds_to_call_parent() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let call_id = next_call_id();
        let call = call_to_guest(call_id);
        let _call = call.enter();
        {
            // A Hyperlight span around a VM exit, closed before the guest span.
            let exit = tracing::trace_span!(target: "hyperlight_host::outb", "handle_outb");
            let _exit = exit.enter();
            guest_event(call.id(), call_id, Some(1), BASE_NS + 10, "during exit");
        }
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 20);
    });

    let spans = finished(&exporter);
    let call = find(&spans, "call-to-guest");
    let exit = find(&spans, "handle_outb");
    let handle = find(&spans, "handle");
    assert_eq!(event_names(handle), ["during exit"]);
    assert!(exit.events.is_empty());
    assert_eq!(handle.parent_span_id, span_id(call));
}

#[test]
fn byte_cap_releases_events_to_call_parent() {
    let (exporter, _provider, tracer) = otel();
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let layer = hyperlight_otel::wrap(bridge, tracer).with_max_pending_bytes(1);
    with_default(
        &Dispatch::new(tracing_subscriber::registry().with(layer)),
        || {
            let app = tracing::info_span!("app");
            let _app = app.enter();
            let call_id = next_call_id();
            guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "over cap");
            span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 20);
        },
    );

    let spans = finished(&exporter);
    assert_eq!(event_names(find(&spans, "app")), ["over cap"]);
    assert!(find(&spans, "handle").events.is_empty());
}

#[test]
fn byte_cap_never_evicts_the_running_call() {
    let (exporter, _provider, tracer) = otel();
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    // Room for one buffered event, not two.
    let layer = hyperlight_otel::wrap(bridge, tracer).with_max_pending_bytes(600);
    with_default(
        &Dispatch::new(tracing_subscriber::registry().with(layer)),
        || {
            let app = tracing::info_span!("app");
            let _app = app.enter();
            let call_id = next_call_id();
            guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "a");
            guest_event(app.id(), call_id, Some(2), BASE_NS + 20, "b");
            span_close(call_id, 1, None, "outer", BASE_NS, BASE_NS + 40);
            span_close(call_id, 2, Some(1), "inner", BASE_NS + 15, BASE_NS + 30);
        },
    );

    let spans = finished(&exporter);
    let app = find(&spans, "app");
    let outer = find(&spans, "outer");
    let inner = find(&spans, "inner");
    assert_eq!(event_names(outer), ["a"]);
    assert_eq!(event_names(app), ["b"]);
    assert!(inner.events.is_empty());
    assert_eq!(inner.parent_span_id, span_id(outer));
}

#[test]
fn untimed_span_covers_its_events_and_is_marked() {
    let (exporter, _provider, tracer) = otel();
    let before = SystemTime::now();
    with_default(&wrapped(tracer, true), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_event(app.id(), call_id, Some(1), BASE_NS, "early");
        span_close_untimed(call_id, 1, "handle");
    });

    let spans = finished(&exporter);
    let handle = find(&spans, "handle");
    assert_eq!(
        attribute(handle, "hyperlight.guest.reception_time").as_deref(),
        Some("true")
    );
    assert_eq!(event_names(handle), ["early"]);
    assert_eq!(handle.start_time, at(BASE_NS));
    assert!(handle.end_time >= before);
}

#[test]
fn standalone_layer_exports_guest_spans() {
    let (exporter, _provider, tracer) = otel();
    let subscriber = tracing_subscriber::registry().with(hyperlight_otel::layer(tracer));
    with_default(&Dispatch::new(subscriber), || {
        let call_id = next_call_id();
        guest_event(None, call_id, Some(1), BASE_NS + 10, "in handle");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 20);
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    let handle = find(&spans, "handle");
    assert_eq!(handle.parent_span_id, SpanId::INVALID);
    assert_eq!(event_names(handle), ["in handle"]);
}

/// Enables everything, like a `TRACE` formatting layer.
struct All;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for All {}

#[test]
fn per_layer_filter_uses_nearest_visible_parent() {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::filter::LevelFilter;

    let (exporter, _provider, tracer) = otel();
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let subscriber = tracing_subscriber::registry()
        .with(All)
        .with(hyperlight_otel::wrap(bridge, tracer).with_filter(LevelFilter::INFO));
    with_default(&Dispatch::new(subscriber), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        // `call-to-guest` exists for `All` but this layer filters it out.
        let call = call_to_guest(call_id);
        let _call = call.enter();
        guest_event(call.id(), call_id, None, BASE_NS + 100, "outside spans");
        guest_event(call.id(), call_id, Some(1), BASE_NS + 200, "in handle");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 300);
    });

    let spans = finished(&exporter);
    let app = find(&spans, "app");
    let handle = find(&spans, "handle");
    assert_eq!(event_names(app), ["outside spans"]);
    assert_eq!(handle.parent_span_id, span_id(app));
    assert_eq!(event_names(handle), ["in handle"]);
}

#[test]
fn span_only_call_under_hidden_root_starts_a_new_trace() {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::filter::LevelFilter;

    let (exporter, _provider, tracer) = otel();
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let subscriber = tracing_subscriber::registry()
        .with(All)
        .with(hyperlight_otel::wrap(bridge, tracer).with_filter(LevelFilter::INFO));
    with_default(&Dispatch::new(subscriber), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        // An independent root that this layer filters out.
        let detached = tracing::debug_span!(parent: None, "detached");
        let _detached = detached.enter();
        let call_id = next_call_id();
        let call = call_to_guest(call_id);
        let _call = call.enter();
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 300);
    });

    let spans = finished(&exporter);
    let app = find(&spans, "app");
    let handle = find(&spans, "handle");
    assert_eq!(handle.parent_span_id, SpanId::INVALID);
    assert_ne!(handle.span_context.trace_id(), app.span_context.trace_id());
}

#[test]
fn suppressed_telemetry_exports_no_guest_tracing() {
    let (exporter, _provider, tracer) = otel();
    with_default(&wrapped(tracer, true), || {
        let _suppressed = opentelemetry::Context::enter_telemetry_suppressed_scope();
        let call_id = next_call_id();
        guest_event(None, call_id, Some(2), BASE_NS + 100, "in parse");
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 300);
        span_close(call_id, 2, Some(1), "parse", BASE_NS + 50, BASE_NS + 200);
    });
    assert!(finished(&exporter).is_empty());
}
