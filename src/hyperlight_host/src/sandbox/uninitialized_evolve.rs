// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.
use rand::RngExt;
use tracing::{Span, instrument};

use super::snapshot::NextAction;
#[allow(deprecated)]
use super::{SandboxConfiguration, trace};
use crate::hypervisor::hyperlight_vm::{HyperlightVm, HyperlightVmError};
use crate::hypervisor::virtual_machine::get_available_hypervisor;
use crate::mem::exe::LoadInfo;
use crate::mem::mgr::SandboxMemoryManager;
use crate::mem::shared_mem::GuestSharedMemory;
#[cfg(gdb)]
use crate::sandbox::config::DebugInfo;
#[cfg(feature = "mem_profile")]
use crate::sandbox::trace::MemTraceInfo;
#[cfg(target_os = "linux")]
use crate::signal_handlers::setup_signal_handlers;
#[allow(deprecated)]
use crate::{Result, Sandbox, UninitializedSandbox};

#[allow(deprecated)]
#[instrument(err(Debug), skip_all, parent = Span::current(), level = "Trace")]
pub(super) fn initialize_sandbox(u_sbox: UninitializedSandbox) -> Result<Sandbox> {
    let (mut hshm, gshm) = u_sbox.mgr.build()?;

    // Get the host page size. Narrowed to u32 because the guest ABI
    // stores it as u32, but widened back to usize
    // for host-side alignment calculations in set_up_hypervisor_partition.
    let page_size = u32::try_from(page_size::get())?;

    let mut vm = set_up_hypervisor_partition(
        gshm,
        &u_sbox.config,
        u_sbox.stack_top_gva,
        page_size as usize,
        u_sbox.load_info,
    )?;

    let seed = {
        let mut rng = rand::rng();
        rng.random::<u64>()
    };

    #[cfg(target_os = "linux")]
    setup_signal_handlers(&u_sbox.config)?;

    // Apply any file mappings that were prepared before evolve.
    // This must happen before vm.initialise() so the mapped data is
    // visible to the guest's init code.
    //
    // Each PreparedFileMapping is marked consumed immediately after
    // its map_region succeeds — on Windows, WhpVm::map_memory copies
    // the handle into its own cleanup list, so we must not let
    // PreparedFileMapping::drop also release it (double-close).
    // Unconsumed mappings (those after a failed map_region) are
    // cleaned up by Drop when `pending` goes out of scope.
    let pending = u_sbox.pending_file_mappings;
    for mut prepared in pending {
        let region = prepared.to_memory_region()?;
        unsafe { vm.map_region(&region) }.map_err(|e| {
            crate::HyperlightError::HyperlightVmError(HyperlightVmError::MapRegion(e))
        })?;

        // Mark consumed immediately after map_region succeeds.
        // On Windows, WhpVm::map_memory copies the file mapping handle
        // into its own `file_mappings` vec for cleanup on drop. If we
        // deferred mark_consumed(), both PreparedFileMapping::drop and
        // WhpVm::drop would release the same handle — a double-close.
        // For linux see https://github.com/hyperlight-dev/hyperlight/issues/1290.
        prepared.mark_consumed();
    }

    let initialise_guest = matches!(vm.get_next_action(), NextAction::Initialise(_));
    let buffer_size = u_sbox
        .config
        .get_guest_tracing_buffer_size(hshm.layout.get_g2h_buffer_size());
    let (tracing_config, _span) = trace::start(
        &mut hshm,
        &vm,
        u_sbox.config.get_guest_tracing_level(),
        None,
        u_sbox.config.get_guest_tracing_delivery(),
        buffer_size,
    );
    let result = vm.initialise(seed, &mut hshm, &u_sbox.host_funcs, tracing_config);
    if result.is_err() {
        hshm.drain_tracing_after_failure();
    }
    trace::end(&mut hshm);
    result.map_err(HyperlightVmError::Initialize)?;

    if initialise_guest {
        hshm.require_initialization_complete()?;
    }

    Ok(Sandbox::from_uninit(
        u_sbox.host_funcs,
        hshm,
        vm,
        u_sbox.config,
        initialise_guest.then_some(tracing_config),
    ))
}

#[allow(deprecated)]
pub(crate) fn set_up_hypervisor_partition(
    mgr: SandboxMemoryManager<GuestSharedMemory>,
    config: &SandboxConfiguration,
    stack_top_gva: u64,
    page_size: usize,
    _load_info: LoadInfo,
) -> Result<HyperlightVm> {
    if let Some(hypervisor) = get_available_hypervisor() {
        hypervisor.resolve_memory_reset_strategy(config.get_memory_reset_strategy())?;
    }

    // Create gdb thread if gdb is enabled and the configuration is provided
    #[cfg(gdb)]
    let gdb_conn = if let Some(DebugInfo { port }) = config.get_guest_debug_info() {
        use crate::hypervisor::gdb::create_gdb_thread;

        let gdb_conn = create_gdb_thread(port);

        // in case the gdb thread creation fails, we still want to continue
        // without gdb
        match gdb_conn {
            Ok(gdb_conn) => Some(gdb_conn),
            Err(e) => {
                tracing::error!("Could not create gdb connection: {:#}", e);

                None
            }
        }
    } else {
        None
    };

    #[cfg(feature = "mem_profile")]
    let trace_info = MemTraceInfo::new(_load_info.info)?;

    Ok(HyperlightVm::new(
        mgr.shared_mem,
        mgr.scratch_mem,
        mgr.layout.get_pt_base_gpa(),
        mgr.next_action,
        stack_top_gva,
        page_size,
        config,
        #[cfg(gdb)]
        gdb_conn,
        #[cfg(feature = "mem_profile")]
        trace_info,
    )
    .map_err(HyperlightVmError::Create)?)
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;

    use hyperlight_testing::simple_guest_as_pathbuf;

    use super::initialize_sandbox;
    use crate::sandbox::snapshot::Snapshot;
    use crate::sandbox::uninitialized::GuestBinary;
    use crate::{HyperlightError, SandboxBuilder, UninitializedSandbox};

    #[test]
    fn test_evolve() {
        let guest_bin_paths = vec![simple_guest_as_pathbuf()];
        for guest_bin_path in guest_bin_paths {
            let u_sbox =
                UninitializedSandbox::new(GuestBinary::FilePath(guest_bin_path), None).unwrap();
            initialize_sandbox(u_sbox).unwrap();
        }
    }

    #[test]
    fn evolve_rejects_incomplete_initialization() {
        let path = simple_guest_as_pathbuf().with_file_name("simpleguest-incomplete-init");
        let sandbox = UninitializedSandbox::new(GuestBinary::FilePath(path), None).unwrap();
        let err = sandbox.evolve().unwrap_err();

        assert_matches!(
            err,
            HyperlightError::TransportError(msg)
                if msg == "Guest did not complete initialization"
        );
    }

    #[test]
    fn from_snapshot_rejects_incomplete_initialization() {
        let path = simple_guest_as_pathbuf().with_file_name("simpleguest-incomplete-init");
        let snapshot =
            Snapshot::from_binary(GuestBinary::FilePath(path), Default::default()).unwrap();

        let err = SandboxBuilder::from_snapshot(Arc::new(snapshot))
            .build()
            .unwrap_err();

        assert_matches!(
            err,
            HyperlightError::TransportError(msg)
                if msg == "Guest did not complete initialization"
        );
    }
}
