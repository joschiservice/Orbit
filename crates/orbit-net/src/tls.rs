//! Mutual TLS with self-signed ed25519 device certificates.
//!
//! Every device presents a self-signed X.509 certificate whose subject public key is
//! its ed25519 [`DeviceKey`]. Trust is not derived from the certificate chain but from
//! the key itself: the verifiers below accept any well-formed ed25519 certificate,
//! verify the TLS 1.3 handshake signature against the certificate's key (proving the
//! peer holds the private key) and expose the peer [`DeviceId`]. Authorization
//! (enrolled or not) happens afterwards in the server.

use orbit_core::{DeviceId, DeviceKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme,
};
use std::sync::Arc;

/// SNI name used on every connection (certificates are not bound to host names).
pub const SERVER_NAME: &str = "orbit";

/// Certificate + key for one device.
pub struct DeviceCert {
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
}

impl Clone for DeviceCert {
    fn clone(&self) -> Self {
        DeviceCert {
            cert: self.cert.clone(),
            key: self.key.clone_key(),
        }
    }
}

/// Create the self-signed certificate for a device key.
pub fn device_cert(key: &DeviceKey) -> anyhow::Result<DeviceCert> {
    let pkcs8 = key.pkcs8_der();
    let kp = rcgen::KeyPair::try_from(pkcs8.as_slice())?;
    let mut params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()])?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(
        rcgen::DnType::CommonName,
        format!("orbit-device {}", key.id()),
    );
    // Long validity: identity is the key, rotation happens by re-enrollment.
    params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    params.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let cert = params.self_signed(&kp)?;
    Ok(DeviceCert {
        cert: cert.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)),
    })
}

/// Extract the DeviceId (base64url ed25519 public key) from a certificate.
pub fn device_id_from_cert(cert: &[u8]) -> Result<DeviceId, TlsError> {
    let (_, parsed) = x509_parser::parse_x509_certificate(cert)
        .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
    let spki = parsed.public_key();
    // OID 1.3.101.112 = id-Ed25519
    if spki.algorithm.algorithm.to_id_string() != "1.3.101.112" {
        return Err(TlsError::InvalidCertificate(CertificateError::Other(
            rustls::OtherError(Arc::new(NotEd25519)),
        )));
    }
    let bytes: [u8; 32] = spki
        .subject_public_key
        .data
        .as_ref()
        .try_into()
        .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
    Ok(DeviceId::from_public_bytes(&bytes))
}

#[derive(Debug)]
struct NotEd25519;
impl std::fmt::Display for NotEd25519 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("certificate key is not ed25519")
    }
}
impl std::error::Error for NotEd25519 {}

fn verify_handshake(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, TlsError> {
    if dss.scheme != SignatureScheme::ED25519 {
        return Err(TlsError::PeerMisbehaved(
            rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
        ));
    }
    let id = device_id_from_cert(cert)?;
    if id.verify(message, dss.signature()) {
        Ok(HandshakeSignatureValid::assertion())
    } else {
        Err(TlsError::InvalidCertificate(CertificateError::BadSignature))
    }
}

/// Client side: accepts any ed25519 server cert, optionally pinned to a DeviceId.
#[derive(Debug)]
pub struct OrbitServerVerifier {
    pub expected: Option<DeviceId>,
}

impl ServerCertVerifier for OrbitServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let id = device_id_from_cert(end_entity)?;
        if let Some(expected) = &self.expected {
            if &id != expected {
                return Err(TlsError::InvalidCertificate(
                    CertificateError::NotValidForName,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_handshake(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Server side: requires a client cert, accepts any ed25519 one.
#[derive(Debug)]
pub struct OrbitClientVerifier;

impl ClientCertVerifier for OrbitClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        device_id_from_cert(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_handshake(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub(crate) fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(std::time::Duration::from_secs(10)));
    t.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(std::time::Duration::from_secs(30)).expect("idle timeout"),
    ));
    t.max_concurrent_bidi_streams(1024u32.into());
    t.max_concurrent_uni_streams(0u32.into());
    Arc::new(t)
}

pub(crate) fn server_config(cert: &DeviceCert) -> anyhow::Result<quinn::ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(OrbitClientVerifier))
        .with_single_cert(vec![cert.cert.clone()], cert.key.clone_key())?;
    tls.alpn_protocols = vec![orbit_proto::ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

pub(crate) fn client_config(
    cert: &DeviceCert,
    expected: Option<DeviceId>,
) -> anyhow::Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(OrbitServerVerifier { expected }))
        .with_client_auth_cert(vec![cert.cert.clone()], cert.key.clone_key())?;
    tls.alpn_protocols = vec![orbit_proto::ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

/// DeviceId of the remote side of an established connection.
pub fn peer_device_id(conn: &quinn::Connection) -> Option<DeviceId> {
    let certs = conn
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    device_id_from_cert(certs.first()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_roundtrip_device_id() {
        let key = DeviceKey::generate();
        let c = device_cert(&key).unwrap();
        assert_eq!(device_id_from_cert(&c.cert).unwrap(), key.id());
    }
}
