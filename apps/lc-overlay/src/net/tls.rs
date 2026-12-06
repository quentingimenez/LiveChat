//! Politique TLS commune à l'appairage HTTP et au client WebSocket v2.
//!
//! Par défaut, toute URL de serveur doit être chiffrée (`https://` ou `wss://`).
//! Le legacy Electron tolérait un appairage HTTP puis rétrogradait
//! silencieusement la vérification TLS (`rejectUnauthorized: false`) ; ici la
//! dérogation est **explicite**, **journalisée** et **réservée aux builds de
//! développement** (`cfg!(debug_assertions)`), via
//! `LIVECHAT_INSECURE_TLS=1`. Un build release ignore cette variable : le jeton
//! overlay ne peut donc jamais être échangé en clair dans un binaire distribué.
//!
//! Every connection of the overlay (WebSocket, REST, pairing, uploads, link
//! fetches) uses the one rustls policy of [`client_config`]: ring, TLS 1.3 and
//! 1.2, certificates checked by the OS store through rustls-platform-verifier
//! (so a root an antivirus or a company proxy installed is trusted, as by the
//! browser). TLS is never left to the OS itself: SChannel has no TLS 1.3 on
//! Windows 10, and the public host only accepts TLS 1.3.

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_platform_verifier::Verifier;

/// Variable d'environnement de dérogation TLS (développement uniquement).
pub(crate) const INSECURE_TLS_ENV: &str = "LIVECHAT_INSECURE_TLS";

/// Indique si la dérogation TLS est active.
///
/// La variable doit valoir `1`, `true`, `yes` ou `on` (insensible à la casse) et
/// le binaire doit être un build debug. Toute activation est journalisée en
/// avertissement pour laisser une trace exploitable.
pub(crate) fn insecure_tls_enabled() -> bool {
    let requested = match std::env::var(INSECURE_TLS_ENV) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    };
    if !requested {
        return false;
    }
    if !cfg!(debug_assertions) {
        tracing::warn!(
            variable = INSECURE_TLS_ENV,
            "dérogation TLS ignorée : les builds release exigent un certificat vérifié"
        );
        return false;
    }
    tracing::warn!(
        variable = INSECURE_TLS_ENV,
        "vérification TLS désactivée (développement uniquement) — ne pas utiliser en production"
    );
    true
}

/// Vérifie qu'un schéma d'URL est acceptable pour un canal porteur de jeton.
///
/// `allow_insecure` est injecté par les tests ; le code de production passe
/// `insecure_tls_enabled()`.
pub(crate) fn require_secure_scheme(
    scheme: &str,
    context: &str,
    allow_insecure: bool,
) -> Result<(), String> {
    match scheme {
        "https" | "wss" => Ok(()),
        "http" | "ws" if allow_insecure => {
            tracing::warn!(context, "schéma non chiffré accepté en développement");
            Ok(())
        }
        "http" | "ws" => Err(format!(
            "{context} non chiffré refusé : utilisez HTTPS/WSS (développement uniquement : {INSECURE_TLS_ENV}=1)"
        )),
        other => Err(format!("schéma {context} non supporté : {other}")),
    }
}

/// The rustls policy of every overlay connection, one per TLS mode, kept for
/// the whole process (the verifier is built once and TLS sessions resume).
///
/// `insecure` is the development derogation of [`insecure_tls_enabled`]: any
/// certificate is then accepted.
pub(crate) fn client_config(insecure: bool) -> Result<Arc<ClientConfig>, String> {
    static SECURE: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    static INSECURE: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let cached = if insecure { &INSECURE } else { &SECURE };
    cached
        .get_or_init(|| build_client_config(insecure).map(Arc::new))
        .clone()
}

/// A reqwest client builder that uses the policy of [`client_config`].
pub(crate) fn http_client_builder(insecure: bool) -> Result<reqwest::ClientBuilder, String> {
    let config = client_config(insecure)?;
    Ok(http_client_builder_with(&config))
}

fn http_client_builder_with(config: &ClientConfig) -> reqwest::ClientBuilder {
    reqwest::Client::builder().use_preconfigured_tls(config.clone())
}

fn build_client_config(insecure: bool) -> Result<ClientConfig, String> {
    let verifier: Arc<dyn ServerCertVerifier> = if insecure {
        Arc::new(AcceptAnyCertificate(crypto_provider()))
    } else {
        let verifier = Verifier::new(crypto_provider())
            .map_err(|error| format!("vérificateur de certificats indisponible : {error}"))?;
        Arc::new(verifier)
    };
    config_with_verifier(verifier)
}

/// The policy itself: ring, TLS 1.3 then 1.2, no client certificate. No ALPN:
/// the WebSocket upgrade and reqwest (HTTP/1.1 only here) both speak HTTP/1.1.
fn config_with_verifier(verifier: Arc<dyn ServerCertVerifier>) -> Result<ClientConfig, String> {
    Ok(ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|error| format!("politique TLS impossible : {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Development derogation: accepts any certificate for any name, but still
/// checks that the server holds the key of the certificate it sent.
#[derive(Debug)]
struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_schemes_are_always_accepted() {
        assert!(require_secure_scheme("https", "serverUrl", false).is_ok());
        assert!(require_secure_scheme("wss", "serverUrl", false).is_ok());
    }

    #[test]
    fn insecure_schemes_are_rejected_without_derogation() {
        let error = require_secure_scheme("http", "serverUrl", false).expect_err("refus http");
        assert!(
            error.contains("HTTPS"),
            "message explicite attendu: {error}"
        );
        assert!(error.contains(INSECURE_TLS_ENV));
        assert!(require_secure_scheme("ws", "serverUrl", false).is_err());
    }

    #[test]
    fn insecure_schemes_are_accepted_with_derogation() {
        assert!(require_secure_scheme("http", "serverUrl", true).is_ok());
        assert!(require_secure_scheme("ws", "serverUrl", true).is_ok());
    }

    #[test]
    fn unsupported_scheme_is_rejected() {
        assert!(require_secure_scheme("ftp", "serverUrl", false).is_err());
    }
}

/// Real handshakes against a local server that allows a single TLS version:
/// the TLS 1.3-only server is the public host's setting, which SChannel could
/// not reach on Windows 10.
#[cfg(test)]
mod connections {
    use std::net::SocketAddr;

    use rustls::version::{TLS12, TLS13};
    use rustls::ProtocolVersion;
    use rustls_platform_verifier::Verifier;
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::Connector;

    use super::*;
    use crate::net::test_support::{serve_tls_once, test_pki, TestPki, TlsService};

    /// The shared policy, with the OS verifier also trusting the test authority.
    fn trusting(pki: &TestPki) -> ClientConfig {
        let verifier = Verifier::new_with_extra_roots([pki.authority.clone()], crypto_provider())
            .expect("vérificateur avec l'autorité de test");
        config_with_verifier(Arc::new(verifier)).expect("politique TLS")
    }

    async fn websocket(config: Arc<ClientConfig>, address: SocketAddr) -> Result<(), String> {
        let socket = TcpStream::connect(address)
            .await
            .map_err(|error| error.to_string())?;
        let request = format!("wss://localhost:{}/", address.port())
            .into_client_request()
            .map_err(|error| error.to_string())?;
        tokio_tungstenite::client_async_tls_with_config(
            request,
            socket,
            None,
            Some(Connector::Rustls(config)),
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    async fn https_get(
        builder: reqwest::ClientBuilder,
        address: SocketAddr,
    ) -> Result<String, String> {
        let client = builder
            .resolve("localhost", address)
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .get(format!("https://localhost:{}/", address.port()))
            .send()
            .await
            .map_err(|error| format!("{error:?}"))?;
        response.text().await.map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn websocket_negotiates_tls13_with_a_tls13_only_server() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::WebSocket).await;
        websocket(Arc::new(trusting(&pki)), address)
            .await
            .expect("handshake WebSocket en TLS 1.3");
        assert_eq!(
            negotiated.await.ok().flatten(),
            Some(ProtocolVersion::TLSv1_3)
        );
    }

    #[tokio::test]
    async fn websocket_still_negotiates_tls12_with_a_tls12_only_server() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS12, TlsService::WebSocket).await;
        websocket(Arc::new(trusting(&pki)), address)
            .await
            .expect("handshake WebSocket en TLS 1.2");
        assert_eq!(
            negotiated.await.ok().flatten(),
            Some(ProtocolVersion::TLSv1_2)
        );
    }

    #[tokio::test]
    async fn secure_websocket_rejects_a_certificate_the_os_does_not_trust() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::WebSocket).await;
        let error = websocket(client_config(false).expect("politique TLS"), address)
            .await
            .expect_err("certificat inconnu refusé");
        assert!(
            error.to_lowercase().contains("certificate"),
            "erreur de certificat attendue : {error}"
        );
        assert_eq!(negotiated.await.ok().flatten(), None);
    }

    #[tokio::test]
    async fn insecure_websocket_accepts_a_self_signed_certificate() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::WebSocket).await;
        websocket(client_config(true).expect("politique TLS"), address)
            .await
            .expect("dérogation de développement");
        assert_eq!(
            negotiated.await.ok().flatten(),
            Some(ProtocolVersion::TLSv1_3)
        );
    }

    #[tokio::test]
    async fn https_client_checks_certificates_with_the_shared_policy() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::Http).await;
        let body = https_get(http_client_builder_with(&trusting(&pki)), address)
            .await
            .expect("GET HTTPS en TLS 1.3");
        assert_eq!(body, "ok");
        assert_eq!(
            negotiated.await.ok().flatten(),
            Some(ProtocolVersion::TLSv1_3)
        );
    }

    #[tokio::test]
    async fn secure_https_client_rejects_a_certificate_the_os_does_not_trust() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::Http).await;
        let error = https_get(http_client_builder(false).expect("client"), address)
            .await
            .expect_err("certificat inconnu refusé");
        assert!(
            error.to_lowercase().contains("certificate"),
            "erreur de certificat attendue : {error}"
        );
        assert_eq!(negotiated.await.ok().flatten(), None);
    }

    #[tokio::test]
    async fn insecure_https_client_accepts_a_self_signed_certificate() {
        let pki = test_pki();
        let (address, negotiated) = serve_tls_once(&pki, &TLS13, TlsService::Http).await;
        let body = https_get(http_client_builder(true).expect("client"), address)
            .await
            .expect("dérogation de développement");
        assert_eq!(body, "ok");
        assert_eq!(
            negotiated.await.ok().flatten(),
            Some(ProtocolVersion::TLSv1_3)
        );
    }
}
