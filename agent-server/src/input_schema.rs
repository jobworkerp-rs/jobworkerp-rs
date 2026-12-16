//! JSON Schema checks for the inputs of registered tools.
//!
//! Tool schemas come from the runners (an MCP server's inputSchema, a runner's hand-written
//! schema), so the whole JSON Schema vocabulary has to be accepted, not a subset.

use serde_json::Value;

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

#[cfg(test)]
mod tests {
    use super::{compile, validate_arguments};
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

    #[test]
    fn schemas_that_are_not_objects_or_not_valid_are_refused() {
        assert!(compile(&json!(true)).is_err());
        assert!(compile(&json!({"type": "object", "minProperties": "two"})).is_err());
        assert!(compile(&json!({"type": "object", "properties": {}})).is_ok());
    }
}
