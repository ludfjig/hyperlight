// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Guest events and spans reach the embedder's `tracing` subscriber.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyperlight_host::{GuestTracingDelivery, SandboxBuilder};
use hyperlight_testing::simple_guest_as_pathbuf;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_core::LevelFilter;

#[derive(Debug, Clone)]
struct Captured {
    target: String,
    level: Level,
    span: Option<String>,
    fields: BTreeMap<String, String>,
}

impl Captured {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

type Filter = Box<dyn Fn(&Metadata<'_>) -> bool>;

struct ThreadCapture {
    filter: Filter,
    events: Vec<Captured>,
    spans: HashMap<u64, &'static Metadata<'static>>,
    stack: Vec<u64>,
}

thread_local! {
    static CAPTURE: RefCell<Option<ThreadCapture>> = const { RefCell::new(None) };
}

/// One global subscriber that sends each thread's output to that thread's
/// capture. Interest is always `sometimes`, so no callsite caches `never`.
struct CaptureSubscriber;

static NEXT_SPAN: AtomicU64 = AtomicU64::new(1);

impl Subscriber for CaptureSubscriber {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::TRACE)
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        CAPTURE.with(|c| {
            c.try_borrow()
                .ok()
                .and_then(|c| c.as_ref().map(|c| (c.filter)(metadata)))
                .unwrap_or(false)
        })
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let id = NEXT_SPAN.fetch_add(1, Ordering::Relaxed);
        CAPTURE.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                c.spans.insert(id, attrs.metadata());
            }
        });
        Id::from_u64(id)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = FieldsVisitor::default();
        event.record(&mut visitor);
        CAPTURE.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                let span = if event.is_contextual() {
                    c.stack.last().and_then(|id| c.spans.get(id))
                } else {
                    event.parent().and_then(|id| c.spans.get(&id.into_u64()))
                };
                let span = span.map(|meta| meta.name().to_string());
                c.events.push(Captured {
                    target: event.metadata().target().to_string(),
                    level: *event.metadata().level(),
                    span,
                    fields: visitor.0,
                });
            }
        });
    }

    fn current_span(&self) -> tracing_core::span::Current {
        CAPTURE.with(|c| {
            c.borrow()
                .as_ref()
                .and_then(|c| {
                    let id = *c.stack.last()?;
                    Some(tracing_core::span::Current::new(
                        Id::from_u64(id),
                        c.spans.get(&id)?,
                    ))
                })
                .unwrap_or_else(tracing_core::span::Current::none)
        })
    }

    fn enter(&self, span: &Id) {
        CAPTURE.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                c.stack.push(span.into_u64());
            }
        });
    }

    fn exit(&self, _: &Id) {
        CAPTURE.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                c.stack.pop();
            }
        });
    }
}

#[derive(Default)]
struct FieldsVisitor(BTreeMap<String, String>);

impl Visit for FieldsVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

/// Runs `f` and returns the events this thread emitted that pass `filter`.
fn capture(filter: impl Fn(&Metadata<'_>) -> bool + 'static, f: impl FnOnce()) -> Vec<Captured> {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| tracing::subscriber::set_global_default(CaptureSubscriber).unwrap());
    CAPTURE.with(|c| {
        *c.borrow_mut() = Some(ThreadCapture {
            filter: Box::new(filter),
            events: Vec::new(),
            spans: HashMap::new(),
            stack: Vec::new(),
        })
    });
    tracing_core::callsite::rebuild_interest_cache();
    f();
    CAPTURE.with(|c| c.borrow_mut().take().unwrap().events)
}

fn guest_events(events: &[Captured]) -> Vec<&Captured> {
    events
        .iter()
        .filter(|e| e.target == "hyperlight_guest")
        .collect()
}

fn span_closes(events: &[Captured]) -> Vec<&Captured> {
    events
        .iter()
        .filter(|e| e.target == "hyperlight_guest::span")
        .collect()
}

/// Guest `LogMessage` takes the level as a `GuestLogFilter` number.
const INFO: i32 = 3;
const DEBUG: i32 = 4;

#[test]
fn no_sandbox_level_sends_nothing() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("hello".to_string(), INFO))
                .unwrap();
            sbox.call::<u32>("FuzzGuestTrace", (2u32, "m".to_string()))
                .unwrap();
        },
    );
    assert!(guest_events(&events).is_empty(), "{events:#?}");
    assert!(span_closes(&events).is_empty(), "{events:#?}");
}

#[test]
fn events_follow_the_sandbox_level() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("info message".to_string(), INFO))
                .unwrap();
            sbox.call::<()>("LogMessage", ("debug message".to_string(), DEBUG))
                .unwrap();
        },
    );
    let guest = guest_events(&events);
    assert_eq!(guest.len(), 1, "{events:#?}");
    let event = guest[0];
    assert_eq!(event.level, Level::INFO);
    assert_eq!(event.field("message"), Some("info message"));
    assert!(event.field("call_id").is_some());
    assert_eq!(event.field("fields"), None);
    assert!(
        event
            .field("unix_ns")
            .is_some_and(|ns| ns.parse::<u64>().is_ok())
    );
    assert!(
        event
            .field("guest_file")
            .is_some_and(|f| f.ends_with("main.rs"))
    );
}

#[test]
fn filter_limits_guest_events() {
    let events = capture(
        |m| m.target() != "hyperlight_guest" || *m.level() <= Level::WARN,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::TRACE)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("info message".to_string(), INFO))
                .unwrap();
        },
    );
    assert!(guest_events(&events).is_empty(), "{events:#?}");
}

#[test]
fn guest_spans_become_span_close_events() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::TRACE)
                .build()
                .unwrap();
            sbox.call::<u32>("FuzzGuestTrace", (3u32, "nested".to_string()))
                .unwrap();
        },
    );
    let closes: Vec<_> = span_closes(&events)
        .into_iter()
        .filter(|e| e.field("name") == Some("fuzz_traced_function"))
        .collect();
    assert_eq!(closes.len(), 4, "{events:#?}");

    // Parents come before children, and each child names the span before it.
    for pair in closes.windows(2) {
        assert_eq!(
            pair[1].field("guest_parent_id"),
            pair[0].field("guest_span_id"),
            "{closes:#?}"
        );
    }
    for close in &closes {
        let time = |name| close.field(name).unwrap().parse::<u64>().unwrap();
        assert!(time("start_unix_ns") <= time("end_unix_ns"));
        assert_eq!(close.field("incomplete"), Some("false"));
        assert!(close.span.is_none(), "span close events have no parent");
    }

    let nested: Vec<_> = guest_events(&events)
        .into_iter()
        .filter(|e| e.field("message") == Some("nested"))
        .collect();
    assert_eq!(nested.len(), 3, "{events:#?}");
    assert!(nested.iter().all(|e| e.field("guest_span_id").is_some()));
    assert!(
        nested[2]
            .field("guest_span")
            .is_some_and(|path| path.matches("fuzz_traced_function").count() == 3),
        "{nested:#?}"
    );
}

#[test]
fn spans_can_be_turned_off_alone() {
    let events = capture(
        |m| m.target() != "hyperlight_guest::span",
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::TRACE)
                .build()
                .unwrap();
            sbox.call::<u32>("FuzzGuestTrace", (2u32, "events only".to_string()))
                .unwrap();
        },
    );
    assert!(span_closes(&events).is_empty(), "{events:#?}");
    let guest = guest_events(&events);
    assert_eq!(guest.len(), 2, "{events:#?}");
    assert!(guest.iter().all(|e| e.field("call_id").is_some()));
}

#[test]
fn call_to_guest_wraps_guest_events() {
    // Hyperlight's own host spans are at `TRACE`. Leave them out.
    let events = capture(
        |m| !m.is_span() || m.name() == "call-to-guest",
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("inside".to_string(), INFO))
                .unwrap();
        },
    );
    let guest = guest_events(&events);
    assert_eq!(guest.len(), 1, "{events:#?}");
    assert_eq!(guest[0].span.as_deref(), Some("call-to-guest"));
}

#[test]
fn flush_each_event_sends_the_same_events() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .guest_tracing_delivery(GuestTracingDelivery::FlushEachEvent)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("now".to_string(), INFO))
                .unwrap();
        },
    );
    let guest = guest_events(&events);
    assert_eq!(guest.len(), 1, "{events:#?}");
    assert_eq!(guest[0].field("message"), Some("now"));
}

#[test]
fn snapshot_without_level_sends_nothing() {
    let snapshot = {
        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_tracing_level(LevelFilter::DEBUG)
            .build()
            .unwrap();
        sbox.snapshot().unwrap()
    };
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_snapshot(snapshot).build().unwrap();
            sbox.call::<()>("LogMessage", ("hidden".to_string(), INFO))
                .unwrap();
        },
    );
    assert!(guest_events(&events).is_empty(), "{events:#?}");
}

/// Calls `LogMessage` once at each level and counts the guest events.
fn count_guest_events(sbox: &mut hyperlight_host::Sandbox) -> usize {
    let events = capture(
        |_| true,
        || {
            for level in 1..=5 {
                sbox.call::<()>("LogMessage", ("hello".to_string(), level))
                    .unwrap();
            }
        },
    );
    guest_events(&events).len()
}

#[test]
fn level_set_on_sandbox_survives_restore() {
    let snapshot = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::TRACE)
        .build()
        .unwrap()
        .snapshot()
        .unwrap();
    let mut sbox = SandboxBuilder::from_snapshot(snapshot.clone())
        .build()
        .unwrap();
    sbox.set_guest_tracing_level(LevelFilter::ERROR).unwrap();

    assert_eq!(count_guest_events(&mut sbox), 1);
    sbox.restore(snapshot).unwrap();
    assert_eq!(count_guest_events(&mut sbox), 1);
}

#[test]
fn level_can_be_turned_off_and_on() {
    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::TRACE)
        .build()
        .unwrap();
    assert_eq!(count_guest_events(&mut sbox), 5);
    sbox.set_guest_tracing_level(LevelFilter::OFF).unwrap();
    assert_eq!(count_guest_events(&mut sbox), 0);
    sbox.set_guest_tracing_level(LevelFilter::INFO).unwrap();
    assert_eq!(count_guest_events(&mut sbox), 3);
}

/// Guest callsites reached while output is off are enabled once a level is set.
#[test]
fn level_can_be_set_after_init_without_one() {
    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .build()
        .unwrap();
    assert_eq!(count_guest_events(&mut sbox), 0);
    sbox.set_guest_tracing_level(LevelFilter::TRACE).unwrap();
    assert_eq!(count_guest_events(&mut sbox), 5);
}

#[test]
fn snapshot_sandbox_uses_its_own_level() {
    let snapshot = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::ERROR)
        .build()
        .unwrap()
        .snapshot()
        .unwrap();
    let mut sbox = SandboxBuilder::from_snapshot(snapshot)
        .guest_tracing_level(LevelFilter::TRACE)
        .build()
        .unwrap();
    assert_eq!(count_guest_events(&mut sbox), 5);
}

/// A small guest-to-host queue still delivers every event, in both modes.
#[test]
fn small_queue_delivers_all_events() {
    for delivery in [
        GuestTracingDelivery::FlushWhenFull,
        GuestTracingDelivery::FlushEachEvent,
    ] {
        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_to_host_queue_size(4)
            .guest_to_host_pool_pages(2)
            .guest_tracing_delivery(delivery)
            .guest_tracing_level(LevelFilter::INFO)
            .build()
            .unwrap();

        let events = capture(
            |_| true,
            || sbox.call::<()>("LogMessageN", 200_i32).unwrap(),
        );
        let entries = guest_events(&events)
            .into_iter()
            .filter(|e| {
                e.field("message")
                    .is_some_and(|m| m.starts_with("log entry"))
            })
            .count();
        assert_eq!(entries, 200, "{delivery:?}");
    }
}

/// Hyperlight's own spans never parent guest events, even with an exit per
/// event.
#[test]
fn guest_events_are_children_of_call_to_guest() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .guest_tracing_delivery(GuestTracingDelivery::FlushEachEvent)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessage", ("inside".to_string(), INFO))
                .unwrap();
        },
    );
    let guest = guest_events(&events);
    assert_eq!(guest.len(), 1, "{events:#?}");
    assert_eq!(guest[0].span.as_deref(), Some("call-to-guest"));
}

/// Buffered guest tracing output from before a host function call comes before the
/// host function's own output.
#[test]
fn guest_events_precede_host_function_output() {
    for delivery in [
        GuestTracingDelivery::FlushWhenFull,
        GuestTracingDelivery::FlushEachEvent,
    ] {
        let events = capture(
            |_| true,
            || {
                let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                    .guest_tracing_level(LevelFilter::INFO)
                    .guest_tracing_delivery(delivery)
                    .host_function("HostNoOp", || tracing::info!("in host function"))
                    .build()
                    .unwrap();
                sbox.call::<()>("LogThenHostNoOp", ()).unwrap();
            },
        );
        let messages: Vec<_> = events
            .iter()
            .filter_map(|e| e.field("message"))
            .filter(|m| *m == "log before host call" || *m == "in host function")
            .collect();
        assert_eq!(
            messages,
            ["log before host call", "in host function"],
            "{delivery:?}"
        );
    }
}

/// A wrong counter rate stretches or shrinks the span, so it fails one bound.
#[test]
fn guest_span_times_match_host_time() {
    const SLEEP: Duration = Duration::from_millis(50);
    let unix_ns = |time: SystemTime| time.duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    let mut call_end = 0;
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .host_function("HostNoOp", || std::thread::sleep(SLEEP))
                .build()
                .unwrap();
            sbox.call::<()>("SpanAroundHostNoOp", ()).unwrap();
            call_end = unix_ns(SystemTime::now());
        },
    );
    let closes = span_closes(&events);
    let timed = closes
        .iter()
        .find(|e| e.field("name") == Some("timed"))
        .unwrap();
    let time = |name| timed.field(name).unwrap().parse::<u64>().unwrap();
    let (start, end) = (time("start_unix_ns"), time("end_unix_ns"));
    let margin = SLEEP.as_nanos() as u64 * 4 / 5;
    assert!(end - start >= margin, "{timed:?}");
    assert!(end + margin <= call_end, "{timed:?} {call_end}");
}

#[test]
fn many_events_all_arrive() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessageN", 10_000_i32).unwrap();
        },
    );
    let guest = guest_events(&events);
    let entries = guest
        .iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("log entry"))
        })
        .count();
    assert_eq!(entries, 10_000);
    assert!(guest.iter().all(|e| e.level != Level::WARN));
}

/// Spans past the per-call limit are dropped and reported once.
#[test]
fn dropped_output_is_reported() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::TRACE)
                .build()
                .unwrap();
            sbox.call::<()>("OpenSpansN", 1100_u32).unwrap();
        },
    );
    let siblings = span_closes(&events)
        .into_iter()
        .filter(|e| e.field("name") == Some("sibling"))
        .count();
    assert!((1000..1024).contains(&siblings), "{siblings}");
    let warnings: Vec<_> = guest_events(&events)
        .into_iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("dropped guest tracing output"))
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert_eq!(warnings[0].level, Level::WARN);
    let expected = format!(
        "dropped guest tracing output: 0 records in the guest, {} in the host",
        1100 - siblings
    );
    assert_eq!(warnings[0].field("message"), Some(expected.as_str()));
}

/// A small guest tracing buffer still delivers every event.
#[test]
fn small_buffer_delivers_all_events() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .guest_tracing_buffer_size(512)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessageN", 200_i32).unwrap();
        },
    );
    let entries = guest_events(&events)
        .into_iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("log entry"))
        })
        .count();
    assert_eq!(entries, 200);
}

/// `DropWhenFull` drops what does not fit and reports it at `DEBUG`.
#[test]
fn drop_when_full_drops_and_reports_at_debug() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::DEBUG)
                .guest_tracing_delivery(GuestTracingDelivery::DropWhenFull)
                .guest_tracing_buffer_size(512)
                .build()
                .unwrap();
            sbox.call::<()>("LogMessageN", 200_i32).unwrap();
        },
    );
    let guest = guest_events(&events);
    let entries = guest
        .iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("log entry"))
        })
        .count();
    assert!(entries > 0 && entries < 200, "{entries}");
    let reports: Vec<_> = guest
        .iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("dropped guest tracing output"))
        })
        .collect();
    assert_eq!(reports.len(), 1, "{reports:#?}");
    assert_eq!(reports[0].level, Level::DEBUG);
    let expected = format!(
        "dropped guest tracing output: {} records in the guest, 0 in the host",
        200 - entries
    );
    assert_eq!(reports[0].field("message"), Some(expected.as_str()));
}

/// Delivery can change between calls.
#[test]
fn delivery_can_change_between_calls() {
    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::INFO)
        .build()
        .unwrap();
    for delivery in [
        GuestTracingDelivery::FlushEachEvent,
        GuestTracingDelivery::FlushWhenFull,
    ] {
        sbox.set_guest_tracing_delivery(delivery).unwrap();
        let events = capture(
            |_| true,
            || {
                sbox.call::<()>("LogMessage", ("x".to_string(), INFO))
                    .unwrap()
            },
        );
        assert_eq!(guest_events(&events).len(), 1, "{delivery:?}");
    }
}

/// Buffered output sent with the result does not take the space the result
/// needs, even on the smallest queue.
#[test]
fn output_and_result_share_a_small_queue() {
    for delivery in [
        GuestTracingDelivery::FlushWhenFull,
        GuestTracingDelivery::FlushEachEvent,
    ] {
        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_to_host_queue_size(2)
            .guest_to_host_pool_pages(2)
            .guest_tracing_delivery(delivery)
            .guest_tracing_level(LevelFilter::INFO)
            .build()
            .unwrap();

        let bytes = vec![7u8; 3000];
        let events = capture(
            |_| true,
            || {
                let echoed = sbox
                    .call::<Vec<u8>>("LogThenEchoBytes", bytes.clone())
                    .unwrap();
                assert_eq!(echoed, bytes);
            },
        );
        let logged = guest_events(&events)
            .iter()
            .filter(|e| {
                e.field("message")
                    .is_some_and(|m| m.starts_with("log before result"))
            })
            .count();
        assert_eq!(logged, 1, "{delivery:?}");
    }
}

/// Output sent before a host call leaves the whole queue for its reply.
#[test]
fn output_before_a_host_call_leaves_room_for_its_reply() {
    // The reply needs three of the four buffers.
    let expected = vec![1u8; 9 * 1024];
    let reply = expected.clone();
    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_to_host_buffer_size(4096)
        .guest_to_host_queue_size(4)
        .guest_to_host_pool_pages(4)
        .guest_tracing_level(LevelFilter::INFO)
        .host_function("HostEchoVecBytes", move |_: Vec<u8>| reply.clone())
        .build()
        .unwrap();
    let events = capture(
        |_| true,
        || {
            let result: Vec<u8> = sbox
                .call("LogThenRoundTripHostVecBytes", Vec::<u8>::new())
                .unwrap();
            assert_eq!(result, expected);
        },
    );
    let logged = guest_events(&events)
        .iter()
        .filter(|e| e.field("message") == Some("log before host call"))
        .count();
    assert_eq!(logged, 1, "{events:#?}");
}

/// Output the guest published before the host cancels its call still reaches
/// the subscriber.
#[test]
fn published_output_survives_cancellation() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    // A kill can land before the guest publishes, so later tries wait longer.
    for delay in [50, 200, 1000].map(Duration::from_millis) {
        let done = Arc::new(AtomicBool::new(false));
        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_tracing_level(LevelFilter::INFO)
            .build()
            .unwrap();
        let interrupt = sbox.interrupt_handle();
        let finished = done.clone();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(delay);
            // Kill until the call ends, so the test cannot hang.
            for _ in 0..500 {
                if finished.load(Ordering::Acquire) {
                    return;
                }
                interrupt.kill();
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the call was not cancelled");
        });
        let events = capture(
            |_| true,
            || {
                let result = sbox.call::<()>("LogDeferredThenSpin", ());
                done.store(true, Ordering::Release);
                assert!(result.is_err());
            },
        );
        killer.join().unwrap();
        let published = guest_events(&events)
            .iter()
            .filter(|e| e.field("message") == Some("published before spin"))
            .count();
        if published == 0 && delay < Duration::from_millis(1000) {
            continue;
        }
        assert_eq!(published, 1, "{events:#?}");
        // The open span ends with the call and is marked incomplete.
        let closes = span_closes(&events);
        assert_eq!(closes.len(), 1, "{events:#?}");
        assert_eq!(closes[0].field("name"), Some("spinning"));
        assert_eq!(closes[0].field("incomplete"), Some("true"));
        return;
    }
}

/// Buffered output reaches the subscriber when the guest panics, aborts, or
/// raises an unhandled exception.
#[test]
fn buffered_output_survives_guest_failures() {
    for kind in 0..3 {
        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_tracing_level(LevelFilter::INFO)
            .build()
            .unwrap();
        let events = capture(
            |_| true,
            || {
                let result = sbox.call::<()>("LogThenFail", kind);
                assert!(
                    matches!(
                        result,
                        Err(hyperlight_host::HyperlightError::GuestAborted(..))
                    ),
                    "{kind}: {result:?}"
                );
            },
        );
        let logged = guest_events(&events)
            .iter()
            .filter(|e| e.field("message") == Some("logged before failure"))
            .count();
        assert_eq!(logged, 1, "{kind}: {events:#?}");
        let closes = span_closes(&events);
        assert_eq!(closes.len(), 1, "{kind}: {events:#?}");
        assert_eq!(closes[0].field("name"), Some("failing"));
        assert_eq!(closes[0].field("incomplete"), Some("true"));
    }
}

#[test]
fn field_only_event_keeps_its_field() {
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                .guest_tracing_level(LevelFilter::INFO)
                .build()
                .unwrap();
            sbox.call::<()>("LogFieldOnly", ()).unwrap();
        },
    );
    let guest = guest_events(&events);
    let with_fields: Vec<_> = guest.iter().filter_map(|e| e.field("fields")).collect();
    assert_eq!(with_fields, [r#"{"answer":"42"}"#], "{events:#?}");
}

#[test]
fn filter_change_applies_from_next_call() {
    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::INFO)
        .build()
        .unwrap();
    for allow in [true, false, true] {
        let events = capture(
            move |m| allow || m.target() != "hyperlight_guest",
            || {
                sbox.call::<()>("LogMessage", ("x".to_string(), INFO))
                    .unwrap()
            },
        );
        assert_eq!(guest_events(&events).len(), usize::from(allow));
    }
}

#[test]
fn sandboxes_from_one_snapshot_get_distinct_call_ids() {
    let snapshot = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .build()
        .unwrap()
        .snapshot()
        .unwrap();
    let events = capture(
        |_| true,
        || {
            for _ in 0..2 {
                let mut sbox = SandboxBuilder::from_snapshot(snapshot.clone())
                    .guest_tracing_level(LevelFilter::WARN)
                    .build()
                    .unwrap();
                sbox.call::<()>("LogMessage", ("x".to_string(), 1)).unwrap();
            }
        },
    );
    let ids: Vec<_> = guest_events(&events)
        .iter()
        .filter_map(|e| e.field("call_id"))
        .collect();
    assert_eq!(ids.len(), 2, "{events:#?}");
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn spans_work_after_a_snapshot_file_round_trip() {
    use std::sync::Arc;

    use hyperlight_host::sandbox::snapshot::{OciTag, Snapshot};

    let snapshot = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::TRACE)
        .build()
        .unwrap()
        .snapshot()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let tag = OciTag::new("latest").unwrap();
    snapshot.save(dir.path(), &tag).unwrap();
    let loaded = Arc::new(Snapshot::checked_load(dir.path(), tag).unwrap());
    let events = capture(
        |_| true,
        || {
            let mut sbox = SandboxBuilder::from_snapshot(loaded)
                .guest_tracing_level(LevelFilter::TRACE)
                .build()
                .unwrap();
            sbox.call::<u32>("FuzzGuestTrace", (2u32, "loaded".to_string()))
                .unwrap();
        },
    );
    let closes = span_closes(&events)
        .into_iter()
        .filter(|e| e.field("name") == Some("fuzz_traced_function"))
        .count();
    assert_eq!(closes, 3, "{events:#?}");
}

/// One reply that fills every upper guest-to-host slot leaves only 256-byte
/// slots. A larger batch spreads over them, so no output is dropped.
#[test]
fn held_reply_does_not_drop_buffered_output() {
    use hyperlight_common::func::Bytes;

    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::INFO)
        .host_function("HostEchoByteChunks", |_: Vec<Bytes>| {
            vec![Bytes::from(vec![7u8; 44_000])]
        })
        .build()
        .unwrap();
    let held: i32 = sbox
        .call("RetainHostByteChunks", Vec::<Bytes>::new())
        .unwrap();
    assert_eq!(held, 44_000);
    let events = capture(|_| true, || sbox.call::<()>("LogMessageN", 20_i32).unwrap());
    let logged = guest_events(&events)
        .iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("log entry"))
        })
        .count();
    assert_eq!(logged, 20, "{events:#?}");
}

/// With the upper slot held and too few descriptors for a full batch spread
/// over 256-byte slots, the guest drops a batch that does not fit, reports the
/// loss, and the call succeeds.
#[test]
fn held_reply_with_few_descriptors_drops_and_reports() {
    use hyperlight_common::func::Bytes;

    let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
        .guest_tracing_level(LevelFilter::INFO)
        .guest_to_host_pool_pages(2)
        .guest_to_host_buffer_size(4096)
        .guest_to_host_queue_size(8)
        .host_function("HostEchoByteChunks", |_: Vec<Bytes>| {
            vec![Bytes::from(vec![7u8; 4000])]
        })
        .build()
        .unwrap();
    sbox.call::<i32>("RetainHostByteChunks", Vec::<Bytes>::new())
        .unwrap();
    let events = capture(
        |_| true,
        || sbox.call::<()>("LogMessageN", 200_i32).unwrap(),
    );
    let reports = guest_events(&events)
        .iter()
        .filter(|e| {
            e.field("message")
                .is_some_and(|m| m.starts_with("dropped guest tracing output"))
        })
        .count();
    assert_eq!(reports, 1, "{events:#?}");
}

#[cfg(feature = "streams")]
mod streams {
    use hyperlight_common::func::Bytes;
    use hyperlight_host::stream::StreamReader;
    use hyperlight_host::{HyperlightError, Sandbox};

    use super::*;

    fn read_all(sbox: &mut Sandbox, mut reader: StreamReader<u8>) -> Vec<u8> {
        sbox.block_on(async {
            let mut data = Vec::new();
            while let Some(chunk) = reader
                .read_chunk()
                .await
                .map_err(|e| HyperlightError::Error(e.to_string()))?
            {
                data.extend_from_slice(&chunk);
            }
            Ok::<_, HyperlightError>(data)
        })
        .unwrap()
    }

    /// Each progress turn is its own output call, so a producer's span ends
    /// with the turn that opened it. Streams and output share small queues
    /// and held replies without losing either.
    #[test]
    fn stream_producer_output_across_turns() {
        let data: Vec<u8> = (0..24 * 1024).map(|i| (i % 251) as u8).collect();
        for delivery in [
            GuestTracingDelivery::FlushWhenFull,
            GuestTracingDelivery::FlushEachEvent,
        ] {
            for small in [false, true] {
                let mut builder = SandboxBuilder::from_file(simple_guest_as_pathbuf())
                    .guest_tracing_level(LevelFilter::INFO)
                    .guest_tracing_delivery(delivery)
                    .host_function("HostEchoByteChunks", |_: Vec<Bytes>| {
                        vec![Bytes::from_static(b"retained")]
                    });
                if small {
                    // 16 lower slots of 256 bytes and one 4 KiB upper slot,
                    // which the held reply takes.
                    builder = builder
                        .guest_to_host_pool_pages(2)
                        .guest_to_host_buffer_size(4096);
                }
                let mut sbox = builder.build().unwrap();
                if small {
                    sbox.call::<i32>("RetainHostByteChunks", Vec::<Bytes>::new())
                        .unwrap();
                }
                let events = capture(
                    |_| true,
                    || {
                        let reader: StreamReader<u8> =
                            sbox.call("LoggedStream", data.clone()).unwrap();
                        assert_eq!(read_all(&mut sbox, reader), data);
                    },
                );
                let case = format!("{delivery:?}, small: {small}");
                let chunks: Vec<_> = guest_events(&events)
                    .into_iter()
                    .filter(|e| e.field("message") == Some("chunk"))
                    .collect();
                assert_eq!(chunks.len(), 24, "{case}: {events:#?}");
                let first_call = chunks[0].field("call_id");
                assert!(
                    chunks.iter().any(|e| e.field("call_id") != first_call),
                    "{case}: the producer should run in later turns"
                );
                for chunk in &chunks {
                    let in_first_turn = chunk.field("call_id") == first_call;
                    assert_eq!(
                        chunk.field("guest_span_id").is_some(),
                        in_first_turn,
                        "{case}: {chunk:?}"
                    );
                }
                let closes = span_closes(&events);
                assert_eq!(closes.len(), 1, "{case}: {events:#?}");
                assert_eq!(closes[0].field("name"), Some("producer"));
                assert_eq!(closes[0].field("incomplete"), Some("true"));
            }
        }
    }

    /// Output, a result, and a changed STATUS fill a four-entry queue. The
    /// guest makes the host read the output, so the result and STATUS fit.
    #[test]
    fn output_makes_room_for_result_and_status() {
        const RESULT_LEN: usize = 2 * 4096 + 2048;

        let mut sbox = SandboxBuilder::from_file(simple_guest_as_pathbuf())
            .guest_tracing_level(LevelFilter::INFO)
            .guest_to_host_queue_size(4)
            .guest_to_host_buffer_size(4096)
            .build()
            .unwrap();
        sbox.call::<()>("AllocAndWritePattern", RESULT_LEN as u64)
            .unwrap();
        let reader: StreamReader<u8> = sbox.call("StreamThenWait", Vec::<u8>::new()).unwrap();
        drop(reader);
        let events = capture(
            |_| true,
            || {
                // The call drops the producer, which changes STATUS.
                let pattern: Vec<u8> = sbox.call("LogThenReadPattern", ()).unwrap();
                assert_eq!(pattern.len(), RESULT_LEN);
            },
        );
        let logged = guest_events(&events)
            .iter()
            .filter(|e| e.field("message") == Some("before pattern"))
            .count();
        assert_eq!(logged, 1, "{events:#?}");
        // A snapshot fails while the host still sees a live task.
        sbox.snapshot().unwrap();
    }
}
