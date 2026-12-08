// Every TLS client and server here, including those inside async-nats, reqwest and the OIDC
// client, uses the process-wide rustls provider. aws-lc-rs is the only one compiled in. It
// offers the X25519MLKEM768 post-quantum hybrid key exchange first and falls back to
// classical groups for peers without it.
pub fn install() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

// reqwest without its ring feature panics with "No provider set" when no process default exists.
pub fn http_client() -> reqwest::ClientBuilder {
    install();
    reqwest::Client::builder()
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefers_post_quantum_key_exchange() {
        super::install();
        let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
        assert_eq!(
            provider.kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert_eq!(
            config.crypto_provider().kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }
}
