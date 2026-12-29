//! AI agents as replicas of their user ([technical design: AI agents]): paired with a key of their
//! own and no secrets key, marked as AI agents' in the list of replicas, named in history
//! as such, unable to purge, govern or change the library's own records, and revoked on
//! their own.
//!
//! [technical design: AI agents]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#14-ai-agents

use crate::common;

use std::path::PathBuf;

use crate::common::{library, now, pair_ai_agent_named, pair_named, sync_in_memory};
use nibkeep_base::EntityId;
use nibkeep_crypto::PassphraseParams;
use nibkeep_model::{FieldDef, FieldName, Name, TypeDef, TypeName, Value, ValueKind, fields};
use nibkeep_node::{Edit, Library, Needs, NewProtection, NodeError, PairingCode};
use nibkeep_testkit::TestRng;

const LAPTOP: usize = 0;
const AGENT: usize = 1;
const DESK: usize = 2;

/// A laptop with a book, an AI agent named Claude paired with it on the same computer,
/// and, if asked, a desk paired with it too.
struct Devices {
	rng: TestRng,
	libraries: Vec<Library>,
	directories: Vec<PathBuf>,
	book: TypeName,
	at: u64,
}

impl Devices {
	fn new(seed: &str, with_desk: bool) -> Self {
		let mut rng = TestRng::new(seed);
		let (directory, mut laptop) = library(&format!("{seed} laptop"), &mut rng);
		let book = TypeName::from_static("local.book");
		laptop
			.define_type(
				laptop.personal_space(),
				&TypeDef::new(book.clone(), 1),
				now(),
				&mut rng,
			)
			.expect("defines");
		let mut devices = Self {
			rng,
			libraries: vec![laptop],
			directories: vec![directory],
			book,
			at: now() + 100_000,
		};
		devices.add(LAPTOP, "Leviathan Wakes");
		let directory = Self::new_directory(&format!("{seed} agent"));
		let code = PairingCode::generate(&mut devices.rng);
		let (paired, joined) = pair_ai_agent_named(
			&mut devices.libraries[LAPTOP],
			&directory,
			("laptop", "Claude"),
			&code,
			&mut devices.rng,
		);
		paired.expect("paired");
		devices.libraries.push(joined.expect("joined").library);
		devices.directories.push(directory);
		if with_desk {
			let directory = Self::new_directory(&format!("{seed} desk"));
			let code = PairingCode::generate(&mut devices.rng);
			let (paired, joined) = pair_named(
				&mut devices.libraries[LAPTOP],
				&directory,
				"desk",
				(&code, &code),
				&mut devices.rng,
			);
			paired.expect("paired");
			devices.libraries.push(joined.expect("joined").library);
			devices.directories.push(directory);
			devices.synced(LAPTOP, AGENT);
		}
		devices
	}

	fn new_directory(name: &str) -> PathBuf {
		let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		std::fs::remove_dir(&directory).expect("removes");
		directory
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	/// Adds a book with a name on a device, and returns it.
	fn add(&mut self, device: usize, name: &str) -> EntityId {
		let at = self.tick();
		let library = &mut self.libraries[device];
		library
			.create_entity(
				library.personal_space(),
				std::slice::from_ref(&self.book),
				vec![(fields::NAME, Value::Name(Name::new(name)))],
				at,
				&mut self.rng,
			)
			.expect("adds")
	}

	/// The names of the books a device shows, sorted.
	fn books(&self, device: usize) -> Vec<String> {
		let library = &self.libraries[device];
		let mut books: Vec<String> = library
			.entities(library.personal_space(), Some(&self.book))
			.expect("lists")
			.into_iter()
			.filter_map(|listed| listed.name)
			.collect();
		books.sort();
		books
	}

	fn sync(
		&mut self,
		a: usize,
		b: usize,
	) -> (
		Result<nibkeep_node::Synced, NodeError>,
		Result<nibkeep_node::Synced, NodeError>,
	) {
		let at = self.tick();
		let (first, second) = if a < b {
			let (left, right) = self.libraries.split_at_mut(b);
			(&mut left[a], &mut right[0])
		} else {
			let (left, right) = self.libraries.split_at_mut(a);
			(&mut right[0], &mut left[b])
		};
		sync_in_memory(first, second, at, (a, b))
	}

	fn synced(&mut self, a: usize, b: usize) {
		let (first, second) = self.sync(a, b);
		first.expect("the first synced");
		second.expect("the second synced");
	}

	/// How many changes a device's personal space holds.
	fn changes(&self, device: usize) -> usize {
		self.libraries[device].status().expect("a status").spaces[0].changes
	}

	fn personal(&self) -> nibkeep_base::SpaceId {
		self.libraries[LAPTOP].personal_space()
	}
}

fn refused<T: std::fmt::Debug>(result: &Result<T, NodeError>) -> bool {
	matches!(result, Err(NodeError::AiAgentMayNot(_)))
}

#[test]
fn an_ai_agent_is_paired_as_a_replica_of_its_own() {
	let mut devices = Devices::new("ai agent paired", false);
	let protection = NewProtection::Passphrase(
		"secrets of the laptop",
		PassphraseParams::new(64, 1, 1).expect("valid"),
	);
	devices.libraries[LAPTOP]
		.set_up_secrets(&protection, now() + 500, &mut devices.rng)
		.expect("sets up secrets");
	devices.synced(AGENT, LAPTOP);
	let replicas = devices.libraries[LAPTOP].replicas().expect("lists");
	let agent = replicas
		.iter()
		.find(|replica| replica.ai_agent)
		.expect("an AI agent's replica");
	assert_eq!(agent.name.as_deref(), Some("Claude"));
	assert_eq!(
		replicas.iter().filter(|replica| replica.ai_agent).count(),
		1
	);
	assert!(devices.libraries[AGENT].is_ai_agent().expect("knows"));
	assert!(!devices.libraries[LAPTOP].is_ai_agent().expect("knows"));
	assert!(
		devices.libraries[AGENT]
			.replicas()
			.expect("lists")
			.iter()
			.any(|replica| replica.this && replica.ai_agent)
	);
	assert_eq!(devices.books(AGENT), ["Leviathan Wakes"]);
	assert!(
		devices.libraries[AGENT]
			.secrets_protection()
			.expect("reads")
			.is_none(),
		"an AI agent gets no secrets key"
	);
}

#[test]
fn an_ai_agent_may_not_purge_govern_or_change_the_librarys_records() {
	let mut devices = Devices::new("ai agent refused", false);
	let personal = devices.personal();
	let at = devices.tick();
	let book = devices.libraries[AGENT]
		.entities(personal, Some(&devices.book))
		.expect("lists")[0]
		.id;
	let laptop = devices.libraries[LAPTOP].replicas().expect("lists")[0].clone();
	let agent = &mut devices.libraries[AGENT];
	let rng = &mut devices.rng;
	assert!(refused(&agent.purge(
		personal,
		book,
		&fields::NAME,
		None,
		at,
		rng
	)));
	assert!(refused(&agent.define_type(
		personal,
		&TypeDef::new(TypeName::from_static("local.film"), 1),
		at,
		rng
	)));
	// Nor deletes or restores a type, whose definitions are the library's records.
	assert!(refused(&agent.delete_type(
		personal,
		&TypeName::from_static("local.book"),
		at,
		rng
	)));
	assert!(refused(&agent.restore_type(
		personal,
		&TypeName::from_static("local.book"),
		at,
		rng
	)));
	assert!(refused(&agent.revoke(&[laptop.id], at, rng)));
	let dating = common::today();
	let endpoint = Edit::Set(
		fields::ENDPOINT,
		vec![Value::Text(
			"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
		)],
	);
	assert!(refused(&agent.edit_entity(
		personal,
		laptop.id,
		vec![endpoint],
		&dating,
		at,
		rng
	)));
	// Records keep the types that NibKeep gave them, for every replica.
	let replica_type = Edit::AddType(TypeName::from_static("org.nibkeep.replica"));
	assert!(
		agent
			.edit_entity(personal, book, vec![replica_type], &dating, at, rng)
			.is_err()
	);
	// The data it may change, and settling keys after a sync governs nothing.
	let before = devices.changes(AGENT);
	let agent = &mut devices.libraries[AGENT];
	agent
		.edit_entity(
			personal,
			book,
			vec![Edit::Set(
				fields::NAME,
				vec![Value::Name(Name::new("Caliban's War"))],
			)],
			&dating,
			at,
			&mut devices.rng,
		)
		.expect("edits the book");
	agent
		.settle_keys(at, &mut devices.rng)
		.expect("settles its keys");
	assert_eq!(devices.changes(AGENT), before + 1);
	devices.synced(AGENT, LAPTOP);
	assert_eq!(devices.books(LAPTOP), ["Caliban's War"]);
}

#[test]
fn an_ai_agent_may_not_take_away_or_delete_the_librarys_records() {
	let mut devices = Devices::new("ai agent takes away", false);
	let personal = devices.personal();
	let at = devices.tick();
	let films = devices.libraries[LAPTOP]
		.add_policy(personal, "Films", Needs::FALLBACK, at, &mut devices.rng)
		.expect("adds a policy");
	// A record that the laptop deleted, which the AI agent may not bring back.
	let laptop_record = devices.libraries[LAPTOP].replicas().expect("lists")[0].clone();
	let device = laptop_record.device.expect("a device record");
	let dating = common::today();
	devices.libraries[LAPTOP]
		.edit_entity(
			personal,
			device,
			vec![Edit::Delete],
			&dating,
			at,
			&mut devices.rng,
		)
		.expect("deletes its device's record");
	devices.synced(LAPTOP, AGENT);
	let at = devices.tick();
	let laptop = laptop_record.id;
	let before = devices.changes(AGENT);
	let agent = &mut devices.libraries[AGENT];
	let book = agent
		.entities(personal, Some(&devices.book))
		.expect("lists")[0]
		.id;
	let rng = &mut devices.rng;
	// Its user's records stay as they are: a replica's record and its endpoint, a deleted
	// device's record, which every replica would take as an AI agent's change, and a
	// storage policy, which no book is merged into.
	let edits = [
		(laptop, Edit::Set(fields::ENDPOINT, Vec::new())),
		(laptop, Edit::Delete),
		(device, Edit::Restore),
	];
	for (entity, edit) in edits {
		let result = agent.edit_entity(personal, entity, vec![edit.clone()], &dating, at, rng);
		assert!(refused(&result), "{edit:?}: {result:?}");
	}
	let removal = agent.remove_policy(personal, films, at, rng);
	assert!(refused(&removal), "{removal:?}");
	let merge = agent.merge_entities(personal, book, films, at, rng);
	assert!(refused(&merge), "{merge:?}");
	assert_eq!(devices.changes(AGENT), before);
	let agent = &mut devices.libraries[AGENT];
	let rng = &mut devices.rng;
	// Its user's data it may still delete, and restore.
	agent
		.edit_entity(personal, book, vec![Edit::Delete], &dating, at, rng)
		.expect("deletes the book");
	devices.synced(AGENT, LAPTOP);
	nibkeep_testkit::assert_empty!(devices.books(LAPTOP));
	let at = devices.tick();
	devices.libraries[AGENT]
		.edit_entity(
			personal,
			book,
			vec![Edit::Restore],
			&dating,
			at,
			&mut devices.rng,
		)
		.expect("restores the book");
	devices.synced(AGENT, LAPTOP);
	assert_eq!(devices.books(LAPTOP), ["Leviathan Wakes"]);
}

#[test]
fn history_names_an_ai_agents_changes_as_its_own() {
	let mut devices = Devices::new("ai agent named", false);
	let book = devices.add(AGENT, "Abaddon's Gate");
	devices.synced(AGENT, LAPTOP);
	let personal = devices.personal();
	for device in [LAPTOP, AGENT] {
		let history = devices.libraries[device]
			.history(personal, book, Some(&fields::NAME))
			.expect("reads")
			.expect("a history");
		let author = history.fields[0].values[0]
			.author
			.clone()
			.expect("an author");
		assert_eq!(author.user.name.as_deref(), Some("Ada"));
		assert_eq!(author.ai_agent.as_deref(), Some("Claude"), "{device}");
	}
	let first = devices.libraries[LAPTOP]
		.entities(personal, Some(&devices.book))
		.expect("lists")
		.into_iter()
		.find(|listed| listed.name.as_deref() == Some("Leviathan Wakes"))
		.expect("the first book")
		.id;
	let history = devices.libraries[LAPTOP]
		.history(personal, first, Some(&fields::NAME))
		.expect("reads")
		.expect("a history");
	let author = history.fields[0].values[0]
		.author
		.clone()
		.expect("an author");
	assert_eq!(author.ai_agent, None, "the user's own change");
}

#[test]
fn a_revoked_ai_agent_reads_nothing_added_later_and_the_rest_keep_working() {
	let mut devices = Devices::new("ai agent revoked", true);
	// The AI agent's device has the laptop's name, which still names the laptop alone.
	let by_device = devices.libraries[DESK]
		.to_revoke("laptop")
		.expect("names one");
	assert_eq!(by_device.len(), 1);
	assert!(!by_device[0].ai_agent);
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let named = laptop.to_revoke("Claude").expect("names the AI agent");
	assert_eq!(named.len(), 1);
	assert!(named[0].ai_agent);
	let ids: Vec<EntityId> = named.iter().map(|replica| replica.id).collect();
	laptop.revoke(&ids, at, &mut devices.rng).expect("revokes");
	devices.add(LAPTOP, "Cibola Burn");
	devices.synced(LAPTOP, DESK);
	assert_eq!(devices.books(DESK), ["Cibola Burn", "Leviathan Wakes"]);
	let (agent, laptop) = devices.sync(AGENT, LAPTOP);
	assert!(agent.is_err() && laptop.is_err(), "the laptop refuses it");
	assert_eq!(devices.books(AGENT), ["Leviathan Wakes"]);
	// The desk, on whose device name the AI agent was too, keeps syncing.
	devices.add(DESK, "Nemesis Games");
	devices.synced(DESK, LAPTOP);
	assert_eq!(devices.books(LAPTOP).len(), 3);
}

#[test]
fn a_secret_field_is_marked_for_good_and_an_ai_agent_cannot_unmark_it() {
	let mut devices = Devices::new("ai agent secrets", false);
	let personal = devices.personal();
	let pin: FieldName = "local.pin".parse().expect("a field");
	let login = TypeDef::new(TypeName::from_static("local.login"), 1)
		.with_field(pin.clone(), FieldDef::new(ValueKind::Text).secret());
	let at = devices.tick();
	devices.libraries[LAPTOP]
		.define_type(personal, &login, at, &mut devices.rng)
		.expect("defines");
	devices.synced(LAPTOP, AGENT);
	let agent = &devices.libraries[AGENT];
	assert!(
		agent
			.secret_fields(personal)
			.expect("a space")
			.contains(&pin)
	);
	// Which the laptop's record says, in a statement that governs the space.
	let laptop = devices.libraries[LAPTOP].replicas().expect("lists")[0].id;
	let history = agent
		.history(personal, laptop, Some(&fields::SECRET_FIELD))
		.expect("reads")
		.expect("a history");
	let marks: Vec<&Value> = history.fields[0]
		.values
		.iter()
		.map(|value| &value.value)
		.collect();
	// Beside the vocabulary's, which the library marked when it was founded, each once.
	let mut expected: Vec<Value> = nibkeep_std::secret_fields()
		.iter()
		.map(|field| Value::Text(field.to_string()))
		.collect();
	expected.push(Value::Text("local.pin".to_owned()));
	let mut marks: Vec<Value> = marks.into_iter().cloned().collect();
	marks.sort_by_key(|mark| mark.as_text().map(str::to_owned));
	expected.sort_by_key(|mark| mark.as_text().map(str::to_owned));
	assert_eq!(marks, expected);
	// The AI agent may not take it back.
	let at = devices.tick();
	let dating = common::today();
	let agent = &mut devices.libraries[AGENT];
	let unmarking = agent.edit_entity(
		personal,
		laptop,
		vec![Edit::Set(fields::SECRET_FIELD, Vec::new())],
		&dating,
		at,
		&mut devices.rng,
	);
	assert!(
		matches!(unmarking, Err(NodeError::AiAgentMayNot(_))),
		"{unmarking:?}"
	);
}

/// An AI agent's replica that writes, by other means than NibKeep's programs, what an AI agent
/// may not, such as a replica's endpoint or an unknown field of NibKeep's own, has that change
/// set aside by the devices it syncs with.
#[test]
fn what_an_ai_agent_may_not_write_counts_nowhere_it_arrives() {
	let mut devices = Devices::new("ai agent writes what it may not", false);
	let personal = devices.personal();
	let laptop = devices.libraries[LAPTOP].replicas().expect("lists")[0].clone();
	let unlocker = nibkeep_node::Unlocker::Passphrase("battery staple");
	let cases = [
		(
			fields::ENDPOINT,
			Value::Text("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned()),
		),
		(
			"org.nibkeep.something-new".parse().expect("a field name"),
			Value::Text("?".to_owned()),
		),
	];
	for (count, (field, value)) in cases.into_iter().enumerate() {
		// It writes its own files while its program is closed.
		let directory = devices.directories[AGENT].clone();
		drop(devices.libraries.remove(AGENT));
		let at = devices.tick();
		let statement = devices.rng.statement_id();
		let operation = nibkeep_model::Operation::assert(nibkeep_model::Statement::new(
			statement,
			laptop.id,
			field.clone(),
			value,
		));
		common::forge(
			&directory,
			&unlocker,
			(personal, vec![operation]),
			(None, at),
			&mut devices.rng,
		);
		devices
			.libraries
			.insert(AGENT, Library::open(&directory, &unlocker).expect("opens"));
		devices.synced(AGENT, LAPTOP);
		assert_eq!(
			devices.libraries[LAPTOP].set_aside().expect("lists").len(),
			count + 1,
			"the laptop sets aside what it wrote to {field}"
		);
		let shown = devices.libraries[LAPTOP]
			.entity(personal, laptop.id, common::this_day())
			.expect("reads")
			.expect("the laptop's record");
		// The laptop states its own endpoint there as it syncs.
		assert!(
			shown
				.values(&field)
				.iter()
				.all(|shown| shown.statement != statement),
			"what it wrote to {field} does not show"
		);
	}
}

/// Moves a book's name to a title of its own.
fn to_title(
	migrating: &nibkeep_model::migration::Migrating<'_>,
) -> Vec<nibkeep_model::migration::Write> {
	migrating
		.of_field(&fields::NAME)
		.map(|statement| {
			nibkeep_model::migration::Write::new(
				FieldName::from_static("local.title"),
				statement.value.clone(),
				[statement.id],
			)
		})
		.collect()
}

#[test]
fn an_ai_agent_migrates_nothing() {
	let mut devices = Devices::new("ai agent migrates nothing", false);
	let personal = devices.personal();
	let book = devices.book.clone();
	devices.libraries[AGENT].set_migrations(vec![nibkeep_model::migration::Migration {
		name: "local.titles".parse().expect("a name"),
		of_types: vec![book],
		replaces: vec![fields::NAME],
		reads: Vec::new(),
		run: to_title,
	}]);
	let at = devices.tick();
	let agent = &mut devices.libraries[AGENT];
	assert!(refused(&agent.migrate(personal, at, &mut devices.rng)));
	// Nor after a write of its own, which would write the migration's notes.
	devices.add(AGENT, "Caliban's War");
	assert_eq!(devices.books(AGENT), ["Caliban's War", "Leviathan Wakes"]);
}

impl Devices {
	/// Pairs another device of the user with the laptop, and returns its place among the
	/// devices.
	fn pair(&mut self, seed: &str, name: &str) -> usize {
		let directory = Self::new_directory(&format!("{seed} {name}"));
		let code = PairingCode::generate(&mut self.rng);
		let (paired, joined) = pair_named(
			&mut self.libraries[LAPTOP],
			&directory,
			name,
			(&code, &code),
			&mut self.rng,
		);
		paired.expect("paired");
		self.libraries.push(joined.expect("joined").library);
		self.directories.push(directory);
		self.libraries.len() - 1
	}

	/// The replica of a device, as the laptop lists it.
	fn replica(&self, device: usize) -> EntityId {
		(self.libraries[device]
			.replicas()
			.expect("lists")
			.into_iter())
		.find(|replica| replica.this)
		.expect("its own")
		.id
	}

	/// What the passphrase of a device's library is.
	const fn unlocker(device: usize) -> nibkeep_node::Unlocker<'static> {
		nibkeep_node::Unlocker::Passphrase(if device == LAPTOP {
			"correct horse"
		} else {
			"battery staple"
		})
	}

	/// The keys of the personal space that a device holds, and its replica's.
	fn keys(&self, device: usize) -> (nibkeep_keys::ReplicaKeys, nibkeep_log::SpaceKeys) {
		let personal = self.libraries[LAPTOP].personal_space();
		common::replica_keys(&self.directories[device], &Self::unlocker(device), personal)
	}

	/// Saves a key of the personal space under a number in the key file of a device, which
	/// holds it once it opens again.
	fn save_key(&mut self, device: usize, number: u64, key: &nibkeep_crypto::Key) {
		let personal = self.libraries[LAPTOP].personal_space();
		let path = common::replica_folder(&self.directories[device]).join("keys.cbor");
		let mut key_file = nibkeep_keys::KeyFile::read(&path).expect("reads");
		let compartment = (key_file.unlock_replica(&Self::unlocker(device))).expect("unlocks");
		let mut keys = key_file.replica(&compartment).expect("opens");
		let held = keys.spaces.get_mut(&personal).expect("its keys");
		held.insert(number, key.clone());
		(key_file.set_replica(&keys, &compartment, &mut self.rng)).expect("seals");
		key_file.write(&path).expect("writes");
	}

	/// Commits operations to the personal space on a device as one turned against its user
	/// could, at the time `at`.
	fn forge(&mut self, device: usize, operations: Vec<nibkeep_model::Operation>, at: u64) {
		let personal = self.libraries[LAPTOP].personal_space();
		let directory = self.directories[device].clone();
		let unlocker = Self::unlocker(device);
		drop(self.libraries.remove(device));
		common::forge(
			&directory,
			&unlocker,
			(personal, operations),
			(None, at),
			&mut self.rng,
		);
		let library = Library::open(&directory, &unlocker).expect("opens");
		self.libraries.insert(device, library);
	}

	/// The statement that seals a key of the personal space, under a number, to the replica of
	/// `device`, naming `hash` as its hash.
	fn give_key(
		&mut self,
		device: usize,
		(number, key, hash): (u64, &nibkeep_crypto::Key, nibkeep_base::Hash),
	) -> nibkeep_model::Operation {
		let personal = self.libraries[LAPTOP].personal_space();
		let record = self.replica(device);
		let to = self.keys(device).0.decryption.encryption_key();
		let sealed = nibkeep_governance::SealedSpaceKey::seal(
			&to,
			personal,
			record,
			(number, key, hash),
			&mut self.rng,
		);
		nibkeep_governance::give_key(record, &sealed, &mut self.rng)
	}

	/// The number of the key that a device writes with in the personal space.
	fn writes_with(&self, device: usize) -> u64 {
		let library = &self.libraries[device];
		library
			.space_key_numbers(library.personal_space())
			.expect("numbers")
			.1
	}

	/// The numbers of the keys of the personal space that a recovery code opens, and of those
	/// that it lacks, as the laptop checks it.
	fn opened_by(&self, code: &nibkeep_crypto::RecoveryCode) -> (Vec<u64>, Vec<u64>) {
		let check = self.libraries[LAPTOP].check_recovery_code(code);
		let keys = check.expect("checks").spaces.remove(0);
		(keys.opens, keys.lacks)
	}
}

#[test]
fn an_ai_agent_that_names_a_new_key_first_keeps_it_from_nobody() {
	let seed = "agent names a key first";
	let mut devices = Devices::new(seed, true);
	let phone = devices.pair(seed, "phone");
	devices.synced(LAPTOP, DESK);
	devices.synced(LAPTOP, AGENT);
	let code = nibkeep_crypto::RecoveryCode::generate(&mut devices.rng);
	let at = devices.tick();
	devices.libraries[LAPTOP]
		.add_recovery_code(&code, false, at, &mut devices.rng)
		.expect("names the code");
	let (early, phones) = (devices.tick(), devices.replica(phone));
	devices.tick();
	let at = devices.tick();
	devices.libraries[LAPTOP]
		.revoke(&[phones], at, &mut devices.rng)
		.expect("revokes");
	devices.add(LAPTOP, "Caliban's War");
	let number = devices.writes_with(LAPTOP);
	assert_ne!(number, 0);
	// The hash stands in the change that gave the key, which the agent reads. It states the
	// key's number and hash before that change, by the clock, sealing nothing of use.
	let hash = nibkeep_crypto::key_hash(devices.keys(LAPTOP).1.get(number).expect("the key"));
	let nothing = nibkeep_crypto::Key::generate(&mut devices.rng);
	let named = devices.give_key(AGENT, (number, &nothing, hash));
	devices.forge(AGENT, vec![named], early);
	devices.synced(AGENT, LAPTOP);
	devices.synced(DESK, LAPTOP);
	devices.synced(DESK, LAPTOP);

	assert_eq!(devices.writes_with(DESK), number);
	assert_eq!(devices.books(DESK), ["Caliban's War", "Leviathan Wakes"]);
	assert_eq!(devices.writes_with(LAPTOP), number);
	assert_eq!(devices.opened_by(&code), (vec![number], vec![]));
}

/// Has the desk, which turned against its user, seal a key of its own to the phone under the
/// number of a key of the personal space, which the laptop wrote a book with, naming the
/// key's hash or the one that `named` gives, and date that before the laptop's key; then
/// syncs the phone with the desk, which has the laptop's key too if `told` says so, and with
/// the laptop, and returns what books it shows.
fn books_beside_a_false_key(
	devices: &mut Devices,
	(phone, number): (usize, u64),
	(early, told): (u64, bool),
	named: Option<nibkeep_base::Hash>,
) -> Vec<String> {
	if told {
		devices.synced(LAPTOP, DESK);
	}
	let false_key = nibkeep_crypto::Key::generate(&mut devices.rng);
	let hash = named.unwrap_or_else(|| nibkeep_crypto::key_hash(&false_key));
	let given = devices.give_key(phone, (number, &false_key, hash));
	devices.forge(DESK, vec![given], early);
	devices.synced(DESK, phone);
	// The phone writes nothing with a key that another may take the place of.
	devices.add(phone, "Abaddon's Gate");
	for _ in 0..3 {
		devices.synced(LAPTOP, phone);
	}
	assert_eq!(devices.books(LAPTOP), devices.books(phone));
	devices.books(phone)
}

#[test]
fn a_false_key_under_the_number_of_another_is_not_taken_for_it() {
	// Both keys come at once, or the false one first.
	for told in [true, false] {
		let seed = &format!("false key {told}");
		let mut devices = Devices::new(seed, true);
		let phone = devices.pair(seed, "phone");
		let tablet = devices.pair(seed, "tablet");
		devices.synced(LAPTOP, DESK);
		devices.synced(LAPTOP, phone);
		let early = devices.tick();
		devices.tick();
		let (at, tablets) = (devices.tick(), devices.replica(tablet));
		devices.libraries[LAPTOP]
			.revoke(&[tablets], at, &mut devices.rng)
			.expect("revokes");
		devices.add(LAPTOP, "Caliban's War");
		let number = devices.writes_with(LAPTOP);
		assert_eq!(
			books_beside_a_false_key(&mut devices, (phone, number), (early, told), None),
			["Abaddon's Gate", "Caliban's War", "Leviathan Wakes"],
			"the desk was told: {told}"
		);
	}
}

/// Devices whose laptop gave the personal space a key under the number 7, as an earlier
/// version drew one, and wrote a book with it, which the phone has not heard of; with the
/// phone and a time before that.
fn with_a_drawn_number(seed: &str) -> (Devices, usize, u64) {
	let mut devices = Devices::new(seed, true);
	let phone = devices.pair(seed, "phone");
	devices.synced(LAPTOP, DESK);
	devices.synced(LAPTOP, phone);
	// The laptop, as an earlier version, gives the space a new key under a number that has
	// nothing to do with it.
	let key = nibkeep_crypto::Key::generate(&mut devices.rng);
	devices.save_key(LAPTOP, 7, &key);
	let hash = nibkeep_crypto::key_hash(&key);
	let given = [LAPTOP, DESK, phone].map(|device| devices.give_key(device, (7, &key, hash)));
	let early = devices.tick();
	devices.tick();
	let at = devices.tick();
	devices.forge(LAPTOP, given.into(), at);
	// And writes a book with it, before it has a newer version.
	let at = devices.tick();
	let book = EntityId::random(&mut devices.rng);
	let written = [
		(fields::TYPE, Value::Text(devices.book.to_string())),
		(fields::NAME, Value::Name(Name::new("Caliban's War"))),
	]
	.map(|(field, value)| {
		let id = nibkeep_base::StatementId::random(&mut devices.rng);
		nibkeep_model::Operation::assert(nibkeep_model::Statement::new(id, book, field, value))
	});
	assert_eq!(devices.keys(LAPTOP).1.newest().0, 7);
	devices.forge(LAPTOP, written.into(), at);
	(devices, phone, early)
}

#[test]
fn of_two_keys_under_a_number_that_earlier_versions_drew_the_one_that_reads_more_is_taken() {
	let (mut devices, phone, early) = with_a_drawn_number("false key, drawn number");
	// The desk, which turned against its user, gives a key of its own before the laptop's, and
	// both reach the phone at once.
	let false_key = nibkeep_crypto::Key::generate(&mut devices.rng);
	let hash = nibkeep_crypto::key_hash(&false_key);
	let given = devices.give_key(phone, (7, &false_key, hash));
	devices.forge(DESK, vec![given], early);
	devices.synced(DESK, LAPTOP);
	devices.synced(LAPTOP, phone);
	assert!(devices.keys(phone).1.get(7).is_some());
	assert_eq!(devices.books(phone), ["Caliban's War", "Leviathan Wakes"]);
	devices.synced(LAPTOP, DESK);
	// Nothing is written with a key under such a number from then on.
	for device in [LAPTOP, DESK, phone] {
		assert_ne!(devices.writes_with(device), 7, "device {device}");
	}
}

#[test]
fn a_hash_that_fits_a_drawn_number_and_is_no_keys_hides_no_key() {
	let (mut devices, phone, early) = with_a_drawn_number("made-up hash, drawn number");
	let mut digest = [9; 32];
	digest[..8].copy_from_slice(&7_u64.to_le_bytes());
	let made_up = nibkeep_base::Hash::from_blake3_digest(&digest);
	assert_eq!(nibkeep_crypto::key_number(&made_up), 7);
	assert_eq!(
		books_beside_a_false_key(&mut devices, (phone, 7), (early, true), Some(made_up)),
		["Abaddon's Gate", "Caliban's War", "Leviathan Wakes"]
	);
}
