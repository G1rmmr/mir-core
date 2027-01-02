//! Prepared storage for saved component fields. Keep spare strings when a
//! reference becomes null or a list changes length.
use crate::runtime::{
    checkpoint::external::json,
    components::{
        Preparation, copy_structured, park_string, prepare_strings, text_capacity, truncate_entries,
    },
};
use crate::{FieldDefinition, FieldType};
use serde_json::{Value, value::RawValue};

pub(super) struct SavedValue {
    pub(super) value: Value,
    idle: Vec<String>,
}

impl SavedValue {
    pub(super) fn capacity_cost(kind: &FieldType) -> usize {
        let payload = match kind {
            FieldType::List { item, max } => {
                let entry = size_of::<Value>()
                    + text_capacity(item).map_or(0, |bytes| size_of::<String>() + bytes);
                usize::from(*max) * entry
            }
            FieldType::Vec2 => 2 * size_of::<Value>(),
            FieldType::Color => 4 * size_of::<Value>(),
            FieldType::Entity | FieldType::Asset(_) => {
                size_of::<String>() + text_capacity(kind).unwrap()
            }
            _ => text_capacity(kind).unwrap_or(0),
        };
        size_of::<Self>() + payload
    }

    pub(super) fn prepare(field: &FieldDefinition) -> Self {
        let mut preparation = Preparation::default();
        let mut value = field.default.clone();
        let mut idle = Vec::new();
        preparation.value(&mut value, &field.kind);
        prepare_strings(
            std::slice::from_ref(&value),
            &field.kind,
            &mut idle,
            &mut preparation,
        );
        Self { value, idle }
    }

    pub(super) fn reset(&mut self, field: &FieldDefinition) {
        copy_structured(&field.default, &mut self.value, &mut self.idle);
    }

    pub(super) fn read(&mut self, field: &FieldDefinition, raw: &RawValue) -> bool {
        let raw = raw.get().as_bytes();
        let kind = &field.kind;
        if let Some(items) = self.value.as_array_mut() {
            let (item, limit) = match kind {
                FieldType::List { item, max } => (item.as_ref(), usize::from(*max)),
                FieldType::Vec2 => (&FieldType::Number, 2),
                FieldType::Color => (&FieldType::Number, 4),
                _ => return false,
            };
            let mut len = 0;
            let valid = json::array(raw, |raw| {
                if len == limit {
                    return None;
                }
                if len == items.len() {
                    items.push(Value::Null);
                }
                let value = &mut items[len];
                read_scalar(item, raw, value, &mut self.idle)?;
                len += 1;
                Some(())
            });
            if valid.is_none() {
                return false;
            }
            truncate_entries(items, len, &mut self.idle);
        } else if read_scalar(kind, raw, &mut self.value, &mut self.idle).is_none() {
            return false;
        }
        kind.accepts(&self.value)
    }
}

fn read_scalar(
    kind: &FieldType,
    raw: &[u8],
    out: &mut Value,
    idle: &mut Vec<String>,
) -> Option<()> {
    match kind {
        FieldType::Number => {
            if !matches!(raw.first(), Some(b'-' | b'0'..=b'9')) {
                return None;
            }
            *out = Value::Number(serde_json::from_slice(raw).ok()?);
        }
        FieldType::Boolean => {
            *out = Value::Bool(match raw {
                b"true" => true,
                b"false" => false,
                _ => return None,
            });
        }
        FieldType::Asset(_) | FieldType::Entity if raw == b"null" => park_string(out.take(), idle),
        FieldType::String | FieldType::Enum(_) | FieldType::Entity | FieldType::Asset(_) => {
            if out.is_null() {
                *out = Value::String(idle.pop()?);
            }
            let Value::String(text) = out else {
                return None;
            };
            text.clear();
            let limit = text_capacity(kind)?.min(text.capacity());
            json::unescape(raw, |part| {
                if part.len() > limit - text.len() {
                    return None;
                }
                text.push_str(std::str::from_utf8(part).ok()?);
                Some(())
            })?;
        }
        FieldType::Vec2 | FieldType::Color | FieldType::List { .. } => return None,
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn saved_text_and_nullable_list_reuse_storage_at_their_limits() {
        let entities = serde_json::from_value(json!({
            "type":"list","item":{"type":"entity"},"max":2
        }))
        .unwrap();
        let list = r#"["ce348c7c-edb2-4962-afe5-ac89222aabb0",null]"#;
        let switched = r#"[null,"4a2bbe45-ece1-40cc-a20d-a3800c23e517"]"#;
        let mut saved = SavedValue::prepare(&entities);
        let text = serde_json::from_value(json!({"type":"string","default":""})).unwrap();
        let valid = format!("\"{}\\n\"", "a".repeat(4095));
        let too_long = format!("\"{}\\n\"", "a".repeat(4096));
        let mut label = SavedValue::prepare(&text);
        let counts = allocation_counter::measure(|| {
            for input in [list, switched, "[]", list] {
                let raw: &RawValue = serde_json::from_str(input).unwrap();
                assert!(saved.read(&entities, raw));
                assert_eq!(
                    saved.value.as_array().unwrap().len(),
                    if input == "[]" { 0 } else { 2 }
                );
            }
            for input in [&valid, &too_long, &valid] {
                let raw: &RawValue = serde_json::from_str(input).unwrap();
                assert_eq!(label.read(&text, raw), input == &valid);
                label.reset(&text);
            }
        });
        assert_eq!((counts.count_total, counts.bytes_total), (0, 0));
        assert_eq!(saved.value, serde_json::from_str::<Value>(list).unwrap());
    }
}
