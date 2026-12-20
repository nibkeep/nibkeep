//! Who may use a relay: everyone, or the endpoints that its list names.

use std::path::Path;

use iroh::SecretKey;
use nibkeep_relay::forward::{Access, Error, Event, ListError};
use nibkeep_relay::testing::{self, Local};

use crate::{endpoint, events, folder, home_relay, new_key, wait_for};

/// Writes the list: each key's endpoint ID in z-base-32, on a line of its own, after a comment.
fn write_list(path: &Path, keys: &[&SecretKey]) {
	let mut text = String::from("# The endpoints that this relay forwards for.\n\n");
	for key in keys {
		text.push_str(&key.public().to_z32());
		text.push_str("  # a device\n");
	}
	std::fs::write(path, text).expect("written");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_relay_takes_every_endpoint() {
	let folder = folder("access-open");
	let (events, _) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Open).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	for _ in 0..3 {
		let endpoint = endpoint(&relay, new_key()).await;
		assert_eq!(home_relay(&endpoint).await, Ok(()));
		endpoint.close().await;
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_relay_refuses_an_endpoint_it_does_not_list_until_its_list_does() {
	let folder = folder("access-listed");
	let list = folder.join("endpoints");
	let (anna, ben) = (new_key(), new_key());
	write_list(&list, &[&anna]);
	let (events, mut seen) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Listed(list.clone())).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	let listed = endpoint(&relay, anna.clone()).await;
	assert_eq!(home_relay(&listed).await, Ok(()));
	let unlisted = endpoint(&relay, ben.clone()).await;
	assert_eq!(
		home_relay(&unlisted).await,
		Err("not listed on this relay".to_owned())
	);
	let refused = wait_for(&mut seen, |event| matches!(event, Event::Refused { .. })).await;
	assert!(matches!(refused, Event::Refused { endpoint, others: 0 } if endpoint == ben.public()));
	unlisted.close().await;

	write_list(&list, &[&anna, &ben]);
	let read = wait_for(&mut seen, |event| matches!(event, Event::Listed { .. })).await;
	assert!(matches!(read, Event::Listed { endpoints: 2 }), "{read:?}");
	let now_listed = endpoint(&relay, ben).await;
	assert_eq!(home_relay(&now_listed).await, Ok(()));
	listed.close().await;
	now_listed.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endpoint_taken_off_the_list_is_disconnected() {
	let folder = folder("access-taken-off");
	let list = folder.join("endpoints");
	let anna = new_key();
	write_list(&list, &[&anna]);
	let (events, mut seen) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Listed(list.clone())).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	let endpoint = endpoint(&relay, anna).await;
	assert_eq!(home_relay(&endpoint).await, Ok(()));
	// The relay told of its list as it started.
	let first = wait_for(&mut seen, |event| matches!(event, Event::Listed { .. })).await;
	assert!(matches!(first, Event::Listed { endpoints: 1 }), "{first:?}");
	write_list(&list, &[]);
	let read = wait_for(&mut seen, |event| matches!(event, Event::Listed { .. })).await;
	assert!(matches!(read, Event::Listed { endpoints: 0 }), "{read:?}");
	// It is let go at once, and refused as it connects again.
	assert_eq!(
		home_relay_refused(&endpoint).await,
		"not listed on this relay".to_owned()
	);
	endpoint.close().await;
}

/// Waits until the endpoint's home relay refuses it, and gives the reason.
async fn home_relay_refused(endpoint: &iroh::Endpoint) -> String {
	use iroh::Watcher as _;
	let mut statuses = endpoint.home_relay_status();
	let deadline = std::time::Instant::now() + crate::WAIT;
	loop {
		if let Some(reason) = statuses
			.get()
			.iter()
			.find_map(|status| status.auth_denied_reason().map(str::to_owned))
		{
			return reason;
		}
		assert!(std::time::Instant::now() < deadline, "not refused");
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_does_not_read_leaves_the_endpoints_listed_before() {
	let folder = folder("access-bad-list");
	let list = folder.join("endpoints");
	let anna = new_key();
	write_list(&list, &[&anna]);
	let (events, mut seen) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Listed(list.clone())).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	let text = format!("{}\nnot an endpoint\n", anna.public().to_z32());
	std::fs::write(&list, text).expect("written");
	let refused = wait_for(&mut seen, |event| matches!(event, Event::ListNotRead(_))).await;
	assert!(
		matches!(
			&refused,
			Event::ListNotRead(ListError::Line { line: 2, .. })
		),
		"{refused:?}"
	);
	// Taken away, the file leaves the list as it was too.
	std::fs::remove_file(&list).expect("removed");
	let gone = wait_for(&mut seen, |event| matches!(event, Event::ListNotRead(_))).await;
	assert!(
		matches!(&gone, Event::ListNotRead(ListError::Read { .. })),
		"{gone:?}"
	);
	let endpoint = endpoint(&relay, anna).await;
	assert_eq!(home_relay(&endpoint).await, Ok(()));
	endpoint.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_relay_does_not_start_without_a_list_that_reads() {
	let folder = folder("access-no-list");
	let list = folder.join("endpoints");
	let (events, _) = events();
	let missing = Local::start(
		testing::settings(&folder, Access::Listed(list.clone())).expect("settings"),
		events.clone(),
	)
	.await;
	assert!(
		matches!(missing, Err(Error::List(ListError::Read { .. }))),
		"{missing:?}"
	);
	std::fs::write(&list, "# a comment\nybndrfg8ejkmcpqxot1uwisza345h769\n").expect("written");
	let wrong = Local::start(
		testing::settings(&folder, Access::Listed(list)).expect("settings"),
		events,
	)
	.await;
	assert!(
		matches!(wrong, Err(Error::List(ListError::Line { line: 2, .. }))),
		"{wrong:?}"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_relay_also_forwards_for_the_endpoints_its_mailboxes_admit() {
	use nibkeep_base::MailboxId;
	use nibkeep_crypto::Ed25519SigningKey;
	use nibkeep_relay::forward::Admits;
	use nibkeep_relay::mailbox::Settings;
	use nibkeep_relay::testing::{TestClock, mailboxes};
	use nibkeep_sync::mailbox::{Caller, Mailboxes as _, Token};
	use nibkeep_testkit::{TestRng, millis_at};
	use std::sync::Arc;
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::time::Duration;

	let folder = folder("access-mailboxes");
	let list = folder.join("endpoints");
	write_list(&list, &[]);
	let clock = TestClock::at(millis_at("2027-01-15", 12, 0));
	let mut store =
		mailboxes(&folder.join("mailboxes"), Settings::default(), &clock).expect("opens");
	// A replica that proved its key by a hello to the mailbox it opened, and a guest that
	// presented a pass.
	let mut rng = TestRng::new("access mailboxes");
	let (replica, guest, stranger) = (new_key(), new_key(), new_key());
	let caller = Caller {
		mailbox: MailboxId::from_random_bytes(rng.bytes()),
		key: rng.signing_key().short_key(),
		endpoint: *replica.public().as_bytes(),
	};
	let relay_key = Ed25519SigningKey::from_bytes(&rng.bytes());
	let token = Token::sign(&relay_key, caller.mailbox, 1 << 30, clock.now() + 1);
	assert!(store.open(&token, &caller).expect("opens"));
	store.welcome(&caller).expect("welcomes");
	let pass = store.guest_pass(&caller).expect("asks").expect("a pass");
	store
		.present(&pass.pass, guest.public().as_bytes())
		.expect("presents")
		.expect("works");
	let mut settings = testing::settings(&folder, Access::Listed(list)).expect("settings");
	let admitting = store.clone();
	// Whether the store does not read now.
	let fails = Arc::new(AtomicBool::new(false));
	let unread = Arc::clone(&fails);
	settings.admits = Some(Admits::new(move |endpoint| {
		if unread.load(Ordering::SeqCst) {
			return None;
		}
		admitting.forwards(endpoint.as_bytes()).ok()
	}));
	let (events, _) = events();
	let relay = Local::start(settings, events).await.expect("a relay");
	let admitted = endpoint(&relay, guest).await;
	assert_eq!(home_relay(&admitted).await, Ok(()));
	admitted.close().await;
	let refused = endpoint(&relay, stranger).await;
	assert_eq!(
		home_relay(&refused).await,
		Err("not listed on this relay".to_owned())
	);
	refused.close().await;

	// While the store does not read, the relay lets a connected device stay, and no new one in.
	let admitted = endpoint(&relay, replica).await;
	assert_eq!(home_relay(&admitted).await, Ok(()));
	fails.store(true, Ordering::SeqCst);
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(home_relay(&admitted).await, Ok(()));
	let late = endpoint(&relay, new_key()).await;
	assert_eq!(
		home_relay(&late).await,
		Err("not listed on this relay".to_owned())
	);
	late.close().await;
	assert_eq!(home_relay(&admitted).await, Ok(()));
	fails.store(false, Ordering::SeqCst);

	// The relay lets go of a connected device that the owner devices remove.
	let remover = Caller {
		key: rng.signing_key().short_key(),
		endpoint: [9; 32],
		..caller
	};
	store
		.set_owners(&caller, &[caller.key.id(), remover.key.id()])
		.expect("sets")
		.expect("takes");
	store
		.set_owners(&remover, &[remover.key.id()])
		.expect("sets")
		.expect("takes");
	assert_eq!(
		home_relay_refused(&admitted).await,
		"not listed on this relay".to_owned()
	);
	admitted.close().await;
}
