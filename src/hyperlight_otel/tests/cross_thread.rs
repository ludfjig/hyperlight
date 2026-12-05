// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! The last handle of a call parent is dropped on another thread.

mod common;

use std::thread;

use common::*;
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn parent_closed_on_another_thread_releases_events() {
    let (exporter, _provider, tracer) = otel();
    let filter = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("hyperlight_guest::span", LevelFilter::OFF);
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let dispatch = Dispatch::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(hyperlight_otel::wrap(bridge, tracer)),
    );
    with_default(&dispatch, || {
        let app = tracing::info_span!("app");
        let call_id = next_call_id();
        app.in_scope(|| {
            guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "waiting");
            span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 20);
        });
        let last = app.clone();
        drop(app);
        assert!(finished(&exporter).is_empty());
        thread::spawn(move || drop(last)).join().unwrap();
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    assert_eq!(event_names(find(&spans, "app")), ["waiting"]);
}

#[test]
fn over_cap_events_go_to_parent_before_cross_thread_close() {
    let (exporter, _provider, tracer) = otel();
    let filter = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("hyperlight_guest::span", LevelFilter::OFF);
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    // Room for one buffered event, not two.
    let layer = hyperlight_otel::wrap(bridge, tracer).with_max_pending_bytes(600);
    let dispatch = Dispatch::new(tracing_subscriber::registry().with(filter).with(layer));
    with_default(&dispatch, || {
        let app = tracing::info_span!("app");
        let call_id = next_call_id();
        app.in_scope(|| {
            guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "buffered");
            guest_event(app.id(), call_id, Some(1), BASE_NS + 20, "over cap");
            span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 30);
        });
        let last = app.clone();
        drop(app);
        thread::spawn(move || drop(last)).join().unwrap();
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    let mut names = event_names(find(&spans, "app"));
    names.sort();
    assert_eq!(names, ["buffered", "over cap"]);
}
