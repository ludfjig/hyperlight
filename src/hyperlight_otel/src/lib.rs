// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Exports Hyperlight guest spans and events to OpenTelemetry.
//!
//! `hyperlight-host` emits guest tracing output as `tracing` events. Guest events use
//! target [`GUEST_EVENT_TARGET`]. Guest spans arrive at the end of each guest
//! call as span close events with target [`GUEST_SPAN_TARGET`]. This crate
//! turns them into OpenTelemetry spans with mapped guest times, and attaches
//! each guest event to its guest span.
//!
//! Use [`wrap`] when the embedder also uses `tracing-opentelemetry`. It hides
//! guest events from the wrapped layer, so each guest event is exported once
//! and a guest `ERROR` event never sets the status of a host span. Use
//! [`layer`] only without `tracing-opentelemetry`.
//!
//! ```no_run
//! use opentelemetry::trace::TracerProvider as _;
//! use tracing_subscriber::layer::SubscriberExt;
//! use tracing_subscriber::util::SubscriberInitExt;
//!
//! # fn run(provider: opentelemetry_sdk::trace::SdkTracerProvider) {
//! let tracer = provider.tracer("app");
//! tracing_subscriber::registry()
//!     .with(hyperlight_otel::wrap(
//!         tracing_opentelemetry::layer().with_tracer(tracer.clone()),
//!         tracer,
//!     ))
//!     .init();
//! # }
//! ```
//!
//! Placement:
//! * A guest span's parent is its guest parent span. A root guest span goes
//!   under the call parent: `call-to-guest` when the filter enables it, else
//!   the span the embedder called the sandbox in. With neither, it starts a
//!   new trace. When a per-layer filter hides the call parent from this
//!   layer, its nearest visible ancestor takes its place. For a call with no
//!   guest event inside a guest span, the layer uses the span current at call
//!   end. A host function that leaves a span entered after it returns changes
//!   that span.
//! * Guest tracing output is skipped while the current OpenTelemetry context
//!   suppresses telemetry.
//! * A guest event goes into its guest span. An event outside any exported
//!   guest span goes into the call parent's span. With no recording call
//!   parent, it is not exported, as `tracing-opentelemetry` does for any event
//!   outside a span.
//! * Times are mapped guest times. Without them, spans and events use the host
//!   reception time and carry `hyperlight.guest.reception_time = true`. Guest
//!   fields become attributes named `hyperlight.guest.field.<key>`. SDK span
//!   limits apply.
//!
//! Guest events wait for their guest span to close. The layer must see
//! [`GUEST_SPAN_TARGET`] at the same levels as [`GUEST_EVENT_TARGET`].
//! Otherwise waiting events go to the call parent's span when the call ends.
//! The host marks the end of each call with a span on
//! [`GUEST_CALL_END_TARGET`], at the most severe level of the call's guest
//! tracing output. Keep it enabled, even when span closes are filtered. Without it,
//! waiting events go to the call parent's span when that span closes, or to
//! the call parent when the thread's next call sends output.
//! Past the byte cap, other calls' waiting events go to their call parents'
//! spans, ended calls first, then oldest. An event that does not fit beside
//! its own call's waiting events goes to its call parent's span at once. Past
//! 1024 calls with state, a new call releases the oldest ended call, else the
//! oldest call.

mod core;
mod record;

use std::any::TypeId;

use opentelemetry::trace::Tracer;
use tracing_core::span::{Attributes, Id, Record};
use tracing_core::subscriber::Interest;
use tracing_core::{Dispatch, Event, LevelFilter, Metadata, Subscriber};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::core::Core;

/// Target of guest events.
pub const GUEST_EVENT_TARGET: &str = "hyperlight_guest";
/// Target of guest span close events.
pub const GUEST_SPAN_TARGET: &str = "hyperlight_guest::span";
/// Target of the span that marks the end of a call with guest tracing output.
pub const GUEST_CALL_END_TARGET: &str = "hyperlight_guest::call_end";

/// Default cap on guest event bytes waiting for their guest span to close,
/// per layer.
pub const DEFAULT_MAX_PENDING_BYTES: usize = 8 << 20;

/// Returns a layer that exports guest tracing output with `tracer`.
///
/// Combined with a separate `tracing-opentelemetry` layer, guest events are
/// exported twice. Use [`wrap`] for that case.
pub fn layer<T>(tracer: T) -> GuestLayer<T>
where
    T: Tracer + Send + Sync + 'static,
{
    GuestLayer {
        core: Core::new(tracer, true, DEFAULT_MAX_PENDING_BYTES),
    }
}

/// Wraps a `tracing-opentelemetry` layer and exports guest tracing output with `tracer`.
///
/// Everything except guest tracing output reaches `otel_layer` unchanged.
pub fn wrap<S, O, T>(
    otel_layer: OpenTelemetryLayer<S, O>,
    tracer: T,
) -> WrappedLayer<OpenTelemetryLayer<S, O>, T>
where
    T: Tracer + Send + Sync + 'static,
{
    WrappedLayer {
        inner: otel_layer,
        core: Core::new(tracer, false, DEFAULT_MAX_PENDING_BYTES),
    }
}

/// Exports guest tracing output to OpenTelemetry. Made by [`layer`].
pub struct GuestLayer<T> {
    core: Core<T>,
}

/// A `tracing-opentelemetry` layer plus guest tracing output export. Made by [`wrap`].
pub struct WrappedLayer<L, T> {
    inner: L,
    core: Core<T>,
}

impl<T> GuestLayer<T>
where
    T: Tracer + Send + Sync + 'static,
{
    /// Sets the cap on buffered guest event bytes for this layer, across all
    /// calls.
    ///
    /// Past the cap, waiting events of other calls go to their call parents'
    /// spans to make room. An event that does not fit beside its own call's
    /// waiting events goes straight to its call parent's span.
    pub fn with_max_pending_bytes(mut self, bytes: usize) -> Self {
        self.core.set_max_pending_bytes(bytes);
        self
    }
}

impl<L, T> WrappedLayer<L, T>
where
    T: Tracer + Send + Sync + 'static,
{
    /// Sets the cap on buffered guest event bytes for this layer, across all
    /// calls.
    ///
    /// Past the cap, waiting events of other calls go to their call parents'
    /// spans to make room. An event that does not fit beside its own call's
    /// waiting events goes straight to its call parent's span.
    pub fn with_max_pending_bytes(mut self, bytes: usize) -> Self {
        self.core.set_max_pending_bytes(bytes);
        self
    }
}

fn is_guest(metadata: &Metadata<'_>) -> bool {
    matches!(
        metadata.target(),
        GUEST_EVENT_TARGET | GUEST_SPAN_TARGET | GUEST_CALL_END_TARGET
    )
}

fn is_call_end(metadata: &Metadata<'_>) -> bool {
    metadata.target() == GUEST_CALL_END_TARGET
}

impl<S, T> Layer<S> for GuestLayer<T>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    T: Tracer + Send + Sync + 'static,
{
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        self.core.register_dispatch(subscriber);
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
        if is_call_end(attrs.metadata()) {
            self.core.on_call_end(attrs);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.core.on_event(event, &ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        self.core.on_close(&id, &ctx);
    }
}

impl<S, L, T> Layer<S> for WrappedLayer<L, T>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    L: Layer<S>,
    T: Tracer + Send + Sync + 'static,
{
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        self.core.register_dispatch(subscriber);
        self.inner.on_register_dispatch(subscriber);
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        self.inner.on_layer(subscriber);
    }

    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        let inner = self.inner.register_callsite(metadata);
        if is_guest(metadata) {
            Interest::always()
        } else {
            inner
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: Context<'_, S>) -> bool {
        is_guest(metadata) || self.inner.enabled(metadata, ctx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        // Guest tracing output can arrive at any level the sandbox allows.
        None
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if is_call_end(attrs.metadata()) {
            self.core.on_call_end(attrs);
        } else {
            self.inner.on_new_span(attrs, id, ctx);
        }
    }

    fn on_record(&self, span: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        self.inner.on_record(span, values, ctx);
    }

    fn on_follows_from(&self, span: &Id, follows: &Id, ctx: Context<'_, S>) {
        self.inner.on_follows_from(span, follows, ctx);
    }

    fn event_enabled(&self, event: &Event<'_>, ctx: Context<'_, S>) -> bool {
        is_guest(event.metadata()) || self.inner.event_enabled(event, ctx)
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if is_guest(event.metadata()) {
            self.core.on_event(event, &ctx);
        } else {
            self.inner.on_event(event, ctx);
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.inner.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.inner.on_exit(id, ctx);
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if ctx.metadata(&id).is_some_and(is_call_end) {
            return;
        }
        // Release before the wrapped layer ends the span, so it still records.
        self.core.on_close(&id, &ctx);
        self.inner.on_close(id, ctx);
    }

    fn on_id_change(&self, old: &Id, new: &Id, ctx: Context<'_, S>) {
        self.inner.on_id_change(old, new, ctx);
    }

    unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
        if id == TypeId::of::<Self>() {
            return Some(self as *const Self as *const ());
        }
        // SAFETY: the caller upholds the `downcast_raw` contract, which the
        // wrapped layer requires unchanged.
        unsafe { self.inner.downcast_raw(id) }
    }
}
