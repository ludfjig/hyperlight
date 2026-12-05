// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! A filter that passes guest events but drops `DEBUG` span close events.

mod common;

use common::*;
use opentelemetry::trace::{TraceContextExt, Tracer as _};
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;

fn filtered(tracer: opentelemetry_sdk::trace::SdkTracer) -> Dispatch {
    let filter = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("hyperlight_guest::span", LevelFilter::INFO);
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    Dispatch::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(hyperlight_otel::wrap(bridge, tracer)),
    )
}

#[test]
fn idle_thread_releases_at_parent_close() {
    let (exporter, _provider, tracer) = otel();
    with_default(&filtered(tracer), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "waiting");
        span_close_debug(call_id, 1, "handle", BASE_NS, BASE_NS + 20);
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    let app = find(&spans, "app");
    assert_eq!(event_names(app), ["waiting"]);
    assert_eq!(app.events[0].timestamp, at(BASE_NS + 10));
}

#[test]
fn next_call_releases_leftovers_of_ended_call() {
    let (exporter, _provider, tracer) = otel();
    with_default(&filtered(tracer), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let first = next_call_id();
        guest_event(app.id(), first, Some(1), BASE_NS + 10, "in handle");
        guest_event(app.id(), first, Some(2), BASE_NS + 11, "in filtered span");
        span_close(first, 1, None, "handle", BASE_NS, BASE_NS + 20);
        span_close_debug(first, 2, "filtered", BASE_NS + 5, BASE_NS + 15);
        let second = next_call_id();
        guest_event(app.id(), second, None, BASE_NS + 30, "next call");
    });

    let spans = finished(&exporter);
    assert_eq!(event_names(find(&spans, "handle")), ["in handle"]);
    // Released by the next call's record, not at the app span's close.
    assert_eq!(
        event_names(find(&spans, "app")),
        ["in filtered span", "next call"]
    );
}

#[test]
fn call_end_releases_events_to_a_raw_parent_before_it_ends() {
    let (exporter, _provider, tracer) = otel();
    let filter = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("hyperlight_guest::span", LevelFilter::INFO);
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(hyperlight_otel::layer(tracer.clone()));
    let raw = opentelemetry::Context::current_with_span(tracer.start("raw"));
    {
        let _raw = raw.clone().attach();
        with_default(&Dispatch::new(subscriber), || {
            let call_id = next_call_id();
            guest_event(None, call_id, Some(1), BASE_NS + 10, "waiting");
            span_close_debug(call_id, 1, "handle", BASE_NS, BASE_NS + 20);
            call_end(call_id);
        });
    }
    raw.span().end();

    let spans = finished(&exporter);
    assert_eq!(event_names(find(&spans, "raw")), ["waiting"]);
}

#[test]
fn released_events_keep_their_order_across_guest_spans() {
    let (exporter, _provider, tracer) = otel();
    with_default(&filtered(tracer), || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        for (span, message) in [(1, "a1"), (2, "b1"), (1, "a2"), (2, "b2"), (1, "a3")] {
            guest_event(app.id(), call_id, Some(span), BASE_NS + 10, message);
        }
        span_close_debug(call_id, 1, "first", BASE_NS, BASE_NS + 20);
        span_close_debug(call_id, 2, "second", BASE_NS, BASE_NS + 20);
        call_end(call_id);
    });

    let spans = finished(&exporter);
    assert_eq!(
        event_names(find(&spans, "app")),
        ["a1", "b1", "a2", "b2", "a3"]
    );
}
