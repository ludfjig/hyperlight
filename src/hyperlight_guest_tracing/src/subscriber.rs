// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

use alloc::borrow::Cow;

use hyperlight_common::trace::GuestRecord;
use tracing_core::span::{Attributes, Current, Id, Record};
use tracing_core::subscriber::{Interest, Subscriber};
use tracing_core::{Dispatch, Event, LevelFilter, Metadata};

use crate::state::{self, EventRecord};
use crate::visitor::FieldsVisitor;
use crate::{EVENT_LEVEL, SPAN_LEVEL, level_enabled, level_filter, now};

/// ID given to a span that is not recorded.
const UNTRACKED: u64 = u64::MAX;

struct GuestSubscriber;

pub(crate) fn install() {
    let _ = tracing_core::dispatcher::set_global_default(Dispatch::new(GuestSubscriber));
}

impl Subscriber for GuestSubscriber {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.enabled(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let filter = if metadata.is_span() {
            &SPAN_LEVEL
        } else {
            &EVENT_LEVEL
        };
        level_enabled(filter, metadata.level())
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(level_filter(&EVENT_LEVEL).max(level_filter(&SPAN_LEVEL)))
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut visitor = FieldsVisitor::span();
        attrs.record(&mut visitor);
        let metadata = attrs.metadata();
        let id = state::recording(|state| {
            let id = state.alloc_id(metadata)?;
            let parent_id = if attrs.is_contextual() {
                state.current_span()
            } else {
                attrs.parent().map(Id::into_u64)
            };
            state.push(&GuestRecord::SpanOpen {
                id,
                parent_id,
                level: (*metadata.level()).into(),
                counter: now(),
                name: Cow::Borrowed(metadata.name()),
                target: Cow::Borrowed(metadata.target()),
                fields: visitor.fields,
            });
            Some(id)
        });
        // An unrecorded span still needs a valid ID for its handle.
        Id::from_u64(id.flatten().unwrap_or(UNTRACKED))
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        let id = span.into_u64();
        if id == UNTRACKED {
            return;
        }
        match state::with_state(|state| state.is_live(id)) {
            Some(true) => {}
            Some(false) => return,
            None => return crate::count_dropped(),
        }
        let mut visitor = FieldsVisitor::span();
        values.record(&mut visitor);
        state::recording(|state| {
            state.push(&GuestRecord::SpanFields {
                id,
                fields: visitor.fields,
            })
        });
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = FieldsVisitor::event();
        event.record(&mut visitor);
        let metadata = event.metadata();
        let parent = if event.is_contextual() {
            None
        } else {
            Some(event.parent().map(Id::into_u64))
        };
        state::record_event(
            EventRecord {
                level: (*metadata.level()).into(),
                parent,
                target: metadata.target(),
                file: metadata.file(),
                line: metadata.line(),
                message: visitor.message,
                fields: visitor.fields,
            },
            now(),
        );
    }

    fn enter(&self, span: &Id) {
        state::with_state(|state| state.enter(span.into_u64()));
    }

    fn exit(&self, span: &Id) {
        state::with_state(|state| state.exit(span.into_u64()));
    }

    fn clone_span(&self, span: &Id) -> Id {
        state::with_state(|state| state.clone_span(span.into_u64()));
        span.clone()
    }

    fn current_span(&self) -> Current {
        state::with_state(|state| state.current()).unwrap_or_else(Current::none)
    }

    fn try_close(&self, span: Id) -> bool {
        let id = span.into_u64();
        if id == UNTRACKED {
            return false;
        }
        state::recording(|state| {
            let closed = state.release(id);
            if closed {
                state.push(&GuestRecord::SpanClose { id, counter: now() });
            }
            closed
        })
        .unwrap_or(false)
    }
}
