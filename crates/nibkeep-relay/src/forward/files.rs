//! A certificate and its key from files in PEM, read again when they change, as a tool
//! such as Certbot renews them.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{Error as TlsError, InconsistentKeys};
use tokio::time::MissedTickBehavior;

use super::settled::Settled;
use super::{Event, Events};

/// Why a certificate and its key do not read. No error names what the key's file holds.
#[derive(Debug, thiserror::Error)]
pub enum CertificateError {
	/// A file cannot be read.
	#[error("cannot read {}: {error}", path.display())]
	Read {
		/// The file.
		path: PathBuf,
		/// Why.
		error: std::io::Error,
	},
	/// The certificate's file holds no certificate.
	#[error("{} holds no certificate in PEM", .0.display())]
	NoCertificate(PathBuf),
	/// The key's file holds no private key.
	#[error("{} holds no private key in PEM", .0.display())]
	NoKey(PathBuf),
	/// The key cannot sign, as one of a kind that TLS does not take.
	#[error("the key in {} cannot be used: {error}", path.display())]
	Key {
		/// The key's file.
		path: PathBuf,
		/// Why.
		error: TlsError,
	},
	/// The key is not the certificate's, as while a renewal has written one file and not
	/// yet the other.
	#[error("the key in {} is not that of the certificate in {}", key.display(), certificate.display())]
	Mismatch {
		/// The certificate's file.
		certificate: PathBuf,
		/// The key's file.
		key: PathBuf,
	},
}

/// What the relay found in the files the last time it looked: each one's bytes, or why it
/// could not read them.
#[derive(PartialEq, Eq)]
pub(super) struct Seen {
	certificate: Result<Vec<u8>, String>,
	key: Result<Vec<u8>, String>,
}

/// The files of a certificate and its key.
pub(super) struct Files {
	certificate: PathBuf,
	key: PathBuf,
	provider: Arc<CryptoProvider>,
}

/// Serves the last certificate and key that read.
pub(super) struct Resolver(RwLock<Arc<CertifiedKey>>);

impl fmt::Debug for Resolver {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.debug_struct("Resolver").finish_non_exhaustive()
	}
}

impl ResolvesServerCert for Resolver {
	fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
		Some(Arc::clone(
			&self.0.read().unwrap_or_else(PoisonError::into_inner),
		))
	}
}

impl Files {
	/// The files at these paths, whose key `provider` loads.
	pub(super) fn new(certificate: PathBuf, key: PathBuf, provider: Arc<CryptoProvider>) -> Self {
		Self {
			certificate,
			key,
			provider,
		}
	}

	/// Reads both files, and the pair that they hold.
	async fn look(&self) -> (Seen, Result<CertifiedKey, CertificateError>) {
		let certificate = tokio::fs::read(&self.certificate).await;
		let key = tokio::fs::read(&self.key).await;
		let seen = Seen {
			certificate: certificate
				.as_ref()
				.map(Clone::clone)
				.map_err(ToString::to_string),
			key: key.as_ref().map(Clone::clone).map_err(ToString::to_string),
		};
		let pair = certificate
			.map_err(|error| CertificateError::Read {
				path: self.certificate.clone(),
				error,
			})
			.and_then(|certificate| {
				let key = key.map_err(|error| CertificateError::Read {
					path: self.key.clone(),
					error,
				})?;
				self.pair(&certificate, &key)
			});
		(seen, pair)
	}

	/// The certificate's chain and its key, which must be the certificate's.
	fn pair(&self, certificate: &[u8], key: &[u8]) -> Result<CertifiedKey, CertificateError> {
		let chain = CertificateDer::pem_slice_iter(certificate)
			.collect::<Result<Vec<_>, _>>()
			.ok()
			.filter(|chain| !chain.is_empty())
			.ok_or_else(|| CertificateError::NoCertificate(self.certificate.clone()))?;
		// What a key that does not read held stays out of the error.
		let key = PrivateKeyDer::from_pem_slice(key)
			.map_err(|_| CertificateError::NoKey(self.key.clone()))?;
		CertifiedKey::from_der(chain, key, &self.provider).map_err(|error| match error {
			TlsError::InconsistentKeys(InconsistentKeys::KeyMismatch) => {
				CertificateError::Mismatch {
					certificate: self.certificate.clone(),
					key: self.key.clone(),
				}
			}
			error => CertificateError::Key {
				path: self.key.clone(),
				error,
			},
		})
	}

	/// A resolver that serves the pair that the files hold now.
	pub(super) async fn resolver(&self) -> Result<(Resolver, Seen), CertificateError> {
		let (seen, pair) = self.look().await;
		Ok((Resolver(RwLock::new(Arc::new(pair?))), seen))
	}

	/// Looks at the files every `every`, and serves their pair once they changed, stayed
	/// the same for one look more, and read: a chain caught while it is written, whose
	/// first certificate is whole and the others not yet, is not served for one look. A
	/// pair that does not read, as while a renewal has written one file and not yet the
	/// other, leaves the last. It tells each change once.
	pub(super) async fn watch(
		self,
		resolver: Arc<Resolver>,
		seen: Seen,
		every: Duration,
		events: Events,
	) {
		let mut ticks = tokio::time::interval(every);
		ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
		ticks.tick().await;
		let mut settled = Settled::new(seen);
		loop {
			ticks.tick().await;
			let (now, pair) = self.look().await;
			if !settled.take(now) {
				continue;
			}
			match pair {
				Ok(pair) => {
					*resolver.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(pair);
					events(Event::CertificateRead);
				}
				Err(error) => events(Event::CertificateNotRead(error)),
			}
		}
	}
}
