use bytes::Bytes;

/// TLS connection metadata.
/// Available as a request extension.
#[derive(Clone, Debug)]
pub struct TlsConnectionInfo {
    pub(crate) peer_certificates: Vec<Bytes>,
}

impl TlsConnectionInfo {
    /// Certificate provided by the client for mutual TLS authentication, if there is any.
    /// Encoded as ASN.1 DER.
    ///
    /// **Warning**: Only populated when using `rustls`.
    pub fn peer_certificate(&self) -> Option<Bytes> {
        self.peer_certificates.first().cloned()
    }
}
