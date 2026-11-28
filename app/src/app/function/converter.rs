use anyhow::Result;
use infra::infra::runner::rows::RunnerWithSchema;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings;
use proto::DEFAULT_METHOD_NAME;
use proto::jobworkerp::data::{RunnerData, RunnerType, StreamingOutputType, WorkerData, WorkerId};
use proto::jobworkerp::function::data::FunctionSpecs;

pub trait FunctionSpecConverter {
    fn get_method_output_type(runner_data: Option<&RunnerData>, method_name: &str) -> i32 {
        runner_data
            .and_then(|d| d.method_proto_map.as_ref())
            .and_then(|map| map.schemas.get(method_name))
            .map(|schema| schema.output_type)
            .unwrap_or(StreamingOutputType::NonStreaming as i32)
    }

    /// Runner specs, or None when no method of the runner can run as a function.
    fn callable_runner_specs(runner: RunnerWithSchema) -> Option<FunctionSpecs> {
        let declared = declares_methods(&runner);
        offered_specs(declared, Self::convert_runner_to_function_specs(runner))
    }

    /// Worker specs (all methods, or only `using`), or None when nothing
    /// requested can run as a function.
    fn callable_worker_specs(
        worker_id: WorkerId,
        worker_data: WorkerData,
        runner: RunnerWithSchema,
        using: Option<&str>,
    ) -> Result<Option<FunctionSpecs>> {
        match using {
            Some(using) => {
                Self::convert_worker_using_to_function_specs(worker_id, worker_data, runner, using)
            }
            None => {
                let declared = declares_methods(&runner);
                Self::convert_worker_to_function_specs(worker_id, worker_data, runner)
                    .map(|specs| offered_specs(declared, specs))
            }
        }
    }

    fn convert_runner_to_function_specs(runner: RunnerWithSchema) -> FunctionSpecs {
        let runner_data = runner.data.as_ref();
        let method_schemas = function_method_schemas(&runner);

        FunctionSpecs {
            runner_type: runner_data
                .map(|d| d.runner_type)
                .unwrap_or(RunnerType::Plugin as i32),
            runner_id: runner.id,
            worker_id: None,
            name: runner_data.map_or(String::new(), |d| d.name.clone()),
            description: runner_data.map_or(String::new(), |d| d.description.clone()),
            settings_schema: runner.settings_schema,
            methods: Some(proto::jobworkerp::function::data::MethodSchemaMap {
                schemas: method_schemas,
            }),
        }
    }

    fn convert_worker_to_function_specs(
        id: WorkerId,
        data: WorkerData,
        runner: RunnerWithSchema,
    ) -> Result<FunctionSpecs> {
        let runner_data = runner.data.as_ref();

        let workflow_schema = runner_data.and_then(|d| {
            Self::extract_workflow_schema(d.runner_type, data.runner_settings.as_slice())
        });

        let method_schemas = if let Some(wf_schema) = workflow_schema {
            // Workflow worker: extract summary and input schema from workflow definition
            let (name, summary) = wf_schema
                .get("document")
                .and_then(|d| {
                    d.as_object().map(|d| {
                        (
                            Some(DEFAULT_METHOD_NAME.to_string()),
                            d.get("summary")
                                .and_then(|s| s.as_str().map(|s| s.to_string())),
                        )
                    })
                })
                .unwrap_or_default();
            let input_schema = wf_schema.get("input").cloned();
            let input_schema =
                input_schema.map(|s| Self::parse_as_json_with_key_or_noop("schema", s));
            let input_schema =
                input_schema.map(|s| Self::parse_as_json_with_key_or_noop("document", s));

            let default_method = runner
                .method_json_schema_map
                .as_ref()
                .and_then(|map| map.schemas.get(proto::DEFAULT_METHOD_NAME));

            let result_schema = default_method.and_then(|schema| schema.result_schema.clone());
            let output_type = Self::get_method_output_type(runner_data, proto::DEFAULT_METHOD_NAME);

            let mut schemas = std::collections::HashMap::new();
            schemas.insert(
                name.unwrap_or(proto::DEFAULT_METHOD_NAME.to_string()),
                proto::jobworkerp::function::data::MethodSchema {
                    description: summary,
                    arguments_schema: input_schema
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "{}".to_string()),
                    result_schema,
                    output_type,
                    annotations: None,
                },
            );
            schemas
        } else {
            function_method_schemas(&runner)
        };

        Ok(FunctionSpecs {
            runner_type: runner_data
                .map(|d| d.runner_type)
                .unwrap_or(RunnerType::Plugin as i32),
            runner_id: runner.id,
            worker_id: Some(id),
            name: data.name,
            description: data.description,
            settings_schema: String::new(),
            methods: Some(proto::jobworkerp::function::data::MethodSchemaMap {
                schemas: method_schemas,
            }),
        })
    }

    /// Convert Runner + specific using to FunctionSpecs
    ///
    /// Returns a FunctionSpecs with a single tool (the specified using).
    /// Works for MCP servers, Plugins, and all other runners with method_json_schema_map.
    /// Returns error if the runner doesn't support usings or the using doesn't exist,
    /// and None if the method is a client streaming method (not a function).
    fn convert_runner_using_to_function_specs(
        runner: RunnerWithSchema,
        using: &str,
    ) -> Result<Option<FunctionSpecs>> {
        let Some((runner_data, proto_schema)) = offered_method(&runner, using, |data| {
            format!("Method '{}' not found in runner '{}'", using, data.name)
        })?
        else {
            return Ok(None);
        };

        let json_schema = runner
            .method_json_schema_map
            .as_ref()
            .and_then(|map| map.schemas.get(using));

        let mut method_schemas = std::collections::HashMap::new();
        method_schemas.insert(
            using.to_string(),
            proto::jobworkerp::function::data::MethodSchema {
                description: proto_schema.description.clone(),
                arguments_schema: json_schema
                    .map(|s| s.args_schema.clone())
                    .unwrap_or_else(|| "{}".to_string()),
                result_schema: json_schema.and_then(|s| s.result_schema.clone()),
                output_type: Self::get_method_output_type(Some(runner_data), using),
                annotations: None,
            },
        );

        Ok(Some(FunctionSpecs {
            runner_type: runner_data.runner_type,
            runner_id: runner.id,
            worker_id: None,
            name: runner_data.name.clone(),
            description: proto_schema
                .description
                .clone()
                .unwrap_or_else(|| format!("{} - {}", runner_data.description, using)),
            settings_schema: String::new(),
            methods: Some(proto::jobworkerp::function::data::MethodSchemaMap {
                schemas: method_schemas,
            }),
        }))
    }

    /// Convert Worker + specific using to FunctionSpecs
    ///
    /// Returns a FunctionSpecs with a single tool (the specified using).
    /// Works for Workers backed by MCP servers, Plugins, and all other runners with method_json_schema_map.
    /// Returns error if the runner doesn't support usings or the using doesn't exist,
    /// and None if the method is a client streaming method (not a function).
    fn convert_worker_using_to_function_specs(
        worker_id: WorkerId,
        worker_data: WorkerData,
        runner: RunnerWithSchema,
        using: &str,
    ) -> Result<Option<FunctionSpecs>> {
        let Some((runner_data, proto_schema)) = offered_method(&runner, using, |data| {
            format!(
                "Method '{}' not found in Worker '{}' (runner '{}')",
                using, worker_data.name, data.name
            )
        })?
        else {
            return Ok(None);
        };

        // For workflow runners with "run" method, extract summary and input_schema
        // from the workflow definition stored in runner_settings
        let workflow_override = if using == DEFAULT_METHOD_NAME {
            Self::extract_workflow_schema(runner_data.runner_type, &worker_data.runner_settings)
        } else {
            None
        };

        let json_schema = runner
            .method_json_schema_map
            .as_ref()
            .and_then(|map| map.schemas.get(using));
        let (description, arguments_schema) = if let Some(wf_schema) = workflow_override {
            let summary = wf_schema
                .get("document")
                .and_then(|d| d.get("summary"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            let input_schema = wf_schema.get("input").cloned();
            let input_schema =
                input_schema.map(|s| Self::parse_as_json_with_key_or_noop("schema", s));
            let input_schema =
                input_schema.map(|s| Self::parse_as_json_with_key_or_noop("document", s));
            let args_str = input_schema
                .map(|s| s.to_string())
                .unwrap_or_else(|| "{}".to_string());
            (summary, args_str)
        } else {
            (
                proto_schema.description.clone(),
                json_schema
                    .map(|s| s.args_schema.clone())
                    .unwrap_or_else(|| "{}".to_string()),
            )
        };

        let result_schema = json_schema.and_then(|s| s.result_schema.clone());

        let mut method_schemas = std::collections::HashMap::new();
        method_schemas.insert(
            using.to_string(),
            proto::jobworkerp::function::data::MethodSchema {
                description: description.clone(),
                arguments_schema,
                result_schema,
                output_type: Self::get_method_output_type(Some(runner_data), using),
                annotations: None,
            },
        );

        Ok(Some(FunctionSpecs {
            runner_type: runner_data.runner_type,
            runner_id: runner.id,
            worker_id: Some(worker_id),
            name: worker_data.name.clone(),
            description: description
                .unwrap_or_else(|| format!("{} - {}", worker_data.description, using)),
            settings_schema: String::new(),
            methods: Some(proto::jobworkerp::function::data::MethodSchemaMap {
                schemas: method_schemas,
            }),
        }))
    }

    /// Extract workflow schema from runner_settings bytes.
    fn extract_workflow_schema(
        runner_type: i32,
        runner_settings: &[u8],
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        if runner_type == RunnerType::Workflow as i32 {
            ProstMessageCodec::deserialize_message::<WorkflowRunnerSettings>(runner_settings)
                .ok()
                .and_then(|s| s.schema())
        } else {
            None
        }
    }

    #[allow(clippy::if_same_then_else)]
    fn parse_as_json_with_key_or_noop(key: &str, value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(mut value_map) => {
                if let Some(candidate_value) = value_map.remove(key) {
                    if candidate_value.is_object()
                        && candidate_value.as_object().is_some_and(|o| !o.is_empty())
                    {
                        candidate_value
                    } else if candidate_value.is_string()
                        && candidate_value.as_str().is_some_and(|s| !s.is_empty())
                    {
                        candidate_value
                    } else {
                        tracing::warn!(
                            "data key:{} is not a valid json or string: {:#?}",
                            key,
                            &candidate_value
                        );
                        value_map.insert(key.to_string(), candidate_value.clone());
                        serde_json::Value::Object(value_map)
                    }
                } else {
                    serde_json::Value::Object(value_map)
                }
            }
            _ => {
                tracing::warn!("value is not json object: {:#?}", &value);
                value
            }
        }
    }
}

// Functions have no client input feed, so methods that require one (client
// streaming methods) are not offered as functions: they would always be
// rejected when called (see `ensure_callable_as_function`, which also resolves
// unknown names to the default method like enqueue validation does; listing
// only needs the declared names).

/// The runner data and the schema of method `using`, or None when it is a
/// client streaming method. A missing runner or method is an error, with
/// `not_found` describing the method.
fn offered_method<'a>(
    runner: &'a RunnerWithSchema,
    using: &str,
    not_found: impl FnOnce(&RunnerData) -> String,
) -> Result<Option<(&'a RunnerData, &'a proto::jobworkerp::data::MethodSchema)>> {
    let runner_data = runner
        .data
        .as_ref()
        .ok_or_else(|| JobWorkerError::NotFound("Runner data not found".to_string()))?;
    let schema = runner_data
        .method_proto_map
        .as_ref()
        .and_then(|map| map.schemas.get(using))
        .ok_or_else(|| JobWorkerError::NotFound(not_found(runner_data)))?;
    if schema.require_client_stream {
        // The caller logs the skipped target; this only adds the reason.
        tracing::debug!(
            "method '{}' requires client stream input and is not offered as a function",
            using
        );
        return Ok(None);
    }
    Ok(Some((runner_data, schema)))
}

fn declares_methods(runner: &RunnerWithSchema) -> bool {
    runner
        .data
        .as_ref()
        .and_then(|data| data.method_proto_map.as_ref())
        .is_some_and(|map| !map.schemas.is_empty())
}

/// None when every declared method was left out as a client streaming
/// method. A runner that declares no methods is always listed.
fn offered_specs(declared: bool, specs: FunctionSpecs) -> Option<FunctionSpecs> {
    let has_methods = specs
        .methods
        .as_ref()
        .is_some_and(|methods| !methods.schemas.is_empty());
    (has_methods || !declared).then_some(specs)
}

/// Methods offered as functions.
fn function_method_schemas(
    runner: &RunnerWithSchema,
) -> std::collections::HashMap<String, proto::jobworkerp::function::data::MethodSchema> {
    runner
        .data
        .as_ref()
        .and_then(|d| d.method_proto_map.as_ref())
        .map(|proto_map| {
            proto_map
                .schemas
                .iter()
                .filter(|(_, proto_schema)| !proto_schema.require_client_stream)
                .map(|(name, proto_schema)| {
                    let json_schema = runner
                        .method_json_schema_map
                        .as_ref()
                        .and_then(|m| m.schemas.get(name));
                    (
                        name.clone(),
                        proto::jobworkerp::function::data::MethodSchema {
                            description: proto_schema.description.clone(),
                            arguments_schema: json_schema
                                .map(|s| s.args_schema.clone())
                                .unwrap_or_else(|| "{}".to_string()),
                            result_schema: json_schema.and_then(|s| s.result_schema.clone()),
                            output_type: proto_schema.output_type,
                            annotations: None, // MCP annotations can be added here if needed
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
    use proto::jobworkerp::data::{
        MethodJsonSchema, MethodJsonSchemaMap, MethodProtoMap, MethodSchema, RunnerId,
    };

    struct TestConverter;
    impl FunctionSpecConverter for TestConverter {}

    fn make_workflow_json(summary: &str) -> String {
        serde_json::json!({
            "document": {
                "name": "test-workflow",
                "summary": summary
            },
            "input": {
                "schema": {
                    "document": {
                        "type": "object",
                        "properties": {
                            "owner": { "type": "string" },
                            "repo": { "type": "string" }
                        }
                    }
                }
            }
        })
        .to_string()
    }

    fn make_runner_with_schema(runner_type: RunnerType) -> RunnerWithSchema {
        let mut proto_schemas = std::collections::HashMap::new();
        proto_schemas.insert(
            DEFAULT_METHOD_NAME.to_string(),
            MethodSchema {
                args_proto: String::new(),
                result_proto: String::new(),
                description: Some("Execute workflow with pre-configured definition".to_string()),
                output_type: StreamingOutputType::NonStreaming as i32,
                ..Default::default()
            },
        );
        let mut json_schemas = std::collections::HashMap::new();
        json_schemas.insert(
            DEFAULT_METHOD_NAME.to_string(),
            MethodJsonSchema {
                args_schema: "{}".to_string(),
                result_schema: Some(r#"{"type":"object"}"#.to_string()),
                client_stream_data_schema: None,
            },
        );
        RunnerWithSchema {
            id: Some(RunnerId { value: 1 }),
            data: Some(RunnerData {
                name: runner_type.as_str_name().to_string(),
                description: "Generic runner description".to_string(),
                runner_type: runner_type as i32,
                runner_settings_proto: String::new(),
                definition: String::new(),
                method_proto_map: Some(MethodProtoMap {
                    schemas: proto_schemas,
                }),
            }),
            settings_schema: String::new(),
            method_json_schema_map: Some(MethodJsonSchemaMap {
                schemas: json_schemas,
            }),
        }
    }

    #[test]
    fn test_unified_workflow_worker_uses_summary_as_description() {
        let summary = "Review a Gitea PR using AI code review agent";
        let workflow_json = make_workflow_json(summary);

        let settings = jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings {
            workflow_source: Some(
                jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource::WorkflowData(
                    workflow_json,
                ),
            ),
            workflow_context: None,
        };
        let runner_settings = ProstMessageCodec::serialize_message(&settings).unwrap();

        let worker_data = WorkerData {
            name: "gitea-code-review-workflow".to_string(),
            description: "Worker description".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings,
            ..Default::default()
        };

        let runner = make_runner_with_schema(RunnerType::Workflow);
        let worker_id = WorkerId { value: 100 };

        let specs = TestConverter::convert_worker_to_function_specs(worker_id, worker_data, runner)
            .unwrap();

        assert_eq!(specs.name, "gitea-code-review-workflow");

        let methods = specs.methods.unwrap();
        let method = methods.schemas.get(DEFAULT_METHOD_NAME).unwrap();
        assert_eq!(
            method.description.as_deref(),
            Some(summary),
            "Workflow summary should be used as method description, not the generic runner description"
        );
    }

    #[test]
    fn test_non_workflow_worker_uses_runner_method_description() {
        let worker_data = WorkerData {
            name: "my-command-worker".to_string(),
            description: "Worker description".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings: vec![],
            ..Default::default()
        };

        let runner = make_runner_with_schema(RunnerType::Command);
        let worker_id = WorkerId { value: 300 };

        let specs = TestConverter::convert_worker_to_function_specs(worker_id, worker_data, runner)
            .unwrap();

        let methods = specs.methods.unwrap();
        let method = methods.schemas.get(DEFAULT_METHOD_NAME).unwrap();
        assert_eq!(
            method.description.as_deref(),
            Some("Execute workflow with pre-configured definition"),
            "Non-workflow worker should use runner's method description"
        );
    }

    #[test]
    fn test_workflow_worker_extracts_input_schema() {
        let workflow_json = make_workflow_json("Test workflow");

        let settings = jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings {
            workflow_source: Some(
                jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource::WorkflowData(
                    workflow_json,
                ),
            ),
            workflow_context: None,
        };
        let runner_settings = ProstMessageCodec::serialize_message(&settings).unwrap();

        let worker_data = WorkerData {
            name: "test-wf".to_string(),
            description: "desc".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings,
            ..Default::default()
        };

        let runner = make_runner_with_schema(RunnerType::Workflow);
        let worker_id = WorkerId { value: 400 };

        let specs = TestConverter::convert_worker_to_function_specs(worker_id, worker_data, runner)
            .unwrap();

        let methods = specs.methods.unwrap();
        let method = methods.schemas.get(DEFAULT_METHOD_NAME).unwrap();
        let args_schema: serde_json::Value =
            serde_json::from_str(&method.arguments_schema).unwrap();
        let props = args_schema.get("properties").unwrap();
        assert!(
            props.get("owner").is_some(),
            "Input schema should contain 'owner' from workflow definition"
        );
        assert!(
            props.get("repo").is_some(),
            "Input schema should contain 'repo' from workflow definition"
        );
    }

    #[test]
    fn test_convert_worker_using_workflow_run_uses_summary() {
        let summary = "Review a Gitea PR using AI code review agent";
        let workflow_json = make_workflow_json(summary);

        let settings = jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings {
            workflow_source: Some(
                jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource::WorkflowData(
                    workflow_json,
                ),
            ),
            workflow_context: None,
        };
        let runner_settings = ProstMessageCodec::serialize_message(&settings).unwrap();

        let worker_data = WorkerData {
            name: "gitea-code-review-workflow".to_string(),
            description: "Worker description".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings,
            ..Default::default()
        };

        let runner = make_runner_with_schema(RunnerType::Workflow);
        let worker_id = WorkerId { value: 500 };

        let specs = TestConverter::convert_worker_using_to_function_specs(
            worker_id,
            worker_data,
            runner,
            "run",
        )
        .unwrap()
        .unwrap();

        // Name should be the raw worker name (tool name combining is done by ToolConverter)
        assert_eq!(specs.name, "gitea-code-review-workflow");

        // Description should be workflow summary, not generic runner description
        assert_eq!(specs.description, summary);

        let methods = specs.methods.unwrap();
        let method = methods.schemas.get("run").unwrap();
        assert_eq!(
            method.description.as_deref(),
            Some(summary),
            "Method description should be workflow summary"
        );

        // arguments_schema should be workflow input schema
        let args_schema: serde_json::Value =
            serde_json::from_str(&method.arguments_schema).unwrap();
        let props = args_schema.get("properties").unwrap();
        assert!(
            props.get("owner").is_some(),
            "Input schema should contain 'owner' from workflow definition"
        );
    }

    #[test]
    fn test_convert_worker_using_non_workflow_uses_runner_description() {
        let worker_data = WorkerData {
            name: "my-mcp-worker".to_string(),
            description: "Worker description".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings: vec![],
            ..Default::default()
        };

        let runner = make_runner_with_schema(RunnerType::Command);
        let worker_id = WorkerId { value: 600 };

        let specs = TestConverter::convert_worker_using_to_function_specs(
            worker_id,
            worker_data,
            runner,
            "run",
        )
        .unwrap()
        .unwrap();

        let methods = specs.methods.unwrap();
        let method = methods.schemas.get("run").unwrap();
        assert_eq!(
            method.description.as_deref(),
            Some("Execute workflow with pre-configured definition"),
            "Non-workflow worker should use runner's method description"
        );
    }

    const CLIENT_STREAM_METHOD: &str = "run_with_client";

    fn add_method(runner: &mut RunnerWithSchema, name: &str, require_client_stream: bool) {
        let data = runner.data.as_mut().unwrap();
        data.method_proto_map.as_mut().unwrap().schemas.insert(
            name.to_string(),
            MethodSchema {
                output_type: StreamingOutputType::Streaming as i32,
                require_client_stream,
                ..Default::default()
            },
        );
        runner
            .method_json_schema_map
            .as_mut()
            .unwrap()
            .schemas
            .insert(
                name.to_string(),
                MethodJsonSchema {
                    args_schema: "{}".to_string(),
                    result_schema: None,
                    client_stream_data_schema: None,
                },
            );
    }

    fn runner_with_client_stream_method() -> RunnerWithSchema {
        let mut runner = make_runner_with_schema(RunnerType::Command);
        add_method(&mut runner, CLIENT_STREAM_METHOD, true);
        runner
    }

    fn method_names(specs: &FunctionSpecs) -> Vec<String> {
        let mut names: Vec<String> = specs
            .methods
            .as_ref()
            .unwrap()
            .schemas
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }

    #[test]
    fn runner_specs_omit_methods_that_require_client_stream() {
        let specs =
            TestConverter::convert_runner_to_function_specs(runner_with_client_stream_method());
        assert_eq!(method_names(&specs), vec![DEFAULT_METHOD_NAME.to_string()]);
    }

    #[test]
    fn worker_specs_omit_methods_that_require_client_stream() {
        let worker_data = WorkerData {
            name: "command-worker".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            ..Default::default()
        };
        let specs = TestConverter::convert_worker_to_function_specs(
            WorkerId { value: 700 },
            worker_data,
            runner_with_client_stream_method(),
        )
        .unwrap();
        assert_eq!(method_names(&specs), vec![DEFAULT_METHOD_NAME.to_string()]);
    }

    #[test]
    fn specs_keep_streaming_methods_without_client_stream() {
        let mut runner = runner_with_client_stream_method();
        add_method(&mut runner, "run_stream", false);
        let specs = TestConverter::convert_runner_to_function_specs(runner);
        assert_eq!(
            method_names(&specs),
            vec![DEFAULT_METHOD_NAME.to_string(), "run_stream".to_string()]
        );
    }

    #[test]
    fn a_runner_with_only_client_stream_methods_has_nothing_callable() {
        let mut client_only = make_runner_with_schema(RunnerType::Plugin);
        client_only
            .data
            .as_mut()
            .unwrap()
            .method_proto_map
            .as_mut()
            .unwrap()
            .schemas
            .clear();
        add_method(&mut client_only, CLIENT_STREAM_METHOD, true);
        assert!(TestConverter::callable_runner_specs(client_only).is_none());

        let mixed = TestConverter::callable_runner_specs(runner_with_client_stream_method());
        assert_eq!(
            method_names(&mixed.unwrap()),
            vec![DEFAULT_METHOD_NAME.to_string()]
        );

        // A runner that declares no methods is always listed.
        let mut empty = make_runner_with_schema(RunnerType::Plugin);
        empty.data.as_mut().unwrap().method_proto_map = None;
        assert!(TestConverter::callable_runner_specs(empty).is_some());
    }

    #[test]
    fn worker_specs_are_not_offered_for_client_stream_only_requests() {
        let worker = || WorkerData {
            name: "command-worker".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            ..Default::default()
        };
        let id = WorkerId { value: 800 };
        let runner = runner_with_client_stream_method;

        let specs = TestConverter::callable_worker_specs(
            id,
            worker(),
            runner(),
            Some(CLIENT_STREAM_METHOD),
        )
        .unwrap();
        assert!(
            specs.is_none(),
            "a client streaming method is not a function"
        );

        let specs =
            TestConverter::callable_worker_specs(id, worker(), runner(), Some(DEFAULT_METHOD_NAME))
                .unwrap()
                .unwrap();
        assert_eq!(method_names(&specs), vec![DEFAULT_METHOD_NAME.to_string()]);

        let mut client_only = runner();
        client_only
            .data
            .as_mut()
            .unwrap()
            .method_proto_map
            .as_mut()
            .unwrap()
            .schemas
            .remove(DEFAULT_METHOD_NAME);
        let specs = TestConverter::callable_worker_specs(id, worker(), client_only, None).unwrap();
        assert!(
            specs.is_none(),
            "a worker with nothing callable is not listed"
        );

        let specs = TestConverter::callable_worker_specs(id, worker(), runner(), None)
            .unwrap()
            .unwrap();
        assert_eq!(method_names(&specs), vec![DEFAULT_METHOD_NAME.to_string()]);
    }

    #[test]
    fn a_runner_method_is_offered_unless_it_is_a_client_stream_method() {
        let runner = runner_with_client_stream_method;
        assert!(
            TestConverter::convert_runner_using_to_function_specs(runner(), CLIENT_STREAM_METHOD)
                .unwrap()
                .is_none()
        );
        let specs =
            TestConverter::convert_runner_using_to_function_specs(runner(), DEFAULT_METHOD_NAME)
                .unwrap()
                .unwrap();
        assert_eq!(method_names(&specs), vec![DEFAULT_METHOD_NAME.to_string()]);
        // An unknown name is still an error, not a skipped method.
        assert!(
            TestConverter::convert_runner_using_to_function_specs(runner(), "unknown").is_err()
        );
    }
}
