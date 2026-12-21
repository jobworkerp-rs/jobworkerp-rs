use std::env;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    tonic_prost_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .file_descriptor_set_path(out_dir.join("jobworkerp_runner.bin")) // for reflection
        .type_attribute(
            ".",
            "#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]",
        )
        .message_attribute(
            ".jobworkerp.runner.llm.LLMChatArgs.ChatMessage",
            "#[serde(try_from = \"crate::runner::llm_chat_serde::ChatMessageSerde\", into = \"crate::runner::llm_chat_serde::ChatMessageSerde\")] #[schemars(with = \"crate::runner::llm_chat_serde::ChatMessageSchema\")]",
        )
        .field_attribute(
            ".jobworkerp.runner.llm.LLMChatArgs.MessageParts.items",
            "#[serde(default)]",
        )
        // .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
        .compile_protos(
            &[
                // TODO proto file path
                "protobuf/jobworkerp/runner/common.proto",
                "protobuf/jobworkerp/runner/command_args.proto",
                "protobuf/jobworkerp/runner/command_result.proto",
                "protobuf/jobworkerp/runner/command_runner.proto",
                "protobuf/jobworkerp/runner/command_session_args.proto",
                "protobuf/jobworkerp/runner/command_stream_result.proto",
                "protobuf/jobworkerp/runner/docker_runner.proto",
                "protobuf/jobworkerp/runner/docker_args.proto",
                "protobuf/jobworkerp/runner/docker_result.proto",
                "protobuf/jobworkerp/runner/docker_stream_result.proto",
                "protobuf/jobworkerp/runner/http_request_runner.proto",
                "protobuf/jobworkerp/runner/http_request_args.proto",
                "protobuf/jobworkerp/runner/http_request_result.proto",
                "protobuf/jobworkerp/runner/python_command_result.proto",
                "protobuf/jobworkerp/runner/env_options.proto",
                "protobuf/jobworkerp/runner/python_command_runner.proto",
                "protobuf/jobworkerp/runner/python_command_args.proto",
                "protobuf/jobworkerp/runner/workflow_result.proto",
                "protobuf/jobworkerp/runner/grpc/runner.proto",
                "protobuf/jobworkerp/runner/grpc/args.proto",
                "protobuf/jobworkerp/runner/grpc/unary_result.proto",
                "protobuf/jobworkerp/runner/grpc/streaming_result.proto",
                "protobuf/jobworkerp/runner/llm/runner.proto",
                "protobuf/jobworkerp/runner/llm/completion_result.proto",
                "protobuf/jobworkerp/runner/llm/completion_args.proto",
                "protobuf/jobworkerp/runner/llm/chat_result.proto",
                "protobuf/jobworkerp/runner/llm/chat_args.proto",
                "protobuf/jobworkerp/runner/llm/token_count_args.proto",
                "protobuf/jobworkerp/runner/llm/token_count_result.proto",
                "protobuf/jobworkerp/runner/llm/embedding_args.proto",
                "protobuf/jobworkerp/runner/llm/embedding_result.proto",
                "protobuf/jobworkerp/runner/mcp_server_result.proto",
                "protobuf/jobworkerp/runner/create_workflow_args.proto",
                "protobuf/jobworkerp/runner/create_workflow_result.proto",
                "protobuf/jobworkerp/runner/workflow_runner_settings.proto",
                "protobuf/jobworkerp/runner/workflow_run_args.proto",
                "protobuf/jobworkerp/runner/function_set_selector_settings.proto",
                "protobuf/jobworkerp/runner/function_set_selector_args.proto",
                "protobuf/jobworkerp/runner/function_set_selector_result.proto",
                "protobuf/jobworkerp/runner/sandbox_common.proto",
                "protobuf/jobworkerp/runner/sandbox_settings.proto",
                "protobuf/jobworkerp/runner/sandbox_args.proto",
                "protobuf/jobworkerp/runner/sandbox_result.proto",
            ],
            &["../proto/protobuf/", "protobuf"],
        )
        .unwrap_or_else(|e| panic!("Failed to compile protos {e:?}"));

    Ok(())
}
