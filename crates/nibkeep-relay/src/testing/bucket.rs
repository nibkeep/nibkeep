//! A bucket with an S3 interface, in the test's process: the requests that [`Bucket`] sends,
//! each checked against its signature with the same secret, over plain HTTP on 127.0.0.1. A
//! test can make it fail, and cut its reads.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::bucket::sigv4::{self, Request, Scope, parse_authorization, sha256_hex};
use crate::bucket::{Bucket, BucketError, BucketKeys, BucketPlace, LEAST_PART, elements, escaped};

/// The fake's bucket, region and keys.
const BUCKET: &str = "mailboxes";
const REGION: &str = "test-region-1";
const KEY_ID: &str = "AKIDTESTKEY";
const SECRET: &str = "test/secret+of=the/fake";

/// The most of a request's body that the fake takes: a part of 64 MiB.
const MOST_BODY: usize = 64 << 20;

/// A bucket in the test's process, until dropped.
#[derive(Debug)]
pub struct FakeBucket {
	shared: Arc<Shared>,
	address: SocketAddr,
}

#[derive(Debug, Default)]
struct Shared {
	state: Mutex<State>,
	stopped: AtomicBool,
}

/// A multipart upload: its object's key, and each part's ETag and bytes by its number.
type Upload = (String, BTreeMap<u32, (String, Vec<u8>)>);

#[derive(Debug, Default)]
struct State {
	objects: BTreeMap<String, Vec<u8>>,
	/// The multipart uploads begun and not completed or aborted, by their ID.
	uploads: BTreeMap<String, Upload>,
	next_upload: u64,
	failing: bool,
	/// The object for which alone every request fails.
	failing_for: Option<String>,
	/// How many bytes of a read it sends before it cuts the connection.
	cut_reads: Option<usize>,
	/// Each request's method and path, as it came.
	requests: Vec<(String, String)>,
}

impl FakeBucket {
	/// Starts a bucket at a free port of 127.0.0.1.
	///
	/// # Errors
	///
	/// If it cannot take a port.
	pub fn start() -> io::Result<Self> {
		let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		let address = listener.local_addr()?;
		let shared = Arc::new(Shared::default());
		let accepting = shared.clone();
		std::thread::Builder::new()
			.name("fake-bucket".to_owned())
			.spawn(move || {
				for stream in listener.incoming() {
					if accepting.stopped.load(Ordering::SeqCst) {
						return;
					}
					let Ok(stream) = stream else {
						continue;
					};
					let shared = accepting.clone();
					let _ = std::thread::Builder::new()
						.name("fake-bucket-connection".to_owned())
						.spawn(move || {
							let _ = serve(&shared, stream);
						});
				}
			})?;
		Ok(Self { shared, address })
	}

	/// Its URL, as `--bucket` takes it.
	#[must_use]
	pub fn url(&self) -> String {
		format!("http://{}/{BUCKET}", self.address)
	}

	/// Its region.
	#[must_use]
	pub fn region(&self) -> &'static str {
		REGION
	}

	/// Where it is, as [`Bucket::open`] takes it.
	///
	/// # Panics
	///
	/// Never: its URL reads.
	#[must_use]
	pub fn place(&self) -> BucketPlace {
		BucketPlace::parse(&self.url(), REGION).expect("the fake's URL reads")
	}

	/// The keys that it takes.
	#[must_use]
	pub fn keys(&self) -> BucketKeys {
		BucketKeys::new(KEY_ID.to_owned(), SECRET.to_owned())
	}

	/// Writes its keys to a file at `path`, as `--bucket-keys` takes them, readable by its
	/// owner alone.
	///
	/// # Errors
	///
	/// If the file cannot be written.
	pub fn write_keys(&self, path: &Path) -> io::Result<()> {
		if path.exists() {
			std::fs::remove_file(path)?;
		}
		nibkeep_drives::make_private_file(path)?
			.write_all(format!("{KEY_ID}\n{SECRET}\n").as_bytes())
	}

	/// A client of it, whose parts are of the least size that S3 takes, 5 MiB.
	///
	/// # Errors
	///
	/// As [`Bucket::open`].
	pub fn client(&self) -> Result<Bucket, BucketError> {
		Ok(Bucket::open(self.place(), self.keys())?.with_part_size(LEAST_PART))
	}

	fn state(&self) -> MutexGuard<'_, State> {
		self.shared.state()
	}

	/// Fails every request for the object `key`, and no other, as a service that lost a part of it.
	pub fn set_failing_for(&self, key: Option<&str>) {
		self.state().failing_for = key.map(str::to_owned);
	}

	/// Fails every request with status 503 while `failing`, as a service that is down.
	pub fn set_failing(&self, failing: bool) {
		self.state().failing = failing;
	}

	/// Cuts each read after `bytes` of the object, or no more with `None`.
	pub fn cut_reads_after(&self, bytes: Option<usize>) {
		self.state().cut_reads = bytes;
	}

	/// The objects that it holds, by their keys in the bucket.
	#[must_use]
	pub fn objects(&self) -> BTreeMap<String, Vec<u8>> {
		self.state().objects.clone()
	}

	/// How many multipart uploads are begun and neither completed nor aborted.
	#[must_use]
	pub fn open_uploads(&self) -> usize {
		self.state().uploads.len()
	}

	/// How many requests of `method` came, such as `GET`.
	#[must_use]
	pub fn requests(&self, method: &str) -> usize {
		self.state()
			.requests
			.iter()
			.filter(|(made, _)| made == method)
			.count()
	}

	/// Puts an object, as another program would.
	pub fn put(&self, key: &str, bytes: Vec<u8>) {
		self.state().objects.insert(key.to_owned(), bytes);
	}
}

impl Drop for FakeBucket {
	fn drop(&mut self) {
		self.shared.stopped.store(true, Ordering::SeqCst);
		// Wakes the thread that accepts, which then ends.
		let _ = TcpStream::connect_timeout(&self.address, Duration::from_secs(1));
	}
}

impl Shared {
	fn state(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// A request, as it came.
struct Incoming {
	method: String,
	/// The path, decoded.
	path: String,
	query: Vec<(String, String)>,
	/// Headers, by their lowercase names.
	headers: Vec<(String, String)>,
	body: Vec<u8>,
}

impl Incoming {
	fn header(&self, name: &str) -> Option<&str> {
		self.headers
			.iter()
			.find(|(header, _)| header == name)
			.map(|(_, value)| value.as_str())
	}

	fn query(&self, name: &str) -> Option<&str> {
		self.query
			.iter()
			.find(|(query, _)| query == name)
			.map(|(_, value)| value.as_str())
	}
}

/// An answer: its status, its headers, its body, and whether it is cut after so many bytes.
struct Outgoing {
	status: u16,
	headers: Vec<(String, String)>,
	body: Vec<u8>,
	cut: Option<usize>,
	/// A HEAD's answer: the length of a body that is not sent.
	head: Option<usize>,
}

impl Outgoing {
	fn status(status: u16) -> Self {
		Self {
			status,
			headers: Vec::new(),
			body: Vec::new(),
			cut: None,
			head: None,
		}
	}

	fn xml(status: u16, body: String) -> Self {
		let mut answer = Self::status(status);
		answer
			.headers
			.push(("Content-Type".to_owned(), "application/xml".to_owned()));
		answer.body = body.into_bytes();
		answer
	}

	fn error(status: u16, code: &str) -> Self {
		Self::xml(
			status,
			format!(
				"<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{code}</Message></Error>"
			),
		)
	}
}

/// Answers the requests of one connection until it ends.
fn serve(shared: &Shared, stream: TcpStream) -> io::Result<()> {
	stream.set_read_timeout(Some(Duration::from_secs(30)))?;
	let mut writer = stream.try_clone()?;
	let mut reader = BufReader::new(stream);
	loop {
		let Some(request) = read_request(&mut reader)? else {
			return Ok(());
		};
		if shared.stopped.load(Ordering::SeqCst) {
			return Ok(());
		}
		let answer = answer(shared, &request);
		let reason = match answer.status {
			200 => "OK",
			204 => "No Content",
			206 => "Partial Content",
			400 => "Bad Request",
			403 => "Forbidden",
			404 => "Not Found",
			416 => "Range Not Satisfiable",
			503 => "Service Unavailable",
			_ => "Other",
		};
		let length = answer.head.unwrap_or(answer.body.len());
		let mut head = format!(
			"HTTP/1.1 {} {reason}\r\nContent-Length: {length}\r\n",
			answer.status
		);
		for (name, value) in &answer.headers {
			let _ = write!(head, "{name}: {value}\r\n");
		}
		head.push_str("\r\n");
		writer.write_all(head.as_bytes())?;
		// The answer to a HEAD has no body, a refusal's either: a client that sends its next
		// request on the connection would read those bytes as the start of that one's answer.
		if answer.head.is_none() && request.method != "HEAD" {
			match answer.cut {
				Some(cut) if cut < answer.body.len() => {
					writer.write_all(&answer.body[..cut])?;
					writer.flush()?;
					return writer.shutdown(std::net::Shutdown::Both);
				}
				_ => writer.write_all(&answer.body)?,
			}
		}
		writer.flush()?;
	}
}

/// Reads a request, or `None` once the connection ends.
fn read_request(reader: &mut BufReader<TcpStream>) -> io::Result<Option<Incoming>> {
	let mut line = String::new();
	if reader.read_line(&mut line)? == 0 {
		return Ok(None);
	}
	let mut parts = line.split_whitespace();
	let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
		return Err(io::Error::other("no request line"));
	};
	let method = method.to_owned();
	let (path, query) = target.split_once('?').unwrap_or((target, ""));
	let path = decoded(path);
	let query = query
		.split('&')
		.filter(|pair| !pair.is_empty())
		.map(|pair| {
			let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
			(decoded(name), decoded(value))
		})
		.collect();
	let mut headers = Vec::new();
	loop {
		let mut line = String::new();
		reader.read_line(&mut line)?;
		let line = line.trim_end_matches(['\r', '\n']);
		if line.is_empty() {
			break;
		}
		if let Some((name, value)) = line.split_once(':') {
			headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
		}
	}
	let length: usize = headers
		.iter()
		.find(|(name, _)| name == "content-length")
		.and_then(|(_, value)| value.parse().ok())
		.unwrap_or(0);
	if length > MOST_BODY {
		return Err(io::Error::other("a body too large"));
	}
	let mut body = vec![0; length];
	reader.read_exact(&mut body)?;
	Ok(Some(Incoming {
		method,
		path,
		query,
		headers,
		body,
	}))
}

/// A text with its `%XX` decoded.
fn decoded(text: &str) -> String {
	let bytes = text.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut at = 0;
	while at < bytes.len() {
		if bytes[at] == b'%'
			&& at + 2 < bytes.len()
			&& let Some(byte) = std::str::from_utf8(&bytes[at + 1..at + 3])
				.ok()
				.and_then(|pair| u8::from_str_radix(pair, 16).ok())
		{
			out.push(byte);
			at += 3;
			continue;
		}
		out.push(bytes[at]);
		at += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

/// Whether the request bears a signature of the fake's keys, and the hash of its body.
fn signed(request: &Incoming) -> bool {
	let Some(authorization) = request
		.header("authorization")
		.and_then(parse_authorization)
	else {
		return false;
	};
	let (Some(time), Some(payload)) = (
		request.header("x-amz-date"),
		request.header("x-amz-content-sha256"),
	) else {
		return false;
	};
	if authorization.key_id != KEY_ID
		|| authorization.region != REGION
		|| authorization.service != "s3"
		|| !time.starts_with(&authorization.day)
		|| !authorization.signed.iter().any(|name| name == "host")
		|| !authorization.signed.iter().any(|name| name == "x-amz-date")
		|| payload != sha256_hex(&request.body)
	{
		return false;
	}
	let mut headers = Vec::new();
	for name in &authorization.signed {
		let Some(value) = request.header(name) else {
			return false;
		};
		headers.push((name.clone(), value.to_owned()));
	}
	let (signature, _) = sigv4::signature(
		&Request {
			method: &request.method,
			path: &request.path,
			query: &request.query,
			headers: &headers,
			payload,
		},
		time,
		&Scope {
			day: &authorization.day,
			region: REGION,
			service: "s3",
		},
		SECRET,
	);
	signature == authorization.signature
}

/// Answers a request.
fn answer(shared: &Shared, request: &Incoming) -> Outgoing {
	let mut state = shared.state();
	state
		.requests
		.push((request.method.clone(), request.path.clone()));
	if state.failing {
		return Outgoing::error(503, "ServiceUnavailable");
	}
	if !signed(request) {
		return Outgoing::error(403, "SignatureDoesNotMatch");
	}
	let Some(key) = request
		.path
		.strip_prefix(&format!("/{BUCKET}/"))
		.filter(|key| !key.is_empty())
	else {
		return Outgoing::error(404, "NoSuchBucket");
	};
	let key = key.to_owned();
	if state.failing_for.as_ref() == Some(&key) {
		return Outgoing::error(500, "InternalError");
	}
	match (request.method.as_str(), request.query("uploadId")) {
		("PUT", Some(upload)) => {
			let Some(number) = request
				.query("partNumber")
				.and_then(|number| number.parse::<u32>().ok())
				.filter(|number| (1..=10_000).contains(number))
			else {
				return Outgoing::error(400, "InvalidArgument");
			};
			let etag = format!("\"{}\"", &sha256_hex(&request.body)[..32]);
			let Some((_, parts)) = state.uploads.get_mut(upload) else {
				return Outgoing::error(404, "NoSuchUpload");
			};
			parts.insert(number, (etag.clone(), request.body.clone()));
			let mut answer = Outgoing::status(200);
			answer.headers.push(("ETag".to_owned(), etag));
			answer
		}
		("PUT", None) => {
			state.objects.insert(key, request.body.clone());
			let mut answer = Outgoing::status(200);
			answer.headers.push((
				"ETag".to_owned(),
				format!("\"{}\"", &sha256_hex(&request.body)[..32]),
			));
			answer
		}
		("POST", None) if request.query("uploads").is_some() => {
			state.next_upload += 1;
			// An ID with what a query must encode.
			let upload = format!("up+{}/x=", state.next_upload);
			state
				.uploads
				.insert(upload.clone(), (key.clone(), BTreeMap::new()));
			Outgoing::xml(
				200,
				format!(
					"<?xml version=\"1.0\" encoding=\"UTF-8\"?><InitiateMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{}</UploadId></InitiateMultipartUploadResult>",
					escaped(&key),
					escaped(&upload)
				),
			)
		}
		("POST", Some(upload)) => complete(&mut state, &key, upload, &request.body),
		("DELETE", Some(upload)) => match state.uploads.remove(upload) {
			Some(_) => Outgoing::status(204),
			None => Outgoing::error(404, "NoSuchUpload"),
		},
		("DELETE", None) => {
			state.objects.remove(&key);
			Outgoing::status(204)
		}
		("HEAD", None) => match state.objects.get(&key) {
			Some(bytes) => {
				let mut answer = Outgoing::status(200);
				answer.head = Some(bytes.len());
				answer
			}
			None => Outgoing::status(404),
		},
		("GET", None) => read(&state, &key, request),
		_ => Outgoing::error(400, "NotImplemented"),
	}
}

/// Answers a read of an object, whole or from a range.
fn read(state: &State, key: &str, request: &Incoming) -> Outgoing {
	let Some(bytes) = state.objects.get(key) else {
		return Outgoing::error(404, "NoSuchKey");
	};
	let mut answer = match request.header("range") {
		None => {
			let mut answer = Outgoing::status(200);
			answer.body.clone_from(bytes);
			answer
		}
		Some(range) => {
			let Some((first, last)) = range
				.strip_prefix("bytes=")
				.and_then(|range| range.split_once('-'))
			else {
				return Outgoing::error(400, "InvalidRange");
			};
			let Ok(first) = first.parse::<usize>() else {
				return Outgoing::error(400, "InvalidRange");
			};
			let last = last
				.parse::<usize>()
				.map_or(bytes.len().saturating_sub(1), |last| {
					last.min(bytes.len().saturating_sub(1))
				});
			if first >= bytes.len() || last < first {
				return Outgoing::error(416, "InvalidRange");
			}
			let mut answer = Outgoing::status(206);
			answer.headers.push((
				"Content-Range".to_owned(),
				format!("bytes {first}-{last}/{}", bytes.len()),
			));
			answer.body = bytes[first..=last].to_vec();
			answer
		}
	};
	answer.cut = state.cut_reads;
	answer
}

/// Completes a multipart upload from the parts that its body lists, as S3 does: each but the
/// last of 5 MiB at least, with the ETags they were given.
fn complete(state: &mut State, key: &str, upload: &str, body: &[u8]) -> Outgoing {
	let Some((upload_key, parts)) = state.uploads.get(upload) else {
		return Outgoing::error(404, "NoSuchUpload");
	};
	if upload_key != key {
		return Outgoing::error(400, "InvalidRequest");
	}
	let body = String::from_utf8_lossy(body);
	let numbers = elements(&body, "PartNumber");
	let etags = elements(&body, "ETag");
	if numbers.is_empty() || numbers.len() != etags.len() {
		return Outgoing::error(400, "MalformedXML");
	}
	let mut bytes = Vec::new();
	for (index, (number, etag)) in numbers.iter().zip(&etags).enumerate() {
		let Some((stored, part)) = number
			.parse::<u32>()
			.ok()
			.and_then(|number| parts.get(&number))
		else {
			return Outgoing::error(400, "InvalidPart");
		};
		if stored != etag {
			return Outgoing::error(400, "InvalidPart");
		}
		if index + 1 < numbers.len() && (part.len() as u64) < LEAST_PART {
			// As S3 may say it: in an answer of status 200.
			return Outgoing::xml(
				200,
				"<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>EntityTooSmall</Code></Error>"
					.to_owned(),
			);
		}
		bytes.extend_from_slice(part);
	}
	state.uploads.remove(upload);
	state.objects.insert(key.to_owned(), bytes);
	Outgoing::xml(
		200,
		format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{}</Key></CompleteMultipartUploadResult>",
			escaped(key)
		),
	)
}
