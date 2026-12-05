// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Guest tracing settings the host sends the guest, and records the guest
//! sends the host.
//!
//! A batch is postcard [`GuestRecord`] values back to back in one `Tracing`
//! message. Postcard values are self-delimiting, so a batch needs no lengths
//! or separators. Decoded records are untrusted.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::log_level::GuestLogFilter;

/// Smallest guest tracing buffer size.
pub const MIN_BUFFER_SIZE: u32 = 128;

/// A full batch and its header fill one default 4 KiB guest-to-host buffer.
pub const DEFAULT_BUFFER_SIZE: u32 = 4096 - crate::transport::MsgHeader::SIZE as u32;

/// Largest guest tracing buffer size. The host drops a larger batch unread.
pub const MAX_BUFFER_SIZE: u32 = 64 * 1024;

/// Most fields on one record. The decoder rejects a record with more.
pub const MAX_FIELDS: usize = 64;

/// Level of a guest event or span. Variant order is the wire tag. A record
/// always has a level, so `Off` is only in [`GuestLogFilter`], where `Off` is 0
/// and `Error` is 1.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<tracing_core::Level> for Level {
    fn from(level: tracing_core::Level) -> Self {
        match level {
            tracing_core::Level::ERROR => Self::Error,
            tracing_core::Level::WARN => Self::Warn,
            tracing_core::Level::INFO => Self::Info,
            tracing_core::Level::DEBUG => Self::Debug,
            tracing_core::Level::TRACE => Self::Trace,
        }
    }
}

impl From<log::Level> for Level {
    fn from(level: log::Level) -> Self {
        match level {
            log::Level::Error => Self::Error,
            log::Level::Warn => Self::Warn,
            log::Level::Info => Self::Info,
            log::Level::Debug => Self::Debug,
            log::Level::Trace => Self::Trace,
        }
    }
}

impl From<Level> for tracing_core::Level {
    fn from(level: Level) -> Self {
        match level {
            Level::Error => Self::ERROR,
            Level::Warn => Self::WARN,
            Level::Info => Self::INFO,
            Level::Debug => Self::DEBUG,
            Level::Trace => Self::TRACE,
        }
    }
}

/// A field recorded on a guest event or span, with its value formatted as text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field<'a> {
    #[serde(borrow)]
    pub name: Cow<'a, str>,
    #[serde(borrow)]
    pub value: Cow<'a, str>,
}

/// One guest tracing record. Variant order and field order are the wire
/// format. `counter` is the guest TSC on x86_64 and `CNTVCT_EL0` on aarch64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuestRecord<'a> {
    /// The guest started a call or initialization. The host pairs `counter` with
    /// its clock at call start to estimate when later records occurred.
    CallStart { counter: u64 },
    /// An event from a guest `tracing` or `log` macro.
    Event {
        level: Level,
        counter: u64,
        /// The event's guest parent span, if any.
        span_id: Option<u64>,
        #[serde(borrow)]
        target: Cow<'a, str>,
        #[serde(borrow)]
        file: Option<Cow<'a, str>>,
        line: Option<u32>,
        #[serde(borrow)]
        message: Cow<'a, str>,
        #[serde(borrow, deserialize_with = "bounded_fields")]
        fields: Vec<Field<'a>>,
    },
    /// A guest span was created. IDs increase, so a parent has a lower ID.
    SpanOpen {
        id: u64,
        parent_id: Option<u64>,
        level: Level,
        counter: u64,
        #[serde(borrow)]
        name: Cow<'a, str>,
        #[serde(borrow)]
        target: Cow<'a, str>,
        #[serde(borrow, deserialize_with = "bounded_fields")]
        fields: Vec<Field<'a>>,
    },
    /// Fields recorded on an open span. A value replaces an earlier one with
    /// the same name.
    SpanFields {
        id: u64,
        #[serde(borrow, deserialize_with = "bounded_fields")]
        fields: Vec<Field<'a>>,
    },
    /// A guest span was closed.
    SpanClose { id: u64, counter: u64 },
    /// Records the guest dropped since its previous `Dropped` record.
    Dropped { count: u32 },
}

/// Decodes at most [`MAX_FIELDS`] fields.
fn bounded_fields<'de, D>(deserializer: D) -> core::result::Result<Vec<Field<'de>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Fields;

    impl<'de> serde::de::Visitor<'de> for Fields {
        type Value = Vec<Field<'de>>;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "at most {MAX_FIELDS} fields")
        }

        fn visit_seq<A>(self, mut seq: A) -> core::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut fields = Vec::new();
            while let Some(field) = seq.next_element()? {
                if fields.len() == MAX_FIELDS {
                    return Err(serde::de::Error::custom("too many fields"));
                }
                fields.push(field);
            }
            Ok(fields)
        }
    }

    deserializer.deserialize_seq(Fields)
}

/// Appends one encoded record to `out`.
pub fn append_record(record: &GuestRecord<'_>, out: &mut Vec<u8>) -> Result<(), postcard::Error> {
    let taken = core::mem::take(out);
    *out = postcard::to_extend(record, taken)?;
    Ok(())
}

/// Encodes one record into `out` without allocating. Returns its length.
/// Fails when `out` is too small.
pub fn encode_record_to_slice(
    record: &GuestRecord<'_>,
    out: &mut [u8],
) -> Result<usize, postcard::Error> {
    postcard::to_slice(record, out).map(|used| used.len())
}

/// Decodes a batch in order. Stops at the first bad record.
pub fn decode_records(batch: &[u8]) -> RecordIter<'_> {
    RecordIter { rest: batch }
}

/// Iterator over the records of one batch.
pub struct RecordIter<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Result<GuestRecord<'a>, postcard::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        match postcard::take_from_bytes(self.rest) {
            Ok((record, tail)) => {
                self.rest = tail;
                Some(Ok(record))
            }
            Err(e) => {
                self.rest = &[];
                Some(Err(e))
            }
        }
    }
}

/// When the guest sends its tracing output to the host.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
#[non_exhaustive]
pub enum GuestTracingDelivery {
    /// The guest buffers output. It sends the buffer when it fills, which
    /// costs a VM exit, and at exits that happen anyway: host function calls
    /// and the end of the call. Buffered output costs its own exit before a
    /// host function call that returns a string or bytes, when the queue
    /// cannot hold both the output and the next message, and at the end of
    /// initialization. Nothing is dropped to save an exit.
    #[default]
    FlushWhenFull = 0,
    /// The guest sends each event as soon as it is recorded, with any span
    /// records waiting in the buffer. Each event costs one VM exit. Use it to
    /// see output from a call that fails or hangs.
    FlushEachEvent = 1,
    /// Like [`FlushWhenFull`](Self::FlushWhenFull), but a record that does
    /// not fit the buffer is dropped and counted, so a full buffer never costs
    /// a VM exit.
    DropWhenFull = 2,
}

/// Guest tracing settings, packed in a `u64`: event level in bits 0 to 3, span
/// level in 4 to 7, delivery in 8 to 9, buffer size in 16 to 39.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestTracingConfig {
    /// Most verbose guest event level to send.
    pub event_level: GuestLogFilter,
    /// Most verbose guest span level to record.
    pub span_level: GuestLogFilter,
    pub delivery: GuestTracingDelivery,
    /// The guest clamps it to `MIN_BUFFER_SIZE..=MAX_BUFFER_SIZE` and reads 0
    /// as `DEFAULT_BUFFER_SIZE`.
    pub buffer_size: u32,
}

impl GuestTracingConfig {
    /// Sends and records nothing.
    pub const OFF: Self = Self {
        event_level: GuestLogFilter::Off,
        span_level: GuestLogFilter::Off,
        delivery: GuestTracingDelivery::FlushWhenFull,
        buffer_size: 0,
    };

    /// Marks a configuration in scratch memory that the guest has not applied.
    pub const UPDATE_PENDING: u64 = 1 << 63;

    const DELIVERY_SHIFT: u32 = 8;
    const DELIVERY_MASK: u64 = 0x3;
    const BUFFER_SIZE_SHIFT: u32 = 16;
    const BUFFER_SIZE_MASK: u64 = 0xff_ffff;
}

impl From<GuestTracingConfig> for u64 {
    fn from(config: GuestTracingConfig) -> Self {
        u64::from(config.event_level)
            | (u64::from(config.span_level) << 4)
            | (u64::from(config.delivery as u8) << GuestTracingConfig::DELIVERY_SHIFT)
            | ((u64::from(config.buffer_size) & GuestTracingConfig::BUFFER_SIZE_MASK)
                << GuestTracingConfig::BUFFER_SIZE_SHIFT)
    }
}

impl TryFrom<u64> for GuestTracingConfig {
    type Error = ();

    fn try_from(value: u64) -> Result<Self, ()> {
        let buffer_mask = Self::BUFFER_SIZE_MASK << Self::BUFFER_SIZE_SHIFT;
        if value & !(0x3ff | buffer_mask) != 0 {
            return Err(());
        }
        let delivery = match (value >> Self::DELIVERY_SHIFT) & Self::DELIVERY_MASK {
            0 => GuestTracingDelivery::FlushWhenFull,
            1 => GuestTracingDelivery::FlushEachEvent,
            2 => GuestTracingDelivery::DropWhenFull,
            _ => return Err(()),
        };
        Ok(Self {
            event_level: GuestLogFilter::try_from(value & 0xf)?,
            span_level: GuestLogFilter::try_from((value >> 4) & 0xf)?,
            delivery,
            buffer_size: ((value >> Self::BUFFER_SIZE_SHIFT) & Self::BUFFER_SIZE_MASK) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn sample() -> Vec<GuestRecord<'static>> {
        let field = Field {
            name: "user".into(),
            value: "42".into(),
        };
        vec![
            GuestRecord::CallStart { counter: 1 },
            GuestRecord::SpanOpen {
                id: 1,
                parent_id: None,
                level: Level::Info,
                counter: 2,
                name: "handle".into(),
                target: "guest".into(),
                fields: vec![field.clone()],
            },
            GuestRecord::Event {
                level: Level::Warn,
                counter: 3,
                span_id: Some(1),
                target: "guest".into(),
                file: Some("src/main.rs".into()),
                line: Some(12),
                message: "hello".into(),
                fields: vec![field.clone()],
            },
            GuestRecord::SpanFields {
                id: 1,
                fields: vec![field],
            },
            GuestRecord::SpanClose { id: 1, counter: 4 },
            GuestRecord::Dropped { count: 2 },
        ]
    }

    #[test]
    fn batch_round_trips() {
        let records = sample();
        let mut batch = Vec::new();
        for record in &records {
            append_record(record, &mut batch).unwrap();
        }
        let decoded: Vec<_> = decode_records(&batch).map(Result::unwrap).collect();
        assert_eq!(decoded, records);
    }

    #[test]
    fn too_many_fields_fail_to_decode() {
        let field = Field {
            name: "k".into(),
            value: "v".into(),
        };
        let record = |count| GuestRecord::SpanFields {
            id: 1,
            fields: vec![field.clone(); count],
        };
        let mut batch = Vec::new();
        append_record(&record(MAX_FIELDS), &mut batch).unwrap();
        assert!(decode_records(&batch).all(|r| r.is_ok()));
        batch.clear();
        append_record(&record(MAX_FIELDS + 1), &mut batch).unwrap();
        assert!(decode_records(&batch).any(|r| r.is_err()));
    }

    #[test]
    fn truncated_batch_reports_one_error() {
        let mut batch = Vec::new();
        for record in &sample() {
            append_record(record, &mut batch).unwrap();
        }
        batch.truncate(batch.len() - 1);
        let results: Vec<_> = decode_records(&batch).collect();
        assert!(results.last().unwrap().is_err());
        assert_eq!(results.iter().filter(|r| r.is_err()).count(), 1);
    }

    #[test]
    fn guest_tracing_config_round_trips() {
        for delivery in [
            GuestTracingDelivery::FlushWhenFull,
            GuestTracingDelivery::FlushEachEvent,
            GuestTracingDelivery::DropWhenFull,
        ] {
            let config = GuestTracingConfig {
                event_level: GuestLogFilter::Info,
                span_level: GuestLogFilter::Trace,
                delivery,
                buffer_size: 65536,
            };
            assert_eq!(GuestTracingConfig::try_from(u64::from(config)), Ok(config));
        }
        assert_eq!(u64::from(GuestTracingConfig::OFF), 0);
        assert!(GuestTracingConfig::try_from(3 << 8).is_err());
        assert!(GuestTracingConfig::try_from(1 << 10).is_err());
        assert!(GuestTracingConfig::try_from(1 << 40).is_err());
        assert!(GuestTracingConfig::try_from(6).is_err());
    }
}
