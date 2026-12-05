// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

#![no_main]

use std::sync::{Mutex, OnceLock};

use hyperlight_host::func::{ParameterValue, ReturnType, ReturnValue};
use hyperlight_host::{Sandbox, SandboxBuilder};
use hyperlight_testing::simple_guest_for_fuzzing_as_pathbuf;
use libfuzzer_sys::arbitrary::Arbitrary;
use libfuzzer_sys::{Corpus, fuzz_target};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

static SANDBOX: OnceLock<Mutex<Sandbox>> = OnceLock::new();

/// Enables all output, so the host decodes every guest span and event.
struct EnableAll;

impl Subscriber for EnableAll {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[derive(Debug)]
struct FuzzInput {
    max_depth: u8,
    message: String,
}

impl<'a> Arbitrary<'a> for FuzzInput {
    fn arbitrary(
        u: &mut libfuzzer_sys::arbitrary::Unstructured<'_>,
    ) -> libfuzzer_sys::arbitrary::Result<Self> {
        let max_depth = u.arbitrary::<u8>()?;
        // Limit message length to 1024 characters
        let message_length = u.arbitrary_len::<u16>()? as usize % 1024;

        let message = u
            .arbitrary::<String>()?
            .chars()
            .take(message_length)
            .collect();
        Ok(FuzzInput { max_depth, message })
    }
}

// This fuzz target exercises the guest function `FuzzGuestTrace` in the simple Rust guest.
// The function takes two parameters: a `u32` max depth and a `String` message.
// The function recursively traces calls up to the specified depth, logging the message at each level.
// The fuzzer provides various depths and messages to test the tracing functionality.
//
// The fuzzer uses a `u8` for max depth (0-255) and a `String` for the message.
// This is to avoid `SandboxOverflow` errors from excessively deep recursion.
//
// The goal is to ensure that the tracing and logging mechanisms in the sandbox
// can handle a variety of inputs without crashing or misbehaving.
// The sandbox shall correctly handle any number of spans and logs without crashing.
// Any unexpected errors from the guest should be reported.
fuzz_target!(
    init: {
        tracing::subscriber::set_global_default(EnableAll).unwrap();
        let sandbox = SandboxBuilder::from_file(simple_guest_for_fuzzing_as_pathbuf())
            .guest_tracing_level(tracing::level_filters::LevelFilter::TRACE)
            .build()
            .unwrap();

        SANDBOX.set(Mutex::new(sandbox)).unwrap();
    },

    |data: FuzzInput| -> Corpus {
        let (max_depth, msg_len) = (data.max_depth as u32, data.message.len());
        let msg = data.message;

        let mut sandbox = SANDBOX.get().unwrap().lock().unwrap();

        let func_params = vec![ParameterValue::UInt(max_depth), ParameterValue::String(msg)];
        let result = sandbox.call_type_erased_guest_function_by_name("FuzzGuestTrace", ReturnType::UInt, func_params);

        match result {
            Ok(ret_val) => {
                if let ReturnValue::UInt(depth_reached) = ret_val {
                    assert!(depth_reached == max_depth);
                    Corpus::Keep
                } else {
                panic!(
                    "While fuzzing FuzzGuestTrace with max_depth: {}, msg length: {}, the guest function return unexpected type: {:?}",
                    max_depth,
                    msg_len,
                    ret_val
                );
                }
            }
            Err(e) => {
                panic!(
                    "While fuzzing FuzzGuestTrace with max_depth: {}, msg length: {}, the guest function aborted with error: {:?}",
                    max_depth,
                    msg_len,
                    e);
            }
        }
    }
);
