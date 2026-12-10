//! The rustls default provider is process-wide state, so this lives in its own
//! test binary: nothing else can have installed a provider before it runs.

use jobworkerp_base::test_process::free_port;
use jobworkerp_runner::jobworkerp::runner::grpc::GrpcRunnerSettings;
use jobworkerp_runner::jobworkerp::runner::grpc::grpc_runner_settings::TlsConfig;
use jobworkerp_runner::runner::grpc::common::GrpcConnection;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

#[tokio::test]
async fn custom_ca_tls_connection_installs_post_quantum_provider() {
    assert!(
        CryptoProvider::get_default().is_none(),
        "the test must start without a process default provider"
    );

    let CertifiedKey { cert, .. } =
        generate_simple_self_signed(vec!["localhost".to_string()]).expect("generate test CA");
    let ca_file = tempfile::NamedTempFile::new().expect("create CA file");
    std::fs::write(ca_file.path(), cert.pem()).expect("write CA file");

    let settings = GrpcRunnerSettings {
        host: "127.0.0.1".to_string(),
        // Nothing listens here, so the connection attempt fails fast.
        port: free_port() as u32,
        tls: true,
        connection_timeout: Some(1_000),
        tls_config: Some(TlsConfig {
            ca_cert_path: ca_file.path().to_string_lossy().into_owned(),
            server_name_override: "localhost".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = GrpcConnection::new().create(&settings).await;
    assert!(result.is_err(), "nothing listens on the port");

    let provider = CryptoProvider::get_default().expect("TLS setup must install a provider");
    let groups: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert!(
        groups.contains(&NamedGroup::X25519MLKEM768),
        "expected X25519MLKEM768 in {groups:?}"
    );
}
