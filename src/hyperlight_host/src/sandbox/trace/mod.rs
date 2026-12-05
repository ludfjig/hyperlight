// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

mod guest;
#[cfg(feature = "mem_profile")]
mod mem_profile;

#[cfg(feature = "fuzzing")]
pub(crate) use guest::handle_batches;
pub(crate) use guest::{CallTrace, end, start};
pub use guest::{GUEST_CALL_END_TARGET, GUEST_EVENT_TARGET, GUEST_SPAN_TARGET};
#[cfg(feature = "mem_profile")]
pub(crate) use mem_profile::MemTraceInfo;
