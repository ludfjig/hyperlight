// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Emits the events `hyperlight-host` emits for guest tracing output, and reads the export.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::trace::{SpanId, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracer, SdkTracerProvider, SpanData};
use tracing::span::Id;
use tracing::{Level, Span};

pub const BASE_NS: u64 = 1_795_029_435_000_000_000;

static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_call_id() -> u64 {
    NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn otel() -> (InMemorySpanExporter, SdkTracerProvider, SdkTracer) {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let tracer = provider.tracer("test");
    (exporter, provider, tracer)
}

pub fn call_to_guest(call_id: u64) -> Span {
    tracing::trace_span!(target: "hyperlight_host::sandbox", "call-to-guest", call_id, function = "handle")
}

/// A guest event at `INFO`.
pub fn guest_event(
    parent: Option<Id>,
    call_id: u64,
    guest_span_id: Option<u64>,
    unix_ns: u64,
    message: &str,
) {
    tracing::event!(
        target: "hyperlight_guest",
        parent: parent,
        Level::INFO,
        call_id = call_id,
        guest_target = "simpleguest",
        guest_file = "src/main.rs",
        guest_line = 12u64,
        guest_span_id = guest_span_id,
        guest_span = "handle",
        unix_ns = unix_ns,
        fields = r#"{"user":"42"}"#,
        "{}",
        message
    );
}

/// A guest event at `ERROR`.
pub fn guest_error(
    parent: Option<Id>,
    call_id: u64,
    guest_span_id: Option<u64>,
    unix_ns: u64,
    message: &str,
) {
    tracing::event!(
        target: "hyperlight_guest",
        parent: parent,
        Level::ERROR,
        call_id = call_id,
        guest_target = "simpleguest",
        guest_span_id = guest_span_id,
        unix_ns = unix_ns,
        "{}",
        message
    );
}

/// A guest span close event at `INFO`.
pub fn span_close(
    call_id: u64,
    guest_span_id: u64,
    guest_parent_id: Option<u64>,
    name: &str,
    start_unix_ns: u64,
    end_unix_ns: u64,
) {
    tracing::event!(
        target: "hyperlight_guest::span",
        parent: None,
        Level::INFO,
        call_id = call_id,
        guest_span_id = guest_span_id,
        guest_parent_id = guest_parent_id,
        name = name,
        guest_target = "simpleguest",
        start_unix_ns = start_unix_ns,
        end_unix_ns = end_unix_ns,
        fields = r#"{"k":"v"}"#,
        incomplete = false
    );
}

/// A guest span close event at `DEBUG`.
pub fn span_close_debug(
    call_id: u64,
    guest_span_id: u64,
    name: &str,
    start_unix_ns: u64,
    end_unix_ns: u64,
) {
    tracing::event!(
        target: "hyperlight_guest::span",
        parent: None,
        Level::DEBUG,
        call_id = call_id,
        guest_span_id = guest_span_id,
        name = name,
        guest_target = "simpleguest",
        start_unix_ns = start_unix_ns,
        end_unix_ns = end_unix_ns,
        incomplete = false
    );
}

/// A guest span close event with no guest times.
pub fn span_close_untimed(call_id: u64, guest_span_id: u64, name: &str) {
    tracing::event!(
        target: "hyperlight_guest::span",
        parent: None,
        Level::INFO,
        call_id = call_id,
        guest_span_id = guest_span_id,
        name = name,
        guest_target = "simpleguest",
        incomplete = false
    );
}

/// The span that marks the end of a call, at `INFO`.
pub fn call_end(call_id: u64) {
    drop(tracing::span!(
        target: "hyperlight_guest::call_end",
        parent: None,
        Level::INFO,
        "call_end",
        call_id = call_id
    ));
}

pub fn at(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

pub fn finished(exporter: &InMemorySpanExporter) -> Vec<SpanData> {
    exporter.get_finished_spans().unwrap()
}

pub fn find<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    let mut found = spans.iter().filter(|span| span.name == name);
    let span = found.next().unwrap_or_else(|| panic!("no span {name}"));
    assert!(found.next().is_none(), "span {name} exported twice");
    span
}

pub fn event_names(span: &SpanData) -> Vec<String> {
    span.events
        .iter()
        .map(|event| event.name.to_string())
        .collect()
}

pub fn span_id(span: &SpanData) -> SpanId {
    span.span_context.span_id()
}

pub fn attribute(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}
