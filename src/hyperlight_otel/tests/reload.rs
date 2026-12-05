// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! A host function reloads the filter mid-call to drop span close events.

mod common;

use common::*;
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;

#[test]
fn reload_mid_call_keeps_buffered_event() {
    let (exporter, _provider, tracer) = otel();
    let (filter, handle) = reload::Layer::new(Targets::new().with_default(LevelFilter::TRACE));
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let dispatch = Dispatch::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(hyperlight_otel::wrap(bridge, tracer)),
    );
    with_default(&dispatch, || {
        let app = tracing::info_span!("app");
        let _app = app.enter();
        let call_id = next_call_id();
        guest_event(app.id(), call_id, Some(1), BASE_NS + 10, "before reload");
        handle
            .reload(
                Targets::new()
                    .with_default(LevelFilter::TRACE)
                    .with_target("hyperlight_guest::span", LevelFilter::OFF),
            )
            .unwrap();
        span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 20);
    });

    let spans = finished(&exporter);
    assert_eq!(spans.len(), 1);
    assert_eq!(event_names(find(&spans, "app")), ["before reload"]);
}
