// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! One thread releases a call's leftover events while another closes the call parent.

mod common;

use std::sync::{Arc, Barrier};
use std::thread;

use common::*;
use tracing::Dispatch;
use tracing::dispatcher::with_default;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;

const ROUNDS: u64 = 200;

#[test]
fn release_racing_parent_close_exports_once() {
    let (exporter, _provider, tracer) = otel();
    let filter = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("hyperlight_guest::span", LevelFilter::INFO);
    let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
    let dispatch = Dispatch::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(hyperlight_otel::wrap(bridge, tracer)),
    );
    with_default(&dispatch, || {
        for round in 0..ROUNDS {
            let app = tracing::info_span!("app", round);
            let call_id = next_call_id();
            app.in_scope(|| {
                guest_event(app.id(), call_id, Some(1), BASE_NS + 1, "in handle");
                guest_event(app.id(), call_id, Some(2), BASE_NS + 2, "leftover");
                span_close(call_id, 1, None, "handle", BASE_NS, BASE_NS + 10);
                // Filtered, so span 2's event stays pending after the call ends.
                span_close_debug(call_id, 2, "filtered", BASE_NS + 1, BASE_NS + 5);
            });
            let barrier = Arc::new(Barrier::new(2));
            let closer = {
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    drop(app);
                })
            };
            barrier.wait();
            // A record of the next call releases the ended call's leftovers.
            guest_event(None, next_call_id(), None, BASE_NS, "next");
            closer.join().unwrap();
        }
    });

    let spans = finished(&exporter);
    let apps: Vec<_> = spans.iter().filter(|span| span.name == "app").collect();
    assert_eq!(apps.len() as u64, ROUNDS);
    for app in apps {
        assert_eq!(event_names(app), ["leftover"]);
    }
}
