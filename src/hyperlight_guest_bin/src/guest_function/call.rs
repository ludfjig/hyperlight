// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

use alloc::format;
use alloc::vec::Vec;

use hyperlight_common::flatbuffer_wrappers::function_call::{FunctionCall, FunctionCallType};
use hyperlight_common::flatbuffer_wrappers::function_types::{
    FunctionCallResult, ParameterType, ReturnValue,
};
use hyperlight_common::flatbuffer_wrappers::guest_error::{ErrorCode, GuestError};
use hyperlight_guest::error::{HyperlightGuestError, Result};
use hyperlight_guest::transport::DispatchAction;
use hyperlight_guest::{bail, transport};
use tracing::instrument;

use crate::REGISTERED_GUEST_FUNCTIONS;

core::arch::global_asm!(
    ".weak guest_dispatch_function",
    ".set guest_dispatch_function, {}",
    sym guest_dispatch_function_default,
);

#[tracing::instrument(skip_all, parent = tracing::Span::current(), level= "Trace")]
fn guest_dispatch_function_default(function_call: FunctionCall) -> Result<ReturnValue> {
    let name = &function_call.function_name;
    bail!(ErrorCode::GuestFunctionNotFound => "No handler found for function call: {name:#?}");
}

#[instrument(skip_all, level = "Trace")]
pub(crate) fn call_guest_function(function_call: FunctionCall) -> Result<ReturnValue> {
    // Validate this is a Guest Function Call
    if function_call.function_call_type() != FunctionCallType::Guest {
        return Err(HyperlightGuestError::new(
            ErrorCode::GuestError,
            format!(
                "Invalid function call type: {:#?}, should be Guest.",
                function_call.function_call_type()
            ),
        ));
    }

    // Find the function definition for the function call.
    // Use &raw const to get an immutable reference to the static HashMap
    // this is to avoid the clippy warning "shared reference to mutable static"
    #[allow(clippy::deref_addrof)]
    if let Some(registered_function_definition) =
        unsafe { (*(&raw const REGISTERED_GUEST_FUNCTIONS)).get(&function_call.function_name) }
    {
        let function_call_parameter_types: Vec<ParameterType> = function_call
            .parameters
            .iter()
            .flatten()
            .map(|p| p.into())
            .collect();

        // Verify that the function call has the correct parameter types and length.
        registered_function_definition.verify_parameters(&function_call_parameter_types)?;

        (registered_function_definition.function_pointer)(function_call)
    } else {
        // The given function is not registered. The guest should implement a function called
        // guest_dispatch_function to handle this.
        unsafe extern "Rust" {
            fn guest_dispatch_function(function_call: FunctionCall) -> Result<ReturnValue>;
        }

        unsafe { guest_dispatch_function(function_call) }
    }
}

pub(crate) fn internal_dispatch_function() {
    transport::maybe_refresh();
    crate::refresh_guest_tracing_config();
    hyperlight_guest_tracing::call_start();

    let dispatch = transport::with_ctx(|ctx| ctx.recv_h2g_dispatch())
        .expect("H2G dispatch deserialization failed");

    #[cfg(feature = "libc")]
    crate::refresh_libc_rng();

    let response = match dispatch {
        DispatchAction::Call(cid, fc) => {
            let res = call_guest_function(fc).map_err(|err| GuestError::new(err.kind, err.message));
            Some((cid, FunctionCallResult::new(res)))
        }
        DispatchAction::Progress => None,
    };

    // A returned stream's first window can share the response's halt.
    hyperlight_guest::task::run_ready();

    // The host reads the batch with the result, after the guest halts.
    hyperlight_guest_tracing::flush_deferred();

    match response {
        Some((cid, result)) => transport::with_ctx(|ctx| {
            ctx.send_h2g_result(cid, result)
                .expect("Failed to send function call result");
        }),
        None => transport::with_ctx(|ctx| {
            ctx.finish_progress_turn()
                .expect("Failed to finish the progress turn");
        }),
    }
}
