// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 The Hyperlight Authors.
#![no_main]

use std::borrow::Cow;

use hyperlight_common::trace::{Field, GuestRecord, Level, append_record, decode_records};
use libfuzzer_sys::arbitrary::{Arbitrary, Result as FuzzResult, Unstructured};
use libfuzzer_sys::fuzz_target;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const MAX_GENERATED_FIELDS: usize = 32;

/// A record to round trip and raw bytes to decode as a batch.
#[derive(Debug)]
struct Input<'a> {
    record: GuestRecord<'a>,
    raw: &'a [u8],
}

impl<'a> Arbitrary<'a> for Input<'a> {
    fn arbitrary(u: &mut Unstructured<'a>) -> FuzzResult<Self> {
        let record = match u.arbitrary::<u8>()? % 6 {
            0 => GuestRecord::CallStart {
                counter: u.arbitrary()?,
            },
            1 => GuestRecord::Event {
                level: level(u)?,
                counter: u.arbitrary()?,
                span_id: u.arbitrary()?,
                target: text(u)?,
                file: optional_text(u)?,
                line: u.arbitrary()?,
                message: text(u)?,
                fields: fields(u)?,
            },
            2 => GuestRecord::SpanOpen {
                id: u.arbitrary()?,
                parent_id: u.arbitrary()?,
                level: level(u)?,
                counter: u.arbitrary()?,
                name: text(u)?,
                target: text(u)?,
                fields: fields(u)?,
            },
            3 => GuestRecord::SpanFields {
                id: u.arbitrary()?,
                fields: fields(u)?,
            },
            4 => GuestRecord::SpanClose {
                id: u.arbitrary()?,
                counter: u.arbitrary()?,
            },
            _ => GuestRecord::Dropped {
                count: u.arbitrary()?,
            },
        };
        Ok(Input {
            record,
            raw: u.arbitrary()?,
        })
    }
}

fn level(u: &mut Unstructured<'_>) -> FuzzResult<Level> {
    Ok(match u.arbitrary::<u8>()? % 5 {
        0 => Level::Error,
        1 => Level::Warn,
        2 => Level::Info,
        3 => Level::Debug,
        _ => Level::Trace,
    })
}

fn text<'a>(u: &mut Unstructured<'a>) -> FuzzResult<Cow<'a, str>> {
    Ok(Cow::Borrowed(u.arbitrary::<&str>()?))
}

fn optional_text<'a>(u: &mut Unstructured<'a>) -> FuzzResult<Option<Cow<'a, str>>> {
    Ok(if u.arbitrary()? { Some(text(u)?) } else { None })
}

fn fields<'a>(u: &mut Unstructured<'a>) -> FuzzResult<Vec<Field<'a>>> {
    let count = usize::from(u.arbitrary::<u8>()?).min(MAX_GENERATED_FIELDS);
    (0..count)
        .map(|_| {
            Ok(Field {
                name: text(u)?,
                value: text(u)?,
            })
        })
        .collect()
}

/// Enables all output, so the host emits every guest record.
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

fuzz_target!(
    init: {
        tracing::subscriber::set_global_default(EnableAll).unwrap();
    },
    |input: Input<'_>| {
    // Arbitrary batches must decode or fail without panicking.
    for _ in decode_records(input.raw) {}

    let mut batch = Vec::new();
    append_record(&input.record, &mut batch).expect("encoding failed");

    // The host handles arbitrary and valid batches without panicking.
    hyperlight_host::__private::handle_guest_tracing(&[input.raw, &batch, input.raw]);

    let decoded: Vec<_> = decode_records(&batch)
        .collect::<Result<_, _>>()
        .expect("decoding failed");
    assert_eq!(decoded, [input.record]);
});
