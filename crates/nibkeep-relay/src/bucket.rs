//! Buckets with an S3 interface, where a relay's mailboxes keep the blobs that came whole
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#109-mailboxes)).
//!
//! [`Bucket`] is a small client of its own: the few requests that the mailboxes need, signed
//! with AWS's Signature Version 4, over HTTPS, by path-style addressing, which every service
//! with an S3 interface takes. Its methods wait for their answer, so they are called from
//! threads that may block, never from a Tokio runtime's tasks: the client runs a small
//! runtime of its own.

pub(crate) mod sigv4;

use std::fmt::{self, Write as _};
use std::fs::File;
use std::future::Future;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Method, Response, StatusCode, Url};
use zeroize::Zeroizing;

use sigv4::{EMPTY_PAYLOAD, Request, Scope, canonical_query, sha256_hex, uri_encode};

/// The size of a multipart upload's parts unless set otherwise: 16 MiB. A blob of that size
/// or less goes up by one request.
pub const PART: u64 = 16 << 20;

/// The least size of a part but the last, as S3 takes them: 5 MiB.
pub const LEAST_PART: u64 = 5 << 20;

/// The most size of a part: 5 GiB.
pub const MOST_PART: u64 = 5 << 30;

/// The most parts of an upload.
pub const MOST_PARTS: u64 = 10_000;

/// How many tries in a row that bring no bytes fail a read of an object, which otherwise
/// starts again where it was cut.
const READ_TRIES: u32 = 3;

/// How long a request waits to connect, and then for each piece of its answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The most of an error's answer that is read, for its code.
const ERROR_ANSWER: usize = 64 * 1024;

/// Why a request to the bucket failed. None says the keys' secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BucketError {
	/// The service did not answer, or its answer was cut.
	#[error("the bucket cannot be reached: {0}")]
	Unreachable(String),
	/// The service refused the request, with the code of S3's errors that it gave.
	#[error("the bucket refused a request with status {status}{}", code_text(.code))]
	Refused {
		/// The answer's HTTP status.
		status: u16,
		/// S3's code of the error, such as `AccessDenied`, or empty.
		code: String,
	},
	/// The service's answer did not say what S3's would.
	#[error("the bucket's answer does not read: {0}")]
	Answer(String),
	/// The client's runtime stopped, as the relay does.
	#[error("the bucket's client has stopped")]
	Stopped,
	/// The bucket holds none of the objects that the relay looked for there, so that it is not
	/// the mailboxes', or lost them all.
	#[error("the bucket holds none of the objects that the mailboxes name")]
	HoldsNone,
	/// The mailboxes hold blobs in a bucket, but the relay was not given it.
	#[error("the mailboxes keep files in a bucket, which the relay was not given")]
	NotGiven,
	/// The mailboxes were given a bucket before.
	#[error("the mailboxes were given a bucket before")]
	Given,
}

fn code_text(code: &str) -> String {
	if code.is_empty() {
		String::new()
	} else {
		format!(" ({code})")
	}
}

impl BucketError {
	/// Whether the service refused the bucket's keys or their rights, rather than failing:
	/// a person must change them.
	#[must_use]
	pub fn refuses_the_keys(&self) -> bool {
		match self {
			Self::Refused { status, code } => {
				matches!(*status, 401 | 403)
					|| matches!(
						code.as_str(),
						"AccessDenied"
							| "InvalidAccessKeyId"
							| "SignatureDoesNotMatch"
							| "NoSuchBucket"
							| "AuthorizationHeaderMalformed"
					)
			}
			_ => false,
		}
	}
}

/// Where a relay keeps blobs: a bucket of a service with an S3 interface, addressed by path,
/// as `https://HOST[:PORT]/BUCKET[/PREFIX]`, in a region. Plain `http://` is taken only for a
/// service on the relay's own computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketPlace {
	/// `https://HOST[:PORT]`.
	origin: String,
	/// `HOST[:PORT]`, as the `Host` header says it.
	authority: String,
	bucket: String,
	/// What the relay's objects' keys begin with: empty, or ending with `/`.
	prefix: String,
	region: String,
}

impl BucketPlace {
	/// The bucket of `url`, `https://HOST[:PORT]/BUCKET[/PREFIX]`, in `region`.
	///
	/// # Errors
	///
	/// Says why if the URL does not name a bucket so, or names one at a host other than the
	/// relay's own by plain `http://`.
	pub fn parse(url: &str, region: &str) -> Result<Self, String> {
		let parsed = Url::parse(url).map_err(|error| format!("{url} is no URL: {error}"))?;
		// A URL's . and .. are resolved as it is read, which would name another bucket.
		if url.split('/').any(|segment| {
			matches!(
				segment.to_ascii_lowercase().as_str(),
				"." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
			)
		}) {
			return Err(format!("{url} has a . or .. folder in its path"));
		}
		let Some(host) = parsed.host_str() else {
			return Err(format!("{url} names no host"));
		};
		let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
		match parsed.scheme() {
			"https" => {}
			"http" if local => {}
			"http" => {
				return Err(format!(
					"{url} is plain http, which the relay takes only for a service on its own computer: use https"
				));
			}
			scheme => return Err(format!("{url} is {scheme}, not https")),
		}
		if !parsed.username().is_empty() || parsed.password().is_some() {
			return Err(
				"the bucket's URL holds no keys: give them in a file, with --bucket-keys"
					.to_owned(),
			);
		}
		if parsed.query().is_some() || parsed.fragment().is_some() {
			return Err(format!(
				"{url} has a query or a fragment, which a bucket's URL has not"
			));
		}
		let path = parsed.path().trim_matches('/');
		let mut segments = path.split('/');
		let bucket = segments.next().unwrap_or_default().to_owned();
		if bucket.is_empty() {
			return Err(format!(
				"{url} names no bucket: give it as https://HOST/BUCKET"
			));
		}
		let mut prefix = String::new();
		for segment in segments {
			let segment = percent_decoded(segment)
				.ok_or_else(|| format!("{url} has a path that does not read as UTF-8"))?;
			if segment.is_empty() || segment == "." || segment == ".." {
				return Err(format!("{url} has an empty, . or .. folder in its path"));
			}
			prefix.push_str(&segment);
			prefix.push('/');
		}
		let bucket = percent_decoded(&bucket)
			.ok_or_else(|| format!("{url} has a bucket that does not read as UTF-8"))?;
		if region.is_empty() {
			return Err("the bucket needs its region, such as us-east-1".to_owned());
		}
		let authority = match parsed.port() {
			Some(port) => format!("{host}:{port}"),
			None => host.to_owned(),
		};
		Ok(Self {
			origin: format!("{}://{authority}", parsed.scheme()),
			authority,
			bucket,
			prefix,
			region: region.to_owned(),
		})
	}

	/// The bucket's name.
	#[must_use]
	pub fn bucket(&self) -> &str {
		&self.bucket
	}

	/// The region.
	#[must_use]
	pub fn region(&self) -> &str {
		&self.region
	}

	/// What the keys of the relay's objects begin with: empty, or ending with `/`.
	#[must_use]
	pub fn prefix(&self) -> &str {
		&self.prefix
	}

	/// The path of an object, not yet encoded.
	fn path(&self, key: &str) -> String {
		format!("/{}/{}{key}", self.bucket, self.prefix)
	}
}

impl fmt::Display for BucketPlace {
	/// The bucket's URL, and its region.
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			formatter,
			"{}{}",
			self.origin,
			uri_encode(&self.path(""), false).trim_end_matches('/')
		)?;
		write!(formatter, " in the region {}", self.region)
	}
}

/// A text with its `%XX` decoded, if it reads as UTF-8.
fn percent_decoded(text: &str) -> Option<String> {
	let bytes = text.as_bytes();
	let mut decoded = Vec::with_capacity(bytes.len());
	let mut at = 0;
	while at < bytes.len() {
		if bytes[at] == b'%' && at + 2 < bytes.len() {
			let pair = std::str::from_utf8(&bytes[at + 1..at + 3]).ok()?;
			decoded.push(u8::from_str_radix(pair, 16).ok()?);
			at += 3;
		} else {
			decoded.push(bytes[at]);
			at += 1;
		}
	}
	String::from_utf8(decoded).ok()
}

/// The keys of a bucket: an access key's ID, and its secret, which no log, error or `Debug`
/// shows, and which is wiped from memory once dropped.
#[derive(Clone)]
pub struct BucketKeys {
	id: String,
	secret: Zeroizing<String>,
}

impl BucketKeys {
	/// The keys `id` and `secret`.
	#[must_use]
	pub fn new(id: String, secret: String) -> Self {
		Self {
			id,
			secret: Zeroizing::new(secret),
		}
	}

	/// The keys in the file at `path`: the access key's ID on its first line, and its secret
	/// on its second. The file must be readable by its owner alone, as other users
	/// of the server could otherwise read the secret.
	///
	/// # Errors
	///
	/// Says why if the file cannot be read, may be read by others, or does not hold the two
	/// lines; it never quotes the file.
	pub fn read(path: &Path) -> Result<Self, String> {
		let shown = path.display();
		let cannot = |error| format!("cannot read the bucket's keys in {shown}: {error}");
		// Opening a pipe would wait for its other end.
		if !std::fs::metadata(path).map_err(cannot)?.is_file() {
			return Err(format!("{shown} is no file"));
		}
		Self::read_open(std::fs::File::open(path).map_err(cannot)?, path)
	}

	/// The keys in `file`, which was opened at `path`: what is read is the file that was looked
	/// at, whatever is at the path by then.
	fn read_open(mut file: File, path: &Path) -> Result<Self, String> {
		let shown = path.display();
		let cannot = |error| format!("cannot read the bucket's keys in {shown}: {error}");
		let metadata = file.metadata().map_err(cannot)?;
		if nibkeep_drives::others_may_open(&file).map_err(cannot)? {
			return Err(format!(
				"{shown} holds the bucket's secret, but other users may read it: {}",
				nibkeep_drives::how_to_make_private(path)
			));
		}
		if !metadata.is_file() {
			return Err(format!("{shown} is no file"));
		}
		let mut text = Zeroizing::new(String::new());
		file.read_to_string(&mut text).map_err(cannot)?;
		let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
		let (Some(id), Some(secret), None) = (lines.next(), lines.next(), lines.next()) else {
			return Err(format!(
				"{shown} does not hold the bucket's keys: the access key's ID on one line, and its secret on the next"
			));
		};
		Ok(Self::new(id.to_owned(), secret.to_owned()))
	}

	/// The access key's ID, which is no secret.
	#[must_use]
	pub fn id(&self) -> &str {
		&self.id
	}

	pub(crate) fn secret(&self) -> &str {
		&self.secret
	}
}

impl fmt::Debug for BucketKeys {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("BucketKeys")
			.field("id", &self.id)
			.finish_non_exhaustive()
	}
}

/// A client of a bucket. Clones share it, and its runtime, which stops once the last is
/// dropped.
#[derive(Clone)]
pub struct Bucket {
	inner: Arc<Inner>,
}

struct Inner {
	runtime: Runtime,
	client: reqwest::Client,
	place: BucketPlace,
	keys: BucketKeys,
	part: u64,
}

impl fmt::Debug for Bucket {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Bucket")
			.field("place", &self.inner.place)
			.field("keys", &self.inner.keys)
			.finish_non_exhaustive()
	}
}

/// A Tokio runtime that stops without waiting for its tasks once dropped, which it may be on
/// a runtime's thread.
struct Runtime(Option<tokio::runtime::Runtime>);

impl Drop for Runtime {
	fn drop(&mut self) {
		if let Some(runtime) = self.0.take() {
			runtime.shutdown_background();
		}
	}
}

impl Bucket {
	/// A client of the bucket at `place`, with `keys`, and parts of [`PART`]. It sends
	/// nothing yet: [`Bucket::check`] tries the keys.
	///
	/// # Errors
	///
	/// If its runtime or its HTTP client cannot be made.
	pub fn open(place: BucketPlace, keys: BucketKeys) -> Result<Self, BucketError> {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(2)
			.thread_name("bucket")
			.enable_all()
			.build()
			.map_err(|error| BucketError::Unreachable(format!("no runtime: {error}")))?;
		let mut roots = rustls::RootCertStore::empty();
		roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
		// TLS 1.2 or 1.3, as a service of a third party may lack 1.3; what goes there is sealed.
		let tls = rustls::ClientConfig::builder_with_provider(nibkeep_tls::provider_with_x25519())
			.with_safe_default_protocol_versions()
			.map_err(|error| BucketError::Unreachable(format!("no TLS: {error}")))?
			.with_root_certificates(roots)
			.with_no_client_auth();
		let client = reqwest::Client::builder()
			.tls_backend_preconfigured(tls)
			.connect_timeout(CONNECT_TIMEOUT)
			.read_timeout(READ_TIMEOUT)
			.pool_idle_timeout(Duration::from_secs(30))
			.redirect(reqwest::redirect::Policy::none())
			.no_proxy()
			.build()
			.map_err(|error| BucketError::Unreachable(format!("no HTTP client: {error}")))?;
		Ok(Self {
			inner: Arc::new(Inner {
				runtime: Runtime(Some(runtime)),
				client,
				place,
				keys,
				part: PART,
			}),
		})
	}

	/// The same client with parts of `bytes`, from [`LEAST_PART`] to [`MOST_PART`]; a blob of
	/// that size or less goes up by one request. For tests, whose blobs are small.
	#[must_use]
	pub fn with_part_size(self, bytes: u64) -> Self {
		let part = bytes.clamp(LEAST_PART, MOST_PART);
		match Arc::try_unwrap(self.inner) {
			Ok(mut inner) => {
				inner.part = part;
				Self {
					inner: Arc::new(inner),
				}
			}
			Err(inner) => Self { inner },
		}
	}

	/// Where the bucket is.
	#[must_use]
	pub fn place(&self) -> &BucketPlace {
		&self.inner.place
	}

	/// The size of the parts of an upload of `size` bytes, or `None` for one request: the
	/// part size set, or more where the upload would have more than [`MOST_PARTS`].
	#[must_use]
	pub fn parts_of(&self, size: u64) -> Option<u64> {
		part_size(size, self.inner.part)
	}

	/// Tries the keys on the bucket, by asking for an object that need not be there.
	///
	/// # Errors
	///
	/// As the bucket answers: [`BucketError::refuses_the_keys`] tells whether a person must
	/// change the settings.
	pub fn check(&self) -> Result<(), BucketError> {
		self.head("nibrelay-check").map(|_| ())
	}

	/// Puts an object of `body` at `key`.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn put(&self, key: &str, body: Vec<u8>) -> Result<(), BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		self.wait(async move {
			let answer = inner
				.send(Method::PUT, &key, Vec::new(), Vec::new(), body)
				.await?;
			succeeded(answer).await.map(|_| ())
		})
	}

	/// The size of the object at `key`, or `None` if there is none.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn head(&self, key: &str) -> Result<Option<u64>, BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		self.wait(async move {
			let answer = inner
				.send(Method::HEAD, &key, Vec::new(), Vec::new(), Vec::new())
				.await?;
			if answer.status() == StatusCode::NOT_FOUND {
				return Ok(None);
			}
			if !answer.status().is_success() {
				return succeeded(answer).await.map(|_| None);
			}
			let size = answer
				.headers()
				.get(reqwest::header::CONTENT_LENGTH)
				.and_then(|value| value.to_str().ok())
				.and_then(|value| value.parse().ok())
				.ok_or_else(|| BucketError::Answer("a HEAD without its size".to_owned()))?;
			Ok(Some(size))
		})
	}

	/// Deletes the object at `key`, if there is one.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn delete(&self, key: &str) -> Result<(), BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		self.wait(async move {
			let answer = inner
				.send(Method::DELETE, &key, Vec::new(), Vec::new(), Vec::new())
				.await?;
			if answer.status() == StatusCode::NOT_FOUND {
				return Ok(());
			}
			succeeded(answer).await.map(|_| ())
		})
	}

	/// The bytes of the object at `key` from `offset` on, `length` of them, as they come; or
	/// `None` if there is no object there. A read that is cut starts again where it was cut,
	/// and fails after three tries in a row that bring nothing. Read it from a thread that
	/// may block.
	///
	/// # Errors
	///
	/// As the bucket answers the first request.
	pub fn read_from(
		&self,
		key: &str,
		offset: u64,
		length: u64,
	) -> Result<Option<ObjectReader>, BucketError> {
		if length == 0 {
			let (_, receiver) = tokio::sync::mpsc::channel(1);
			return Ok(Some(ObjectReader {
				receiver,
				chunk: Vec::new(),
				at: 0,
				left: 0,
			}));
		}
		let inner = self.inner.clone();
		let key = key.to_owned();
		let first = {
			let inner = inner.clone();
			let key = key.clone();
			self.wait(async move { inner.get(&key, offset, length).await })?
		};
		let Some(first) = first else {
			return Ok(None);
		};
		let (sender, receiver) = tokio::sync::mpsc::channel(4);
		self.inner
			.runtime
			.0
			.as_ref()
			.ok_or(BucketError::Stopped)?
			.spawn(stream(inner, key, offset, length, first, sender));
		Ok(Some(ObjectReader {
			receiver,
			chunk: Vec::new(),
			at: 0,
			left: length,
		}))
	}

	/// Begins a multipart upload to `key`: its upload's ID.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn start_upload(&self, key: &str) -> Result<String, BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		self.wait(async move {
			let query = vec![("uploads".to_owned(), String::new())];
			let answer = inner
				.send(Method::POST, &key, query, Vec::new(), Vec::new())
				.await?;
			let text = succeeded(answer).await?;
			element(&text, "UploadId")
				.filter(|upload| !upload.is_empty())
				.ok_or_else(|| BucketError::Answer("a new upload without its ID".to_owned()))
		})
	}

	/// Uploads the part numbered `number`, from 1, of `upload` to `key`: its ETag.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn upload_part(
		&self,
		key: &str,
		upload: &str,
		number: u32,
		body: Vec<u8>,
	) -> Result<String, BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		let query = vec![
			("partNumber".to_owned(), number.to_string()),
			("uploadId".to_owned(), upload.to_owned()),
		];
		self.wait(async move {
			let answer = inner
				.send(Method::PUT, &key, query, Vec::new(), body)
				.await?;
			if !answer.status().is_success() {
				return succeeded(answer).await.map(|_| String::new());
			}
			answer
				.headers()
				.get(reqwest::header::ETAG)
				.and_then(|value| value.to_str().ok())
				.map(str::to_owned)
				.ok_or_else(|| BucketError::Answer("a part without its ETag".to_owned()))
		})
	}

	/// Completes `upload` to `key` from its parts, whose ETags are `parts`, numbered from 1.
	///
	/// # Errors
	///
	/// As the bucket answers, which may refuse it in an answer of status 200.
	pub fn finish_upload(
		&self,
		key: &str,
		upload: &str,
		parts: &[String],
	) -> Result<(), BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		let query = vec![("uploadId".to_owned(), upload.to_owned())];
		let mut body = String::from("<CompleteMultipartUpload>");
		for (number, etag) in (1..).zip(parts) {
			let _ = write!(
				body,
				"<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
				escaped(etag)
			);
		}
		body.push_str("</CompleteMultipartUpload>");
		self.wait(async move {
			let answer = inner
				.send(Method::POST, &key, query, Vec::new(), body.into_bytes())
				.await?;
			let text = succeeded(answer).await?;
			// S3 may refuse it after it said 200, in the answer's body.
			if text.contains("<Error>") {
				return Err(BucketError::Refused {
					status: 200,
					code: element(&text, "Code").unwrap_or_default(),
				});
			}
			Ok(())
		})
	}

	/// Abandons `upload` to `key`, and its parts, if it is there.
	///
	/// # Errors
	///
	/// As the bucket answers.
	pub fn abort_upload(&self, key: &str, upload: &str) -> Result<(), BucketError> {
		let inner = self.inner.clone();
		let key = key.to_owned();
		let query = vec![("uploadId".to_owned(), upload.to_owned())];
		self.wait(async move {
			let answer = inner
				.send(Method::DELETE, &key, query, Vec::new(), Vec::new())
				.await?;
			if answer.status() == StatusCode::NOT_FOUND {
				return Ok(());
			}
			succeeded(answer).await.map(|_| ())
		})
	}

	/// Runs `future` on the client's runtime, and waits for it on this thread.
	fn wait<T: Send + 'static>(
		&self,
		future: impl Future<Output = Result<T, BucketError>> + Send + 'static,
	) -> Result<T, BucketError> {
		let runtime = self.inner.runtime.0.as_ref().ok_or(BucketError::Stopped)?;
		let (sender, receiver) = mpsc::sync_channel(1);
		runtime.spawn(async move {
			let _ = sender.send(future.await);
		});
		receiver.recv().map_err(|_| BucketError::Stopped)?
	}
}

/// The size of the parts of an upload of `size` bytes with parts of `part`, or `None` for one
/// request: more than `part` where the upload would have more than [`MOST_PARTS`].
#[must_use]
pub fn part_size(size: u64, part: u64) -> Option<u64> {
	if size <= part {
		return None;
	}
	let least = size.div_ceil(MOST_PARTS);
	// Whole MiB, as services count them.
	let least = least.div_ceil(1 << 20) << 20;
	Some(part.max(least).clamp(LEAST_PART, MOST_PART))
}

impl Inner {
	/// Sends a request for `key`, signed.
	async fn send(
		&self,
		method: Method,
		key: &str,
		query: Vec<(String, String)>,
		extra: Vec<(String, String)>,
		body: Vec<u8>,
	) -> Result<Response, BucketError> {
		let place = &self.place;
		let path = place.path(key);
		let payload = if body.is_empty() {
			EMPTY_PAYLOAD.to_owned()
		} else {
			sha256_hex(&body)
		};
		let seconds = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or(0, |since| since.as_secs());
		let time = sigv4::amz_time(seconds);
		let mut headers = vec![
			("host".to_owned(), place.authority.clone()),
			("x-amz-content-sha256".to_owned(), payload.clone()),
			("x-amz-date".to_owned(), time.clone()),
		];
		headers.extend(extra);
		let request = Request {
			method: method.as_str(),
			path: &path,
			query: &query,
			headers: &headers,
			payload: &payload,
		};
		let scope = Scope {
			day: &time[..8],
			region: &place.region,
			service: "s3",
		};
		let authorization =
			sigv4::authorization(&request, &time, &scope, self.keys.id(), self.keys.secret());
		let mut url = format!("{}{}", place.origin, uri_encode(&path, false));
		if !query.is_empty() {
			url.push('?');
			url.push_str(&canonical_query(&query));
		}
		let url = Url::parse(&url).map_err(|error| BucketError::Answer(error.to_string()))?;
		let mut builder = self.client.request(method, url);
		for (name, value) in &headers {
			builder = builder.header(name.as_str(), value.as_str());
		}
		builder
			.header(reqwest::header::AUTHORIZATION, authorization)
			.body(body)
			.send()
			.await
			.map_err(|error| BucketError::Unreachable(error.without_url().to_string()))
	}

	/// Asks for `length` bytes of the object at `key` from `offset` on: the answer, whose body
	/// begins at `offset`, or `None` if there is no object there.
	async fn get(
		&self,
		key: &str,
		offset: u64,
		length: u64,
	) -> Result<Option<Answer>, BucketError> {
		let range = format!("bytes={offset}-{}", offset + length - 1);
		let answer = self
			.send(
				Method::GET,
				key,
				Vec::new(),
				vec![("range".to_owned(), range)],
				Vec::new(),
			)
			.await?;
		match answer.status() {
			StatusCode::NOT_FOUND => Ok(None),
			StatusCode::PARTIAL_CONTENT => Ok(Some(Answer { answer, skip: 0 })),
			// A service that does not take ranges sends the whole object.
			StatusCode::OK => Ok(Some(Answer {
				answer,
				skip: offset,
			})),
			_ => succeeded(answer).await.map(|_| None),
		}
	}
}

/// An answer to a read, and how many of its bytes come before the offset asked for.
struct Answer {
	answer: Response,
	skip: u64,
}

/// Sends the bytes of a read as they come, starting again where a read is cut.
async fn stream(
	inner: Arc<Inner>,
	key: String,
	offset: u64,
	length: u64,
	first: Answer,
	sender: tokio::sync::mpsc::Sender<Result<Vec<u8>, String>>,
) {
	let end = offset + length;
	let mut at = offset;
	let mut answer = Some(first);
	let mut tries = 0;
	loop {
		let Answer {
			answer: mut response,
			mut skip,
		} = match answer.take() {
			Some(answer) => answer,
			None => match inner.get(&key, at, end - at).await {
				Ok(Some(answer)) => answer,
				Ok(None) => {
					let _ = sender.send(Err("the object went".to_owned())).await;
					return;
				}
				Err(error) => {
					tries += 1;
					if tries >= READ_TRIES {
						let _ = sender.send(Err(error.to_string())).await;
						return;
					}
					continue;
				}
			},
		};
		let from = at;
		// The answer's end, or a failure, ends the loop.
		while let Ok(Some(chunk)) = response.chunk().await {
			let mut chunk = Vec::from(chunk);
			if skip > 0 {
				let skipped = usize::try_from(skip).unwrap_or(usize::MAX).min(chunk.len());
				chunk.drain(..skipped);
				skip -= skipped as u64;
			}
			let room = usize::try_from(end - at).unwrap_or(usize::MAX);
			chunk.truncate(room);
			if chunk.is_empty() {
				continue;
			}
			at += chunk.len() as u64;
			if sender.send(Ok(chunk)).await.is_err() || at == end {
				return;
			}
		}
		if at == end {
			return;
		}
		// A read that brought bytes before it was cut starts the count again.
		tries = if at > from { 1 } else { tries + 1 };
		if tries >= READ_TRIES {
			let _ = sender
				.send(Err("the bucket cut the read again and again".to_owned()))
				.await;
			return;
		}
	}
}

/// The bytes of an object as they come from the bucket.
pub struct ObjectReader {
	receiver: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
	chunk: Vec<u8>,
	at: usize,
	left: u64,
}

impl fmt::Debug for ObjectReader {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("ObjectReader")
			.field("left", &self.left)
			.finish_non_exhaustive()
	}
}

impl Read for ObjectReader {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if buffer.is_empty() || self.left == 0 {
			return Ok(0);
		}
		while self.at == self.chunk.len() {
			match self.receiver.blocking_recv() {
				Some(Ok(chunk)) => {
					self.chunk = chunk;
					self.at = 0;
				}
				Some(Err(why)) => return Err(io::Error::other(why)),
				None => {
					return Err(io::Error::new(
						io::ErrorKind::UnexpectedEof,
						"the bucket's client stopped before the object's end",
					));
				}
			}
		}
		let count = buffer.len().min(self.chunk.len() - self.at);
		buffer[..count].copy_from_slice(&self.chunk[self.at..self.at + count]);
		self.at += count;
		self.left = self.left.saturating_sub(count as u64);
		Ok(count)
	}
}

/// The body of a successful answer, as text; or the error that the bucket said.
async fn succeeded(answer: Response) -> Result<String, BucketError> {
	let status = answer.status();
	if status.is_success() {
		return answer
			.text()
			.await
			.map_err(|error| BucketError::Unreachable(error.without_url().to_string()));
	}
	let mut answer = answer;
	let mut text = Vec::new();
	while text.len() < ERROR_ANSWER {
		match answer.chunk().await {
			Ok(Some(chunk)) => text.extend_from_slice(&chunk),
			Ok(None) | Err(_) => break,
		}
	}
	let text = String::from_utf8_lossy(&text);
	Err(BucketError::Refused {
		status: status.as_u16(),
		code: element(&text, "Code").unwrap_or_default(),
	})
}

/// The text of the first element `name` in an XML answer, unescaped.
pub(crate) fn element(xml: &str, name: &str) -> Option<String> {
	elements(xml, name).into_iter().next()
}

/// The texts of the elements `name` in an XML answer, unescaped.
pub(crate) fn elements(xml: &str, name: &str) -> Vec<String> {
	let open = format!("<{name}>");
	let close = format!("</{name}>");
	let mut found = Vec::new();
	let mut rest = xml;
	while let Some(start) = rest.find(&open) {
		rest = &rest[start + open.len()..];
		let Some(end) = rest.find(&close) else {
			break;
		};
		found.push(unescaped(&rest[..end]));
		rest = &rest[end + close.len()..];
	}
	found
}

/// XML's text with its five entities written out.
fn unescaped(text: &str) -> String {
	text.replace("&quot;", "\"")
		.replace("&apos;", "'")
		.replace("&lt;", "<")
		.replace("&gt;", ">")
		.replace("&amp;", "&")
}

/// A text as XML's text holds it.
pub(crate) fn escaped(text: &str) -> String {
	text.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Who may read a file is asked of the one that is read, not of what comes to its path in
	/// between.
	#[test]
	fn the_keys_are_read_from_the_file_that_was_looked_at() {
		let name = format!("nibkeep-relay-bucket-keys-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		let (path, other) = (folder.join("keys"), folder.join("other"));
		for (path, lines) in [(&path, "id\nsecret\n"), (&other, "id-2\nanother\n")] {
			let mut file = nibkeep_drives::make_private_file(path).expect("makes one");
			std::io::Write::write_all(&mut file, lines.as_bytes()).expect("writes");
		}
		let open = File::open(&path).expect("opens");
		std::fs::rename(&other, &path).expect("replaces");
		let keys = BucketKeys::read_open(open, &path).expect("reads");
		assert_eq!((keys.id(), keys.secret()), ("id", "secret"));
		let keys = BucketKeys::read(&path).expect("reads");
		assert_eq!((keys.id(), keys.secret()), ("id-2", "another"));
		let _ = std::fs::remove_dir_all(&folder);
	}

	#[test]
	fn a_bucket_is_named_by_its_url_by_path() {
		let place = BucketPlace::parse("https://s3.example.org/mailboxes", "eu-1").expect("reads");
		assert_eq!(place.origin, "https://s3.example.org");
		assert_eq!(place.authority, "s3.example.org");
		assert_eq!(place.bucket(), "mailboxes");
		assert_eq!(place.prefix(), "");
		assert_eq!(place.path("ab"), "/mailboxes/ab");
		assert_eq!(
			place.to_string(),
			"https://s3.example.org/mailboxes in the region eu-1"
		);
		let place =
			BucketPlace::parse("https://s3.example.org:8443/b/relay%20one/x/", "r").expect("reads");
		assert_eq!(place.authority, "s3.example.org:8443");
		assert_eq!(place.prefix(), "relay one/x/");
		assert_eq!(place.path("ab"), "/b/relay one/x/ab");
		assert!(BucketPlace::parse("http://127.0.0.1:9000/b", "r").is_ok());
		assert!(BucketPlace::parse("http://[::1]:9000/b", "r").is_ok());
		for wrong in [
			"http://s3.example.org/b",
			"https://s3.example.org",
			"https://s3.example.org/",
			"https://id:secret@s3.example.org/b",
			"https://s3.example.org/b?x=1",
			"https://s3.example.org/b/../c",
			"ftp://s3.example.org/b",
			"not a url",
		] {
			assert!(BucketPlace::parse(wrong, "r").is_err(), "{wrong}");
		}
		assert!(BucketPlace::parse("https://s3.example.org/b", "").is_err());
	}

	#[test]
	fn the_secret_is_never_shown() {
		let keys = BucketKeys::new("AKIDEXAMPLE".to_owned(), "very secret".to_owned());
		let shown = format!("{keys:?}");
		assert!(shown.contains("AKIDEXAMPLE"));
		assert!(!shown.contains("very secret"));
	}

	#[test]
	fn parts_grow_to_keep_an_upload_within_ten_thousand() {
		assert_eq!(part_size(PART, PART), None);
		assert_eq!(part_size(PART + 1, PART), Some(PART));
		// 1 TiB in 16 MiB parts would be 65,536 of them.
		let tib: u64 = 1 << 40;
		let part = part_size(tib, PART).expect("in parts");
		assert!(tib.div_ceil(part) <= MOST_PARTS);
		assert_eq!(part % (1 << 20), 0);
		// The least size of a part holds whatever is set.
		assert_eq!(part_size(LEAST_PART * 3, 1), Some(LEAST_PART));
	}

	#[test]
	fn elements_of_xml_read_unescaped() {
		let xml = "<R><UploadId>a&amp;b</UploadId><ETag>&quot;x&quot;</ETag><ETag>y</ETag></R>";
		assert_eq!(element(xml, "UploadId").as_deref(), Some("a&b"));
		assert_eq!(elements(xml, "ETag"), ["\"x\"", "y"]);
		assert_eq!(element(xml, "Code"), None);
		assert_eq!(escaped("<a&b>"), "&lt;a&amp;b&gt;");
	}

	#[test]
	fn a_refusal_of_the_keys_is_told_from_a_failure() {
		let refused = |status, code: &str| BucketError::Refused {
			status,
			code: code.to_owned(),
		};
		assert!(refused(403, "AccessDenied").refuses_the_keys());
		assert!(refused(400, "AuthorizationHeaderMalformed").refuses_the_keys());
		assert!(!refused(503, "SlowDown").refuses_the_keys());
		assert!(!BucketError::Unreachable("down".to_owned()).refuses_the_keys());
	}
}
