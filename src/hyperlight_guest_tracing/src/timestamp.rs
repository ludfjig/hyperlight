// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

/// Reads the guest timestamp counter.
#[cfg(target_arch = "x86_64")]
pub fn now() -> u64 {
    // SAFETY: `rdtsc` has no preconditions.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Reads the guest virtual counter.
#[cfg(target_arch = "aarch64")]
pub fn now() -> u64 {
    let counter: u64;
    // SAFETY: Reading `CNTVCT_EL0` has no side effects. The `isb` keeps the
    // read from running before earlier instructions.
    unsafe {
        core::arch::asm!(
            "isb",
            "mrs {}, cntvct_el0",
            out(reg) counter,
            options(nomem, nostack, preserves_flags)
        );
    }
    counter
}
