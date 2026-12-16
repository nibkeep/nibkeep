//! The client of a bucket with an S3 interface against a fake in the test's process, which
//! checks each request's signature: objects whole and in parts, reads from an offset that go
//! on after a cut, and a bucket that fails and comes back.

use std::io::Read as _;

use nibkeep_relay::bucket::{Bucket, BucketError, BucketKeys, LEAST_PART};
use nibkeep_relay::testing::FakeBucket;

/// Bytes that differ from place to place, so that a read from a wrong offset shows.
fn bytes(length: usize) -> Vec<u8> {
	(0..length)
		.map(|index| u8::try_from((index * 7 + index / 256) % 251).expect("a byte"))
		.collect()
}

fn read(bucket: &Bucket, key: &str, offset: u64, length: u64) -> Option<Vec<u8>> {
	let mut reader = bucket.read_from(key, offset, length).expect("reads")?;
	let mut read = Vec::new();
	reader.read_to_end(&mut read).expect("reads to its end");
	Some(read)
}

#[test]
fn an_object_goes_up_reads_from_an_offset_and_goes() {
	let fake = FakeBucket::start().expect("starts");
	let bucket = fake.client().expect("a client");
	bucket.check().expect("the keys hold");
	let object = bytes(300_000);
	bucket.put("a/b c+d", object.clone()).expect("puts");
	assert_eq!(fake.objects().get("a/b c+d"), Some(&object));
	assert_eq!(bucket.head("a/b c+d").expect("heads"), Some(300_000));
	assert_eq!(read(&bucket, "a/b c+d", 0, 300_000).as_ref(), Some(&object));
	assert_eq!(
		read(&bucket, "a/b c+d", 123_457, 300_000 - 123_457).as_deref(),
		Some(&object[123_457..])
	);
	assert_eq!(
		read(&bucket, "a/b c+d", 300_000, 0).as_deref(),
		Some(&[][..])
	);
	bucket.delete("a/b c+d").expect("deletes");
	assert!(fake.objects().is_empty());
	assert_eq!(bucket.head("a/b c+d").expect("heads"), None);
	assert_eq!(read(&bucket, "a/b c+d", 0, 10), None);
	// What is not there deletes as well.
	bucket.delete("a/b c+d").expect("deletes again");
}

#[test]
fn a_bucket_refuses_another_secret() {
	let fake = FakeBucket::start().expect("starts");
	let wrong = Bucket::open(
		fake.place(),
		BucketKeys::new(fake.keys().id().to_owned(), "another".to_owned()),
	)
	.expect("a client");
	let error = wrong.check().expect_err("refused");
	assert!(error.refuses_the_keys(), "{error}");
	assert!(!error.to_string().contains("another"));
	assert!(
		wrong
			.put("x", vec![1])
			.expect_err("refused")
			.refuses_the_keys()
	);
	assert!(fake.objects().is_empty());
}

#[test]
fn a_large_object_goes_up_in_parts() {
	let fake = FakeBucket::start().expect("starts");
	let bucket = fake.client().expect("a client");
	let part = usize::try_from(LEAST_PART).expect("a size");
	let object = bytes(2 * part + 1_000);
	assert_eq!(bucket.parts_of(object.len() as u64), Some(LEAST_PART));
	let upload = bucket.start_upload("big").expect("begins");
	let etags: Vec<String> = object
		.chunks(part)
		.zip(1..)
		.map(|(chunk, number)| {
			bucket
				.upload_part("big", &upload, number, chunk.to_vec())
				.expect("a part")
		})
		.collect();
	assert_eq!(etags.len(), 3);
	assert_eq!(fake.open_uploads(), 1);
	bucket
		.finish_upload("big", &upload, &etags)
		.expect("completes");
	assert_eq!(fake.open_uploads(), 0);
	assert_eq!(fake.objects().get("big"), Some(&object));
	assert_eq!(
		read(&bucket, "big", 0, object.len() as u64).as_ref(),
		Some(&object)
	);
	// An upload abandoned leaves nothing.
	let upload = bucket.start_upload("other").expect("begins");
	bucket
		.upload_part("other", &upload, 1, vec![1; 10])
		.expect("a part");
	bucket.abort_upload("other", &upload).expect("aborts");
	bucket.abort_upload("other", &upload).expect("aborts again");
	assert_eq!(fake.open_uploads(), 0);
	assert!(!fake.objects().contains_key("other"));
}

#[test]
fn a_refusal_in_an_answer_of_status_200_is_a_refusal() {
	let fake = FakeBucket::start().expect("starts");
	let bucket = fake.client().expect("a client");
	let upload = bucket.start_upload("small").expect("begins");
	let etags = vec![
		bucket
			.upload_part("small", &upload, 1, vec![1; 10])
			.expect("a part"),
		bucket
			.upload_part("small", &upload, 2, vec![2; 10])
			.expect("a part"),
	];
	let error = bucket
		.finish_upload("small", &upload, &etags)
		.expect_err("parts too small");
	assert_eq!(
		error,
		BucketError::Refused {
			status: 200,
			code: "EntityTooSmall".to_owned()
		}
	);
	assert!(!fake.objects().contains_key("small"));
}

#[test]
fn a_read_that_is_cut_goes_on_from_where_it_was() {
	let fake = FakeBucket::start().expect("starts");
	let bucket = fake.client().expect("a client");
	let object = bytes(100_000);
	bucket.put("cut", object.clone()).expect("puts");
	fake.cut_reads_after(Some(7_000));
	assert_eq!(
		read(&bucket, "cut", 1, 99_999).as_deref(),
		Some(&object[1..])
	);
	assert!(fake.requests("GET") >= 15);
}

#[test]
fn a_bucket_that_fails_fails_requests_until_it_comes_back() {
	let fake = FakeBucket::start().expect("starts");
	let bucket = fake.client().expect("a client");
	bucket.put("kept", bytes(1_000)).expect("puts");
	fake.set_failing(true);
	let error = bucket.put("new", bytes(10)).expect_err("fails");
	assert!(
		matches!(error, BucketError::Refused { status: 503, .. }),
		"{error}"
	);
	assert!(!error.refuses_the_keys());
	assert!(bucket.read_from("kept", 0, 1_000).is_err());
	assert!(bucket.delete("kept").is_err());
	fake.set_failing(false);
	bucket.put("new", bytes(10)).expect("puts");
	assert_eq!(read(&bucket, "kept", 0, 1_000), Some(bytes(1_000)));
	// One that fails while it is read fails the read, after its tries.
	let mut reader = bucket
		.read_from("kept", 0, 1_000)
		.expect("reads")
		.expect("there");
	fake.cut_reads_after(Some(0));
	let mut first = [0; 1];
	let _ = reader.read(&mut first);
	let mut rest = Vec::new();
	// The first answer came before the cut: it reads whole, or fails; it never reads short.
	match reader.read_to_end(&mut rest) {
		Ok(_) => assert_eq!(rest.len(), 999),
		Err(error) => assert!(!error.to_string().is_empty()),
	}
	fake.cut_reads_after(None);
	drop(fake);
	let error = bucket.head("kept").expect_err("gone");
	assert!(matches!(error, BucketError::Unreachable(_)), "{error}");
}
