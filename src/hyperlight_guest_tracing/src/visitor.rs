// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Debug, Write};

use hyperlight_common::trace::{Field, MAX_FIELDS};
use tracing_core::field::Visit;

/// Collects the fields of an event or span, and the message of an event.
///
/// The message and the fields each keep at most one buffer of text. A value
/// past the limit is cut and ends in `...`, and fields past it are skipped,
/// so a large value is never formatted in full.
pub(crate) struct FieldsVisitor {
    pub message: String,
    pub fields: Vec<Field<'static>>,
    event: bool,
    /// Text left for fields.
    left: usize,
}

impl FieldsVisitor {
    pub(crate) fn event() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
            event: true,
            left: crate::buffer_size(),
        }
    }

    pub(crate) fn span() -> Self {
        Self {
            event: false,
            ..Self::event()
        }
    }

    fn record(&mut self, name: &'static str, write: impl FnOnce(&mut Capped<'_>) -> fmt::Result) {
        if self.event && name == "message" {
            self.message = capture(crate::buffer_size(), write);
        } else if self.fields.len() < MAX_FIELDS && self.left > 0 {
            let value = capture(self.left, write);
            self.left = self.left.saturating_sub(value.len());
            self.fields.push(Field {
                name: Cow::Borrowed(name),
                value: Cow::Owned(value),
            });
        }
    }
}

impl Visit for FieldsVisitor {
    fn record_str(&mut self, field: &tracing_core::Field, value: &str) {
        self.record(field.name(), |w| w.write_str(value));
    }

    fn record_debug(&mut self, field: &tracing_core::Field, value: &dyn Debug) {
        self.record(field.name(), |w| write!(w, "{value:?}"));
    }
}

/// Formats with `write`, keeping at most `max` bytes. Cut text ends in `...`.
pub(crate) fn capture(max: usize, write: impl FnOnce(&mut Capped<'_>) -> fmt::Result) -> String {
    let mut text = String::new();
    let mut writer = Capped {
        out: &mut text,
        left: max,
        cut: false,
    };
    let _ = write(&mut writer);
    if writer.cut {
        text.push_str("...");
    }
    text
}

/// A writer that stops formatting once `left` bytes are written.
pub(crate) struct Capped<'a> {
    out: &'a mut String,
    left: usize,
    cut: bool,
}

impl Write for Capped<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() <= self.left {
            self.out.push_str(s);
            self.left -= s.len();
            return Ok(());
        }
        let mut end = self.left;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.out.push_str(&s[..end]);
        self.left = 0;
        self.cut = true;
        // Stops the formatter, so the rest of the value is not formatted.
        Err(fmt::Error)
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Write;

    use super::capture;

    #[test]
    fn capture_stops_at_the_limit() {
        let mut calls = 0;
        let text = capture(8, |w| {
            for _ in 0..1000 {
                calls += 1;
                w.write_str("abc")?;
            }
            Ok(())
        });
        assert_eq!(text, "abcabcab...");
        assert_eq!(calls, 3);
        assert_eq!(capture(3, |w| w.write_str("éé")), "é...");
        assert_eq!(capture(8, |w| w.write_str("short")), "short");
    }
}
