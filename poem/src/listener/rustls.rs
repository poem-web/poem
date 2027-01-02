use std::{collections::HashMap, sync::Arc};

use bytes::Bytes;
use futures_util::{
    FutureExt, Stream, StreamExt,
    future::BoxFuture,
    stream::{BoxStream, Chain, Pending},
};
use http::{Extensions, uri::Scheme};
use tokio::io::{Error as IoError, Result as IoResult};
use tokio_rustls::{
    rustls::{
        ConfigBuilder, DEFAULT_VERSIONS, RootCertStore, ServerConfig, SupportedProtocolVersion,
        WantsVerifier,
        crypto::{CryptoProvider, aws_lc_rs, aws_lc_rs::sign::any_supported_type},
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier},
        sign::CertifiedKey,
    },
    server::TlsStream,
};

use crate::{
    listener::{Acceptor, IntoTlsConfigStream, Listener},
    web::{LocalAddr, RemoteAddr, TlsConnectionInfo},
};

#[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
enum TlsClientAuth {
    Off,
    Optional(Vec<u8>),
    Required(Vec<u8>),
}

/// Rustls certificate
#[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
#[derive(Default)]
pub struct RustlsCertificate {
    cert: Vec<u8>,
    key: Vec<u8>,
    ocsp_resp: Vec<u8>,
}

impl RustlsCertificate {
    /// Create a [`RustlsCertificate`] object.
    #[inline]
    pub fn new() -> Self {
        Default::default()
    }

    /// Sets the certificates.
    #[must_use]
    pub fn cert(mut self, cert: impl Into<Vec<u8>>) -> Self {
        self.cert = cert.into();
        self
    }

    /// Sets the private key.
    #[must_use]
    pub fn key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.key = key.into();
        self
    }

    /// Sets the DER-encoded OCSP response.
    #[must_use]
    pub fn ocsp_resp(mut self, ocsp_resp: impl Into<Vec<u8>>) -> Self {
        self.ocsp_resp = ocsp_resp.into();
        self
    }
}

impl RustlsCertificate {
    fn create_certificate_key(&self) -> IoResult<CertifiedKey> {
        let cert = CertificateDer::pem_slice_iter(self.cert.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| IoError::other("failed to parse tls certificates"))?;
        let priv_key = PrivateKeyDer::from_pem_slice(self.key.as_slice())
            .map_err(|_| IoError::other("failed to parse tls private keys"))?;

        let key =
            any_supported_type(&priv_key).map_err(|_| IoError::other("invalid private key"))?;

        Ok(CertifiedKey {
            cert,
            key,
            ocsp: if !self.ocsp_resp.is_empty() {
                Some(self.ocsp_resp.clone())
            } else {
                None
            },
        })
    }
}

/// Rustls Config.
#[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
pub struct RustlsConfig {
    certificates: HashMap<String, RustlsCertificate>,
    fallback: Option<RustlsCertificate>,
    client_auth: TlsClientAuth,
    versions: Vec<&'static SupportedProtocolVersion>,
}

impl Default for RustlsConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl RustlsConfig {
    /// Create a new tls config object.
    pub fn new() -> Self {
        Self {
            certificates: HashMap::new(),
            fallback: Default::default(),
            client_auth: TlsClientAuth::Off,
            versions: DEFAULT_VERSIONS.to_vec(),
        }
    }

    /// Sets the certificates.
    ///
    /// Retained in Poem 4 and scheduled for removal in Poem 5. Use
    /// [`RustlsConfig::fallback`] with [`RustlsCertificate::cert`] instead.
    #[deprecated = "replaced by `RustlsConfig::fallback`"]
    #[must_use]
    pub fn cert(mut self, cert: impl Into<Vec<u8>>) -> Self {
        match &mut self.fallback {
            Some(fallback) => fallback.cert = cert.into(),
            None => {
                self.fallback = Some(RustlsCertificate {
                    cert: cert.into(),
                    ..Default::default()
                })
            }
        }
        self
    }

    /// Sets the private key.
    ///
    /// Retained in Poem 4 and scheduled for removal in Poem 5. Use
    /// [`RustlsConfig::fallback`] with [`RustlsCertificate::key`] instead.
    #[deprecated = "replaced by `RustlsConfig::fallback`"]
    #[must_use]
    pub fn key(mut self, key: impl Into<Vec<u8>>) -> Self {
        match &mut self.fallback {
            Some(fallback) => fallback.key = key.into(),
            None => {
                self.fallback = Some(RustlsCertificate {
                    key: key.into(),
                    ..Default::default()
                })
            }
        }
        self
    }

    /// Sets the DER-encoded OCSP response.
    ///
    /// Retained in Poem 4 and scheduled for removal in Poem 5. Use
    /// [`RustlsConfig::fallback`] with [`RustlsCertificate::ocsp_resp`]
    /// instead.
    #[deprecated = "replaced by `RustlsConfig::fallback`"]
    #[must_use]
    pub fn ocsp_resp(mut self, ocsp_resp: impl Into<Vec<u8>>) -> Self {
        match &mut self.fallback {
            Some(fallback) => fallback.ocsp_resp = ocsp_resp.into(),
            None => {
                self.fallback = Some(RustlsCertificate {
                    ocsp_resp: ocsp_resp.into(),
                    ..Default::default()
                })
            }
        }
        self
    }

    /// If the certificate corresponding to the SNI name is not found, it will
    /// fall back to this certificate.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use poem::listener::{Listener, RustlsCertificate, RustlsConfig, TcpListener};
    ///
    /// # let cert_bytes: Vec<u8> = todo!();
    /// # let key_bytes: Vec<u8> = todo!();
    ///
    /// let config =
    ///     RustlsConfig::new().fallback(RustlsCertificate::new().cert(cert_bytes).key(key_bytes));
    /// let listener = TcpListener::bind("0.0.0.0:3000").rustls(config);
    /// ```
    pub fn fallback(mut self, certificate: RustlsCertificate) -> Self {
        self.fallback = Some(certificate);
        self
    }

    /// Add a new certificate to be used for the given SNI `name`.
    pub fn certificate(mut self, name: impl Into<String>, certificate: RustlsCertificate) -> Self {
        self.certificates.insert(name.into(), certificate);
        self
    }

    /// Sets the trust anchor for optional client authentication.
    #[must_use]
    pub fn client_auth_optional(mut self, trust_anchor: impl Into<Vec<u8>>) -> Self {
        self.client_auth = TlsClientAuth::Optional(trust_anchor.into());
        self
    }

    /// Sets the trust anchor for required client authentication.
    #[must_use]
    pub fn client_auth_required(mut self, trust_anchor: impl Into<Vec<u8>>) -> Self {
        self.client_auth = TlsClientAuth::Required(trust_anchor.into());
        self
    }

    /// Sets the supported TLS protocol versions.
    ///
    /// By default, rustls's default versions (TLS 1.2 and TLS 1.3) are enabled.
    /// This setting applies to this listener even if other dependencies enable
    /// additional protocol versions through Cargo features.
    ///
    /// An empty list, or versions incompatible with the process's crypto
    /// provider, causes an error when the configuration is loaded. A streamed
    /// invalid configuration is ignored, keeping the last valid configuration.
    ///
    /// # Example
    ///
    /// ```
    /// use poem::listener::RustlsConfig;
    /// use tokio_rustls::rustls::version::TLS13;
    ///
    /// let config = RustlsConfig::new().versions(&[&TLS13]);
    /// ```
    #[must_use]
    pub fn versions(mut self, versions: &[&'static SupportedProtocolVersion]) -> Self {
        self.versions = versions.to_vec();
        self
    }

    fn create_server_config(&self) -> IoResult<ServerConfig> {
        let fallback = self
            .fallback
            .as_ref()
            .map(|fallback| fallback.create_certificate_key())
            .transpose()?
            .map(Arc::new);
        let mut certificate_keys = HashMap::with_capacity(self.certificates.len());

        for (name, certificate) in &self.certificates {
            certificate_keys.insert(
                name.clone(),
                Arc::new(certificate.create_certificate_key()?),
            );
        }

        let builder = make_server_config_builder(&self.versions)?;
        let builder = match &self.client_auth {
            TlsClientAuth::Off => builder.with_no_client_auth(),
            TlsClientAuth::Optional(trust_anchor) => {
                let verifier =
                    WebPkiClientVerifier::builder(read_trust_anchor(trust_anchor)?.into())
                        .allow_unauthenticated()
                        .build()
                        .map_err(IoError::other)?;
                builder.with_client_cert_verifier(verifier)
            }
            TlsClientAuth::Required(trust_anchor) => {
                let verifier =
                    WebPkiClientVerifier::builder(read_trust_anchor(trust_anchor)?.into())
                        .build()
                        .map_err(IoError::other)?;
                builder.with_client_cert_verifier(verifier)
            }
        };

        let mut server_config = builder.with_cert_resolver(Arc::new(ResolveServerCert {
            certificate_keys,
            fallback,
        }));
        server_config.alpn_protocols = vec!["h2".into(), "http/1.1".into()];

        Ok(server_config)
    }
}

// A port of CryptoProvider::get_default_or_install_from_crate_features while
// always use aws_lc_rs as the default provider.
fn make_server_config_builder(
    versions: &[&'static SupportedProtocolVersion],
) -> IoResult<ConfigBuilder<ServerConfig, WantsVerifier>> {
    if CryptoProvider::get_default().is_none() {
        let provider = aws_lc_rs::default_provider();
        let _ = provider.install_default();
    }

    // SAFETY: `CryptoProvider::get_default()` must be non-null at this point
    let provider = CryptoProvider::get_default().unwrap();

    ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|err| IoError::new(std::io::ErrorKind::InvalidInput, err))
}

fn read_trust_anchor(trust_anchor: &[u8]) -> IoResult<RootCertStore> {
    let mut store = RootCertStore::empty();
    for der in CertificateDer::pem_slice_iter(trust_anchor) {
        let der = der.map_err(|err| IoError::other(err.to_string()))?;
        store
            .add(der)
            .map_err(|err| IoError::other(err.to_string()))?;
    }
    Ok(store)
}

impl<T> IntoTlsConfigStream<RustlsConfig> for T
where
    T: Stream<Item = RustlsConfig> + Send + 'static,
{
    type Stream = Self;

    fn into_stream(self) -> IoResult<Self::Stream> {
        Ok(self)
    }
}

impl IntoTlsConfigStream<RustlsConfig> for RustlsConfig {
    type Stream = futures_util::stream::Once<futures_util::future::Ready<RustlsConfig>>;

    fn into_stream(self) -> IoResult<Self::Stream> {
        let _ = self.create_server_config()?;
        Ok(futures_util::stream::once(futures_util::future::ready(
            self,
        )))
    }
}

/// A wrapper around an underlying listener which implements the TLS or SSL
/// protocol with [`rustls`](https://crates.io/crates/rustls).
///
/// NOTE: You cannot create it directly and should use the
/// [`rustls`](Listener::rustls) method to create it, because
/// it needs to wrap an underlying listener.
#[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
pub struct RustlsListener<T, S> {
    inner: T,
    config_stream: S,
}

impl<T, S> RustlsListener<T, S>
where
    T: Listener,
    S: IntoTlsConfigStream<RustlsConfig>,
{
    pub(crate) fn new(inner: T, config_stream: S) -> Self {
        Self {
            inner,
            config_stream,
        }
    }
}

impl<T: Listener, S: IntoTlsConfigStream<RustlsConfig>> Listener for RustlsListener<T, S> {
    type Acceptor = RustlsAcceptor<T::Acceptor, BoxStream<'static, RustlsConfig>>;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        Ok(RustlsAcceptor::new(
            self.inner.into_acceptor().await?,
            self.config_stream.into_stream()?.boxed(),
        ))
    }
}

/// A TLS or SSL protocol acceptor with [`rustls`](https://crates.io/crates/rustls).
#[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
pub struct RustlsAcceptor<T, S> {
    inner: T,
    config_stream: Chain<S, Pending<RustlsConfig>>,
    current_tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
}

impl<T, S> RustlsAcceptor<T, S>
where
    S: Stream<Item = RustlsConfig> + Send + Unpin + 'static,
{
    pub(crate) fn new(inner: T, config_stream: S) -> Self {
        RustlsAcceptor {
            inner,
            config_stream: config_stream.chain(futures_util::stream::pending()),
            current_tls_acceptor: None,
        }
    }
}

impl<T, S> Acceptor for RustlsAcceptor<T, S>
where
    S: Stream<Item = RustlsConfig> + Send + Unpin + 'static,
    T: Acceptor,
{
    type Io = TlsStream<T::Io>;
    type EstablishFut = BoxFuture<'static, IoResult<(Self::Io, Scheme, Extensions)>>;

    fn local_addr(&self) -> Vec<LocalAddr> {
        self.inner.local_addr()
    }

    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        loop {
            tokio::select! {
                res = self.config_stream.next() => {
                    if let Some(tls_config) = res {
                        match tls_config.create_server_config() {
                            Ok(server_config) => {
                                if self.current_tls_acceptor.is_some() {
                                    tracing::info!("tls config changed.");
                                } else {
                                    tracing::info!("tls config loaded.");
                                }
                                self.current_tls_acceptor = Some(tokio_rustls::TlsAcceptor::from(Arc::new(server_config)));

                            },
                            Err(err) => tracing::error!(error = %err, "invalid tls config."),
                        }
                    } else {
                        unreachable!()
                    }
                }
                res = self.inner.accept() => {
                    let (local_addr, remote_addr, establish_inner) = res?;
                    let tls_acceptor = match &self.current_tls_acceptor {
                        Some(tls_acceptor) => tls_acceptor.clone(),
                        None => return Err(IoError::other("no valid tls config.")),
                    };

                    let establish = async move {
                        let (stream, _, mut extensions) = establish_inner.await?;
                        let stream = tls_acceptor.accept(stream).await?;
                        let peer_certs = stream.get_ref().1.peer_certificates().unwrap_or_default();
                        let tls_conn_info = TlsConnectionInfo {
                            peer_certificates: peer_certs.iter().map(|cert| Bytes::copy_from_slice(cert)).collect()
                        };
                        extensions.insert(tls_conn_info);
                        Ok((stream, Scheme::HTTPS, extensions))
                    }.boxed();

                    return Ok((local_addr, remote_addr, establish));
                }
            }
        }
    }
}

#[derive(Debug)]
struct ResolveServerCert {
    certificate_keys: HashMap<String, Arc<CertifiedKey>>,
    fallback: Option<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for ResolveServerCert {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        client_hello
            .server_name()
            .and_then(|name| self.certificate_keys.get(name).cloned())
            .or_else(|| self.fallback.clone())
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };
    use tokio_rustls::rustls::{ClientConfig, pki_types::ServerName};

    use super::*;
    use crate::listener::TcpListener;

    #[tokio::test]
    async fn tls_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").rustls(
            RustlsConfig::new().fallback(
                RustlsCertificate::new()
                    .cert(include_bytes!("certs/cert1.pem").as_ref())
                    .key(include_bytes!("certs/key1.pem").as_ref()),
            ),
        );
        let mut acceptor = listener.into_acceptor().await.unwrap();
        let local_addr = acceptor.local_addr().pop().unwrap();

        tokio::spawn(async move {
            let config = ClientConfig::builder()
                .with_root_certificates(
                    read_trust_anchor(include_bytes!("certs/chain1.pem")).unwrap(),
                )
                .with_no_client_auth();

            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let domain = ServerName::try_from("testserver.com").unwrap();
            let stream = TcpStream::connect(*local_addr.as_socket_addr().unwrap())
                .await
                .unwrap();
            let mut stream = connector.connect(domain, stream).await.unwrap();
            stream.write_i32(10).await.unwrap();
        });

        let (_, _, establish) = acceptor.accept().await.unwrap();
        let (mut stream, _, _) = establish.await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 10);
    }

    async fn negotiate_version(
        config: RustlsConfig,
        client_version: &'static tokio_rustls::rustls::SupportedProtocolVersion,
    ) -> (
        IoResult<tokio_rustls::rustls::ProtocolVersion>,
        IoResult<()>,
    ) {
        let config = config.fallback(
            RustlsCertificate::new()
                .cert(include_bytes!("certs/cert1.pem").as_ref())
                .key(include_bytes!("certs/key1.pem").as_ref()),
        );
        let server =
            tokio_rustls::TlsAcceptor::from(Arc::new(config.create_server_config().unwrap()));
        let client = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_protocol_versions(&[client_version])
            .unwrap()
            .with_root_certificates(read_trust_anchor(include_bytes!("certs/chain1.pem")).unwrap())
            .with_no_client_auth();
        let client = tokio_rustls::TlsConnector::from(Arc::new(client));
        let (server_io, client_io) = tokio::io::duplex(65536);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let mut stream = server.accept(server_io).await?;
                    stream.write_i32(10).await?;
                    Ok(stream.get_ref().1.protocol_version().unwrap())
                },
                async {
                    let domain = ServerName::try_from("testserver.com").unwrap();
                    let mut stream = client.connect(domain, client_io).await?;
                    assert_eq!(stream.read_i32().await?, 10);
                    Ok(())
                }
            )
        })
        .await
        .expect("TLS handshake timed out")
    }

    #[tokio::test]
    async fn default_tls_versions() {
        use tokio_rustls::rustls::version::{TLS12, TLS13};
        for version in [&TLS12, &TLS13] {
            let (server, client) = negotiate_version(RustlsConfig::new(), version).await;
            assert_eq!(server.unwrap(), version.version);
            client.unwrap();
        }
    }

    #[tokio::test]
    async fn restricted_tls_versions() {
        use tokio_rustls::rustls::version::{TLS12, TLS13};
        for server_version in [&TLS12, &TLS13] {
            for client_version in [&TLS12, &TLS13] {
                let (server, client) = negotiate_version(
                    RustlsConfig::new().versions(&[server_version]),
                    client_version,
                )
                .await;
                if server_version == client_version {
                    assert_eq!(server.unwrap(), server_version.version);
                    client.unwrap();
                } else {
                    assert!(server.is_err(), "server accepted a disabled TLS version");
                    assert!(client.is_err(), "client negotiated a disabled TLS version");
                }
            }
        }
    }

    #[test]
    fn empty_tls_versions_returns_error() {
        let result = RustlsConfig::new().versions(&[]).into_stream();
        assert!(matches!(result, Err(err) if err.kind() == std::io::ErrorKind::InvalidInput));
    }
    #[tokio::test]
    async fn invalid_reload_keeps_tls_versions() {
        use tokio_rustls::rustls::version::{TLS12, TLS13};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (loaded_tx, loaded_rx) = tokio::sync::oneshot::channel();
            let valid = RustlsConfig::new().versions(&[&TLS13]).fallback(
                RustlsCertificate::new()
                    .cert(include_bytes!("certs/cert1.pem").as_ref())
                    .key(include_bytes!("certs/key1.pem").as_ref()),
            );
            let configs = futures_util::stream::iter([valid, RustlsConfig::new().versions(&[])])
                .chain(futures_util::stream::once(async move {
                    // Polled after both configurations have been processed.
                    loaded_tx.send(()).unwrap();
                    futures_util::future::pending::<RustlsConfig>().await
                }));
            let mut acceptor = TcpListener::bind("127.0.0.1:0")
                .rustls(configs)
                .into_acceptor()
                .await
                .unwrap();
            let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
            let server = async {
                for expected_success in [true, false] {
                    let (_, _, establish) = acceptor.accept().await.unwrap();
                    let (mut stream, _, _) = establish.await.unwrap();
                    assert_eq!(stream.read_i32().await.is_ok(), expected_success);
                }
            };
            let client = async {
                loaded_rx.await.unwrap();
                for version in [&TLS13, &TLS12] {
                    let config = ClientConfig::builder_with_provider(Arc::new(
                        aws_lc_rs::default_provider(),
                    ))
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_root_certificates(
                        read_trust_anchor(include_bytes!("certs/chain1.pem")).unwrap(),
                    )
                    .with_no_client_auth();
                    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
                    let domain = ServerName::try_from("testserver.com").unwrap();
                    let stream = TcpStream::connect(addr).await.unwrap();
                    let result = connector.connect(domain, stream).await;
                    if version == &TLS13 {
                        result.unwrap().write_i32(10).await.unwrap();
                    } else {
                        assert!(result.is_err(), "invalid reload re-enabled TLS 1.2");
                    }
                }
            };
            tokio::join!(server, client);
        })
        .await
        .expect("TLS reload test timed out");
    }
}
