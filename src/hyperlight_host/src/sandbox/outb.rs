// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

use std::sync::{Arc, Mutex};

use hyperlight_common::flatbuffer_wrappers::function_call::FunctionCallType;
use hyperlight_common::flatbuffer_wrappers::function_types::FunctionCallResult;
use hyperlight_common::flatbuffer_wrappers::guest_error::{ErrorCode, GuestError};
use hyperlight_common::outb::{Exception, OutBAction};
use hyperlight_common::transport::{MsgKind, PendingMessage};
use tracing::{Span, instrument};

use super::host_funcs::FunctionRegistry;
#[cfg(feature = "mem_profile")]
use crate::hypervisor::regs::CommonRegisters;
use crate::mem::mgr::SandboxMemoryManager;
use crate::mem::shared_mem::HostSharedMemory;
use crate::mem::virtq;
#[cfg(feature = "mem_profile")]
use crate::sandbox::trace::MemTraceInfo;

/// Errors that can occur when handling an outb operation from the guest.
#[derive(Debug, thiserror::Error)]
pub enum HandleOutbError {
    #[error("Guest aborted: error code {code}, message: {message}")]
    GuestAborted {
        /// The error code from the guest
        code: u8,
        /// The error message from the guest
        message: String,
    },
    #[error("Invalid outb port: {0}")]
    InvalidPort(String),
    #[error("Failed to read host function call: {0}")]
    ReadHostFunctionCall(String),
    #[error("Failed to acquire lock at {0}:{1} - {2}")]
    LockFailed(&'static str, u32, String),
    #[error("Failed to write host function response: {0}")]
    WriteHostFunctionResponse(String),
    #[error("Invalid character for debug print: {0}")]
    InvalidDebugPrintChar(u32),
    #[cfg(feature = "mem_profile")]
    #[error("Memory profiling error: {0}")]
    MemProfile(String),
}

const ABORT_TERMINATOR: u8 = 0xFF;
const MAX_ABORT_BUFFER_LEN: usize = 1024;

fn outb_abort(
    mem_mgr: &mut SandboxMemoryManager<HostSharedMemory>,
    data: u32,
) -> Result<(), HandleOutbError> {
    let buffer = mem_mgr.get_abort_buffer_mut();

    let bytes = data.to_le_bytes(); // [len, b1, b2, b3]
    let len = bytes[0].min(3);

    for &b in &bytes[1..=len as usize] {
        if b == ABORT_TERMINATOR {
            let guest_error_code = *buffer.first().unwrap_or(&0);

            let result = {
                let message = if let Some(&maybe_exception_code) = buffer.get(1) {
                    match Exception::try_from(maybe_exception_code) {
                        Ok(exception) => {
                            let extra_msg = String::from_utf8_lossy(&buffer[2..]);
                            format!("Exception: {:?} | {}", exception, extra_msg)
                        }
                        Err(_) => String::from_utf8_lossy(&buffer[1..]).into(),
                    }
                } else {
                    String::new()
                };

                Err(HandleOutbError::GuestAborted {
                    code: guest_error_code,
                    message,
                })
            };

            buffer.clear();
            return result;
        }

        if buffer.len() >= MAX_ABORT_BUFFER_LEN {
            buffer.clear();
            return Err(HandleOutbError::GuestAborted {
                code: 0,
                message: "Guest abort buffer overflowed".into(),
            });
        }

        buffer.push(b);
    }
    Ok(())
}

/// Handles OutB operations from the guest.
#[instrument(err(Debug), skip_all, parent = Span::current(), level= "Trace")]
pub(crate) fn handle_outb(
    mem_mgr: &mut SandboxMemoryManager<HostSharedMemory>,
    host_funcs: &Arc<Mutex<FunctionRegistry>>,
    port: u16,
    data: u32,
    #[cfg(feature = "mem_profile")] regs: &CommonRegisters,
    #[cfg(feature = "mem_profile")] trace_info: &mut MemTraceInfo,
) -> Result<(), HandleOutbError> {
    match port
        .try_into()
        .map_err(|e: anyhow::Error| HandleOutbError::InvalidPort(e.to_string()))?
    {
        OutBAction::VirtqNotify => outb_virtq_call(mem_mgr, host_funcs),
        OutBAction::Abort => outb_abort(mem_mgr, data),
        OutBAction::DebugPrint => {
            let ch: char = match char::from_u32(data) {
                Some(c) => c,
                None => {
                    return Err(HandleOutbError::InvalidDebugPrintChar(data));
                }
            };

            eprint!("{}", ch);
            Ok(())
        }
        #[cfg(feature = "mem_profile")]
        OutBAction::TraceMemoryAlloc => trace_info.handle_trace_mem_alloc(regs, mem_mgr),
        #[cfg(feature = "mem_profile")]
        OutBAction::TraceMemoryFree => trace_info.handle_trace_mem_free(regs, mem_mgr),
    }
}

/// Drain G2H messages published before this notification.
fn outb_virtq_call(
    mem_mgr: &mut SandboxMemoryManager<HostSharedMemory>,
    host_funcs: &Arc<Mutex<FunctionRegistry>>,
) -> Result<(), HandleOutbError> {
    let max_recv_len = mem_mgr.layout.get_g2h_queue_dims().pool_len();

    let Some(consumer) = mem_mgr.g2h_consumer.as_mut() else {
        return Err(HandleOutbError::ReadHostFunctionCall(
            "G2H consumer is not attached".into(),
        ));
    };

    // Drain entries, processing guest tracing output and stream messages, until we find one call.
    let (mut message, reply) = loop {
        let maybe_next = consumer.poll(max_recv_len).map_err(|error| {
            HandleOutbError::ReadHostFunctionCall(format!("G2H poll failed: {error}"))
        })?;

        let Some((request, reply)) = maybe_next else {
            // No entry can be a backpressure or prefill notification.
            return Ok(());
        };

        let message = virtq::RecvMessage::new(request)
            .map_err(|error| HandleOutbError::ReadHostFunctionCall(error.to_string()))?;

        if message.kind() == MsgKind::Request {
            break (message, reply);
        }

        virtq::recv_one_way(
            consumer,
            &mut mem_mgr.mux,
            mem_mgr.guest_trace.as_mut(),
            message,
            reply,
        )
        .map_err(|error| HandleOutbError::ReadHostFunctionCall(format!("{error:#}")))?;
    };

    let cid = message.cid();
    if cid == 0 {
        return Err(HandleOutbError::ReadHostFunctionCall(
            "G2H request has correlation ID zero".into(),
        ));
    }

    let mut resp = reply.into_writable().map_err(|_| {
        HandleOutbError::WriteHostFunctionResponse(
            "G2H request has no writable response buffers".into(),
        )
    })?;

    let call = message
        .decode_call(&mut mem_mgr.mux)
        .map_err(|error| HandleOutbError::ReadHostFunctionCall(error.to_string()))?;

    if call.function_call_type() != FunctionCallType::Host {
        return Err(HandleOutbError::ReadHostFunctionCall(
            "G2H request does not target a host function".into(),
        ));
    }

    let name = call.function_name;
    let args = call.parameters.unwrap_or_default();

    let result = host_funcs
        .try_lock()
        .map_err(|err| HandleOutbError::LockFailed(file!(), line!(), err.to_string()))?
        .call_host_function(&name, args)
        .map_err(|err| GuestError::new(ErrorCode::HostFunctionError, err.to_string()));

    let result = FunctionCallResult::new(result);
    let resp_capacity = resp.capacity();

    // A reader that cannot transfer fails the call like a host function error. Dropping the
    // result closes the reader. Only a failed Mux fails the error result too.
    let mut pending = match PendingMessage::new_result(result, cid, &mut mem_mgr.mux) {
        Ok(pending) => pending,
        Err(err) => {
            let inner = GuestError::new(ErrorCode::HostFunctionError, err.to_string());
            let error = FunctionCallResult::new(Err(inner));

            PendingMessage::new_result(error, cid, &mut mem_mgr.mux)
                .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?
        }
    };

    // Capacity is checked before writing, so an oversized result leaves the
    // chain untouched and can be replaced with a bounded transport error.
    let published = {
        let encoded = pending
            .encode(&mut mem_mgr.encode_buffer)
            .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?;

        virtq::try_write_response(&mut resp, &encoded)
            .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?
    };

    if !published {
        drop(pending);

        let fallback = FunctionCallResult::new(Err(GuestError::new(
            ErrorCode::HostFunctionError,
            "Host response exceeds virtqueue capacity".into(),
        )));

        pending = PendingMessage::new_result(fallback, cid, &mut mem_mgr.mux)
            .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?;

        let encoded = pending
            .encode(&mut mem_mgr.encode_buffer)
            .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?;

        // The guest must receive a response for this correlation id. Failure
        // to fit even this small error makes the transport unusable.
        if !virtq::try_write_response(&mut resp, &encoded)
            .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?
        {
            return Err(HandleOutbError::WriteHostFunctionResponse(format!(
                "Writable response capacity {resp_capacity} cannot hold a transport error"
            )));
        }
    }

    pending
        .settle(consumer.complete(message.into_chain(), resp))
        .map_err(|err| HandleOutbError::WriteHostFunctionResponse(err.to_string()))?;

    Ok(())
}
