//! AWS's Signature Version 4, by which an S3 service knows a request's sender and that
//! nobody changed it: an HMAC-SHA256 of the request in a canonical form, with a key derived
//! from the secret for one day, region and service. The tests check it against the examples
//! that AWS publishes.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

/// The hex SHA-256 of nothing, a request's payload when it has none.
pub(crate) const EMPTY_PAYLOAD: &str =
	"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The algorithm, as the string to sign and the `Authorization` header name it.
const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// What a request's signature covers.
pub(crate) struct Request<'a> {
	/// Its method, such as `GET`.
	pub method: &'a str,
	/// Its path, not yet encoded.
	pub path: &'a str,
	/// Its query's names and values, not yet encoded.
	pub query: &'a [(String, String)],
	/// The headers that the signature covers, `host` and `x-amz-date` among them, in any case.
	pub headers: &'a [(String, String)],
	/// The hex SHA-256 of its payload.
	pub payload: &'a str,
}

/// Where a signature holds: the day of the request, as `YYYYMMDD`, the region and the
/// service.
pub(crate) struct Scope<'a> {
	pub day: &'a str,
	pub region: &'a str,
	pub service: &'a str,
}

impl Scope<'_> {
	fn text(&self) -> String {
		format!("{}/{}/{}/aws4_request", self.day, self.region, self.service)
	}
}

/// A text encoded as SigV4 encodes paths and queries: every byte but the letters, digits,
/// `-`, `.`, `_` and `~` as `%` and two uppercase hex digits, and `/` too unless `slash` is
/// false.
pub(crate) fn uri_encode(text: &str, slash: bool) -> String {
	use std::fmt::Write as _;
	let mut encoded = String::with_capacity(text.len());
	for byte in text.bytes() {
		if byte.is_ascii_alphanumeric()
			|| matches!(byte, b'-' | b'.' | b'_' | b'~')
			|| (byte == b'/' && !slash)
		{
			encoded.push(char::from(byte));
		} else {
			let _ = write!(encoded, "%{byte:02X}");
		}
	}
	encoded
}

/// A query in canonical form: each name and value encoded, sorted by name and then value,
/// joined by `&`. The same text serves as the query of the request's URL.
pub(crate) fn canonical_query(query: &[(String, String)]) -> String {
	let mut pairs: Vec<(String, String)> = query
		.iter()
		.map(|(name, value)| (uri_encode(name, true), uri_encode(value, true)))
		.collect();
	pairs.sort();
	pairs
		.iter()
		.map(|(name, value)| format!("{name}={value}"))
		.collect::<Vec<_>>()
		.join("&")
}

/// The request in canonical form, and the names of the headers that it signs, joined by `;`.
pub(crate) fn canonical_request(request: &Request<'_>) -> (String, String) {
	let mut headers: Vec<(String, String)> = request
		.headers
		.iter()
		.map(|(name, value)| {
			(
				name.to_ascii_lowercase(),
				value.split_whitespace().collect::<Vec<_>>().join(" "),
			)
		})
		.collect();
	headers.sort();
	let signed = headers
		.iter()
		.map(|(name, _)| name.as_str())
		.collect::<Vec<_>>()
		.join(";");
	let mut canonical = format!(
		"{}\n{}\n{}\n",
		request.method,
		uri_encode(request.path, false),
		canonical_query(request.query)
	);
	for (name, value) in &headers {
		canonical.push_str(name);
		canonical.push(':');
		canonical.push_str(value);
		canonical.push('\n');
	}
	canonical.push('\n');
	canonical.push_str(&signed);
	canonical.push('\n');
	canonical.push_str(request.payload);
	(canonical, signed)
}

/// The string that the key signs, for a request at `time`, as `YYYYMMDDTHHMMSSZ`.
fn string_to_sign(time: &str, scope: &Scope<'_>, canonical: &str) -> String {
	format!(
		"{ALGORITHM}\n{time}\n{}\n{}",
		scope.text(),
		sha256_hex(canonical.as_bytes())
	)
}

/// The key that signs requests in `scope`, derived from the secret.
fn signing_key(secret: &str, scope: &Scope<'_>) -> Zeroizing<[u8; 32]> {
	let first = Zeroizing::new(format!("AWS4{secret}"));
	let day = hmac(first.as_bytes(), scope.day.as_bytes());
	let region = hmac(day.as_slice(), scope.region.as_bytes());
	let service = hmac(region.as_slice(), scope.service.as_bytes());
	hmac(service.as_slice(), b"aws4_request")
}

/// The signature of a request at `time`, as `YYYYMMDDTHHMMSSZ`, and the names of the
/// headers that it signs.
pub(crate) fn signature(
	request: &Request<'_>,
	time: &str,
	scope: &Scope<'_>,
	secret: &str,
) -> (String, String) {
	let (canonical, signed) = canonical_request(request);
	let key = signing_key(secret, scope);
	let text = string_to_sign(time, scope, &canonical);
	(
		hex(hmac(key.as_slice(), text.as_bytes()).as_slice()),
		signed,
	)
}

/// The `Authorization` header of a request at `time`, by the key `key_id` with its secret.
pub(crate) fn authorization(
	request: &Request<'_>,
	time: &str,
	scope: &Scope<'_>,
	key_id: &str,
	secret: &str,
) -> String {
	let (signature, signed) = signature(request, time, scope, secret);
	format!(
		"{ALGORITHM} Credential={key_id}/{}, SignedHeaders={signed}, Signature={signature}",
		scope.text()
	)
}

#[cfg(any(test, feature = "testing"))]
/// An `Authorization` header's parts: the key's ID, the scope's day, region and service, the
/// signed headers' names and the signature; `None` if it is not SigV4's.
pub(crate) fn parse_authorization(header: &str) -> Option<Authorization> {
	let rest = header.strip_prefix(ALGORITHM)?.trim_start();
	let mut credential = None;
	let mut signed = None;
	let mut signature = None;
	for part in rest.split(',') {
		let (name, value) = part.trim().split_once('=')?;
		match name {
			"Credential" => credential = Some(value),
			"SignedHeaders" => signed = Some(value),
			"Signature" => signature = Some(value),
			_ => return None,
		}
	}
	let mut credential = credential?.split('/');
	let parsed = Authorization {
		key_id: credential.next()?.to_owned(),
		day: credential.next()?.to_owned(),
		region: credential.next()?.to_owned(),
		service: credential.next()?.to_owned(),
		signed: signed?.split(';').map(str::to_owned).collect(),
		signature: signature?.to_owned(),
	};
	(credential.next() == Some("aws4_request") && credential.next().is_none()).then_some(parsed)
}

/// An `Authorization` header of SigV4, read.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug)]
pub(crate) struct Authorization {
	pub key_id: String,
	pub day: String,
	pub region: String,
	pub service: String,
	pub signed: Vec<String>,
	pub signature: String,
}

/// A moment in seconds since 1970 as SigV4 writes it, `YYYYMMDDTHHMMSSZ`, in UTC.
pub(crate) fn amz_time(seconds: u64) -> String {
	let days = seconds / 86_400;
	let second = seconds % 86_400;
	// Days to a civil date, after Howard Hinnant's `civil_from_days`.
	let shifted = days + 719_468;
	let era = shifted / 146_097;
	let of_era = shifted % 146_097;
	let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
	let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
	let shifted_month = (5 * of_year + 2) / 153;
	let day = of_year - (153 * shifted_month + 2) / 5 + 1;
	let month = if shifted_month < 10 {
		shifted_month + 3
	} else {
		shifted_month - 9
	};
	let year = year_of_era + era * 400 + u64::from(month <= 2);
	format!(
		"{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
		second / 3_600,
		second / 60 % 60,
		second % 60
	)
}

/// The hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
	hex(&Sha256::digest(bytes))
}

/// HMAC-SHA256, its output wiped once dropped.
fn hmac(key: &[u8], message: &[u8]) -> Zeroizing<[u8; 32]> {
	let mut mac =
		<Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes keys of any length");
	mac.update(message);
	let output = mac.finalize().into_bytes();
	let mut bytes = Zeroizing::new([0; 32]);
	bytes.copy_from_slice(&output);
	bytes
}

/// Bytes as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes
		.iter()
		.fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
			let _ = write!(text, "{byte:02x}");
			text
		})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The examples' keys, of Amazon S3's documentation: "Signature Calculations for the
	/// Authorization Header: Transferring Payload in a Single Chunk", in its Developer Guide.
	const S3_KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
	const S3_SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
	const S3_TIME: &str = "20130524T000000Z";
	const S3_SCOPE: Scope<'static> = Scope {
		day: "20130524",
		region: "us-east-1",
		service: "s3",
	};

	fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
		pairs
			.iter()
			.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
			.collect()
	}

	/// Checks a request against its canonical form, string to sign, signature and header.
	fn check(request: &Request<'_>, canonical: &str, to_sign: &str, header: &str) {
		let (made, _) = canonical_request(request);
		assert_eq!(made, canonical);
		assert_eq!(string_to_sign(S3_TIME, &S3_SCOPE, &made), to_sign);
		// The examples write no space after the commas, which AWS takes either way.
		assert_eq!(
			authorization(request, S3_TIME, &S3_SCOPE, S3_KEY_ID, S3_SECRET).replace(", ", ","),
			header
		);
	}

	#[test]
	fn the_s3_example_of_a_get_of_an_object_with_a_range() {
		let headers = pairs(&[
			("Host", "examplebucket.s3.amazonaws.com"),
			("Range", "bytes=0-9 "),
			("x-amz-content-sha256", EMPTY_PAYLOAD),
			("x-amz-date", " 20130524T000000Z "),
		]);
		check(
			&Request {
				method: "GET",
				path: "/test.txt",
				query: &[],
				headers: &headers,
				payload: EMPTY_PAYLOAD,
			},
			"GET\n/test.txt\n\nhost:examplebucket.s3.amazonaws.com\nrange:bytes=0-9\nx-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nx-amz-date:20130524T000000Z\n\nhost;range;x-amz-content-sha256;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
			"AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\n7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972",
			"AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
		);
	}

	#[test]
	fn the_s3_example_of_a_put_of_an_object_whose_name_is_encoded() {
		let payload = sha256_hex(b"Welcome to Amazon S3.");
		assert_eq!(
			payload,
			"44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
		);
		let headers = pairs(&[
			("Host", "examplebucket.s3.amazonaws.com"),
			("Date", "Fri, 24 May 2013 00:00:00 GMT"),
			("x-amz-date", "20130524T000000Z"),
			("x-amz-storage-class", "REDUCED_REDUNDANCY"),
			("x-amz-content-sha256", &payload),
		]);
		check(
			&Request {
				method: "PUT",
				path: "/test$file.text",
				query: &[],
				headers: &headers,
				payload: &payload,
			},
			"PUT\n/test%24file.text\n\ndate:Fri, 24 May 2013 00:00:00 GMT\nhost:examplebucket.s3.amazonaws.com\nx-amz-content-sha256:44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072\nx-amz-date:20130524T000000Z\nx-amz-storage-class:REDUCED_REDUNDANCY\n\ndate;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class\n44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072",
			"AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\n9e0e90d9c76de8fa5b200d8c849cd5b8dc7a3be3951ddb7f6a76b4158342019d",
			"AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class,Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
		);
	}

	#[test]
	fn the_s3_examples_with_a_query() {
		let headers = pairs(&[
			("Host", "examplebucket.s3.amazonaws.com"),
			("x-amz-date", "20130524T000000Z"),
			("x-amz-content-sha256", EMPTY_PAYLOAD),
		]);
		check(
			&Request {
				method: "GET",
				path: "/",
				query: &pairs(&[("lifecycle", "")]),
				headers: &headers,
				payload: EMPTY_PAYLOAD,
			},
			"GET\n/\nlifecycle=\nhost:examplebucket.s3.amazonaws.com\nx-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nx-amz-date:20130524T000000Z\n\nhost;x-amz-content-sha256;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
			"AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\n9766c798316ff2757b517bc739a67f6213b4ab36dd5da2f94eaebf79c77395ca",
			"AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;x-amz-content-sha256;x-amz-date,Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
		);
		check(
			&Request {
				method: "GET",
				path: "/",
				query: &pairs(&[("prefix", "J"), ("max-keys", "2")]),
				headers: &headers,
				payload: EMPTY_PAYLOAD,
			},
			"GET\n/\nmax-keys=2&prefix=J\nhost:examplebucket.s3.amazonaws.com\nx-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nx-amz-date:20130524T000000Z\n\nhost;x-amz-content-sha256;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
			"AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\ndf57d21db20da04d7fa30298dd4488ba3a2b47ca3a489c74750e0f1e7df1b9b7",
			"AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;x-amz-content-sha256;x-amz-date,Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
		);
	}

	/// `get-vanilla` of AWS's test suite of SigV4, as aws-c-auth keeps it in
	/// `tests/aws-signing-test-suite/v4/get-vanilla`: another service, and no header of the
	/// payload's hash.
	#[test]
	fn the_test_suites_get_vanilla() {
		let headers = pairs(&[
			("Host", "example.amazonaws.com"),
			("X-Amz-Date", "20150830T123600Z"),
		]);
		let request = Request {
			method: "GET",
			path: "/",
			query: &[],
			headers: &headers,
			payload: EMPTY_PAYLOAD,
		};
		let scope = Scope {
			day: "20150830",
			region: "us-east-1",
			service: "service",
		};
		let (canonical, _) = canonical_request(&request);
		assert_eq!(
			canonical,
			"GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
		);
		assert_eq!(
			string_to_sign("20150830T123600Z", &scope, &canonical),
			"AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/service/aws4_request\nbb579772317eb040ac9ed261061d46c1f17a8133879d6129b6e1c25292927e63"
		);
		assert_eq!(
			authorization(
				&request,
				"20150830T123600Z",
				&scope,
				"AKIDEXAMPLE",
				"wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"
			),
			"AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
		);
	}

	#[test]
	fn an_authorization_header_reads_back() {
		let header = "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa0";
		let parsed = parse_authorization(header).expect("reads");
		assert_eq!(parsed.key_id, "AKIDEXAMPLE");
		assert_eq!(parsed.day, "20150830");
		assert_eq!(parsed.region, "us-east-1");
		assert_eq!(parsed.service, "service");
		assert_eq!(parsed.signed, ["host", "x-amz-date"]);
		assert_eq!(parsed.signature, "5fa0");
		assert!(parse_authorization("Basic abc").is_none());
		assert!(
			parse_authorization(
				"AWS4-HMAC-SHA256 Credential=A/B/C/D/other, SignedHeaders=host, Signature=1"
			)
			.is_none()
		);
	}

	#[test]
	fn moments_are_written_in_utc() {
		assert_eq!(amz_time(0), "19700101T000000Z");
		assert_eq!(amz_time(1_369_353_600), "20130524T000000Z");
		assert_eq!(amz_time(1_440_938_160), "20150830T123600Z");
		// A leap day, and the last second of a year.
		assert_eq!(amz_time(1_709_164_800), "20240229T000000Z");
		assert_eq!(amz_time(1_798_761_599), "20261231T235959Z");
	}

	#[test]
	fn only_unreserved_bytes_stay_as_they_are() {
		assert_eq!(uri_encode("a-Z_0.~", true), "a-Z_0.~");
		assert_eq!(uri_encode("a b/c+é", true), "a%20b%2Fc%2B%C3%A9");
		assert_eq!(uri_encode("a b/c", false), "a%20b/c");
	}
}
