// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use hyperlight_common::trace::{
    Field, GuestRecord, GuestTracingDelivery, Level, append_record, encode_record_to_slice,
};
use spin::Mutex;
use tracing_core::Metadata;
use tracing_core::span::{Current, Id};

use crate::{DROPPED, buffer_size, count_dropped};

/// Most spans with live handles. Spans past it are not recorded.
const MAX_LIVE_SPANS: usize = 1024;
/// Deepest entered span stack.
const MAX_STACK_DEPTH: usize = 256;
/// Largest encoded `Dropped` record: a tag and a varint `u32`.
const MAX_DROPPED_LEN: usize = 6;
/// Largest encoded `CallStart` record: a tag and a varint `u64`.
const MAX_CALL_START_LEN: usize = 11;
/// Room a [`GuestTracingDelivery::DropWhenFull`] record leaves for control
/// records.
const CONTROL_RESERVE: usize = MAX_DROPPED_LEN + MAX_CALL_START_LEN;

pub(crate) struct State {
    buffer: Vec<u8>,
    /// One buffer of space that a record is encoded into.
    scratch: Vec<u8>,
    /// Encodes `CallStart` and `Dropped` records.
    small: Vec<u8>,
    /// Event and span records in `buffer`.
    buffered: u32,
    /// Sum of the counts of `Dropped` records in `buffer`.
    buffered_dropped: u32,
    /// Timestamp of the `CallStart` record in `buffer`.
    buffered_start: Option<u64>,
    /// Records dropped while the state was held.
    dropped: u32,
    /// Timestamp of the current call, until its `CallStart` is buffered.
    call_start: Option<u64>,
    next_id: u64,
    /// Entered spans, innermost last.
    stack: Vec<u64>,
    /// Open spans, sorted by ID.
    spans: Spans,
}

/// An open span.
struct OpenSpan {
    id: u64,
    handles: u32,
    /// Entries made while the stack was full. Their exits leave the stack.
    skipped: u32,
    metadata: &'static Metadata<'static>,
}

/// Open spans. IDs only grow, so pushing keeps the list sorted.
pub(crate) struct Spans(Vec<OpenSpan>);

impl Spans {
    fn index(&self, id: u64) -> Option<usize> {
        self.0.binary_search_by_key(&id, |span| span.id).ok()
    }

    fn get(&self, id: u64) -> Option<&OpenSpan> {
        self.index(id).map(|i| &self.0[i])
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut OpenSpan> {
        let i = self.index(id)?;
        Some(&mut self.0[i])
    }

    fn remove(&mut self, id: u64) {
        if let Some(i) = self.index(id) {
            self.0.remove(i);
        }
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// Locked with `try_lock`. A record made while the state is locked, for
/// example by code that runs while a batch is sent, is dropped and counted.
static STATE: Mutex<State> = Mutex::new(State::new());

pub(crate) fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.try_lock().map(|mut state| f(&mut state))
}

/// Runs `f`, which makes a record. Counts the record as dropped when the
/// state is locked.
pub(crate) fn recording<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let result = with_state(f);
    if result.is_none() {
        count_dropped();
    }
    result
}

/// Starts a call. Spans from earlier calls are forgotten, so their handles
/// cannot enter, update or close a span of this call.
pub(crate) fn call_start(counter: u64) {
    with_state(|state| {
        state.forget();
        state.call_start = Some(counter);
    });
}

/// Sends the buffer. If the host cannot take its records, drops it and
/// sends a report of the loss instead.
pub(crate) fn flush(deferred: bool) {
    with_state(|state| {
        state.push_dropped();
        state.send(deferred);
        if !state.buffer.is_empty() {
            state.drop_buffer();
            state.push_dropped();
            state.send(deferred);
            // `DropWhenFull` never sends from `push`, so an unsent report
            // goes back into the count instead of filling the buffer.
            if !state.buffer.is_empty() && crate::delivery_is(GuestTracingDelivery::DropWhenFull) {
                state.drop_buffer();
            }
        }
    });
}

/// Forgets all state and frees the buffers. Span IDs keep growing.
pub(crate) fn release_memory() {
    with_state(|state| {
        state.forget();
        state.call_start = None;
        state.buffer = Vec::new();
        state.scratch = Vec::new();
        state.small = Vec::new();
    });
}

/// A guest event, from `tracing` or `log`.
pub(crate) struct EventRecord<'a> {
    pub level: Level,
    /// `None` for a contextual event. `Some(parent)` for an explicit parent.
    pub parent: Option<Option<u64>>,
    pub target: &'a str,
    pub file: Option<&'a str>,
    pub line: Option<u32>,
    pub message: String,
    pub fields: Vec<Field<'static>>,
}

pub(crate) fn record_event(event: EventRecord<'_>, counter: u64) {
    recording(|state| {
        let span_id = event.parent.unwrap_or_else(|| state.stack.last().copied());
        state.push(&GuestRecord::Event {
            level: event.level,
            counter,
            span_id,
            target: Cow::Borrowed(event.target),
            file: event.file.map(Cow::Borrowed),
            line: event.line,
            message: Cow::Owned(event.message),
            fields: event.fields,
        });
        if crate::delivery_is(GuestTracingDelivery::FlushEachEvent) {
            state.send(false);
        }
    });
}

impl State {
    const fn new() -> Self {
        Self {
            buffer: Vec::new(),
            scratch: Vec::new(),
            small: Vec::new(),
            buffered: 0,
            buffered_dropped: 0,
            buffered_start: None,
            dropped: 0,
            call_start: None,
            next_id: 1,
            stack: Vec::new(),
            spans: Spans(Vec::new()),
        }
    }

    /// Registers a new span. Returns `None` when too many spans are live or
    /// the entered stack is full, since the span's parent may not be known.
    pub(crate) fn alloc_id(&mut self, metadata: &'static Metadata<'static>) -> Option<u64> {
        // `u64::MAX` is the ID of unrecorded spans. IDs are never reused.
        if self.spans.len() >= MAX_LIVE_SPANS
            || self.stack.len() >= MAX_STACK_DEPTH
            || self.next_id == u64::MAX
        {
            self.dropped += 1;
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.spans.0.push(OpenSpan {
            id,
            handles: 1,
            skipped: 0,
            metadata,
        });
        Some(id)
    }

    pub(crate) fn is_live(&self, id: u64) -> bool {
        self.spans.get(id).is_some()
    }

    pub(crate) fn current_span(&self) -> Option<u64> {
        self.stack.last().copied()
    }

    pub(crate) fn current(&self) -> Current {
        self.stack
            .last()
            .and_then(|id| Some((*id, self.spans.get(*id)?.metadata)))
            .map_or_else(Current::none, |(id, metadata)| {
                Current::new(Id::from_u64(id), metadata)
            })
    }

    pub(crate) fn enter(&mut self, id: u64) {
        let full = self.stack.len() >= MAX_STACK_DEPTH;
        let Some(span) = self.spans.get_mut(id) else {
            return;
        };
        // While a skipped entry is open, later entries are skipped too, so
        // exits in any order match their entries.
        if full || span.skipped > 0 {
            // Records inside it would name the wrong span.
            span.skipped = span.skipped.saturating_add(1);
            self.dropped += 1;
        } else {
            self.stack.push(id);
        }
    }

    pub(crate) fn exit(&mut self, id: u64) {
        if let Some(span) = self.spans.get_mut(id)
            && span.skipped > 0
        {
            span.skipped -= 1;
            return;
        }
        if let Some(pos) = self.stack.iter().rposition(|&entered| entered == id) {
            self.stack.remove(pos);
        }
    }

    pub(crate) fn clone_span(&mut self, id: u64) {
        if let Some(span) = self.spans.get_mut(id) {
            span.handles = span.handles.saturating_add(1);
        }
    }

    /// Returns `true` when the last handle to the span was dropped.
    pub(crate) fn release(&mut self, id: u64) -> bool {
        let Some(span) = self.spans.get_mut(id) else {
            return false;
        };
        span.handles -= 1;
        if span.handles > 0 {
            return false;
        }
        self.spans.remove(id);
        true
    }

    /// Appends a record. If the record does not fit, sends the buffer first,
    /// or drops the record in [`GuestTracingDelivery::DropWhenFull`].
    pub(crate) fn push(&mut self, record: &GuestRecord<'_>) {
        if crate::delivery_is(GuestTracingDelivery::DropWhenFull) {
            self.push_or_drop(record);
            return;
        }
        let Some(len) = self.encode(record, buffer_size()) else {
            self.dropped += 1;
            return;
        };
        // The first pass sends earlier records. The second sends control
        // records that a failed send restored, when they do not fit beside
        // the record.
        for _ in 0..3 {
            self.push_controls();
            if self.buffer.len() + len <= buffer_size() {
                if self.buffer.try_reserve(len).is_err() {
                    break;
                }
                self.buffer.extend_from_slice(&self.scratch[..len]);
                self.buffered += 1;
                return;
            }
            self.send(false);
            // An unsent batch is dropped to bound guest memory.
            self.drop_buffer();
        }
        self.dropped += 1;
    }

    /// Appends a record if it fits beside room for the control records, and
    /// otherwise drops and counts it. Never sends.
    fn push_or_drop(&mut self, record: &GuestRecord<'_>) {
        let Some(len) = self.encode(record, buffer_size() - CONTROL_RESERVE) else {
            self.dropped = self.dropped.saturating_add(1);
            return;
        };
        // The host needs `CallStart` before the call's other records.
        if let Some(counter) = self.call_start {
            if !self.append_small(&GuestRecord::CallStart { counter }) {
                self.dropped = self.dropped.saturating_add(1);
                return;
            }
            self.call_start = None;
            self.buffered_start = Some(counter);
        }
        if self.buffer.len() + len + MAX_DROPPED_LEN <= buffer_size()
            && self.buffer.try_reserve(len).is_ok()
        {
            self.buffer.extend_from_slice(&self.scratch[..len]);
            self.buffered += 1;
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    /// Encodes `record` into `scratch`, shortened to fit `limit` bytes if
    /// needed. Returns its length.
    fn encode(&mut self, record: &GuestRecord<'_>, limit: usize) -> Option<usize> {
        let size = buffer_size();
        if self.scratch.len() != size {
            self.scratch.clear();
            self.scratch.try_reserve_exact(size).ok()?;
            self.scratch.resize(size, 0);
        }
        let out = &mut self.scratch[..limit];
        if let Ok(len) = encode_record_to_slice(record, out) {
            return Some(len);
        }
        let shortened = shorten(record, limit, &mut self.small)?;
        encode_record_to_slice(&shortened, &mut self.scratch[..limit]).ok()
    }

    /// Buffers a pending `CallStart` and the count of dropped records.
    fn push_controls(&mut self) {
        if let Some(counter) = self.call_start
            && self.append_small(&GuestRecord::CallStart { counter })
        {
            self.call_start = None;
            self.buffered_start = Some(counter);
        }
        self.push_dropped();
    }

    /// Buffers a `Dropped` record when records were dropped.
    fn push_dropped(&mut self) {
        let count = self
            .dropped
            .saturating_add(DROPPED.swap(0, Ordering::Relaxed));
        self.dropped = 0;
        if count == 0 {
            return;
        }
        if self.append_small(&GuestRecord::Dropped { count }) {
            self.buffered_dropped = self.buffered_dropped.saturating_add(count);
        } else {
            self.dropped = self.dropped.saturating_add(count);
        }
    }

    /// Buffers a record of a few bytes without touching `scratch`. Returns
    /// `false` if it was not buffered.
    fn append_small(&mut self, record: &GuestRecord<'_>) -> bool {
        let mut small = core::mem::take(&mut self.small);
        small.clear();
        let mut buffered = false;
        if append_record(record, &mut small).is_ok()
            && self.reserve(small.len())
            && self.buffer.try_reserve(small.len()).is_ok()
        {
            self.buffer.extend_from_slice(&small);
            buffered = true;
        }
        self.small = small;
        buffered
    }

    /// Makes room for `len` bytes, sending the buffer if needed. Never sends
    /// in [`GuestTracingDelivery::DropWhenFull`]. Returns whether the bytes fit.
    fn reserve(&mut self, len: usize) -> bool {
        if self.buffer.len() + len > buffer_size()
            && !crate::delivery_is(GuestTracingDelivery::DropWhenFull)
        {
            self.send(false);
            // An unsent batch is dropped to bound guest memory.
            self.drop_buffer();
        }
        self.buffer.len() + len <= buffer_size()
    }

    /// Forgets spans and records of earlier calls. The host stopped reading
    /// them when their call ended, so they are discarded without a report.
    fn forget(&mut self) {
        self.stack.clear();
        self.spans.clear();
        self.clear_buffer();
        self.dropped = 0;
        DROPPED.store(0, Ordering::Relaxed);
    }

    /// Drops the buffer and counts its losses. A dropped `CallStart` is
    /// buffered again before the next record.
    fn drop_buffer(&mut self) {
        let lost = self.buffered.saturating_add(self.buffered_dropped);
        self.dropped = self.dropped.saturating_add(lost);
        if let Some(counter) = self.buffered_start {
            self.call_start = Some(counter);
        }
        self.clear_buffer();
    }

    fn clear_buffer(&mut self) {
        self.buffer.clear();
        self.buffered = 0;
        self.buffered_dropped = 0;
        self.buffered_start = None;
    }

    /// Sends the buffer. Keeps it if the transport is busy.
    pub(crate) fn send(&mut self, deferred: bool) {
        if self.buffer.is_empty() {
            return;
        }
        if let Some(send) = crate::SEND.get()
            && send(&self.buffer, deferred)
        {
            self.clear_buffer();
        }
    }
}

/// Bytes a cut string can add to its encoding: `...` and two more bytes of
/// length prefix.
const CUT_OVERHEAD: usize = 5;

/// Returns a copy of an oversized event or span open that encodes in at most
/// `limit` bytes. Its fields are dropped and its strings are cut, ending in
/// `...`. Names get up to a quarter of the space each. Other records are not
/// shortened. `scratch` is used for encoding.
fn shorten<'a>(
    record: &GuestRecord<'a>,
    limit: usize,
    scratch: &mut Vec<u8>,
) -> Option<GuestRecord<'a>> {
    let empty = Cow::Borrowed("");
    match record {
        GuestRecord::Event {
            level,
            counter,
            span_id,
            target,
            file,
            line,
            message,
            ..
        } => {
            let event = |target, file, message| GuestRecord::Event {
                level: *level,
                counter: *counter,
                span_id: *span_id,
                target,
                file,
                line: *line,
                message,
                fields: Vec::new(),
            };
            let file_empty = file.as_ref().map(|_| empty.clone());
            let budget = space(
                &event(empty.clone(), file_empty, empty.clone()),
                3,
                limit,
                scratch,
            )?;
            let target = cut(target, budget / 4);
            let file = file.as_ref().map(|file| cut(file, budget / 4));
            let used = target.len() + file.as_ref().map_or(0, |file| file.len());
            let message = cut(message, budget.saturating_sub(used));
            Some(event(target, file, message))
        }
        GuestRecord::SpanOpen {
            id,
            parent_id,
            level,
            counter,
            name,
            target,
            ..
        } => {
            let span = |name, target| GuestRecord::SpanOpen {
                id: *id,
                parent_id: *parent_id,
                level: *level,
                counter: *counter,
                name,
                target,
                fields: Vec::new(),
            };
            let budget = space(&span(empty.clone(), empty.clone()), 2, limit, scratch)?;
            let target = cut(target, budget / 4);
            let name = cut(name, budget.saturating_sub(target.len()));
            Some(span(name, target))
        }
        _ => None,
    }
}

/// Bytes left for the text of `strings` cut strings once `empty`, the record
/// with empty strings, is encoded.
fn space(
    empty: &GuestRecord<'_>,
    strings: usize,
    limit: usize,
    scratch: &mut Vec<u8>,
) -> Option<usize> {
    scratch.clear();
    append_record(empty, scratch).ok()?;
    limit.checked_sub(scratch.len() + strings * CUT_OVERHEAD)
}

/// Cuts `text` to at most `max` bytes plus `...`.
fn cut<'a>(text: &Cow<'a, str>, max: usize) -> Cow<'a, str> {
    if text.len() <= max {
        return text.clone();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut short = String::from(&text[..end]);
    short.push_str("...");
    Cow::Owned(short)
}

#[cfg(test)]
mod tests {
    use alloc::borrow::Cow;
    use alloc::vec;
    use alloc::vec::Vec;

    use hyperlight_common::trace::{
        Field, GuestRecord, Level as GuestLevel, append_record, decode_records,
    };
    use tracing_core::callsite::{Callsite, Identifier};
    use tracing_core::field::FieldSet;
    use tracing_core::metadata::Kind;
    use tracing_core::subscriber::Interest;
    use tracing_core::{Level, Metadata};

    use super::{State, shorten};

    struct TestCallsite;

    impl Callsite for TestCallsite {
        fn set_interest(&self, _: Interest) {}

        fn metadata(&self) -> &Metadata<'_> {
            &META
        }
    }

    static CALLSITE: TestCallsite = TestCallsite;
    static META: Metadata<'static> = Metadata::new(
        "span",
        "test",
        Level::INFO,
        None,
        None,
        None,
        FieldSet::new(&[], Identifier(&CALLSITE)),
        Kind::SPAN,
    );

    #[test]
    fn shortened_records_fit_the_limit() {
        let long = "é".repeat(40_000);
        let event = GuestRecord::Event {
            level: GuestLevel::Info,
            counter: u64::MAX,
            span_id: Some(u64::MAX - 1),
            target: Cow::Borrowed(&long),
            file: Some(Cow::Borrowed(&long)),
            line: Some(u32::MAX),
            message: Cow::Borrowed(&long),
            fields: vec![Field {
                name: Cow::Borrowed("k"),
                value: Cow::Borrowed(&long),
            }],
        };
        let mut scratch = Vec::new();
        for limit in [96, 4048, 65_504] {
            let short = shorten(&event, limit, &mut scratch).unwrap();
            scratch.clear();
            append_record(&short, &mut scratch).unwrap();
            assert!(scratch.len() <= limit, "{} > {limit}", scratch.len());
            // Most of the space goes to the message.
            assert!(scratch.len() + 64 > limit, "{} for {limit}", scratch.len());
        }
    }

    #[test]
    fn spans_past_the_stack_depth_are_not_recorded() {
        let mut state = State::new();
        for _ in 0..super::MAX_STACK_DEPTH {
            let id = state.alloc_id(&META).unwrap();
            state.enter(id);
        }
        assert_eq!(state.alloc_id(&META), None);
        assert_eq!(state.dropped, 1);
    }

    #[test]
    fn exits_of_skipped_entries_keep_the_stack() {
        let mut state = State::new();
        let outer = state.alloc_id(&META).unwrap();
        let a = state.alloc_id(&META).unwrap();
        let b = state.alloc_id(&META).unwrap();
        state.enter(outer);
        for _ in 1..super::MAX_STACK_DEPTH {
            let id = state.alloc_id(&META).unwrap();
            state.enter(id);
        }
        state.enter(outer);
        state.enter(a);
        state.enter(b);
        // Exits in any order leave the stack.
        state.exit(a);
        state.exit(outer);
        state.exit(b);
        assert!(state.stack.contains(&outer));
        assert_eq!(state.stack.len(), super::MAX_STACK_DEPTH);
    }

    #[test]
    fn dropping_a_buffer_counts_its_losses_and_keeps_the_call_start() {
        let mut state = State::new();
        state.call_start = Some(7);
        state.dropped = 100;
        state.push(&GuestRecord::Event {
            level: GuestLevel::Info,
            counter: 8,
            span_id: None,
            target: Cow::Borrowed("t"),
            file: None,
            line: None,
            message: Cow::Borrowed("m"),
            fields: Vec::new(),
        });
        assert_eq!((state.buffered, state.buffered_dropped), (1, 100));
        state.drop_buffer();
        assert_eq!(state.dropped, 101);
        assert_eq!(state.call_start, Some(7));
    }

    #[test]
    fn a_dropped_batch_keeps_call_start_first() {
        let mut state = State::new();
        state.call_start = Some(7);
        let message = "m".repeat(1000);
        for _ in 0..5 {
            state.push(&GuestRecord::Event {
                level: GuestLevel::Info,
                counter: 8,
                span_id: None,
                target: Cow::Borrowed("t"),
                file: None,
                line: None,
                message: Cow::Borrowed(&message),
                fields: Vec::new(),
            });
        }
        // No transport is installed, so the full batch was dropped.
        let first = decode_records(&state.buffer).next().unwrap().unwrap();
        assert_eq!(first, GuestRecord::CallStart { counter: 7 });
    }

    #[test]
    fn drop_when_full_keeps_room_for_the_drop_count() {
        let mut state = State::new();
        state.call_start = Some(7);
        let message = "m".repeat(1000);
        for _ in 0..10 {
            state.push_or_drop(&GuestRecord::Event {
                level: GuestLevel::Info,
                counter: 8,
                span_id: None,
                target: Cow::Borrowed("t"),
                file: None,
                line: None,
                message: Cow::Borrowed(&message),
                fields: Vec::new(),
            });
        }
        let kept = state.buffered;
        assert!(kept > 0 && kept < 10);
        state.push_dropped();
        assert!(state.buffer.len() <= super::buffer_size());
        let records: Vec<_> = decode_records(&state.buffer).map(Result::unwrap).collect();
        assert_eq!(records[0], GuestRecord::CallStart { counter: 7 });
        assert_eq!(
            records.last(),
            Some(&GuestRecord::Dropped { count: 10 - kept })
        );
    }

    #[test]
    fn a_record_that_fits_the_buffer_keeps_its_fields() {
        let mut state = State::new();
        let field = |value: &str| Field {
            name: Cow::Borrowed("k"),
            value: Cow::Owned(value.into()),
        };
        let event = |fields| GuestRecord::Event {
            level: GuestLevel::Info,
            counter: 8,
            span_id: None,
            target: Cow::Borrowed("t"),
            file: None,
            line: None,
            message: Cow::Borrowed("m"),
            fields,
        };
        let mut empty = Vec::new();
        append_record(&event(vec![field("")]), &mut empty).unwrap();
        // Two bytes of length prefix for the value.
        let value = "v".repeat(super::buffer_size() - empty.len() - 1);
        let full = event(vec![field(&value)]);
        let mut encoded = Vec::new();
        append_record(&full, &mut encoded).unwrap();
        assert_eq!(encoded.len(), super::buffer_size());
        state.push(&full);
        assert_eq!(state.buffered, 1);
        assert_eq!(state.buffer, encoded);
    }

    #[test]
    fn reentering_a_skipped_span_stays_skipped() {
        let mut state = State::new();
        let x = state.alloc_id(&META).unwrap();
        let b = state.alloc_id(&META).unwrap();
        let mut filler = Vec::new();
        for _ in 0..super::MAX_STACK_DEPTH {
            let id = state.alloc_id(&META).unwrap();
            state.enter(id);
            filler.push(id);
        }
        state.enter(x);
        // Leave room for both `b` and the second `x`.
        state.exit(filler.pop().unwrap());
        state.exit(filler.pop().unwrap());
        state.enter(b);
        state.enter(x);
        state.exit(x);
        assert_eq!(state.current_span(), Some(b));
    }

    #[test]
    fn span_ids_stop_before_the_unrecorded_id() {
        let mut state = State::new();
        state.next_id = u64::MAX - 1;
        assert_eq!(state.alloc_id(&META), Some(u64::MAX - 1));
        assert_eq!(state.alloc_id(&META), None);
        assert_eq!(state.dropped, 1);
        assert!(state.is_live(u64::MAX - 1));
        assert!(state.release(u64::MAX - 1));
        assert!(!state.is_live(u64::MAX - 1));
    }
}
