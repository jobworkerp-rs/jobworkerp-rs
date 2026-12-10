/// Installs the process-wide rustls crypto provider before a runner sets up a
/// TLS client (Docker over TLS, gRPC).
///
/// Several dependencies enable both the `ring` and `aws-lc-rs` rustls backends,
/// so rustls cannot pick a default on its own: bollard panics without one and
/// tonic falls back to ring. aws-lc-rs is chosen because it supports the
/// post-quantum hybrid key exchange (X25519MLKEM768) that ring lacks.
///
/// Safe to call repeatedly: an already-installed provider is kept as is.
pub(crate) fn install_default_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;
    use rustls::crypto::CryptoProvider;

    #[test]
    fn installs_provider_with_post_quantum_key_exchange() {
        install_default_crypto_provider();

        let provider = CryptoProvider::get_default().expect("provider must be installed");
        let groups: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert!(
            groups.contains(&NamedGroup::X25519MLKEM768),
            "expected X25519MLKEM768 in {groups:?}"
        );
    }

    #[test]
    fn repeated_installation_keeps_the_first_provider() {
        install_default_crypto_provider();
        let first = CryptoProvider::get_default().expect("provider must be installed");

        install_default_crypto_provider();
        let second = CryptoProvider::get_default().expect("provider must be installed");

        assert!(std::sync::Arc::ptr_eq(first, second));
    }
}
