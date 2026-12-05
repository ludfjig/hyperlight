// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Reads the fields of the events `hyperlight-host` emits for guest tracing output.

use std::fmt::{self, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry::KeyValue;
use tracing_core::field::{Field, Visit};
use tracing_core::{Event, Level};

/// Most guest fields read from one `fields` JSON object.
const MAX_FIELDS: usize = 64;

/// A guest event, from target [`crate::GUEST_EVENT_TARGET`].
#[derive(Default)]
pub(crate) struct GuestEvent {
    pub message: String,
    pub call_id: Option<u64>,
    pub guest_target: Option<String>,
    pub guest_file: Option<String>,
    pub guest_line: Option<u64>,
    pub guest_span_id: Option<u64>,
    pub unix_ns: Option<u64>,
    pub fields: Option<String>,
}

/// A guest span close event, from target [`crate::GUEST_SPAN_TARGET`].
#[derive(Default)]
pub(crate) struct SpanClose {
    pub call_id: Option<u64>,
    pub guest_span_id: Option<u64>,
    pub guest_parent_id: Option<u64>,
    pub name: Option<String>,
    pub guest_target: Option<String>,
    pub start_unix_ns: Option<u64>,
    pub end_unix_ns: Option<u64>,
    pub fields: Option<String>,
    pub incomplete: bool,
}

impl GuestEvent {
    pub fn read(event: &Event<'_>) -> Self {
        let mut record = Self::default();
        event.record(&mut record);
        record
    }

    /// Converts the event into an OpenTelemetry span event.
    pub fn into_otel(self, level: &Level) -> opentelemetry::trace::Event {
        let mut attributes = vec![KeyValue::new("level", level.as_str())];
        if let Some(file) = self.guest_file {
            attributes.push(KeyValue::new("code.file.path", file));
        }
        if let Some(line) = self.guest_line {
            attributes.push(KeyValue::new("code.line.number", to_i64(line)));
        }
        if let Some(target) = self.guest_target {
            attributes.push(KeyValue::new("hyperlight.guest.target", target));
        }
        if let Some(call_id) = self.call_id {
            attributes.push(KeyValue::new("hyperlight.call_id", to_i64(call_id)));
        }
        let timestamp = match self.unix_ns {
            Some(ns) => unix_time(ns),
            None => {
                attributes.push(KeyValue::new("hyperlight.guest.reception_time", true));
                SystemTime::now()
            }
        };
        // Guest fields go last, so SDK attribute limits drop them first.
        attributes.extend(guest_fields(self.fields.as_deref()));
        let name = if self.message.is_empty() {
            "guest event".to_owned()
        } else {
            self.message
        };
        opentelemetry::trace::Event::new(name, timestamp, attributes, 0)
    }
}

impl SpanClose {
    pub fn read(event: &Event<'_>) -> Self {
        let mut record = Self::default();
        event.record(&mut record);
        record
    }

    /// Hyperlight's span attributes, without guest fields.
    pub fn attributes(&self, level: &Level) -> Vec<KeyValue> {
        let mut attributes = vec![
            KeyValue::new("level", level.as_str()),
            KeyValue::new("hyperlight.guest", true),
        ];
        if let Some(call_id) = self.call_id {
            attributes.push(KeyValue::new("hyperlight.call_id", to_i64(call_id)));
        }
        if let Some(id) = self.guest_span_id {
            attributes.push(KeyValue::new("hyperlight.guest_span_id", to_i64(id)));
        }
        if let Some(target) = &self.guest_target {
            attributes.push(KeyValue::new("hyperlight.guest.target", target.clone()));
        }
        attributes.push(KeyValue::new(
            "hyperlight.guest.incomplete",
            self.incomplete,
        ));
        attributes
    }

    /// Guest fields as span attributes.
    pub fn fields(&self) -> Vec<KeyValue> {
        guest_fields(self.fields.as_deref())
    }
}

impl Visit for GuestEvent {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "call_id" => self.call_id = Some(value),
            "guest_line" => self.guest_line = Some(value),
            "guest_span_id" => self.guest_span_id = Some(value),
            "unix_ns" => self.unix_ns = Some(value),
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            self.record_u64(field, value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => value.clone_into(&mut self.message),
            "guest_target" => self.guest_target = Some(value.to_owned()),
            "guest_file" => self.guest_file = Some(value.to_owned()),
            "fields" => self.fields = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message.clear();
            let _ = write!(self.message, "{value:?}");
        }
    }
}

impl Visit for SpanClose {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "call_id" => self.call_id = Some(value),
            "guest_span_id" => self.guest_span_id = Some(value),
            "guest_parent_id" => self.guest_parent_id = Some(value),
            "start_unix_ns" => self.start_unix_ns = Some(value),
            "end_unix_ns" => self.end_unix_ns = Some(value),
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            self.record_u64(field, value);
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "incomplete" {
            self.incomplete = value;
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "name" => self.name = Some(value.to_owned()),
            "guest_target" => self.guest_target = Some(value.to_owned()),
            "fields" => self.fields = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}
}

/// Parses the `fields` JSON object into prefixed attributes.
fn guest_fields(json: Option<&str>) -> Vec<KeyValue> {
    let Some(Ok(serde_json::Value::Object(map))) = json.map(serde_json::from_str) else {
        return Vec::new();
    };
    map.into_iter()
        .take(MAX_FIELDS)
        .map(|(key, value)| {
            let value = match value {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            KeyValue::new(format!("hyperlight.guest.field.{key}"), value)
        })
        .collect()
}

pub(crate) fn unix_time(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Approximate heap size of a buffered event, for the pending byte cap.
pub(crate) fn event_size(event: &opentelemetry::trace::Event) -> usize {
    let attributes: usize = event
        .attributes
        .iter()
        .map(|kv| {
            let value = match &kv.value {
                opentelemetry::Value::String(text) => text.as_str().len(),
                _ => 8,
            };
            kv.key.as_str().len() + value + 32
        })
        .sum();
    event.name.len() + attributes + 64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_fields_are_prefixed_strings() {
        let attributes = guest_fields(Some(r#"{"user":"42","n":7}"#));
        let mut pairs: Vec<_> = attributes
            .iter()
            .map(|kv| (kv.key.as_str().to_owned(), kv.value.as_str().into_owned()))
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            [
                ("hyperlight.guest.field.n".to_owned(), "7".to_owned()),
                ("hyperlight.guest.field.user".to_owned(), "42".to_owned()),
            ]
        );
    }

    #[test]
    fn field_only_event_has_a_name() {
        let event = GuestEvent::default().into_otel(&Level::INFO);
        assert_eq!(event.name, "guest event");
    }

    #[test]
    fn malformed_fields_are_ignored() {
        assert!(guest_fields(Some("not json")).is_empty());
        assert!(guest_fields(Some("[1]")).is_empty());
        assert!(guest_fields(None).is_empty());
    }
}
