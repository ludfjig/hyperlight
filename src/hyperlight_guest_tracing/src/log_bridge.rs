// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Records `log` records as guest events.

use alloc::vec::Vec;
use core::fmt::Write;

use log::{Log, Metadata, Record};

use crate::now;
use crate::state::{self, EventRecord};

struct LogBridge;

static LOGGER: LogBridge = LogBridge;

pub(crate) fn install() {
    let _ = log::set_logger(&LOGGER);
}

impl Log for LogBridge {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        // `log::max_level` holds the guest event level.
        true
    }

    fn log(&self, record: &Record<'_>) {
        state::record_event(
            EventRecord {
                level: record.level().into(),
                parent: None,
                target: record.target(),
                file: record.file(),
                line: record.line(),
                message: crate::visitor::capture(crate::buffer_size(), |w| {
                    w.write_fmt(*record.args())
                }),
                fields: Vec::new(),
            },
            now(),
        );
    }

    fn flush(&self) {
        crate::flush();
    }
}
