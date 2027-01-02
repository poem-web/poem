use std::{
    io::{Error as IoError, Result as IoResult},
    sync::{Arc, Weak},
    time::{Duration, UNIX_EPOCH},
};

use futures_util::{FutureExt, future::BoxFuture};
use http::{Extensions, uri::Scheme};
use rcgen::{
    CertificateParams, CustomExtension, DistinguishedName, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::aws_lc_rs::sign::any_ecdsa_type,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
        sign::CertifiedKey,
    },
    server::TlsStream,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::{
    listener::{
        Acceptor, Listener,
        acme::{
            AutoCert, ChallengeType, Http01TokensMap,
            client::AcmeClient,
            jose,
            resolver::{ACME_TLS_ALPN_NAME, ResolveServerCert},
        },
    },
    web::{LocalAddr, RemoteAddr},
};

pub(crate) async fn auto_cert_acceptor<T: Listener>(
    base_listener: T,
    cert_resolver: Arc<ResolveServerCert>,
    challenge_type: ChallengeType,
) -> IoResult<AutoCertAcceptor<T::Acceptor>> {
    let mut server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(cert_resolver);
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    if challenge_type == ChallengeType::TlsAlpn01 {
        server_config
            .alpn_protocols
            .push(ACME_TLS_ALPN_NAME.to_vec());
    }
    let acceptor = TlsAcceptor::from(Arc::new(server_config));
    Ok(AutoCertAcceptor {
        inner: base_listener.into_acceptor().await?,
        acceptor,
    })
}

/// A listener that uses the TLS cert provided by the cert resolver.
pub struct ResolvedCertListener<T> {
    inner: T,
    cert_resolver: Arc<ResolveServerCert>,
    challenge_type: ChallengeType,
}

impl<T> ResolvedCertListener<T> {
    /// Create a new `ResolvedCertListener`.
    pub fn new(
        inner: T,
        cert_resolver: Arc<ResolveServerCert>,
        challenge_type: ChallengeType,
    ) -> Self {
        Self {
            inner,
            cert_resolver,
            challenge_type,
        }
    }
}

impl<T: Listener> Listener for ResolvedCertListener<T> {
    type Acceptor = AutoCertAcceptor<T::Acceptor>;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        auto_cert_acceptor(self.inner, self.cert_resolver, self.challenge_type).await
    }
}

/// A wrapper around an underlying listener which implements the ACME.
pub struct AutoCertListener<T> {
    inner: T,
    auto_cert: AutoCert,
}

impl<T> AutoCertListener<T> {
    pub(crate) fn new(inner: T, auto_cert: AutoCert) -> Self {
        Self { inner, auto_cert }
    }
}

impl<T: Listener> Listener for AutoCertListener<T> {
    type Acceptor = AutoCertAcceptor<T::Acceptor>;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        let mut client = AcmeClient::try_new(
            &self.auto_cert.directory_url,
            self.auto_cert.contacts.clone(),
        )
        .await?;

        let (cache_certs, cert_key) = {
            let mut certs: Option<Vec<_>> = None;
            let mut key = None;

            if let Some(cache_cert) = &self.auto_cert.cache_cert {
                match CertificateDer::pem_slice_iter(cache_cert.as_slice())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| IoError::other(format!("invalid pem: {err}")))
                {
                    Ok(c) => certs = Some(c),
                    Err(err) => {
                        tracing::warn!("failed to parse cached tls certificates: {err}")
                    }
                };
            }

            if let Some(cache_key) = &self.auto_cert.cache_key {
                match PrivatePkcs8KeyDer::pem_slice_iter(cache_key.as_slice())
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(k) => key = k.into_iter().next(),
                    Err(err) => {
                        tracing::warn!("failed to parse cached private key: {err}")
                    }
                };
            }

            (certs, key)
        };

        let cert_resolver = Arc::new(ResolveServerCert::default());

        if let (Some(certs), Some(key)) = (cache_certs, cert_key) {
            let certs = certs.into_iter().collect::<Vec<_>>();

            let expires_at = match certs
                .first()
                .and_then(|cert| X509Certificate::from_der(cert.as_ref()).ok())
                .map(|(_, cert)| cert.validity().not_after.timestamp())
                .map(|timestamp| UNIX_EPOCH + Duration::from_secs(timestamp as u64))
            {
                Some(expires_at) => chrono::DateTime::<chrono::Utc>::from(expires_at).to_string(),
                None => "unknown".to_string(),
            };

            tracing::debug!(
                expires_at = expires_at.as_str(),
                "using cached tls certificates"
            );
            *cert_resolver.cert.write() = Some(Arc::new(CertifiedKey::new(
                certs,
                any_ecdsa_type(&PrivateKeyDer::Pkcs8(key)).unwrap(),
            )));
        }

        let weak_cert_resolver = Arc::downgrade(&cert_resolver);
        let challenge_type = self.auto_cert.challenge_type;
        let domains = self.auto_cert.domains;
        let keys_for_http01 = self.auto_cert.keys_for_http01;
        let cache_path = self.auto_cert.cache_path;
        tokio::spawn(async move {
            while let Some(cert_resolver) = Weak::upgrade(&weak_cert_resolver) {
                if cert_resolver.is_expired() {
                    match issue_cert(
                        &mut client,
                        &cert_resolver,
                        &domains,
                        challenge_type,
                        keys_for_http01.as_ref(),
                    )
                    .await
                    {
                        Ok(res) => {
                            *cert_resolver.cert.write() = Some(res.rustls_key);
                            if let Some(cache_path) = &cache_path {
                                let pkey_path = cache_path.join("key.pem");
                                tracing::debug!(path =% pkey_path.display(), "write private key to cache path");
                                if let Err(err) = std::fs::write(pkey_path, res.private_pem) {
                                    tracing::error!(error =% err, "failed to write key pem to cache dir");
                                }
                                let cert_path = cache_path.join("cert.pem");
                                tracing::debug!(path =% cert_path.display(), "write certificate to cache path");
                                if let Err(err) = std::fs::write(cert_path, res.public_pem) {
                                    tracing::error!(error =% err, "failed to write cert pem to cache dir");
                                }
                            }
                        }
                        Err(err) => {
                            tracing::error!(error =% err, "failed to issue certificate");
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(60 * 5)).await;
            }
        });
        auto_cert_acceptor(self.inner, cert_resolver, challenge_type).await
    }
}

/// A ACME acceptor.
pub struct AutoCertAcceptor<T> {
    inner: T,
    acceptor: TlsAcceptor,
}

impl<T: Acceptor> Acceptor for AutoCertAcceptor<T> {
    type Io = TlsStream<T::Io>;
    type EstablishFut = BoxFuture<'static, IoResult<(Self::Io, Scheme, Extensions)>>;

    fn local_addr(&self) -> Vec<LocalAddr> {
        self.inner.local_addr()
    }

    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        let (local_addr, remote_addr, establish_inner) = self.inner.accept().await?;

        let acceptor = self.acceptor.clone();

        let establish = async move {
            let (stream, _, extensions) = establish_inner.await?;
            let stream = acceptor.accept(stream).await?;
            Ok((stream, Scheme::HTTPS, extensions))
        }
        .boxed();

        Ok((local_addr, remote_addr, establish))
    }
}

fn gen_acme_cert(domain: &str, acme_hash: &[u8]) -> IoResult<CertifiedKey> {
    let mut params = CertificateParams::new(vec![domain.to_string()])
        .map_err(|err| IoError::other(format!("invalid acme certificate parameters: {err}")))?;
    params.custom_extensions = vec![CustomExtension::new_acme_identifier(acme_hash)];
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|err| IoError::other(format!("failed to generate acme key: {err}")))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| IoError::other(format!("failed to generate acme certificate: {err}")))?;
    let key = any_ecdsa_type(&PrivateKeyDer::Pkcs8(key_pair.serialize_der().into()))
        .map_err(|err| IoError::other(format!("invalid acme key: {err}")))?;
    Ok(CertifiedKey::new(vec![cert.der().clone()], key))
}

/// The result of [`issue_cert`] function.
pub struct IssueCertResult {
    pub private_pem: String,
    pub public_pem: Vec<u8>,
    pub rustls_key: Arc<CertifiedKey>,
}

/// Generate a new certificate via ACME protocol.  Returns the pub cert and
/// private key in PEM format, and the private key as a Rustls object.
///
/// It is up to the caller to make use of the returned certificate, this
/// function does nothing outside for the ACME protocol procedure.
pub async fn issue_cert<T: AsRef<str>>(
    client: &mut AcmeClient,
    resolver: &ResolveServerCert,
    domains: &[T],
    challenge_type: ChallengeType,
    keys_for_http01: Option<&Http01TokensMap>,
) -> IoResult<IssueCertResult> {
    tracing::debug!("issue certificate");
    let order_resp = client.new_order(domains).await?;

    // trigger challenge
    let mut valid = false;

    for i in 1..5 {
        let mut all_valid = true;

        for auth_url in &order_resp.authorizations {
            let resp = client.fetch_authorization(auth_url).await?;

            if resp.status == "valid" {
                continue;
            }

            all_valid = false;

            if resp.status == "pending" {
                let challenge = resp.find_challenge(challenge_type)?;

                match challenge_type {
                    ChallengeType::Http01 => {
                        if let Some(keys) = &keys_for_http01 {
                            let key_authorization =
                                jose::key_authorization(&client.key_pair, &challenge.token)?;
                            keys.insert(challenge.token.to_string(), key_authorization);
                        }
                    }
                    ChallengeType::TlsAlpn01 => {
                        let key_authorization_sha256 =
                            jose::key_authorization_sha256(&client.key_pair, &challenge.token)?;
                        let auth_key = gen_acme_cert(
                            &resp.identifier.value,
                            key_authorization_sha256.as_ref(),
                        )?;

                        resolver
                            .acme_keys
                            .write()
                            .insert(resp.identifier.value.to_string(), Arc::new(auth_key));
                    }
                }

                client
                    .trigger_challenge(&resp.identifier.value, challenge_type, &challenge.url)
                    .await?;
            } else if resp.status == "invalid" {
                return Err(IoError::other(format!(
                    "unable to authorize `{}`: {}",
                    resp.identifier.value,
                    resp.error
                        .as_ref()
                        .map(|problem| &*problem.detail)
                        .unwrap_or("unknown")
                )));
            }
        }

        if all_valid {
            valid = true;
            break;
        }

        tokio::time::sleep(Duration::from_secs(i * 10)).await;
    }

    if !valid {
        return Err(IoError::other("authorization failed too many times"));
    }

    // send csr
    let mut params = CertificateParams::new(
        domains
            .iter()
            .map(|domain| domain.as_ref().to_string())
            .collect::<Vec<_>>(),
    )
    .map_err(|err| IoError::other(format!("invalid certificate request parameters: {err}")))?;
    params.distinguished_name = DistinguishedName::new();
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|err| IoError::other(format!("failed to generate certificate key: {err}")))?;
    let pk = any_ecdsa_type(&PrivateKeyDer::Pkcs8(key_pair.serialize_der().into()))
        .map_err(|err| IoError::other(format!("invalid certificate key: {err}")))?;
    let csr = params
        .serialize_request(&key_pair)
        .map_err(|err| IoError::other(format!("failed to serialize request der: {err}")))?;

    let order_resp = client.send_csr(&order_resp.finalize, csr.der()).await?;

    if order_resp.status == "invalid" {
        return Err(IoError::other(format!(
            "failed to request certificate: {}",
            order_resp
                .error
                .as_ref()
                .map(|problem| &*problem.detail)
                .unwrap_or("unknown")
        )));
    }

    if order_resp.status != "valid" {
        return Err(IoError::other(format!(
            "failed to request certificate: unexpected status `{}`",
            order_resp.status
        )));
    }

    // download certificate
    let acme_cert_pem = client
        .obtain_certificate(
            order_resp
                .certificate
                .as_ref()
                .ok_or_else(|| IoError::other("invalid response: missing `certificate` url"))?,
        )
        .await?;
    let pkey_pem = key_pair.serialize_pem();
    let cert_chain = CertificateDer::pem_slice_iter(acme_cert_pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| IoError::other(format!("invalid pem: {err}")))?;
    let cert_key = CertifiedKey::new(cert_chain, pk);

    tracing::debug!("certificate obtained");

    Ok(IssueCertResult {
        private_pem: pkey_pem,
        public_pem: acme_cert_pem,
        rustls_key: Arc::new(cert_key),
    })
}

#[cfg(test)]
mod tests {
    use x509_parser::{extensions::GeneralName, prelude::FromDer};

    use super::{X509Certificate, gen_acme_cert};

    #[test]
    fn acme_certificate_preserves_domain_and_challenge() {
        let hash = [42; 32];
        let certified_key = gen_acme_cert("example.com", &hash).unwrap();
        let (_, cert) = X509Certificate::from_der(certified_key.cert[0].as_ref()).unwrap();
        // rustls's general-purpose certificate parser rejects the critical ACME
        // extension. Compare the SPKI directly without applying TLS trust
        // rules.
        let signing_public_key = certified_key.key.public_key().unwrap();
        assert_eq!(signing_public_key.as_ref(), cert.public_key().raw);

        let san = cert.subject_alternative_name().unwrap().unwrap();
        assert_eq!(
            san.value.general_names,
            [GeneralName::DNSName("example.com")]
        );

        let extension = cert
            .extensions()
            .iter()
            .find(|extension| extension.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .unwrap();
        assert!(extension.critical);
        assert_eq!(&extension.value[..2], &[0x04, 32]);
        assert_eq!(&extension.value[2..], &hash);
    }

    #[test]
    fn acme_certificate_rejects_invalid_dns_name() {
        assert!(gen_acme_cert("☃.example.com", &[42; 32]).is_err());
    }
}
