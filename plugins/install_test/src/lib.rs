//! Small V2 plugins for the plugin install tests.
//!
//! One source built as several packages: each names itself, describes itself
//! and answers jobs after its package, so a test notices when an old version
//! keeps running after an update. Kept small (no proto, no runtime) because
//! the install tests send the whole library over gRPC.

use jobworkerp_plugin_abi::register_plugin_v2;
use jobworkerp_plugin_abi::v2::{CancelToken, HighLevelSink, PluginV2};
use std::collections::HashMap;

/// The package name without the common prefix, e.g. `install_test_v1`.
fn variant() -> &'static str {
    let package = env!("CARGO_PKG_NAME");
    package.strip_prefix("plugin_runner_").unwrap_or(package)
}

pub struct InstallTestPlugin;

#[async_trait::async_trait]
impl PluginV2 for InstallTestPlugin {
    fn name(&self) -> String {
        variant().to_string()
    }
    fn description(&self) -> String {
        format!("plugin install test: {}", variant())
    }
    fn settings_schema(&self) -> String {
        String::new()
    }
    fn method_proto_map(&self) -> HashMap<String, Vec<u8>> {
        // "run" (the default method) with an empty MethodSchema, whose
        // protobuf encoding is empty: a single-method plugin taking raw bytes.
        HashMap::from([("run".to_string(), Vec::new())])
    }

    fn set_cancellation_token(&mut self, _token: CancelToken) {}

    async fn load(&mut self, _settings: Vec<u8>) -> Result<(), String> {
        Ok(())
    }

    async fn run(
        &mut self,
        _args: Vec<u8>,
        metadata: HashMap<String, String>,
        _using: Option<String>,
    ) -> (Result<Vec<u8>, String>, HashMap<String, String>) {
        (Ok(variant().as_bytes().to_vec()), metadata)
    }

    async fn run_stream(
        &mut self,
        _args: Vec<u8>,
        metadata: HashMap<String, String>,
        _using: Option<String>,
        _output: HighLevelSink,
    ) -> Result<HashMap<String, String>, String> {
        Ok(metadata)
    }
}

register_plugin_v2!(InstallTestPlugin, InstallTestPlugin);
