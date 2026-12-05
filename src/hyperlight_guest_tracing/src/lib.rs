// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

//! Records guest events and spans and sends them to the host.
//!
//! [`init`] installs a `tracing` subscriber and a `log` logger. Both write
//! records into one buffer. The buffer is sent to the host at [`flush`] and
//! [`flush_deferred`], and when it fills or after each event, as
//! [`GuestTracingDelivery`] selects.

#![no_std]

extern crate alloc;

mod log_bridge;
mod state;
mod subscriber;
mod timestamp;
mod visitor;

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use hyperlight_common::log_level::GuestLogFilter;
use hyperlight_common::trace::{
    DEFAULT_BUFFER_SIZE, GuestTracingConfig, GuestTracingDelivery, MAX_BUFFER_SIZE, MIN_BUFFER_SIZE,
};
pub use timestamp::now;

/// Sends one batch to the host. With `deferred`, the guest does not exit and
/// the host reads the batch at the next VM exit. Returns `false` if the batch
/// was not sent.
pub type SendBatch = fn(&[u8], bool) -> bool;

/// Returns `true` when an abort path can flush without blocking.
pub type AbortGuard = fn() -> bool;

static SEND: spin::Once<SendBatch> = spin::Once::new();
static ABORT_GUARD: spin::Once<AbortGuard> = spin::Once::new();
static EVENT_LEVEL: AtomicU8 = AtomicU8::new(0);
static SPAN_LEVEL: AtomicU8 = AtomicU8::new(0);
static DELIVERY: AtomicU8 = AtomicU8::new(GuestTracingDelivery::FlushWhenFull as u8);
static BUFFER_SIZE: AtomicU32 = AtomicU32::new(DEFAULT_BUFFER_SIZE);
/// Records dropped while the recorder state was locked.
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// Installs the guest subscriber and logger.
pub fn init(config: GuestTracingConfig, send: SendBatch) {
    SEND.call_once(|| send);
    subscriber::install();
    log_bridge::install();
    set_config(config);
}

/// Applies a new configuration from the host.
pub fn set_config(config: GuestTracingConfig) {
    let event = u64::from(config.event_level) as u8;
    let span = u64::from(config.span_level) as u8;
    DELIVERY.store(config.delivery as u8, Ordering::Relaxed);
    let size = if config.buffer_size == 0 {
        DEFAULT_BUFFER_SIZE
    } else {
        config.buffer_size.clamp(MIN_BUFFER_SIZE, MAX_BUFFER_SIZE)
    };
    BUFFER_SIZE.store(size, Ordering::Relaxed);
    let event_changed = EVENT_LEVEL.swap(event, Ordering::Relaxed) != event;
    let span_changed = SPAN_LEVEL.swap(span, Ordering::Relaxed) != span;
    if event_changed {
        log::set_max_level(config.event_level.into());
    }
    if event_changed || span_changed {
        tracing_core::callsite::rebuild_interest_cache();
    }
    if !tracing_enabled() {
        state::release_memory();
    }
}

/// Marks the start of a guest call or initialization.
pub fn call_start() {
    if tracing_enabled() {
        state::call_start(now());
    }
}

/// Sends buffered records to the host with a VM exit.
pub fn flush() {
    if tracing_enabled() {
        state::flush(false);
    }
}

/// Publishes buffered records without a VM exit. The host reads them at the
/// next exit, such as a host function call or the end of the call. If the
/// queue is full, the guest exits so the host can drain it.
pub fn flush_deferred() {
    if tracing_enabled() {
        state::flush(true);
    }
}

/// Sets the check [`flush_on_abort`] makes before it flushes.
///
/// A flush can allocate, so the runtime passes a check that its heap lock is
/// free.
pub fn set_abort_guard(guard: AbortGuard) {
    ABORT_GUARD.call_once(|| guard);
}

/// Sends buffered records before an abort, unless the abort guard reports
/// that a flush could block.
pub fn flush_on_abort() {
    if ABORT_GUARD.get().is_none_or(|guard| guard()) {
        flush();
    }
}

fn tracing_enabled() -> bool {
    EVENT_LEVEL.load(Ordering::Relaxed) != 0 || SPAN_LEVEL.load(Ordering::Relaxed) != 0
}

fn delivery_is(delivery: GuestTracingDelivery) -> bool {
    DELIVERY.load(Ordering::Relaxed) == delivery as u8
}

fn buffer_size() -> usize {
    BUFFER_SIZE.load(Ordering::Relaxed) as usize
}

fn count_dropped() {
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

/// Whether a record at `level` passes a filter stored as a [`GuestLogFilter`] number.
fn level_enabled(filter: &AtomicU8, level: &tracing_core::Level) -> bool {
    let rank = match *level {
        tracing_core::Level::ERROR => 1,
        tracing_core::Level::WARN => 2,
        tracing_core::Level::INFO => 3,
        tracing_core::Level::DEBUG => 4,
        tracing_core::Level::TRACE => 5,
    };
    rank <= filter.load(Ordering::Relaxed)
}

fn level_filter(filter: &AtomicU8) -> tracing_core::LevelFilter {
    GuestLogFilter::try_from(u64::from(filter.load(Ordering::Relaxed)))
        .map(Into::into)
        .unwrap_or(tracing_core::LevelFilter::OFF)
}
