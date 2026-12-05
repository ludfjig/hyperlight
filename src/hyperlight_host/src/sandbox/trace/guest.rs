// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Emits guest tracing output as host `tracing` events.
//!
//! Guest events become events with target [`GUEST_EVENT_TARGET`] as they
//! arrive. Guest spans are collected during the call. At its end, each becomes
//! one span close event with target [`GUEST_SPAN_TARGET`], parents first. Then
//! a span with target [`GUEST_CALL_END_TARGET`] marks the end of the call.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use hyperlight_common::log_level::GuestLogFilter;
use hyperlight_common::trace::{
    Field, GuestRecord, GuestTracingConfig, GuestTracingDelivery, MAX_BUFFER_SIZE, decode_records,
};
use tracing::level_filters::{LevelFilter, STATIC_MAX_LEVEL};
use tracing::span::EnteredSpan;
use tracing::{Level, Span};
use tracing_core::callsite::{Callsite, DefaultCallsite};
use tracing_core::field::Value;
use tracing_core::{Event, Kind, Metadata, dispatcher};

use crate::hypervisor::hyperlight_vm::HyperlightVm;
use crate::mem::mgr::SandboxMemoryManager;
use crate::mem::shared_mem::HostSharedMemory;

/// Target of guest events.
pub const GUEST_EVENT_TARGET: &str = "hyperlight_guest";
/// Target of guest span close events.
pub const GUEST_SPAN_TARGET: &str = "hyperlight_guest::span";
/// Target of the span that marks the end of a call with guest tracing output.
///
/// It opens and closes at once, after the call's other guest tracing output, and
/// has one field, `call_id`. Exporters release the call's state on it.
pub const GUEST_CALL_END_TARGET: &str = "hyperlight_guest::call_end";

/// Most bytes of guest span names, targets and fields kept for one call.
const MAX_SPAN_BYTES: usize = 1 << 20;
/// Most guest spans kept for one call.
const MAX_SPANS: usize = 1024;
/// Most distinct field names kept on one span.
const MAX_SPAN_FIELDS: usize = 64;
/// Longest message or field value, in bytes.
const MAX_TEXT: usize = 4096;
/// Longest name, target, file, or field name, in bytes.
const MAX_NAME: usize = 256;
/// Longest `guest_span` path, in bytes.
const MAX_PATH: usize = 1024;

const EVENT_FIELDS: &[&str] = &[
    "message",
    "call_id",
    "guest_target",
    "guest_file",
    "guest_line",
    "guest_span_id",
    "guest_span",
    "unix_ns",
    "fields",
];

const SPAN_FIELDS: &[&str] = &[
    "call_id",
    "guest_span_id",
    "guest_parent_id",
    "name",
    "guest_target",
    "start_unix_ns",
    "end_unix_ns",
    "fields",
    "incomplete",
];

const CALL_END_FIELDS: &[&str] = &["call_id"];

macro_rules! static_callsite {
    ($callsite:ident, $meta:ident, $name:expr, $target:expr, $level:expr, $fields:expr) => {
        static_callsite!(
            $callsite,
            $meta,
            $name,
            $target,
            $level,
            $fields,
            Kind::EVENT
        );
    };
    ($callsite:ident, $meta:ident, $name:expr, $target:expr, $level:expr, $fields:expr, $kind:expr) => {
        static $callsite: DefaultCallsite = DefaultCallsite::new(&$meta);
        static $meta: Metadata<'static> = tracing_core::metadata! {
            name: $name,
            target: $target,
            level: $level,
            fields: $fields,
            callsite: &$callsite,
            kind: $kind,
        };
    };
}

macro_rules! call_end_callsite {
    ($callsite:ident, $meta:ident, $level:expr) => {
        static_callsite!(
            $callsite,
            $meta,
            "call_end",
            GUEST_CALL_END_TARGET,
            $level,
            CALL_END_FIELDS,
            Kind::SPAN
        );
    };
}

call_end_callsite!(END_ERROR, END_ERROR_META, Level::ERROR);
call_end_callsite!(END_WARN, END_WARN_META, Level::WARN);
call_end_callsite!(END_INFO, END_INFO_META, Level::INFO);
call_end_callsite!(END_DEBUG, END_DEBUG_META, Level::DEBUG);
call_end_callsite!(END_TRACE, END_TRACE_META, Level::TRACE);

fn call_end_callsite(level: Level) -> &'static DefaultCallsite {
    match level {
        Level::ERROR => &END_ERROR,
        Level::WARN => &END_WARN,
        Level::INFO => &END_INFO,
        Level::DEBUG => &END_DEBUG,
        Level::TRACE => &END_TRACE,
    }
}

static_callsite!(
    EVENT_ERROR,
    EVENT_ERROR_META,
    "guest event",
    GUEST_EVENT_TARGET,
    Level::ERROR,
    EVENT_FIELDS
);
static_callsite!(
    EVENT_WARN,
    EVENT_WARN_META,
    "guest event",
    GUEST_EVENT_TARGET,
    Level::WARN,
    EVENT_FIELDS
);
static_callsite!(
    EVENT_INFO,
    EVENT_INFO_META,
    "guest event",
    GUEST_EVENT_TARGET,
    Level::INFO,
    EVENT_FIELDS
);
static_callsite!(
    EVENT_DEBUG,
    EVENT_DEBUG_META,
    "guest event",
    GUEST_EVENT_TARGET,
    Level::DEBUG,
    EVENT_FIELDS
);
static_callsite!(
    EVENT_TRACE,
    EVENT_TRACE_META,
    "guest event",
    GUEST_EVENT_TARGET,
    Level::TRACE,
    EVENT_FIELDS
);
static_callsite!(
    SPAN_ERROR,
    SPAN_ERROR_META,
    "guest span",
    GUEST_SPAN_TARGET,
    Level::ERROR,
    SPAN_FIELDS
);
static_callsite!(
    SPAN_WARN,
    SPAN_WARN_META,
    "guest span",
    GUEST_SPAN_TARGET,
    Level::WARN,
    SPAN_FIELDS
);
static_callsite!(
    SPAN_INFO,
    SPAN_INFO_META,
    "guest span",
    GUEST_SPAN_TARGET,
    Level::INFO,
    SPAN_FIELDS
);
static_callsite!(
    SPAN_DEBUG,
    SPAN_DEBUG_META,
    "guest span",
    GUEST_SPAN_TARGET,
    Level::DEBUG,
    SPAN_FIELDS
);
static_callsite!(
    SPAN_TRACE,
    SPAN_TRACE_META,
    "guest span",
    GUEST_SPAN_TARGET,
    Level::TRACE,
    SPAN_FIELDS
);

fn event_callsite(level: Level) -> &'static DefaultCallsite {
    match level {
        Level::ERROR => &EVENT_ERROR,
        Level::WARN => &EVENT_WARN,
        Level::INFO => &EVENT_INFO,
        Level::DEBUG => &EVENT_DEBUG,
        Level::TRACE => &EVENT_TRACE,
    }
}

fn span_callsite(level: Level) -> &'static DefaultCallsite {
    match level {
        Level::ERROR => &SPAN_ERROR,
        Level::WARN => &SPAN_WARN,
        Level::INFO => &SPAN_INFO,
        Level::DEBUG => &SPAN_DEBUG,
        Level::TRACE => &SPAN_TRACE,
    }
}

/// Whether `level` passes the static and global level limits.
fn level_allowed(level: Level) -> bool {
    STATIC_MAX_LEVEL >= level && LevelFilter::current() >= level
}

/// The most verbose level, up to `cap`, whose callsite may be enabled.
///
/// Interest `sometimes` counts as enabled. The subscriber filters exactly at
/// emission.
fn enabled_level(callsite: fn(Level) -> &'static DefaultCallsite, cap: LevelFilter) -> LevelFilter {
    [
        Level::TRACE,
        Level::DEBUG,
        Level::INFO,
        Level::WARN,
        Level::ERROR,
    ]
    .into_iter()
    .find(|&level| cap >= level && level_allowed(level) && !callsite(level).interest().is_never())
    .map_or(LevelFilter::OFF, LevelFilter::from_level)
}

/// Whether the current subscriber takes events from `callsite`, as the
/// `tracing` macros check before they build values.
fn enabled(callsite: &'static DefaultCallsite) -> bool {
    let meta = callsite.metadata();
    if !level_allowed(*meta.level()) {
        return false;
    }
    let interest = callsite.interest();
    !interest.is_never()
        && (interest.is_always() || dispatcher::get_default(|current| current.enabled(meta)))
}

/// Dispatches one event through `callsite` with an explicit `parent`.
/// Returns whether it was emitted.
fn dispatch(
    callsite: &'static DefaultCallsite,
    parent: Option<tracing::Id>,
    values: &[Option<&dyn Value>],
) -> bool {
    let enabled = enabled(callsite);
    if enabled {
        emit(callsite, parent, values);
    }
    enabled
}

/// Emits one event that passed [`enabled`].
fn emit(
    callsite: &'static DefaultCallsite,
    parent: Option<tracing::Id>,
    values: &[Option<&dyn Value>],
) {
    let meta = callsite.metadata();
    dispatcher::get_default(|current| {
        let values = meta.fields().value_set_all(values);
        current.event(&Event::new_child_of(parent.clone(), meta, &values));
    });
}

static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

/// Guest tracing state for one guest call or initialization.
pub(crate) struct CallTrace {
    call_id: u64,
    sandbox_level: LevelFilter,
    /// Explicit parent of guest events. Held so it stays open for the call.
    parent: Span,
    clock: Clock,
    spans: BTreeMap<u64, GuestSpan>,
    /// Bytes charged against [`MAX_SPAN_BYTES`].
    span_bytes: usize,
    delivery: GuestTracingDelivery,
    guest_dropped: u64,
    host_dropped: u64,
    /// Most severe level of the guest events and span closes emitted. The
    /// call end span uses it, so the filter that passed them passes it too.
    emitted: Option<Level>,
}

struct GuestSpan {
    parent_id: Option<u64>,
    /// Names of the span and its ancestors, outermost first, joined by `:`.
    path: SpanPath,
    level: Level,
    name: String,
    target: String,
    fields: Vec<(String, String)>,
    start_counter: u64,
    end_counter: Option<u64>,
}

/// Maps guest timestamps to Unix time within the call's time window.
struct Clock {
    start_unix_ns: u64,
    start: Instant,
    start_counter: Option<u64>,
    /// Guest counter rate. `None` when the hypervisor cannot report it.
    counter_hz: Option<NonZeroU64>,
}

impl Clock {
    fn new(counter_hz: Option<NonZeroU64>) -> Self {
        Self {
            start_unix_ns: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
            start: Instant::now(),
            start_counter: None,
            counter_hz,
        }
    }

    /// Nanoseconds since the call started, by the host's monotonic clock.
    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Maps a guest timestamp to Unix nanoseconds, no later than `limit_ns`
    /// after the call started.
    fn unix_ns(&self, counter: u64, limit_ns: u64) -> Option<u64> {
        let start_counter = self.start_counter?;
        let hz = self.counter_hz?.get();
        let ticks = counter.saturating_sub(start_counter);
        let offset = u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(hz))
            .unwrap_or(u64::MAX)
            .min(limit_ns);
        Some(self.start_unix_ns.saturating_add(offset))
    }
}

/// Starts guest tracing for one call and stores its state in `mem_mgr`.
///
/// Returns the configuration for the guest and the entered `call-to-guest`
/// span, which the caller holds until the call ends.
pub(crate) fn start(
    mem_mgr: &mut SandboxMemoryManager<HostSharedMemory>,
    vm: &HyperlightVm,
    sandbox_level: Option<LevelFilter>,
    function: Option<&str>,
    delivery: GuestTracingDelivery,
    buffer_size: u32,
) -> (GuestTracingConfig, Option<EnteredSpan>) {
    let Some(sandbox_level) = sandbox_level.filter(|level| *level != LevelFilter::OFF) else {
        mem_mgr.guest_trace = None;
        return (GuestTracingConfig::OFF, None);
    };
    let call_id = NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed);
    let span = tracing::trace_span!("call-to-guest", call_id, function).entered();

    // Entered first, so `Span::current()` below is `call-to-guest` when enabled.
    let event_level = enabled_level(event_callsite, sandbox_level);
    let span_level = enabled_level(span_callsite, sandbox_level);
    // Only a call that records anything reads the rate, so a failed read
    // warns only when tracing is on.
    let counter_hz = if event_level == LevelFilter::OFF && span_level == LevelFilter::OFF {
        None
    } else {
        vm.counter_hz()
    };
    let config = GuestTracingConfig {
        event_level: GuestLogFilter::from(event_level),
        span_level: GuestLogFilter::from(span_level),
        delivery,
        buffer_size,
    };
    mem_mgr.guest_trace = Some(CallTrace {
        call_id,
        sandbox_level,
        parent: Span::current(),
        clock: Clock::new(counter_hz),
        spans: BTreeMap::new(),
        span_bytes: 0,
        delivery,
        guest_dropped: 0,
        host_dropped: 0,
        emitted: None,
    });
    (config, Some(span))
}

/// Handles `batches` as the output of one call at `TRACE`, then ends it.
#[cfg(feature = "fuzzing")]
pub(crate) fn handle_batches(batches: &[&[u8]]) {
    let mut output = CallTrace::detached(LevelFilter::TRACE);
    for batch in batches {
        if output.admit(batch.len()) {
            output.handle_batch(batch);
        }
    }
    output.finish();
}

/// Ends guest tracing for the current call and emits its span close events.
pub(crate) fn end(mem_mgr: &mut SandboxMemoryManager<HostSharedMemory>) {
    if let Some(output) = mem_mgr.guest_trace.take() {
        output.finish();
    }
}

impl CallTrace {
    /// Tracing state for a call with no sandbox and no parent span.
    #[cfg(any(test, feature = "fuzzing"))]
    fn detached(sandbox_level: LevelFilter) -> Self {
        Self {
            call_id: 0,
            sandbox_level,
            parent: Span::none(),
            clock: Clock::new(None),
            spans: BTreeMap::new(),
            span_bytes: 0,
            delivery: GuestTracingDelivery::FlushWhenFull,
            guest_dropped: 0,
            host_dropped: 0,
            emitted: None,
        }
    }

    /// Returns `false` when a batch of `len` bytes is too large and must be
    /// dropped unread.
    pub(crate) fn admit(&mut self, len: usize) -> bool {
        if len > MAX_BUFFER_SIZE as usize {
            self.host_dropped += 1;
            return false;
        }
        true
    }

    /// Counts a batch that could not be read.
    pub(crate) fn count_unread(&mut self) {
        self.host_dropped += 1;
    }

    /// Handles one batch of records. Malformed or excess data is dropped.
    pub(crate) fn handle_batch(&mut self, batch: &[u8]) {
        for record in decode_records(batch) {
            match record {
                Ok(record) => self.handle_record(record),
                Err(_) => self.host_dropped += 1,
            }
        }
    }

    fn handle_record(&mut self, record: GuestRecord<'_>) {
        match record {
            GuestRecord::CallStart { counter } => {
                self.clock.start_counter.get_or_insert(counter);
            }
            GuestRecord::Event {
                level,
                counter,
                span_id,
                target,
                file,
                line,
                message,
                fields,
            } => {
                let level = Level::from(level);
                if self.sandbox_level < level {
                    self.host_dropped += 1;
                    return;
                }
                let callsite = event_callsite(level);
                if !enabled(callsite) {
                    return;
                }
                self.note_emitted(level);
                // Only spans whose close events can reach the subscriber are named.
                let span_id = span_id.filter(|id| {
                    self.spans.get(id).is_some_and(|span| {
                        level_allowed(span.level)
                            && !span_callsite(span.level).interest().is_never()
                    })
                });
                let path = span_id
                    .and_then(|id| self.spans.get(&id))
                    .map(|span| span.path.text.as_str());
                let fields = fields_json(fields.iter().map(|f| {
                    (
                        clean(&f.name, MAX_NAME).into_owned(),
                        clean(&f.value, MAX_TEXT).into_owned(),
                    )
                }));
                let unix_ns = self.clock.unix_ns(counter, self.clock.elapsed_ns());
                let message = clean(&message, MAX_TEXT);
                let target = clean(&target, MAX_NAME);
                let target: &str = &target;
                let file = file.as_deref().map(|file| clean(file, MAX_NAME));
                let file = file.as_deref();
                let line = line.map(u64::from);
                emit(
                    callsite,
                    self.parent.id(),
                    &[
                        Some(&tracing::field::display(&message)),
                        Some(&self.call_id),
                        Some(&target),
                        file.as_ref().map(|file| file as &dyn Value),
                        line.as_ref().map(|line| line as &dyn Value),
                        span_id.as_ref().map(|id| id as &dyn Value),
                        path.as_ref().map(|path| path as &dyn Value),
                        unix_ns.as_ref().map(|ns| ns as &dyn Value),
                        fields.as_ref().map(|fields| fields as &dyn Value),
                    ],
                );
            }
            GuestRecord::SpanOpen {
                id,
                parent_id,
                level,
                counter,
                name,
                target,
                fields,
            } => {
                let level = Level::from(level);
                if self.sandbox_level < level {
                    self.host_dropped += 1;
                    return;
                }
                if self.spans.contains_key(&id) {
                    return;
                }
                if self.spans.len() >= MAX_SPANS {
                    self.host_dropped += 1;
                    return;
                }
                // A parent has a lower ID and is already known, so ancestry
                // has no cycles and ID order puts parents first.
                let parent_id = parent_id.filter(|p| *p < id && self.spans.contains_key(p));
                let name = clean(&name, MAX_NAME).into_owned();
                let target = clean(&target, MAX_NAME).into_owned();
                if !self.charge_span_bytes(name.len() + target.len()) {
                    return;
                }
                let parent_path = parent_id
                    .and_then(|p| self.spans.get(&p))
                    .map(|parent| &parent.path);
                let path = SpanPath::new(parent_path, &name);
                self.spans.insert(
                    id,
                    GuestSpan {
                        parent_id,
                        path,
                        level,
                        name,
                        target,
                        fields: Vec::new(),
                        start_counter: counter,
                        end_counter: None,
                    },
                );
                self.record_fields(id, fields);
            }
            GuestRecord::SpanFields { id, fields } => self.record_fields(id, fields),
            GuestRecord::SpanClose { id, counter } => {
                if let Some(span) = self.spans.get_mut(&id) {
                    span.end_counter.get_or_insert(counter);
                }
            }
            GuestRecord::Dropped { count } => {
                self.guest_dropped = self.guest_dropped.saturating_add(u64::from(count));
            }
        }
    }

    /// Merges fields into a span. The last value for a name wins.
    fn record_fields(&mut self, id: u64, fields: Vec<Field<'_>>) {
        let Some(span) = self.spans.get_mut(&id) else {
            return;
        };
        for Field { name, value } in fields {
            let name = clean(&name, MAX_NAME);
            let value = clean(&value, MAX_TEXT).into_owned();
            let index = span.fields.iter().position(|(n, _)| *n == name);
            if index.is_none() && span.fields.len() >= MAX_SPAN_FIELDS {
                self.host_dropped += 1;
                continue;
            }
            // A replaced value gives its bytes back.
            let (added, freed) = match index {
                Some(i) => (value.len(), span.fields[i].1.len()),
                None => (name.len() + value.len(), 0),
            };
            let total = self.span_bytes - freed;
            if total.saturating_add(added) > MAX_SPAN_BYTES {
                self.host_dropped += 1;
                continue;
            }
            self.span_bytes = total + added;
            match index {
                Some(i) => span.fields[i].1 = value,
                None => span.fields.push((name.into_owned(), value)),
            }
        }
    }

    /// Charges `size` bytes of span data. Counts a drop when over the budget.
    fn charge_span_bytes(&mut self, size: usize) -> bool {
        if self.span_bytes.saturating_add(size) > MAX_SPAN_BYTES {
            self.host_dropped += 1;
            return false;
        }
        self.span_bytes += size;
        true
    }

    /// Emits one span close event per guest span, parents first, then
    /// reports any dropped records.
    pub(crate) fn finish(mut self) {
        let limit_ns = self.clock.elapsed_ns();
        for (id, span) in std::mem::take(&mut self.spans) {
            let start = self.clock.unix_ns(span.start_counter, limit_ns);
            // An open span ends with the call.
            let end = match span.end_counter {
                Some(counter) => self.clock.unix_ns(counter, limit_ns),
                None => start.map(|_| self.clock.start_unix_ns.saturating_add(limit_ns)),
            };
            let end = end.zip(start).map(|(end, start)| end.max(start));
            let fields = fields_json(span.fields.into_iter());
            let incomplete = span.end_counter.is_none();
            let emitted = dispatch(
                span_callsite(span.level),
                None,
                &[
                    Some(&self.call_id),
                    Some(&id),
                    span.parent_id.as_ref().map(|id| id as &dyn Value),
                    Some(&span.name.as_str()),
                    Some(&span.target.as_str()),
                    start.as_ref().map(|ns| ns as &dyn Value),
                    end.as_ref().map(|ns| ns as &dyn Value),
                    fields.as_ref().map(|fields| fields as &dyn Value),
                    Some(&incomplete),
                ],
            );
            if emitted {
                self.note_emitted(span.level);
            }
        }
        self.report_drops();
        self.mark_end();
    }

    fn note_emitted(&mut self, level: Level) {
        self.emitted = Some(self.emitted.map_or(level, |emitted| emitted.min(level)));
    }

    /// Opens and closes the call end span, when the call emitted guest tracing output.
    fn mark_end(&self) {
        let Some(level) = self.emitted else {
            return;
        };
        let callsite = call_end_callsite(level);
        if !enabled(callsite) {
            return;
        }
        let meta = callsite.metadata();
        let values = [Some(&self.call_id as &dyn Value)];
        drop(Span::new_root(meta, &meta.fields().value_set_all(&values)));
    }

    /// `DEBUG` when only the guest dropped records in `DropWhenFull`, where
    /// that is expected, and `WARN` otherwise.
    fn drop_report_level(&self) -> Level {
        if self.delivery == GuestTracingDelivery::DropWhenFull && self.host_dropped == 0 {
            Level::DEBUG
        } else {
            Level::WARN
        }
    }

    fn report_drops(&self) {
        let level = self.drop_report_level();
        if self.guest_dropped == 0 && self.host_dropped == 0 || self.sandbox_level < level {
            return;
        }
        let message = format!(
            "dropped guest tracing output: {} records in the guest, {} in the host",
            self.guest_dropped, self.host_dropped
        );
        dispatch(
            event_callsite(level),
            self.parent.id(),
            &[
                Some(&tracing::field::display(&message)),
                Some(&self.call_id),
                Some(&"hyperlight_host"),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
        );
    }
}

/// The `guest_span` path of a guest span.
struct SpanPath {
    text: String,
    /// The path passed [`MAX_PATH`] and ends in `...`.
    cut: bool,
}

impl SpanPath {
    /// The path of a span named `name` under a span with path `parent`.
    /// A cut path is passed on to children unchanged.
    fn new(parent: Option<&SpanPath>, name: &str) -> Self {
        let parent = match parent {
            Some(parent) if parent.cut => {
                return Self {
                    text: parent.text.clone(),
                    cut: true,
                };
            }
            Some(parent) => Some(parent.text.as_str()),
            None => None,
        };
        // Exact capacities keep each path's allocation within the cap.
        let len = parent.map_or(0, |p| p.len() + 1) + name.len();
        let mut full = String::with_capacity(len);
        if let Some(parent) = parent {
            full.push_str(parent);
            full.push(':');
        }
        full.push_str(name);
        if len <= MAX_PATH {
            return Self {
                text: full,
                cut: false,
            };
        }
        let mut text = String::with_capacity(MAX_PATH);
        text.push_str(truncate(&full, MAX_PATH - 3));
        text.push_str("...");
        Self { text, cut: true }
    }
}

/// Encodes cleaned fields as a JSON object with string values. `None` when empty.
fn fields_json(fields: impl Iterator<Item = (String, String)>) -> Option<String> {
    let map: serde_json::Map<String, serde_json::Value> = fields
        .map(|(name, value)| (name, serde_json::Value::from(value)))
        .collect();
    (!map.is_empty()).then(|| serde_json::Value::Object(map).to_string())
}

/// Cuts guest text to `max` bytes and escapes control characters.
fn clean(text: &str, max: usize) -> Cow<'_, str> {
    let text = truncate(text, max);
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            let _ = write!(out, "{}", c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use hyperlight_common::trace::{Level as GuestLevel, MAX_FIELDS, append_record};

    use super::*;

    fn batch(records: &[GuestRecord<'_>]) -> Vec<u8> {
        let mut batch = Vec::new();
        for record in records {
            append_record(record, &mut batch).unwrap();
        }
        batch
    }

    fn span_open(id: u64, parent_id: Option<u64>, level: GuestLevel) -> GuestRecord<'static> {
        GuestRecord::SpanOpen {
            id,
            parent_id,
            level,
            counter: 0,
            name: Cow::Borrowed("span"),
            target: Cow::Borrowed("guest"),
            fields: Vec::new(),
        }
    }

    #[test]
    fn records_past_the_sandbox_level_are_dropped() {
        let mut output = CallTrace::detached(LevelFilter::INFO);
        output.handle_batch(&batch(&[
            GuestRecord::Event {
                level: GuestLevel::Debug,
                counter: 0,
                span_id: None,
                target: Cow::Borrowed("guest"),
                file: None,
                line: None,
                message: Cow::Borrowed("debug"),
                fields: Vec::new(),
            },
            span_open(1, None, GuestLevel::Trace),
            span_open(2, None, GuestLevel::Info),
        ]));
        assert_eq!(output.host_dropped, 2);
        assert_eq!(output.spans.keys().copied().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn drop_when_full_reports_guest_drops_at_debug() {
        let mut output = CallTrace::detached(LevelFilter::TRACE);
        output.guest_dropped = 3;
        assert_eq!(output.drop_report_level(), Level::WARN);
        output.delivery = GuestTracingDelivery::DropWhenFull;
        assert_eq!(output.drop_report_level(), Level::DEBUG);
        output.host_dropped = 1;
        assert_eq!(output.drop_report_level(), Level::WARN);
    }

    #[test]
    fn malformed_batches_are_dropped_and_later_batches_decode() {
        let mut output = CallTrace::detached(LevelFilter::TRACE);
        output.handle_batch(&[0xff; 16]);
        assert!(output.host_dropped > 0);
        output.handle_batch(&batch(&[span_open(1, None, GuestLevel::Info)]));
        assert_eq!(output.spans.len(), 1);
        assert!(!output.admit(MAX_BUFFER_SIZE as usize + 1));
    }

    #[test]
    fn span_parents_are_known_lower_ids() {
        let mut output = CallTrace::detached(LevelFilter::TRACE);
        output.handle_batch(&batch(&[
            span_open(2, None, GuestLevel::Info),
            span_open(3, Some(2), GuestLevel::Info),
            span_open(4, Some(4), GuestLevel::Info),
            span_open(5, Some(9), GuestLevel::Info),
            span_open(1, Some(2), GuestLevel::Info),
            span_open(3, None, GuestLevel::Info),
        ]));
        let parents: Vec<_> = output
            .spans
            .iter()
            .map(|(id, span)| (*id, span.parent_id))
            .collect();
        assert_eq!(
            parents,
            [(1, None), (2, None), (3, Some(2)), (4, None), (5, None)]
        );
    }

    #[test]
    fn replaced_span_fields_give_back_their_bytes() {
        let mut output = CallTrace::detached(LevelFilter::TRACE);
        output.handle_batch(&batch(&[span_open(1, None, GuestLevel::Info)]));
        let value = "v".repeat(MAX_TEXT);
        for _ in 0..1000 {
            output.handle_batch(&batch(&[GuestRecord::SpanFields {
                id: 1,
                fields: vec![Field {
                    name: Cow::Borrowed("progress"),
                    value: Cow::Borrowed(&value),
                }],
            }]));
        }
        output.handle_batch(&batch(&[span_open(2, None, GuestLevel::Info)]));
        assert_eq!(output.host_dropped, 0);
        assert_eq!(output.spans.len(), 2);
    }

    #[test]
    fn span_data_is_capped() {
        let mut output = CallTrace::detached(LevelFilter::TRACE);
        let value = "v".repeat(MAX_TEXT);
        let fields: Vec<_> = (0..MAX_FIELDS)
            .map(|i| Field {
                name: Cow::Owned(format!("f{i}")),
                value: Cow::Borrowed(&value),
            })
            .collect();
        for id in 1..=8 {
            output.handle_batch(&batch(&[
                span_open(id, None, GuestLevel::Info),
                GuestRecord::SpanFields {
                    id,
                    fields: fields.clone(),
                },
            ]));
        }
        assert!(output.span_bytes <= MAX_SPAN_BYTES);
        assert!(output.host_dropped > 0);
    }

    #[test]
    fn fields_are_json_with_string_values() {
        let json = fields_json(
            [("user", "42"), ("q", "a\"b")]
                .into_iter()
                .map(|(n, v)| (n.to_owned(), v.to_owned())),
        );
        assert_eq!(json.as_deref(), Some(r#"{"q":"a\"b","user":"42"}"#));
        assert_eq!(fields_json(std::iter::empty()), None);
    }

    #[test]
    fn span_paths_are_capped() {
        let root = SpanPath::new(None, "load...");
        let child = SpanPath::new(Some(&root), "b");
        assert_eq!(child.text, "load...:b");
        assert!(!child.cut);
        assert!(child.text.capacity() <= MAX_PATH);

        let long = SpanPath::new(None, &"x".repeat(MAX_PATH + 10));
        assert!(long.cut && long.text.ends_with("...") && long.text.len() <= MAX_PATH);
        assert!(long.text.capacity() <= MAX_PATH);
        let below = SpanPath::new(Some(&long), "c");
        assert_eq!(below.text, long.text);

        let multibyte = SpanPath::new(None, &"é".repeat(MAX_PATH));
        assert!(multibyte.cut && multibyte.text.len() <= MAX_PATH);
    }

    #[test]
    fn guest_text_is_cut_and_escaped() {
        assert_eq!(clean("a\nb\x1b[31m", 100), "a\\nb\\u{1b}[31m");
        assert_eq!(clean("héllo", 2), "h");
    }

    #[test]
    fn clock_stays_in_the_call_window() {
        let clock = Clock {
            start_unix_ns: 1_000,
            start: Instant::now(),
            start_counter: Some(100),
            counter_hz: NonZeroU64::new(1_000_000_000),
        };
        assert_eq!(clock.unix_ns(150, 100), Some(1_050));
        assert_eq!(clock.unix_ns(50, 10), Some(1_000));
        assert_eq!(clock.unix_ns(u64::MAX, 10), Some(1_010));
        let no_rate = Clock {
            counter_hz: None,
            ..clock
        };
        assert_eq!(no_rate.unix_ns(150, 100), None);
        let no_anchor = Clock {
            start_counter: None,
            ..clock
        };
        assert_eq!(no_anchor.unix_ns(150, 100), None);
    }
}
