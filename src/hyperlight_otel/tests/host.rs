// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Exports guest tracing output from a real sandbox.

mod common;

use std::sync::Mutex;
use std::time::SystemTime;

use common::*;
use hyperlight_host::SandboxBuilder;
use opentelemetry_sdk::trace::SpanData;
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;

/// Each test installs its own filter. Running them one at a time keeps
/// cached callsite interest from mixing filters.
static SERIAL: Mutex<()> = Mutex::new(());

struct Run {
    spans: Vec<SpanData>,
    start: SystemTime,
    end: SystemTime,
}

fn run(filter: &str) -> Run {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (exporter, _provider, tracer) = otel();
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let dispatch = Dispatch::new(
        tracing_subscriber::registry()
            .with(EnvFilter::new(filter))
            .with(hyperlight_otel::wrap(bridge, tracer)),
    );
    let (start, end) = with_default(&dispatch, || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let mut sandbox = SandboxBuilder::from_file(hyperlight_testing::simple_guest_as_pathbuf())
            .guest_tracing_level(LevelFilter::TRACE)
            .build()
            .unwrap();
        let start = SystemTime::now();
        let depth: u32 = sandbox
            .call("FuzzGuestTrace", (3u32, "nested".to_string()))
            .unwrap();
        assert_eq!(depth, 3);
        sandbox
            .call::<()>("LogMessage", ("hi".to_string(), 3i32))
            .unwrap();
        (start, SystemTime::now())
    });
    Run {
        spans: finished(&exporter),
        start,
        end,
    }
}

fn is_guest(span: &SpanData) -> bool {
    attribute(span, "hyperlight.guest").as_deref() == Some("true")
}

/// Every exported event with this name, with the span that holds it, its
/// time, and whether that time is the host reception time.
fn events_named<'a>(spans: &'a [SpanData], name: &str) -> Vec<(&'a SpanData, SystemTime, bool)> {
    spans
        .iter()
        .flat_map(|span| {
            span.events
                .iter()
                .filter(move |event| event.name == name)
                .map(move |event| {
                    let received = event
                        .attributes
                        .iter()
                        .any(|kv| kv.key.as_str() == "hyperlight.guest.reception_time");
                    (span, event.timestamp, received)
                })
        })
        .collect()
}

fn parent<'a>(spans: &'a [SpanData], span: &SpanData) -> Option<&'a SpanData> {
    spans
        .iter()
        .find(|candidate| span_id(candidate) == span.parent_span_id)
}

fn has_ancestor(spans: &[SpanData], span: &SpanData, ancestor: &SpanData) -> bool {
    let mut next = parent(spans, span);
    while let Some(span) = next {
        if span_id(span) == span_id(ancestor) {
            return true;
        }
        next = parent(spans, span);
    }
    false
}

fn call_to_guest<'a>(spans: &'a [SpanData], function: &str) -> &'a SpanData {
    let mut found = spans.iter().filter(|span| {
        span.name == "call-to-guest" && attribute(span, "function").as_deref() == Some(function)
    });
    let span = found.next().expect("no call-to-guest span");
    assert!(found.next().is_none());
    span
}

#[test]
fn guest_spans_nest_with_mapped_times() {
    let run = run("trace");
    let spans = &run.spans;
    let app = find(spans, "app");
    let call = call_to_guest(spans, "FuzzGuestTrace");
    assert!(has_ancestor(spans, call, app));

    let fuzz: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "fuzz_traced_function")
        .collect();
    assert_eq!(fuzz.len(), 4);
    for span in &fuzz {
        assert!(is_guest(span));
        assert!(has_ancestor(spans, span, call));
        assert!(run.start <= span.start_time && span.start_time <= span.end_time);
        assert!(span.end_time <= run.end);
        assert_eq!(
            attribute(span, "hyperlight.guest.incomplete").as_deref(),
            Some("false")
        );
    }

    // Depth of each fuzz span below the outermost one.
    let depth = |span: &SpanData| {
        let mut depth = 0;
        let mut next = parent(spans, span);
        while let Some(span) = next.filter(|span| span.name == "fuzz_traced_function") {
            depth += 1;
            next = parent(spans, span);
        }
        depth
    };
    let mut depths: Vec<_> = fuzz.iter().map(|span| depth(span)).collect();
    depths.sort();
    assert_eq!(depths, [0, 1, 2, 3]);

    let nested = events_named(spans, "nested");
    assert_eq!(nested.len(), 3);
    let mut nested_depths: Vec<_> = nested
        .iter()
        .map(|(span, time, received)| {
            assert_eq!(span.name, "fuzz_traced_function");
            assert!(!*received && span.start_time <= *time && *time <= span.end_time);
            depth(span)
        })
        .collect();
    nested_depths.sort();
    assert_eq!(nested_depths, [0, 1, 2]);

    let hi = events_named(spans, "hi");
    assert_eq!(hi.len(), 1);
    let (holder, time, _) = hi[0];
    assert!(run.start <= time && time <= run.end);
    let log_call = call_to_guest(spans, "LogMessage");
    assert!(span_id(holder) == span_id(log_call) || has_ancestor(spans, holder, log_call));
}

#[test]
fn info_filter_attaches_events_to_embedder_span() {
    for filter in ["info", "info,hyperlight_guest::span=off"] {
        let run = run(filter);
        let spans = &run.spans;
        assert!(spans.iter().all(|span| !is_guest(span)), "{filter}");
        let app = find(spans, "app");
        assert_eq!(
            event_names(app),
            ["nested", "nested", "nested", "hi"],
            "{filter}"
        );
        for event in app.events.iter() {
            assert!(run.start <= event.timestamp && event.timestamp <= run.end);
        }
    }
}

#[test]
fn guest_spans_off_attaches_events_to_call_to_guest() {
    let run = run("trace,hyperlight_guest::span=off");
    let spans = &run.spans;
    assert!(spans.iter().all(|span| !is_guest(span)));
    let fuzz_call = call_to_guest(spans, "FuzzGuestTrace");
    assert_eq!(event_names(fuzz_call), ["nested", "nested", "nested"]);
    assert_eq!(event_names(call_to_guest(spans, "LogMessage")), ["hi"]);
    assert_eq!(events_named(spans, "nested").len(), 3);
}
