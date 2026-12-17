//! JSON Schema checks for the inputs of registered tools.
//!
//! Tool schemas come from the runners (an MCP server's inputSchema, a runner's hand-written
//! schema), so the whole JSON Schema vocabulary has to be accepted, not a subset.

use serde_json::{Map, Value};

/// Compiles a tool input schema. External `$ref`s are never retrieved: the schema is supplied by a
/// runner or a remote MCP server, and resolving it must not make the Agent Server fetch URLs or
/// read files.
pub fn compile(schema: &Value) -> Result<jsonschema::Validator, String> {
    if !schema.is_object() {
        return Err("tool input schema must be a JSON object".to_owned());
    }
    jsonschema::options()
        .offline()
        .build(schema)
        .map_err(|error| format!("tool input schema is invalid: {}", error.masked()))
}

/// Checks model-written arguments and describes the first violation for the model. Instance
/// values are masked so a large or sensitive argument is not echoed back.
pub fn validate_arguments(arguments: &Value, schema: &Value) -> Result<(), String> {
    let validator = compile(schema)?;
    match validator.iter_errors(arguments).next() {
        None => Ok(()),
        Some(error) => {
            let path = error.instance_path().as_str();
            let path = if path.is_empty() { "/" } else { path };
            Err(format!("argument at {path} is invalid: {}", error.masked()))
        }
    }
}

/// The schema the model sees for a tool whose registration fixes some arguments: the fixed
/// properties, and any other spelling of them protobuf would map to the same field, are taken
/// out, so the model is neither asked for them nor told they exist.
///
/// Only the root `properties` and `required` are rewritten; a fixed property that the root
/// `allOf` or similar still names is not supported.
pub fn without_fixed_arguments(
    mut schema: Value,
    fixed: &Map<String, Value>,
) -> Result<Value, String> {
    if fixed.is_empty() {
        return Ok(schema);
    }
    let Some(root) = schema.as_object_mut() else {
        return Err("tool input schema must be a JSON object".to_owned());
    };
    let Some(properties) = root.get("properties").and_then(Value::as_object) else {
        return Err("the method's input schema has no properties to fix".to_owned());
    };
    if let Some(key) = fixed.keys().find(|key| !properties.contains_key(*key)) {
        return Err(format!(
            "fixed argument {key:?} is not a property of the method's input schema"
        ));
    }
    // The fixed values alone lack what the model sends, so they are checked without the root
    // `required`.
    let required = root.remove("required");
    validate_arguments(&Value::Object(fixed.clone()), &schema)
        .map_err(|reason| format!("fixed {reason}"))?;

    let Some(root) = schema.as_object_mut() else {
        return Err("tool input schema must be a JSON object".to_owned());
    };
    if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
        properties.retain(|name, _| !names_fixed(name, fixed));
    }
    match required {
        Some(Value::Array(mut names)) => {
            names.retain(|name| name.as_str().is_none_or(|name| !names_fixed(name, fixed)));
            if !names.is_empty() {
                root.insert("required".to_owned(), Value::Array(names));
            }
        }
        Some(other) => {
            root.insert("required".to_owned(), other);
        }
        None => {}
    }
    Ok(schema)
}

/// Whether a schema still lists or requires a fixed argument, which would invite the model to
/// send a call that is always refused.
pub fn offers_fixed_arguments(schema: &Value, fixed: &Map<String, Value>) -> bool {
    let listed = schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .map(String::as_str);
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    listed.chain(required).any(|name| names_fixed(name, fixed))
}

/// The arguments a tool's job gets: the model's, with the registration's fixed ones added. The
/// model is told nothing about fixed arguments, so one it sends anyway is refused rather than
/// silently replaced.
pub fn with_fixed_arguments(
    arguments: &Value,
    fixed: &Map<String, Value>,
) -> Result<Value, String> {
    if fixed.is_empty() {
        return Ok(arguments.clone());
    }
    let Some(model_arguments) = arguments.as_object() else {
        return Err("arguments must be a JSON object".to_owned());
    };
    if let Some(key) = model_arguments.keys().find(|key| names_fixed(key, fixed)) {
        return Err(format!(
            "argument {key:?} is fixed by the tool and must not be sent"
        ));
    }
    let mut merged = model_arguments.clone();
    merged.extend(fixed.clone());
    Ok(Value::Object(merged))
}

/// Whether a key may set the same protobuf field as a fixed argument. protobuf takes a field's
/// name or its JSON name (lowerCamelCase, or for an MCP property the property's own name while
/// the field puts `_` for each character fields cannot use), so keys differing only in case or in
/// ASCII characters other than letters and digits may name one field.
///
/// Without the tool's protobuf descriptor this is a deliberately broad match, so a call is
/// refused before its approval; the job's encoding refuses exactly the pairs that name one field.
fn names_fixed(name: &str, fixed: &Map<String, Value>) -> bool {
    if fixed.is_empty() {
        return false;
    }
    let key = field_key(name);
    fixed.keys().any(|fixed_name| field_key(fixed_name) == key)
}

/// Non-ASCII characters are kept. Their fields have one `_` each, so dropping them would make
/// names of different lengths (`名前`, `東京都`) collide; a model sending such a field's bare
/// name (`__`) is left to the job's encoding.
fn field_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_ascii() || c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        compile, offers_fixed_arguments, validate_arguments, with_fixed_arguments,
        without_fixed_arguments,
    };
    use serde_json::json;

    #[test]
    fn type_required_and_boundary_violations_name_their_location() {
        let schema = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "minimum": 1, "maximum": 3},
                "name": {"type": "string", "minLength": 2, "maxLength": 5}
            },
            "required": ["count", "name"],
            "additionalProperties": false
        });

        assert_eq!(
            validate_arguments(&json!({"count": 1, "name": "ab"}), &schema),
            Ok(())
        );
        assert_eq!(
            validate_arguments(&json!({"count": 3, "name": "abcde"}), &schema),
            Ok(())
        );

        let missing = validate_arguments(&json!({"count": 1}), &schema).unwrap_err();
        assert!(missing.starts_with("argument at / is invalid"), "{missing}");
        assert!(missing.contains("name"), "{missing}");
        for (arguments, location) in [
            (json!({"count": 1.5, "name": "ab"}), "/count"),
            (json!({"count": 0, "name": "ab"}), "/count"),
            (json!({"count": 1, "name": "abcdef"}), "/name"),
        ] {
            let error = validate_arguments(&arguments, &schema).unwrap_err();
            assert!(
                error.starts_with(&format!("argument at {location} is invalid")),
                "{error}"
            );
        }
        let extra = validate_arguments(&json!({"count": 1, "name": "ab", "x": 1}), &schema);
        assert!(extra.is_err());
    }

    #[test]
    fn violations_do_not_echo_the_argument_value() {
        let schema = json!({"type": "object", "properties": {"token": {"type": "integer"}}});

        let error = validate_arguments(&json!({"token": "secret-value"}), &schema).unwrap_err();

        assert!(!error.contains("secret-value"), "{error}");
    }

    #[test]
    fn mcp_input_schema_keywords_are_validated_instead_of_refused() {
        let schema = json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "format": "uri", "pattern": "^https://"},
                "mode": {"anyOf": [{"const": "fast"}, {"const": "safe"}]},
                "note": {"type": ["string", "null"]},
                "options": {"type": "object"},
                "target": {"$ref": "#/$defs/target"},
                "pair": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}]}
            },
            "required": ["url"],
            "$defs": {"target": {"type": "object", "properties": {"id": {"type": "integer"}}}}
        });
        let valid = json!({
            "url": "https://example.com",
            "mode": "safe",
            "note": null,
            "options": {"anything": [1, {"nested": true}]},
            "target": {"id": 7},
            "pair": ["a", 1]
        });

        assert_eq!(validate_arguments(&valid, &schema), Ok(()));
        for invalid in [
            json!({"url": "http://example.com"}),
            json!({"url": "https://example.com", "mode": "slow"}),
            json!({"url": "https://example.com", "note": 3}),
            json!({"url": "https://example.com", "target": {"id": "7"}}),
            json!({"url": "https://example.com", "pair": ["a", "b"]}),
        ] {
            assert!(validate_arguments(&invalid, &schema).is_err(), "{invalid}");
        }
    }

    #[test]
    fn properties_outside_the_schema_pass_unless_additional_properties_forbids_them() {
        let open = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let closed = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "additionalProperties": false
        });

        assert_eq!(
            validate_arguments(&json!({"a": "x", "b": 1}), &open),
            Ok(())
        );
        assert!(validate_arguments(&json!({"a": "x", "b": 1}), &closed).is_err());
    }

    #[test]
    fn external_references_are_refused_without_retrieval() {
        for reference in [
            "https://json-schema.invalid/schema.json",
            "file:///etc/passwd",
        ] {
            let schema = json!({
                "type": "object",
                "properties": {"a": {"$ref": reference}}
            });

            assert!(compile(&schema).is_err(), "{reference}");
        }
    }

    fn command_schema() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["runner", "worker"]},
                "wait": {"type": "boolean"},
                "timeout_sec": {"type": "integer", "minimum": 1},
                "command": {"type": "string"}
            },
            "required": ["kind", "command"],
            "additionalProperties": false
        })
    }

    fn fixed(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("fixed arguments object")
    }

    #[test]
    fn fixed_arguments_are_taken_out_of_the_properties_and_required_lists() {
        let schema = without_fixed_arguments(
            command_schema(),
            &fixed(json!({"kind": "runner", "wait": true})),
        )
        .unwrap();

        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "timeout_sec": {"type": "integer", "minimum": 1},
                    "command": {"type": "string"}
                },
                "required": ["command"],
                "additionalProperties": false
            })
        );
    }

    #[test]
    fn other_spellings_of_a_fixed_argument_are_taken_out_too() {
        let schema = json!({
            "type": "object",
            "properties": {
                "timeout_sec": {"type": "integer"},
                "timeoutSec": {"type": "integer"},
                "command": {"type": "string"}
            },
            "required": ["timeoutSec", "command"]
        });

        let schema = without_fixed_arguments(schema, &fixed(json!({"timeout_sec": 60}))).unwrap();

        assert_eq!(schema["properties"], json!({"command": {"type": "string"}}));
        assert_eq!(schema["required"], json!(["command"]));
    }

    #[test]
    fn a_required_list_left_empty_is_dropped() {
        let schema = without_fixed_arguments(
            command_schema(),
            &fixed(json!({"kind": "worker", "command": "ls"})),
        )
        .unwrap();

        assert!(schema.get("required").is_none(), "{schema}");
        assert_eq!(
            schema["properties"],
            json!({
                "wait": {"type": "boolean"},
                "timeout_sec": {"type": "integer", "minimum": 1}
            })
        );
    }

    #[test]
    fn no_fixed_arguments_leave_the_schema_as_it_is() {
        let schema = without_fixed_arguments(command_schema(), &fixed(json!({}))).unwrap();

        assert_eq!(schema, command_schema());
    }

    #[test]
    fn fixed_arguments_outside_the_schema_or_of_the_wrong_value_are_refused() {
        let unknown =
            without_fixed_arguments(command_schema(), &fixed(json!({"server": "a"}))).unwrap_err();
        assert!(unknown.contains("\"server\""), "{unknown}");

        for (arguments, location) in [
            (json!({"kind": "secret-kind"}), "/kind"),
            (json!({"wait": "secret-wait"}), "/wait"),
            (json!({"timeout_sec": 0}), "/timeout_sec"),
        ] {
            let error = without_fixed_arguments(command_schema(), &fixed(arguments)).unwrap_err();
            assert!(error.contains(location), "{error}");
            assert!(!error.contains("secret-"), "{error}");
        }
    }

    #[test]
    fn fixed_arguments_are_added_and_any_spelling_of_one_from_the_model_is_refused() {
        let pinned = fixed(json!({"timeout_sec": 60}));

        assert_eq!(
            with_fixed_arguments(&json!({"command": "ls"}), &pinned),
            Ok(json!({"command": "ls", "timeout_sec": 60}))
        );
        for sent in ["timeout_sec", "timeoutSec", "timeout-sec"] {
            let error = with_fixed_arguments(&json!({sent: 9999}), &pinned).unwrap_err();
            assert!(error.contains(&format!("{sent:?} is fixed")), "{error}");
        }
        assert!(with_fixed_arguments(&json!("ls"), &pinned).is_err());
        assert_eq!(
            with_fixed_arguments(&json!("ls"), &fixed(json!({}))),
            Ok(json!("ls"))
        );
    }

    #[test]
    fn mcp_property_names_with_punctuation_match_their_protobuf_field_names() {
        // The MCP property `server.name` becomes the protobuf field `server_name`.
        let pinned = fixed(json!({"server.name": "sandbox"}));
        for sent in [
            "server_name",
            "serverName",
            "server:name",
            "server/name",
            "server name",
        ] {
            let error = with_fixed_arguments(&json!({sent: "prod"}), &pinned).unwrap_err();
            assert!(error.contains(&format!("{sent:?} is fixed")), "{error}");
        }

        // `名前` and `東京都` become the different fields `__` and `___`.
        let pinned = fixed(json!({"名前": "sandbox"}));
        assert_eq!(
            with_fixed_arguments(&json!({"東京都": "tokyo"}), &pinned),
            Ok(json!({"東京都": "tokyo", "名前": "sandbox"}))
        );
    }

    #[test]
    fn a_fixed_argument_still_listed_or_required_is_offered() {
        let pinned = fixed(json!({"timeout_sec": 60}));
        let offered = |schema| offers_fixed_arguments(&schema, &pinned);

        assert!(offered(json!({"properties": {"timeout_sec": {}}})));
        assert!(offered(json!({"properties": {"timeoutSec": {}}})));
        assert!(offered(
            json!({"properties": {}, "required": ["timeout_sec"]})
        ));
        assert!(!offered(
            json!({"properties": {"command": {}}, "required": ["command"]})
        ));
        assert!(!offered(json!({"type": "object"})));
    }

    #[test]
    fn schemas_without_properties_cannot_have_fixed_arguments() {
        let open = json!({"type": "object"});

        assert!(without_fixed_arguments(open.clone(), &fixed(json!({"a": 1}))).is_err());
        assert_eq!(
            without_fixed_arguments(open.clone(), &fixed(json!({}))),
            Ok(open)
        );
    }

    #[test]
    fn schemas_that_are_not_objects_or_not_valid_are_refused() {
        assert!(compile(&json!(true)).is_err());
        assert!(compile(&json!({"type": "object", "minProperties": "two"})).is_err());
        assert!(compile(&json!({"type": "object", "properties": {}})).is_ok());
    }
}
