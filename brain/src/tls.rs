//! The one TLS setup: rustls with the ring provider and the OS trust store
//! (rustls-platform-verifier), shared by reqwest and tokio-tungstenite.

use std::sync::{Arc, LazyLock, Once};

use rustls_platform_verifier::BuilderVerifierExt;

use crate::error::{Error, Result};

/// Install ring as the process-wide rustls provider. Call before building
/// any client; safe to call many times.
pub fn install_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err: a provider is already installed, which is fine.
        let _ = provider().install_default();
    });
}

/// ring, chosen over aws-lc-rs to keep the C/asm build small. rustls marks
/// it deprecated because it has no post-quantum key exchange.
#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Client config for `wss://`: the OS verifies the server certificate.
pub fn client_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: LazyLock<std::result::Result<Arc<rustls::ClientConfig>, String>> = LazyLock::new(|| {
        install_provider();
        rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .and_then(|b| b.with_platform_verifier())
            .map(|b| Arc::new(b.with_no_client_auth()))
            .map_err(|e| e.to_string())
    });
    CONFIG.clone().map_err(|e| Error::provider(format!("TLS setup failed: {e}")))
}

/// The tokio-tungstenite connector for [`client_config`].
pub fn ws_connector() -> Result<tokio_tungstenite::Connector> {
    Ok(tokio_tungstenite::Connector::Rustls(client_config()?))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ring_provider_and_platform_roots() {
        super::install_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        assert!(super::client_config().is_ok());
    }
}
