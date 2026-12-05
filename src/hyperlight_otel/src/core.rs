// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! State shared by [`crate::GuestLayer`] and [`crate::WrappedLayer`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, ThreadId};
use std::time::SystemTime;

use opentelemetry::trace::{Span as _, SpanBuilder, SpanContext, TraceContextExt, Tracer};
use opentelemetry::{Context as OtelContext, KeyValue};
use tracing_core::dispatcher::WeakDispatch;
use tracing_core::field::{Field, Visit};
use tracing_core::span::{Attributes, Id};
use tracing_core::{Dispatch, Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::record::{GuestEvent, SpanClose, event_size, unix_time};
use crate::{GUEST_EVENT_TARGET, GUEST_SPAN_TARGET};

type OtelEvent = opentelemetry::trace::Event;

/// Most calls with adapter state per layer. A new call past it releases the
/// oldest ended call, else the oldest call.
const DEFAULT_MAX_PENDING_CALLS: usize = 1024;

/// Source of [`Core::instance`] values.
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Pending calls this thread owns, across all layer instances. Other
    /// threads decrement it when they release one.
    static OWNED: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
}

pub(crate) struct Core<T> {
    /// Tells this layer's entries in [`BoundCalls`] from other layers'.
    instance: u64,
    tracer: T,
    dispatch: OnceLock<WeakDispatch>,
    /// Use the thread's current OpenTelemetry context when the call parent has none.
    fallback_to_current: bool,
    /// Cap on `pending.bytes` for this layer instance.
    max_pending_bytes: usize,
    /// Cap on `pending.calls.len()` for this layer instance.
    max_pending_calls: usize,
    /// Calls in `pending.calls` plus removed calls whose events are not yet
    /// attached. Read without the lock.
    pending_calls: AtomicUsize,
    pending: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
    /// Calls with buffered events or exported guest spans, by `call_id`.
    calls: BTreeMap<u64, Call>,
    /// IDs of the calls in `calls` that each thread owns.
    by_thread: HashMap<ThreadId, BTreeSet<u64>>,
    /// Bytes of buffered guest events.
    bytes: usize,
}

/// Adapter state for one guest call.
struct Call {
    thread: ThreadId,
    /// The owning thread's `OWNED` counter.
    owned: Arc<AtomicUsize>,
    /// Context of the call parent. Root guest spans and leftover events go here.
    root: OtelContext,
    /// Guest events waiting for their guest span to close, by guest span ID,
    /// each with its arrival number.
    events: HashMap<u64, Vec<(u64, OtelEvent)>>,
    /// Arrival number of the next buffered event.
    next_seq: u64,
    /// Exported guest spans, by guest span ID, for parenting their children.
    spans: HashMap<u64, SpanContext>,
    /// A span close event arrived, so the guest call has returned.
    ended: bool,
    bytes: usize,
}

/// Pending calls whose parent is this span, as `(layer instance, call ID)`.
/// Stored in its extensions and shared by all layers.
struct BoundCalls(Vec<(u64, u64)>);

impl<T> Core<T>
where
    T: Tracer + Send + Sync + 'static,
{
    pub fn new(tracer: T, fallback_to_current: bool, max_pending_bytes: usize) -> Self {
        Self {
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            tracer,
            dispatch: OnceLock::new(),
            fallback_to_current,
            max_pending_bytes,
            max_pending_calls: DEFAULT_MAX_PENDING_CALLS,
            pending_calls: AtomicUsize::new(0),
            pending: Mutex::new(Pending::default()),
        }
    }

    pub fn set_max_pending_bytes(&mut self, bytes: usize) {
        self.max_pending_bytes = bytes;
    }

    pub fn register_dispatch(&self, dispatch: &Dispatch) {
        let _ = self.dispatch.set(dispatch.downgrade());
    }

    pub fn on_event<S>(&self, event: &Event<'_>, ctx: &Context<'_, S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        match event.metadata().target() {
            // Exporters suppress telemetry they cause themselves.
            GUEST_EVENT_TARGET | GUEST_SPAN_TARGET
                if OtelContext::is_current_telemetry_suppressed() => {}
            GUEST_EVENT_TARGET => self.guest_event(event, ctx),
            GUEST_SPAN_TARGET => self.span_close(event, ctx),
            _ => {}
        }
    }

    /// Releases a call when the host marks its end, while its call parent
    /// still records.
    pub fn on_call_end(&self, attrs: &Attributes<'_>) {
        struct CallId(Option<u64>);
        impl Visit for CallId {
            fn record_u64(&mut self, field: &Field, value: u64) {
                if field.name() == "call_id" {
                    self.0 = Some(value);
                }
            }
            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }
        let mut call_id = CallId(None);
        attrs.record(&mut call_id);
        let Some(call_id) = call_id.0 else {
            return;
        };
        if self.pending_calls.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut pending = self.lock();
        if let Some(call) = self.remove(&mut pending, call_id) {
            self.release(vec![call], &pending);
        }
    }

    /// Releases pending calls bound to a closing span, while its OpenTelemetry span still records.
    pub fn on_close<S>(&self, id: &Id, ctx: &Context<'_, S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        if self.pending_calls.load(Ordering::Acquire) == 0 {
            return;
        }
        let Some(span) = ctx.span(id) else {
            return;
        };
        let ids: Vec<u64> = {
            let mut extensions = span.extensions_mut();
            let Some(BoundCalls(bound)) = extensions.get_mut::<BoundCalls>() else {
                return;
            };
            let mut ids = Vec::new();
            bound.retain(|&(instance, call_id)| {
                let mine = instance == self.instance;
                if mine {
                    ids.push(call_id);
                }
                !mine
            });
            if bound.is_empty() {
                extensions.remove::<BoundCalls>();
            }
            ids
        };
        drop(span);
        if ids.is_empty() {
            return;
        }
        let mut pending = self.lock();
        let released = ids
            .iter()
            .filter_map(|call_id| self.remove(&mut pending, *call_id))
            .collect();
        self.release(released, &pending);
    }

    fn guest_event<S>(&self, event: &Event<'_>, ctx: &Context<'_, S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let record = GuestEvent::read(event);
        let Some(call_id) = record.call_id else {
            return;
        };
        self.release_finished(call_id, false);
        let guest_span_id = record.guest_span_id;
        let otel_event = record.into_otel(event.metadata().level());
        let parent = self.call_parent(event, ctx);
        match guest_span_id {
            None => attach(&self.context_of(parent.as_ref()), vec![otel_event]),
            Some(guest_span_id) => self.buffer(call_id, guest_span_id, otel_event, parent, ctx),
        }
    }

    /// The span a guest event's call parent maps to: its explicit parent, or
    /// the nearest ancestor this layer sees when a per-layer filter hides it.
    fn call_parent<S>(&self, event: &Event<'_>, ctx: &Context<'_, S>) -> Option<Id>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        if let Some(span) = ctx.event_span(event) {
            return Some(span.id());
        }
        let id = event.parent()?;
        let dispatch = self.dispatch.get()?.upgrade()?;
        nearest_visible(dispatch.downcast_ref::<S>()?, id, ctx)
    }

    /// The thread's current span, or the nearest ancestor this layer sees
    /// when a per-layer filter hides it. Other entered spans are not used.
    fn current_parent<S>(&self, ctx: &Context<'_, S>) -> Option<Id>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let dispatch = self.dispatch.get().and_then(WeakDispatch::upgrade);
        let Some(subscriber) = dispatch.as_ref().and_then(|d| d.downcast_ref::<S>()) else {
            return ctx.lookup_current().map(|span| span.id());
        };
        let current = subscriber.current_span();
        nearest_visible(subscriber, current.id()?, ctx)
    }

    fn buffer<S>(
        &self,
        call_id: u64,
        guest_span_id: u64,
        otel_event: OtelEvent,
        parent: Option<Id>,
        ctx: &Context<'_, S>,
    ) where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let size = event_size(&otel_event);
        let mut pending = self.lock();
        match pending.calls.get(&call_id) {
            Some(call) if !call.ended => {
                if self.make_room(&mut pending, call_id, size) {
                    let Pending { calls, bytes, .. } = &mut *pending;
                    if let Some(call) = calls.get_mut(&call_id) {
                        call.push(guest_span_id, otel_event, size);
                        *bytes += size;
                    }
                    return;
                }
                // The host holds the call parent open during the call, so the
                // event can go to its span now.
                let root = call_root(&pending, call_id);
                drop(pending);
                attach(&root, vec![otel_event]);
            }
            Some(call) => {
                let root = call.root.clone();
                drop(pending);
                attach(&root, vec![otel_event]);
            }
            None => {
                drop(pending);
                if let Err(otel_event) = self.insert_call(
                    call_id,
                    parent.clone(),
                    ctx,
                    Some((guest_span_id, otel_event)),
                ) {
                    attach(&self.context_of(parent.as_ref()), vec![otel_event]);
                }
            }
        }
    }

    fn span_close<S>(&self, event: &Event<'_>, ctx: &Context<'_, S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let record = SpanClose::read(event);
        let (Some(call_id), Some(guest_span_id)) = (record.call_id, record.guest_span_id) else {
            return;
        };
        self.release_finished(call_id, true);

        if !self.lock().calls.contains_key(&call_id) {
            let parent = self.current_parent(ctx);
            // Without a first event, inserting always succeeds.
            let _ = self.insert_call(call_id, parent, ctx, None);
        }
        let mut pending = self.lock();
        let Pending { calls, bytes, .. } = &mut *pending;
        let (events, parent_cx) = match calls.get_mut(&call_id) {
            Some(call) => {
                call.ended = true;
                let events: Vec<_> = call
                    .events
                    .remove(&guest_span_id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(_, event)| event)
                    .collect();
                let size: usize = events.iter().map(event_size).sum();
                call.bytes -= size;
                *bytes -= size;
                let parent_cx = record
                    .guest_parent_id
                    .and_then(|id| call.spans.get(&id))
                    .map(|parent| call.root.with_remote_span_context(parent.clone()))
                    .unwrap_or_else(|| call.root.clone());
                (events, parent_cx)
            }
            None => (Vec::new(), OtelContext::new()),
        };
        drop(pending);

        let span_context = self.export_span(&record, event.metadata().level(), events, &parent_cx);

        // Span contexts are not charged to the cap. The host bounds spans per call.
        if let Some(call) = self.lock().calls.get_mut(&call_id) {
            call.spans.insert(guest_span_id, span_context);
        }
    }

    fn export_span(
        &self,
        record: &SpanClose,
        level: &Level,
        events: Vec<OtelEvent>,
        parent_cx: &OtelContext,
    ) -> SpanContext {
        let mut attributes = record.attributes(level);
        let (start, end) = match record.start_unix_ns {
            Some(start) => {
                let start = unix_time(start);
                let end = record.end_unix_ns.map(unix_time).unwrap_or(start);
                (start, end.max(start))
            }
            // No guest times. Use the reception time, widened to cover the
            // span's own events.
            None => {
                attributes.push(KeyValue::new("hyperlight.guest.reception_time", true));
                let now = SystemTime::now();
                let times = events.iter().map(|event| event.timestamp);
                let start = times.clone().min().map_or(now, |first| first.min(now));
                let end = times.max().map_or(now, |last| last.max(now));
                (start, end)
            }
        };
        let name = record.name.clone().unwrap_or_else(|| "guest_span".into());
        // Guest fields go last, so SDK attribute limits drop them first.
        attributes.extend(record.fields());
        let builder = SpanBuilder::from_name(name)
            .with_start_time(start)
            .with_attributes(attributes)
            .with_events(events);
        let mut span = self.tracer.build_with_context(builder, parent_cx);
        let span_context = span.span_context().clone();
        span.end_with_timestamp(end);
        span_context
    }

    /// Creates the state for a call, bound to its parent span, with an
    /// optional first buffered event. Both caps are checked under the lock
    /// that inserts. Returns the first event when the call gets no state.
    fn insert_call<S>(
        &self,
        call_id: u64,
        parent: Option<Id>,
        ctx: &Context<'_, S>,
        mut first: Option<(u64, OtelEvent)>,
    ) -> Result<(), OtelEvent>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        // Resolve the parent before taking any lock. It can start the parent's OpenTelemetry span.
        let root = self.context_of(parent.as_ref());
        let mut call = Call {
            thread: thread::current().id(),
            owned: OWNED.with(Arc::clone),
            root,
            events: HashMap::new(),
            next_seq: 0,
            spans: HashMap::new(),
            ended: false,
            bytes: 0,
        };
        let span = parent.as_ref().and_then(|id| ctx.span(id));
        // Bind and insert under both locks, so `on_close` of the parent sees
        // the call in `pending` whenever it sees the binding.
        let mut extensions = span.as_ref().map(|span| span.extensions_mut());
        let mut pending = self.lock();
        if pending.calls.contains_key(&call_id) {
            return first.map_or(Ok(()), |(_, event)| Err(event));
        }
        if let Some((_, event)) =
            first.take_if(|(_, event)| event_size(event) > self.max_pending_bytes)
        {
            return Err(event);
        }
        if pending.calls.len() >= self.max_pending_calls {
            self.evict(&mut pending);
        }
        if let Some((guest_span_id, event)) = first {
            let size = event_size(&event);
            if !self.make_room(&mut pending, call_id, size) {
                return Err(event);
            }
            call.push(guest_span_id, event, size);
            pending.bytes += size;
        }
        if let Some(extensions) = extensions.as_mut() {
            let entry = (self.instance, call_id);
            match extensions.get_mut::<BoundCalls>() {
                Some(BoundCalls(ids)) => {
                    ids.retain(|&(instance, id)| {
                        instance != self.instance || pending.calls.contains_key(&id)
                    });
                    ids.push(entry);
                }
                None => extensions.insert(BoundCalls(vec![entry])),
            }
        }
        self.add(&mut pending, call_id, call);
        Ok(())
    }

    /// Releases calls on this thread that a record for `call_id` shows have returned.
    fn release_finished(&self, call_id: u64, is_close: bool) {
        if OWNED.with(|owned| owned.load(Ordering::Acquire)) == 0 {
            return;
        }
        let thread = thread::current().id();
        let mut pending = self.lock();
        let finished: Vec<u64> = pending
            .by_thread
            .get(&thread)
            .into_iter()
            .flatten()
            .filter(|id| {
                let Some(call) = pending.calls.get(id) else {
                    return false;
                };
                if **id == call_id {
                    call.ended && !is_close
                } else {
                    // A higher ID started later, so it was a nested call.
                    call.ended || **id > call_id
                }
            })
            .copied()
            .collect();
        let released = finished
            .into_iter()
            .filter_map(|id| self.remove(&mut pending, id))
            .collect();
        self.release(released, &pending);
    }

    /// Releases the oldest ended call, else the oldest call, to make room.
    /// A call whose thread exited, or whose span closes the filter drops,
    /// otherwise keeps its state until its call parent closes.
    fn evict(&self, pending: &mut MutexGuard<'_, Pending>) {
        let victim = pending
            .calls
            .iter()
            .find(|(_, call)| call.ended)
            .or_else(|| pending.calls.iter().next())
            .map(|(id, _)| *id);
        if let Some(call) = victim.and_then(|id| self.remove(pending, id)) {
            self.release(vec![call], pending);
        }
    }

    /// Makes room for `size` more buffered bytes of call `keep` by attaching
    /// other calls' waiting events to their call parents, ended calls first,
    /// then oldest. Those calls keep their span contexts, so their later spans
    /// still find their parents. Returns whether the bytes fit.
    fn make_room(&self, pending: &mut MutexGuard<'_, Pending>, keep: u64, size: usize) -> bool {
        let own = pending.calls.get(&keep).map_or(0, |call| call.bytes);
        if own.saturating_add(size) > self.max_pending_bytes {
            return false;
        }
        while pending.bytes.saturating_add(size) > self.max_pending_bytes {
            let holding = |(id, call): &(&u64, &Call)| **id != keep && call.bytes > 0;
            let victim = pending
                .calls
                .iter()
                .filter(holding)
                .find(|(_, call)| call.ended)
                .or_else(|| pending.calls.iter().find(holding))
                .map(|(id, _)| *id);
            let Pending { calls, bytes, .. } = &mut **pending;
            let Some(call) = victim.and_then(|id| calls.get_mut(&id)) else {
                return false;
            };
            let events = call.take_events();
            *bytes -= call.bytes;
            call.bytes = 0;
            // Attached under the lock, as in `release`, so a concurrent close
            // of the parent waits for it.
            attach(&call.root, events);
        }
        true
    }

    fn add(&self, pending: &mut Pending, call_id: u64, call: Call) {
        call.owned.fetch_add(1, Ordering::AcqRel);
        self.pending_calls.fetch_add(1, Ordering::AcqRel);
        pending
            .by_thread
            .entry(call.thread)
            .or_default()
            .insert(call_id);
        pending.calls.insert(call_id, call);
    }

    fn remove(&self, pending: &mut Pending, call_id: u64) -> Option<Call> {
        let call = pending.calls.remove(&call_id)?;
        if let Some(ids) = pending.by_thread.get_mut(&call.thread) {
            ids.remove(&call_id);
            if ids.is_empty() {
                pending.by_thread.remove(&call.thread);
            }
        }
        pending.bytes -= call.bytes;
        call.owned.fetch_sub(1, Ordering::AcqRel);
        Some(call)
    }

    /// Attaches the leftover events of removed calls to their call parents.
    ///
    /// Runs with the pending lock held, and counts the calls as pending until
    /// their events are attached. A concurrent `on_close` of a parent then
    /// waits, so the wrapped layer ends the parent's span only after this.
    fn release(&self, calls: Vec<Call>, _locked: &MutexGuard<'_, Pending>) {
        let count = calls.len();
        for call in calls {
            #[cfg(test)]
            tests::before_attach();
            let mut call = call;
            let events = call.take_events();
            attach(&call.root, events);
        }
        self.pending_calls.fetch_sub(count, Ordering::AcqRel);
    }

    /// The OpenTelemetry context of a call parent span.
    fn context_of(&self, parent: Option<&Id>) -> OtelContext {
        let found = parent.and_then(|id| {
            let dispatch = self.dispatch.get()?.upgrade()?;
            tracing_opentelemetry::get_otel_context(id, &dispatch)
        });
        match found {
            Some(cx) => cx,
            None if self.fallback_to_current => OtelContext::current(),
            None => OtelContext::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Call {
    fn push(&mut self, guest_span_id: u64, event: OtelEvent, size: usize) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events
            .entry(guest_span_id)
            .or_default()
            .push((seq, event));
        self.bytes += size;
    }

    /// Removes all waiting events, in arrival order.
    fn take_events(&mut self) -> Vec<OtelEvent> {
        let mut events: Vec<_> = self.events.drain().flat_map(|(_, events)| events).collect();
        events.sort_unstable_by_key(|(seq, _)| *seq);
        events.into_iter().map(|(_, event)| event).collect()
    }
}

/// The span `id` or its nearest ancestor that the layer of `ctx` sees.
fn nearest_visible<S>(subscriber: &S, id: &Id, ctx: &Context<'_, S>) -> Option<Id>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    subscriber
        .span(id)?
        .scope()
        .map(|span| span.id())
        .find(|id| ctx.span(id).is_some())
}

/// The context of a pending call's parent.
fn call_root(pending: &Pending, call_id: u64) -> OtelContext {
    pending
        .calls
        .get(&call_id)
        .map_or_else(OtelContext::new, |call| call.root.clone())
}

/// Adds events to the span of `cx`. Drops them when it does not record.
fn attach(cx: &OtelContext, events: Vec<OtelEvent>) {
    if events.is_empty() {
        return;
    }
    let span = cx.span();
    if !span.is_recording() {
        return;
    }
    for event in events {
        span.add_event_with_timestamp(event.name, event.timestamp, event.attributes);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use tracing::Level;
    use tracing::dispatcher::with_default;
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::filter::Targets;
    use tracing_subscriber::layer::SubscriberExt;

    thread_local! {
        static BEFORE_ATTACH: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }

    /// Runs this thread's test hook, if any, before a release attaches events.
    pub(super) fn before_attach() {
        BEFORE_ATTACH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
    }

    #[test]
    fn parent_close_waits_for_a_release_in_progress() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        let bridge = tracing_opentelemetry::layer().with_tracer(tracer.clone());
        let filter = Targets::new()
            .with_default(LevelFilter::TRACE)
            .with_target(crate::GUEST_SPAN_TARGET, LevelFilter::INFO);
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(filter)
                .with(crate::wrap(bridge, tracer)),
        );
        with_default(&dispatch, || {
            let app = tracing::info_span!("app");
            let call_id = 1u64 << 40;
            app.in_scope(|| {
                tracing::event!(
                    target: "hyperlight_guest", parent: app.id(), Level::INFO,
                    call_id, guest_span_id = 2u64, unix_ns = 10u64, "leftover"
                );
                // Span 1 closes, so the call has ended. Span 2's close never comes.
                tracing::event!(
                    target: "hyperlight_guest::span", parent: None, Level::INFO,
                    call_id, guest_span_id = 1u64, name = "handle",
                    start_unix_ns = 1u64, end_unix_ns = 20u64, incomplete = false
                );
            });

            let (started_tx, started_rx) = mpsc::channel();
            let (closed_tx, closed_rx) = mpsc::channel();
            let closer = thread::spawn(move || {
                started_rx.recv().unwrap();
                drop(app);
                let _ = closed_tx.send(());
            });
            // Close the parent on another thread while the release is between
            // taking the call and attaching its events.
            BEFORE_ATTACH.set(Some(Box::new(move || {
                let _ = started_tx.send(());
                let _ = closed_rx.recv_timeout(Duration::from_millis(200));
            })));
            tracing::event!(
                target: "hyperlight_guest", parent: None, Level::INFO,
                call_id = call_id + 1, "next call"
            );
            BEFORE_ATTACH.set(None);
            closer.join().unwrap();
        });

        let spans = exporter.get_finished_spans().unwrap();
        let app = spans.iter().find(|span| span.name == "app").unwrap();
        let names: Vec<_> = app.events.iter().map(|event| event.name.as_ref()).collect();
        assert_eq!(names, ["leftover"]);
    }

    fn capped_layer(
        max_pending_calls: usize,
    ) -> (InMemorySpanExporter, tracing::Dispatch, SdkTracerProvider) {
        capped_layer_with_bytes(max_pending_calls, crate::DEFAULT_MAX_PENDING_BYTES)
    }

    fn capped_layer_with_bytes(
        max_pending_calls: usize,
        max_pending_bytes: usize,
    ) -> (InMemorySpanExporter, tracing::Dispatch, SdkTracerProvider) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let mut layer =
            crate::layer(provider.tracer("test")).with_max_pending_bytes(max_pending_bytes);
        layer.core.max_pending_calls = max_pending_calls;
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
        (exporter, dispatch, provider)
    }

    fn pending_calls(dispatch: &tracing::Dispatch) -> usize {
        let layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry_sdk::trace::SdkTracer>>()
            .unwrap();
        layer.core.lock().calls.len()
    }

    #[test]
    fn concurrent_calls_cannot_pass_the_call_cap() {
        const THREADS: u64 = 8;
        for round in 0..50u64 {
            let (_exporter, dispatch, _provider) = capped_layer(1);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS as usize));
            let threads: Vec<_> = (0..THREADS)
                .map(|i| {
                    let dispatch = dispatch.clone();
                    let barrier = barrier.clone();
                    thread::spawn(move || {
                        with_default(&dispatch, || {
                            barrier.wait();
                            tracing::event!(
                                target: "hyperlight_guest", parent: None, Level::INFO,
                                call_id = (round << 8) + i + 1, guest_span_id = 1u64, "event"
                            );
                        });
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            assert_eq!(pending_calls(&dispatch), 1);
        }
    }

    fn pending_ids(dispatch: &tracing::Dispatch) -> Vec<u64> {
        let layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry_sdk::trace::SdkTracer>>()
            .unwrap();
        layer.core.lock().calls.keys().copied().collect()
    }

    fn pending_bytes(dispatch: &tracing::Dispatch, call_id: u64) -> usize {
        let layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry_sdk::trace::SdkTracer>>()
            .unwrap();
        layer.core.lock().calls[&call_id].bytes
    }

    /// Records a waiting guest event for `call_id`, and closes guest span 1
    /// when `end`, on a new thread.
    fn call_on_thread(dispatch: &tracing::Dispatch, call_id: u64, end: bool) {
        let dispatch = dispatch.clone();
        thread::spawn(move || {
            with_default(&dispatch, || {
                tracing::event!(
                    target: "hyperlight_guest", parent: None, Level::INFO,
                    call_id, guest_span_id = 2u64, "waiting"
                );
                if end {
                    tracing::event!(
                        target: "hyperlight_guest::span", parent: None, Level::INFO,
                        call_id, guest_span_id = 1u64, name = "span",
                        start_unix_ns = 1u64, end_unix_ns = 2u64, incomplete = false
                    );
                }
            });
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_call_past_the_cap_evicts_the_oldest_ended_call() {
        let (exporter, dispatch, _provider) = capped_layer(2);
        call_on_thread(&dispatch, 1, false);
        call_on_thread(&dispatch, 2, true);
        call_on_thread(&dispatch, 3, true);
        assert_eq!(pending_ids(&dispatch), [1, 3]);
        call_on_thread(&dispatch, 4, false);
        assert_eq!(pending_ids(&dispatch), [1, 4]);
        call_on_thread(&dispatch, 5, false);
        assert_eq!(pending_ids(&dispatch), [4, 5]);
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.iter().filter(|span| span.name == "span").count(), 2);
    }

    #[test]
    fn byte_pressure_moves_waiting_events_of_other_calls() {
        let (_exporter, probe, _provider) = capped_layer(4);
        call_on_thread(&probe, 1, false);
        let one = pending_bytes(&probe, 1);

        let (exporter, dispatch, _provider) = capped_layer_with_bytes(4, one + one / 2);
        // Call 1 waits for a span close that never comes, on a thread that exits.
        call_on_thread(&dispatch, 1, false);
        let thread_dispatch = dispatch.clone();
        thread::spawn(move || {
            with_default(&thread_dispatch, || {
                tracing::event!(
                    target: "hyperlight_guest", parent: None, Level::INFO,
                    call_id = 2u64, guest_span_id = 1u64, "waiting"
                );
                tracing::event!(
                    target: "hyperlight_guest::span", parent: None, Level::INFO,
                    call_id = 2u64, guest_span_id = 1u64, name = "second",
                    start_unix_ns = 1u64, end_unix_ns = 2u64, incomplete = false
                );
            });
        })
        .join()
        .unwrap();
        // Call 1 keeps its state without its waiting event.
        assert_eq!(pending_ids(&dispatch), [1, 2]);
        assert_eq!(pending_bytes(&dispatch, 1), 0);
        let spans = exporter.get_finished_spans().unwrap();
        let second = spans.iter().find(|span| span.name == "second").unwrap();
        assert_eq!(second.events.len(), 1);
    }

    #[test]
    fn a_call_over_the_byte_cap_releases_no_other_call() {
        let (_exporter, probe, _provider) = capped_layer(4);
        call_on_thread(&probe, 1, false);
        let one = pending_bytes(&probe, 1);

        let (_exporter, dispatch, _provider) = capped_layer_with_bytes(4, one * 2 + one / 2);
        call_on_thread(&dispatch, 1, false);
        // Call 2 holds one event.
        let thread_dispatch = dispatch.clone();
        // Fits the cap alone, but not beside call 2's waiting event.
        let large = "x".repeat(one);
        thread::spawn(move || {
            with_default(&thread_dispatch, || {
                tracing::event!(
                    target: "hyperlight_guest", parent: None, Level::INFO,
                    call_id = 2u64, guest_span_id = 2u64, "waiting"
                );
                tracing::event!(
                    target: "hyperlight_guest", parent: None, Level::INFO,
                    call_id = 2u64, guest_span_id = 2u64, "{large}"
                );
            });
        })
        .join()
        .unwrap();
        assert_eq!(pending_bytes(&dispatch, 1), one);
        assert_eq!(pending_bytes(&dispatch, 2), one);
    }

    #[test]
    fn byte_pressure_keeps_span_contexts() {
        let (_exporter, probe, _provider) = capped_layer(4);
        call_on_thread(&probe, 1, false);
        let one = pending_bytes(&probe, 1);

        let (_exporter, dispatch, _provider) = capped_layer_with_bytes(4, one + one / 2);
        // Call 1 closes span 1 and still waits on span 2.
        call_on_thread(&dispatch, 1, true);
        call_on_thread(&dispatch, 2, false);
        let layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry_sdk::trace::SdkTracer>>()
            .unwrap();
        let pending = layer.core.lock();
        assert_eq!(pending.calls[&1].bytes, 0);
        assert!(pending.calls[&1].spans.contains_key(&1));
    }

    #[test]
    fn layers_release_their_own_calls_bound_to_a_parent() {
        let first = SdkTracerProvider::builder().build();
        let noop = opentelemetry::trace::noop::NoopTracer::new();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(crate::layer(first.tracer("first")))
                .with(crate::layer(noop)),
        );
        with_default(&dispatch, || {
            let app = tracing::info_span!("app");
            tracing::event!(
                target: "hyperlight_guest", parent: app.id(), Level::INFO,
                call_id = 1u64, guest_span_id = 1u64, "waiting"
            );
            drop(app);
        });
        assert!(pending_ids(&dispatch).is_empty());
        let noop_layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry::trace::noop::NoopTracer>>()
            .unwrap();
        assert!(noop_layer.core.lock().calls.is_empty());
    }

    #[test]
    fn events_past_the_cap_create_no_call_state() {
        let provider = SdkTracerProvider::builder().build();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(crate::layer(provider.tracer("test")).with_max_pending_bytes(0)),
        );
        with_default(&dispatch, || {
            for call_id in 1..=3u64 {
                tracing::event!(
                    target: "hyperlight_guest", parent: None, Level::INFO,
                    call_id, guest_span_id = 1u64, "dropped"
                );
            }
        });
        let layer = dispatch
            .downcast_ref::<crate::GuestLayer<opentelemetry_sdk::trace::SdkTracer>>()
            .unwrap();
        assert_eq!(layer.core.pending_calls.load(super::Ordering::Acquire), 0);
        assert!(layer.core.lock().calls.is_empty());
    }
}
