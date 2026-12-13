use std::env;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // PluginService reports the exact target triple, so that a client picks
    // a plugin build of the same target (std::env::consts lacks the vendor).
    println!(
        "cargo:rustc-env=JOBWORKERP_BUILD_TARGET={}",
        env::var("TARGET").unwrap()
    );

    tonic_prost_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .file_descriptor_set_path(out_dir.join("jobworkerp_descriptor.bin")) // for reflection
        .compile_protos(
            &[
                // TODO proto file path
                "../proto/protobuf/jobworkerp/service/common.proto",
                "../proto/protobuf/jobworkerp/service/runner.proto",
                "../proto/protobuf/jobworkerp/service/worker.proto",
                "../proto/protobuf/jobworkerp/service/worker_instance.proto",
                "../proto/protobuf/jobworkerp/service/job.proto",
                "../proto/protobuf/jobworkerp/service/job_result.proto",
                "../proto/protobuf/jobworkerp/service/plugin.proto",
                // functions
                "../proto/protobuf/jobworkerp/function/service/function.proto",
                "../proto/protobuf/jobworkerp/function/service/function_set.proto",
            ],
            &["../proto/protobuf/"],
        )
        .unwrap_or_else(|e| panic!("Failed to compile protos {e:?}"));

    // Interfaces jobworkerp calls but does not serve stay out of the
    // descriptor set the node's reflection publishes; listing them would
    // advertise services the node does not implement.
    tonic_prost_build::configure()
        .compile_protos(
            &["../proto/protobuf/jobworkerp_outbound/registry/v1/node_registration.proto"],
            &["../proto/protobuf/"],
        )
        .unwrap_or_else(|e| panic!("Failed to compile the registration proto {e:?}"));

    Ok(())
}
