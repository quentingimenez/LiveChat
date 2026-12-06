//! A tiny HTTP server for the `net` tests: one connection per request, one
//! response computed from the path. Shared so the artwork and media download
//! suites exercise the same server instead of two copies that drift apart.
//!
//! Also a one-shot TLS server (WebSocket or HTTP) restricted to one TLS
//! version, with a throwaway certificate authority, for the `tls` tests.

use std::net::SocketAddr;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ProtocolVersion, ServerConfig, SupportedProtocolVersion};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

pub(crate) fn http_response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let mut response = head.into_bytes();
    response.extend_from_slice(body);
    response
}

pub(crate) fn redirect(location: &str) -> Vec<u8> {
    http_response("302 Found", &[("location", location)], b"")
}

/// Serves each request on its own connection with the response `reply`
/// computes from the path.
pub(crate) async fn serve(
    mut reply: impl FnMut(&str) -> Vec<u8> + Send + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("écoute");
    let address = listener.local_addr().expect("adresse");
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_head(&mut socket).await;
            let head = String::from_utf8_lossy(&request);
            let path = head
                .split_whitespace()
                .nth(1)
                .map(str::to_string)
                .unwrap_or_else(|| "/".to_string());
            if socket.write_all(&reply(&path)).await.is_err() {
                return;
            }
        }
    });
    (format!("http://{address}"), task)
}

/// Reads an HTTP request up to the end of its head.
async fn read_head(socket: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let read = match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    request
}

/// Throwaway certificate authority and a `localhost` server certificate it
/// signed. No OS store trusts the authority.
pub(crate) struct TestPki {
    pub(crate) authority: CertificateDer<'static>,
    server: CertificateDer<'static>,
    server_key: Vec<u8>,
}

pub(crate) fn test_pki() -> TestPki {
    let now = time::OffsetDateTime::now_utc();
    let validity = time::Duration::days(1);

    let authority_key = KeyPair::generate().expect("clé de l'autorité");
    let mut authority_params = CertificateParams::new(Vec::<String>::new()).expect("autorité");
    authority_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    authority_params
        .distinguished_name
        .push(DnType::CommonName, "LiveChat test authority");
    authority_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    authority_params.not_before = now - validity;
    authority_params.not_after = now + validity;
    let authority = authority_params
        .self_signed(&authority_key)
        .expect("autorité signée");
    let issuer = Issuer::new(authority_params, authority_key);

    let server_key = KeyPair::generate().expect("clé du serveur");
    let mut server_params =
        CertificateParams::new(vec!["localhost".to_string()]).expect("certificat serveur");
    server_params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server_params.not_before = now - validity;
    server_params.not_after = now + validity;
    let server = server_params
        .signed_by(&server_key, &issuer)
        .expect("certificat serveur signé");

    TestPki {
        authority: authority.der().clone(),
        server: server.der().clone(),
        server_key: server_key.serialize_der(),
    }
}

/// GETs a one-shot TLS 1.3 server with a certificate no OS trusts and returns
/// the body (`ok`): only a client with the development TLS derogation of the
/// shared policy gets through.
pub(crate) async fn get_from_untrusted_tls13_server(
    client: &reqwest::Client,
) -> Result<String, String> {
    let pki = test_pki();
    let (address, _negotiated) =
        serve_tls_once(&pki, &rustls::version::TLS13, TlsService::Http).await;
    let response = client
        .get(format!("https://{address}/"))
        .send()
        .await
        .map_err(|error| format!("{error:?}"))?;
    response.text().await.map_err(|error| error.to_string())
}

/// What the one-shot TLS server speaks once the handshake is done.
pub(crate) enum TlsService {
    WebSocket,
    Http,
}

/// Accepts one TLS connection on 127.0.0.1, allowing only `version`, then
/// serves `service` (`200 ok` for HTTP). The receiver gets the negotiated TLS
/// version, or `None` when the handshake failed.
pub(crate) async fn serve_tls_once(
    pki: &TestPki,
    version: &'static SupportedProtocolVersion,
    service: TlsService,
) -> (SocketAddr, oneshot::Receiver<Option<ProtocolVersion>>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.server_key.clone()));
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .expect("version TLS du serveur")
        .with_no_client_auth()
        .with_single_cert(vec![pki.server.clone(), pki.authority.clone()], key)
        .expect("certificat du serveur");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("écoute");
    let address = listener.local_addr().expect("adresse");
    let (report, negotiated) = oneshot::channel();
    tokio::spawn(async move {
        let Ok((socket, _)) = listener.accept().await else {
            let _ = report.send(None);
            return;
        };
        let mut stream = match acceptor.accept(socket).await {
            Ok(stream) => stream,
            Err(_) => {
                let _ = report.send(None);
                return;
            }
        };
        let _ = report.send(stream.get_ref().1.protocol_version());
        match service {
            TlsService::WebSocket => drop(tokio_tungstenite::accept_async(stream).await),
            TlsService::Http => {
                read_head(&mut stream).await;
                let response = http_response("200 OK", &[], b"ok");
                if stream.write_all(&response).await.is_ok() {
                    drop(stream.shutdown().await);
                }
            }
        }
    });
    (address, negotiated)
}
