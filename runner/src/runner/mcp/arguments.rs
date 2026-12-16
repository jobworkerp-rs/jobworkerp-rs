//! Turns an MCP tool's protobuf-encoded job arguments back into the JSON its
//! inputSchema describes.

use super::schema_converter::{is_free_form_object, sanitize_name};
use anyhow::Result;
use prost_reflect::{DynamicMessage, MessageDescriptor, SerializeOptions};
use serde_json::{Map, Number, Value};

/// The largest integer a double holds exactly (2^53).
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// Decodes `bytes` with the tool's generated message and shapes the JSON as
/// the tool's `input_schema` declares it.
///
/// - Field names are the schema's own names, not protobuf's lowerCamelCase
///   nor the protobuf field names (which replace characters such as `-`).
/// - 64-bit integers are numbers, as the schema's `integer` declares them.
/// - Required scalars and arrays are sent even with their default value:
///   proto3 gives them no presence, so `0`, `false`, `""` and `[]` would
///   otherwise vanish. An optional array is sent only when it is not empty.
/// - Every number without a fractional part is sent as an integer (JSON does
///   not tell `30` from `30.0`). Numbers inside a `google.protobuf.Struct` are
///   doubles, so `30` would otherwise arrive as `30.0`, which servers reading
///   an integer reject.
pub(super) fn decode_tool_arguments(
    message: MessageDescriptor,
    input_schema: &Value,
    bytes: &[u8],
) -> Result<Value> {
    let message = DynamicMessage::decode(message, bytes)?;
    let options = SerializeOptions::new()
        .use_proto_field_name(true)
        .stringify_64_bit_integers(false)
        .skip_default_fields(false);
    let mut json = message.serialize_with_options(serde_json::value::Serializer, &options)?;
    conform_to_schema(&mut json, input_schema);
    Ok(json)
}

fn conform_to_schema(value: &mut Value, schema: &Value) {
    match value {
        // A Struct's object is the caller's own JSON: keep every key.
        Value::Object(object) if is_free_form_object(schema) => object
            .values_mut()
            .for_each(|child| conform_to_schema(child, &Value::Null)),
        Value::Object(object) => {
            *object = with_schema_names(std::mem::take(object), schema);
            drop_unset_optional_arrays(object, schema);
        }
        Value::Array(items) => {
            let item_schema = schema.get("items").unwrap_or(&Value::Null);
            items
                .iter_mut()
                .for_each(|item| conform_to_schema(item, item_schema));
        }
        Value::Number(number) => {
            if let Some(integer) = exact_integer(number) {
                *number = integer;
            }
        }
        _ => {}
    }
}

/// Renames each field from its protobuf name back to the schema's property
/// name, which can contain characters protobuf names replace (such as `-`),
/// and conforms its value to that property's schema.
fn with_schema_names(object: Map<String, Value>, schema: &Value) -> Map<String, Value> {
    let properties = schema.get("properties").and_then(Value::as_object);
    object
        .into_iter()
        .map(|(field_name, mut value)| {
            let property = properties.and_then(|properties| {
                properties.get_key_value(&field_name).or_else(|| {
                    properties
                        .iter()
                        .find(|(name, _)| sanitize_name(name) == field_name)
                })
            });
            let (name, property_schema) = property
                .map(|(name, property_schema)| (name.clone(), property_schema))
                .unwrap_or((field_name, &Value::Null));
            conform_to_schema(&mut value, property_schema);
            (name, value)
        })
        .collect()
}

fn drop_unset_optional_arrays(object: &mut Map<String, Value>, schema: &Value) {
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    object.retain(|name, value| {
        required.iter().any(|required| required == name)
            || !value.as_array().is_some_and(Vec::is_empty)
    });
}

fn exact_integer(number: &Number) -> Option<Number> {
    if !number.is_f64() {
        return None;
    }
    let float = number.as_f64()?;
    (float.fract() == 0.0 && float.abs() <= MAX_EXACT_INTEGER).then(|| Number::from(float as i64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::mcp::schema_converter::json_schema_to_protobuf;
    use command_utils::protobuf::ProtobufDescriptor;
    use serde_json::json;

    fn tool_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "arguments": {"type": "object"},
                "timeoutSec": {"type": "integer"},
                "count": {"type": "integer"},
                "enabled": {"type": "boolean"},
                "label": {"type": "string"},
                "ratio": {"type": "number"},
                "requiredTags": {"type": "array", "items": {"type": "string"}},
                "tags": {"type": "array", "items": {"type": "string"}},
                "nested": {
                    "type": "object",
                    "properties": {
                        "limit": {"type": "integer"},
                        "names": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["limit"]
                },
                "payloads": {"type": "array", "items": {"type": "object"}}
            },
            "required": ["arguments", "timeoutSec", "enabled", "label", "requiredTags"]
        })
    }

    /// Encodes `arguments` the way a JSON caller's job is enqueued, then decodes it.
    fn round_trip(arguments: Value) -> Value {
        round_trip_with(&tool_schema(), arguments)
    }

    fn round_trip_with(schema: &Value, arguments: Value) -> Value {
        let proto = json_schema_to_protobuf(schema, "test", "echo").unwrap();
        let message = ProtobufDescriptor::new(&proto)
            .unwrap()
            .get_messages()
            .remove(0);
        let bytes =
            ProtobufDescriptor::json_to_message(message.clone(), &arguments.to_string(), false)
                .unwrap();
        decode_tool_arguments(message, schema, &bytes).unwrap()
    }

    fn required(extra: Value) -> Value {
        let mut arguments = json!({
            "arguments": {"command": "ls"},
            "timeoutSec": 30,
            "enabled": true,
            "label": "run",
            "requiredTags": ["a"]
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        arguments
    }

    #[test]
    fn a_free_form_object_arrives_as_the_json_object_written() {
        let free_form = json!({
            "command": "ls",
            "timeoutSec": 30,
            "ratio": 1.5,
            "items": [1, "x", null, true, {"empty": []}],
            "nested": {"deep": {}}
        });

        let decoded = round_trip(required(json!({"arguments": free_form})));

        assert_eq!(decoded["arguments"], free_form);
    }

    #[test]
    fn integers_arrive_as_numbers() {
        let decoded = round_trip(required(json!({
            "timeoutSec": 9_007_199_254_740_993_i64,
            "count": -5
        })));

        assert_eq!(decoded["timeoutSec"], json!(9_007_199_254_740_993_i64));
        assert_eq!(decoded["count"], json!(-5));
    }

    #[test]
    fn required_fields_are_sent_with_default_values() {
        let written = json!({
            "arguments": {},
            "timeoutSec": 0,
            "enabled": false,
            "label": "",
            "requiredTags": []
        });

        let decoded = round_trip(written.clone());

        assert_eq!(decoded, written);
    }

    #[test]
    fn optional_fields_are_sent_only_when_written() {
        let decoded = round_trip(required(json!({"count": 0, "ratio": 0.5, "tags": []})));

        let object = decoded.as_object().unwrap();
        assert_eq!(decoded["count"], json!(0));
        assert_eq!(decoded["ratio"], json!(0.5));
        // An empty optional array cannot be told apart from an unset one.
        for unset in ["tags", "nested", "payloads"] {
            assert!(!object.contains_key(unset), "{unset} must not be sent");
        }
    }

    #[test]
    fn names_that_are_not_protobuf_identifiers_keep_the_schema_names() {
        let schema = json!({
            "type": "object",
            "properties": {
                "required-tags": {"type": "array", "items": {"type": "string"}},
                "max.count": {"type": "integer"},
                "sub-config": {
                    "type": "object",
                    "properties": {
                        "dry-run": {"type": "boolean"},
                        "extra-names": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["dry-run"]
                }
            },
            "required": ["required-tags", "sub-config"]
        });
        let written = json!({
            "required-tags": [],
            "max.count": 3,
            "sub-config": {"dry-run": false}
        });
        assert_eq!(round_trip_with(&schema, written.clone()), written);
    }

    #[test]
    fn nested_objects_follow_the_same_rules() {
        let decoded = round_trip(required(json!({
            "nested": {"limit": 0},
            "payloads": [{"list": [], "n": 2}, {}]
        })));

        assert_eq!(decoded["nested"], json!({"limit": 0}));
        assert_eq!(decoded["payloads"], json!([{"list": [], "n": 2}, {}]));
    }
}
