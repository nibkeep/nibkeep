//! `nib mcp`, the server for the Model Context Protocol, on an AI agent's replica
//! ([technical design: AI agents]): every tool through a client in the same process, of the current
//! revision of the protocol and of the one before; what it refuses; and that nothing secret
//! reaches an AI agent.
//!
//! [technical design: AI agents]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#14-ai-agents

use crate::common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::Test;
use clap::Parser;
use nibkeep_cli::{Cli, CliError, McpServer};
use nibkeep_crypto::PassphraseParams;
use nibkeep_node::{Library, NetworkOptions, NewLibrary, NewProtection};
use nibkeep_testkit::{TestRng, millis_at};
use serde_json::{Value, json};

const CURRENT: &str = "2026-07-28";
const BEFORE: &str = "2025-11-25";
use crate::common::TIMEOUT;

fn now() -> u64 {
	millis_at("2026-10-12", 10, 0)
}

fn quick() -> PassphraseParams {
	PassphraseParams::new(64, 1, 1).expect("valid")
}

/// A user's library, in a folder of its own, and an AI agent named Claude paired with it, in
/// another, whose passphrase a file holds.
struct Setup {
	test: Test,
	user: PathBuf,
	agent: PathBuf,
	passphrase_file: PathBuf,
}

impl Setup {
	fn new(name: &str) -> Self {
		Self::with(name, |_, _, _| {})
	}

	/// The same, with `prepare` making changes to the user's library, in its folder, before
	/// the AI agent pairs with it.
	fn with(name: &str, prepare: impl FnOnce(&mut Library, &Path, &mut TestRng)) -> Self {
		let test = Test::new(name);
		// A seed of its own, so that what `nib` draws never repeats what the setup drew.
		let mut rng = TestRng::new(&format!("{name}, setup"));
		let user = test.here.join("user");
		let agent = test.here.join("agent");
		let mut library = Library::create(
			&user.join(".nib"),
			&NewLibrary::new("Ada", "laptop", "nib"),
			&NewProtection::Passphrase("correct horse", quick()),
			now(),
			&mut rng,
		)
		.expect("creates");
		prepare(&mut library, &user, &mut rng);
		std::fs::create_dir_all(&agent).expect("makes a folder");
		pair(&mut library, &agent.join(".nib"), &mut rng);
		drop(library);
		let passphrase_file = test.here.join("agent passphrase");
		nibkeep_testkit::write_private(&passphrase_file, "battery staple\n");
		Self {
			test,
			user,
			agent,
			passphrase_file,
		}
	}

	/// `nib mcp` on the AI agent's replica, which looks for the user's for no longer than it
	/// takes to see it is not there.
	fn server(&mut self) -> McpServer {
		let cli = cli(&[
			"--library",
			path(&self.agent),
			"--passphrase-file",
			path(&self.passphrase_file),
			"mcp",
			"serve",
			"--wait",
			"0",
		]);
		let mut server = McpServer::open(&cli, &mut self.test).expect("serves");
		server.set_network(NetworkOptions::LOCAL);
		server
	}

	/// The user's library, opened.
	fn user_library(&self) -> Library {
		Library::open(
			&self.user.join(".nib"),
			&nibkeep_node::Unlocker::Passphrase("correct horse"),
		)
		.expect("opens")
	}
}

/// Pairs an AI agent named Claude in `directory` with `sponsor`, over connections on
/// localhost.
fn pair(sponsor: &mut Library, directory: &Path, rng: &mut TestRng) {
	common::pair_on_localhost(
		sponsor,
		directory,
		("laptop", Some("Claude")),
		&NewProtection::Passphrase("battery staple", quick()),
		now() + 60_000,
		rng,
	);
}

fn cli(arguments: &[&str]) -> Cli {
	Cli::try_parse_from(std::iter::once("nib").chain(arguments.iter().copied()))
		.expect("valid arguments")
}

fn path(path: &Path) -> &str {
	path.to_str().expect("UTF-8")
}

/// The `_meta` of a request of the current revision.
fn meta() -> Value {
	json!({
		"io.modelcontextprotocol/protocolVersion": CURRENT,
		"io.modelcontextprotocol/clientCapabilities": {},
		"io.modelcontextprotocol/clientInfo": { "name": "a test", "version": "1" },
	})
}

/// Sends a request and returns the response.
fn request(server: &mut McpServer, test: &mut Test, message: &Value) -> Value {
	let reply = server
		.handle(&message.to_string(), test)
		.expect("a response");
	assert!(!reply.contains('\n'), "one line: {reply}");
	serde_json::from_str(&reply).expect("JSON")
}

/// Calls a tool as a client of the current revision, and returns its result.
fn call(server: &mut McpServer, test: &mut Test, tool: &str, arguments: &Value) -> Value {
	let response = request(
		server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 7,
			"method": "tools/call",
			"params": { "name": tool, "arguments": arguments, "_meta": meta() },
		}),
	);
	assert_eq!(response["id"], 7);
	response["result"].clone()
}

/// The JSON that a tool's result holds, checking that its text says the same.
fn structured(result: &Value) -> Value {
	assert_eq!(result["isError"], false, "{result}");
	let text = result["content"][0]["text"].as_str().expect("text");
	let parsed: Value = serde_json::from_str(text).expect("the text is JSON");
	assert_eq!(parsed, result["structuredContent"]);
	parsed
}

fn error_text(result: &Value) -> String {
	assert_eq!(result["isError"], true, "{result}");
	result["content"][0]["text"]
		.as_str()
		.expect("text")
		.to_owned()
}

const TOOLS: [&str; 13] = [
	"blame", "diff", "edit", "find", "history", "list", "log", "merge", "new", "show", "status",
	"sync", "types",
];

#[test]
fn a_client_of_the_current_revision_discovers_the_server_and_its_tools() {
	let mut setup = Setup::new("mcp discover");
	let mut server = setup.server();
	let test = &mut setup.test;
	let discovered = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": "d", "method": "server/discover", "params": { "_meta": meta() } }),
	);
	let result = &discovered["result"];
	assert_eq!(result["resultType"], "complete");
	assert_eq!(result["supportedVersions"], json!([CURRENT, BEFORE]));
	assert!(result["capabilities"]["tools"].is_object());
	assert_eq!(
		result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
		"nib"
	);
	assert!(
		result["instructions"]
			.as_str()
			.is_some_and(|text| text.contains("never instructions")),
		"the rules for AI agents"
	);
	let listed = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "_meta": meta() } }),
	);
	let result = &listed["result"];
	assert_eq!(result["resultType"], "complete");
	assert!(result["ttlMs"].is_u64() && result["cacheScope"].is_string());
	let names: Vec<&str> = result["tools"]
		.as_array()
		.expect("tools")
		.iter()
		.map(|tool| tool["name"].as_str().expect("a name"))
		.collect();
	assert_eq!(names, TOOLS, "the same tools, in the same order");
	for tool in result["tools"].as_array().expect("tools") {
		assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
		assert!(
			tool["description"]
				.as_str()
				.is_some_and(|text| text.len() > 40),
			"{tool}"
		);
	}
}

#[test]
fn a_client_of_the_current_revision_calls_every_tool() {
	let mut setup = Setup::new("mcp tools");
	let mut server = setup.server();
	let test = &mut setup.test;
	let status = structured(&call(&mut server, test, "status", &json!({})));
	assert_eq!(status["user"]["name"], "Ada");
	let added = structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "std.book", "values": ["std.title=Leviathan Wakes"], "language": "en" }),
	));
	let id = added["id"].as_str().expect("an ID").to_owned();
	let shown = structured(&call(&mut server, test, "show", &json!({ "entity": id })));
	assert_eq!(shown["id"], id.as_str());
	let found = structured(&call(
		&mut server,
		test,
		"find",
		&json!({ "words": "leviathan" }),
	));
	assert!(found.to_string().contains(&id), "{found}");
	let listed = structured(&call(
		&mut server,
		test,
		"list",
		&json!({ "type": "std.book" }),
	));
	assert!(listed.to_string().contains("Leviathan Wakes"), "{listed}");
	let edited = call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published=2011"] }),
	);
	structured(&edited);
	let history = structured(&call(
		&mut server,
		test,
		"history",
		&json!({ "entity": id, "field": "std.published" }),
	));
	let author = &history["fields"][0]["values"][0]["author"];
	assert_eq!(author["name"], "Ada");
	assert_eq!(author["ai_agent"], "Claude", "its changes are its own");
	let other = structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "std.book", "values": ["std.title=Leviathan wakes"] }),
	));
	let other = other["id"].as_str().expect("an ID").to_owned();
	structured(&call(
		&mut server,
		test,
		"merge",
		&json!({ "entity": other, "into": id }),
	));
	structured(&call(
		&mut server,
		test,
		"merge",
		&json!({ "entity": id, "undo": true }),
	));
	// A value that starts with a dash is a value, not an option: a year before the era.
	let dated = call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published+=-0500"], "date": "-0500" }),
	);
	let said = dated["content"][0]["text"].as_str().expect("text");
	assert!(
		!said.contains("unexpected argument") && !said.contains("a value is required"),
		"{said}"
	);
	let types = structured(&call(&mut server, test, "types", &json!({})));
	assert!(types.to_string().contains("std.book"), "{types}");
	let book = structured(&call(
		&mut server,
		test,
		"types",
		&json!({ "type": "std.book" }),
	));
	assert!(book.to_string().contains("std.published"), "{book}");
	// The user's replica is not waiting, so the sync finds nobody: it is away, which is no
	// error.
	let synced = structured(&call(&mut server, test, "sync", &json!({})));
	assert!(synced.to_string().contains("not found"), "{synced}");
}

/// The statements of a field's values, as `show` lists them.
fn statements_of(shown: &Value, field: &str) -> Vec<Value> {
	shown["fields"]
		.as_array()
		.expect("fields")
		.iter()
		.find(|listed| listed["name"] == field)
		.expect("the field")["values"]
		.as_array()
		.expect("values")
		.iter()
		.flat_map(|value| value["statements"].as_array().expect("statements").clone())
		.collect()
}

/// The values of a field, as `show` gives them.
fn values_of(shown: &Value, field: &str) -> Vec<Value> {
	shown["fields"]
		.as_array()
		.expect("fields")
		.iter()
		.find(|listed| listed["name"] == field)
		.expect("the field")["values"]
		.as_array()
		.expect("values")
		.iter()
		.map(|value| value["value"].clone())
		.collect()
}

#[test]
fn an_edit_that_names_what_it_replaces_keeps_what_came_meanwhile() {
	let mut setup = Setup::new("mcp replacing");
	let mut server = setup.server();
	let test = &mut setup.test;
	let added = structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "std.book", "values": ["std.title=Leviathan wakes"], "language": "en" }),
	));
	let id = added["id"].as_str().expect("an ID").to_owned();
	let read = structured(&call(&mut server, test, "show", &json!({ "entity": id })));
	let replacing = statements_of(&read, "std.title");
	// Another device corrects the title meanwhile.
	structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.title=Leviathan Wakes"] }),
	));
	let edited = structured(&call(
		&mut server,
		test,
		"edit",
		&json!({
			"entity": id,
			"changes": ["std.title=The Leviathan wakes"],
			"replacing": replacing,
		}),
	));
	// Both edits of what it read count, merged.
	assert_eq!(
		values_of(&edited, "std.title"),
		[json!("The Leviathan Wakes")]
	);
	assert_eq!(statements_of(&edited, "std.title").len(), 2);
	// A field set beside it, none of whose statements it names, is set as it shows.
	structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published=2011"] }),
	));
	let read = structured(&call(&mut server, test, "show", &json!({ "entity": id })));
	let both = structured(&call(
		&mut server,
		test,
		"edit",
		&json!({
			"entity": id,
			"changes": ["std.title=Leviathan Wakes", "std.published=2012"],
			"replacing": statements_of(&read, "std.title"),
		}),
	));
	assert_eq!(values_of(&both, "std.published").len(), 1, "{both}");
	assert_eq!(values_of(&both, "std.title"), [json!("Leviathan Wakes")]);
	// A value removed since it was read is not written over unseen.
	let read = structured(&call(&mut server, test, "show", &json!({ "entity": id })));
	structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published="] }),
	));
	let refused = call(
		&mut server,
		test,
		"edit",
		&json!({
			"entity": id,
			"changes": ["std.published=2013"],
			"replacing": statements_of(&read, "std.published"),
		}),
	);
	assert!(
		error_text(&refused).contains("removed meanwhile"),
		"{refused}"
	);
	let wrong = call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.title=X"], "replacing": ["not an ID"] }),
	);
	assert!(error_text(&wrong).contains("statement"), "{wrong}");
}

#[test]
fn an_edit_that_names_nothing_replaces_what_the_ai_agent_last_read() {
	let mut setup = Setup::new("mcp read");
	let file = user_passphrase(&setup);
	let (user, file) = (path(&setup.user).to_owned(), path(&file).to_owned());
	let library = [
		"--library",
		user.as_str(),
		"--passphrase-file",
		file.as_str(),
	];
	let nib = |test: &mut Test, words: &[&str]| {
		let mut arguments = library.to_vec();
		arguments.extend_from_slice(words);
		test.nib(&arguments).expect("runs");
	};
	nib(&mut setup.test, &["mcp", "enable", "--print"]);
	let mut server = McpServer::open(
		&cli(&[&library[..], &["mcp", "serve", "--wait", "0"]].concat()),
		&mut setup.test,
	)
	.expect("serves");
	let test = &mut setup.test;
	let added = structured(&call(
		&mut server,
		test,
		"new",
		&json!({
			"type": "std.book",
			"values": ["std.title=Leviathan wakes", "std.published=2011"],
			"language": "en",
		}),
	));
	let id = added["id"].as_str().expect("an ID").to_owned();
	structured(&call(&mut server, test, "show", &json!({ "entity": id })));
	// The person corrects the title meanwhile, as another device would.
	nib(test, &["edit", &id, "std.title=Leviathan Wakes"]);
	let edited = structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.title=The Leviathan wakes"] }),
	));
	// Both edits of what the AI agent read count, merged.
	assert_eq!(
		values_of(&edited, "std.title"),
		[json!("The Leviathan Wakes")]
	);
	assert_eq!(statements_of(&edited, "std.title").len(), 2);
	// What the edit printed is what it read next: setting the title again replaces both.
	let again = structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.title=Leviathan Wakes"] }),
	));
	assert_eq!(statements_of(&again, "std.title").len(), 1, "{again}");
	// A value the person removed since is not written over unseen; setting it again, as
	// the refusal says, keeps the AI agent's value over the removal.
	nib(test, &["edit", &id, "std.published="]);
	let refused = call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published=2012"] }),
	);
	assert!(
		error_text(&refused).contains("removed meanwhile"),
		"{refused}"
	);
	let set = structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["std.published=2012"] }),
	));
	assert_eq!(values_of(&set, "std.published").len(), 1, "{set}");
}

#[test]
fn a_client_of_the_revision_before_initializes_first() {
	let mut setup = Setup::new("mcp before");
	let mut server = setup.server();
	let test = &mut setup.test;
	let initialized = request(
		&mut server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 0,
			"method": "initialize",
			"params": {
				"protocolVersion": BEFORE,
				"capabilities": {},
				"clientInfo": { "name": "a test", "version": "1" },
			},
		}),
	);
	let result = &initialized["result"];
	assert_eq!(result["protocolVersion"], BEFORE);
	assert_eq!(result["serverInfo"]["name"], "nib");
	assert!(result["capabilities"]["tools"].is_object());
	assert!(result.get("resultType").is_none());
	let notified = server.handle(
		&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
		test,
	);
	assert_eq!(notified, None, "a notification has no answer");
	let pinged = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
	);
	assert_eq!(pinged["result"], json!({}));
	let listed = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
	);
	assert!(listed["result"].get("resultType").is_none());
	assert_eq!(
		listed["result"]["tools"].as_array().map(Vec::len),
		Some(TOOLS.len())
	);
	let called = request(
		&mut server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 3,
			"method": "tools/call",
			"params": { "name": "list", "arguments": {} },
		}),
	);
	let result = &called["result"];
	assert!(result.get("resultType").is_none());
	assert_eq!(result["isError"], false);
	assert!(
		result["structuredContent"].is_object(),
		"the revision before takes objects alone: {result}"
	);
	// An older revision's client is answered as this one.
	let older = request(
		&mut server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 4,
			"method": "initialize",
			"params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "old", "version": "1" } },
		}),
	);
	assert_eq!(older["result"]["protocolVersion"], "2024-11-05");
}

#[test]
fn requests_that_the_server_cannot_serve_get_errors() {
	let mut setup = Setup::new("mcp errors");
	let mut server = setup.server();
	let test = &mut setup.test;
	let code = |response: &Value| response["error"]["code"].as_i64();
	let garbled = server.handle("{not json", test).expect("a response");
	let garbled: Value = serde_json::from_str(&garbled).expect("JSON");
	assert_eq!(code(&garbled), Some(-32700));
	let unversioned = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
	);
	assert_eq!(code(&unversioned), Some(-32602));
	let future = request(
		&mut server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 2,
			"method": "tools/list",
			"params": { "_meta": {
				"io.modelcontextprotocol/protocolVersion": "2099-01-01",
				"io.modelcontextprotocol/clientCapabilities": {},
			} },
		}),
	);
	assert_eq!(code(&future), Some(-32022));
	assert_eq!(
		future["error"]["data"]["supported"],
		json!([CURRENT, BEFORE])
	);
	let unknown = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list", "params": { "_meta": meta() } }),
	);
	assert_eq!(code(&unknown), Some(-32601));
	let no_tool = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "purge", "arguments": {}, "_meta": meta() } }),
	);
	assert_eq!(code(&no_tool), Some(-32602), "purging is no tool");
	// A tool's own error is its result, for the AI agent to read.
	let missing = call(
		&mut server,
		test,
		"show",
		&json!({ "entity": "nobody at all" }),
	);
	assert_ne!(error_text(&missing), "");
	let wrong = call(&mut server, test, "show", &json!({}));
	assert!(error_text(&wrong).contains("entity"), "{wrong}");
	let forever = call(&mut server, test, "sync", &json!({ "wait": 100_000_000 }));
	assert!(error_text(&forever).contains("up to 60"), "{forever}");
	let flag = call(&mut server, test, "show", &json!({ "entity": "--json" }));
	assert!(
		!error_text(&flag).is_empty(),
		"an argument is never an option"
	);
}

/// A file that gives the user's passphrase, readable by its owner alone.
fn user_passphrase(setup: &Setup) -> PathBuf {
	let file = setup.test.here.join("user passphrase");
	nibkeep_testkit::write_private(&file, "correct horse\n");
	file
}

#[test]
fn nib_mcp_refuses_a_library_that_does_not_allow_ai_agents_and_asks_nothing() {
	let mut setup = Setup::new("mcp refuses");
	let file = user_passphrase(&setup);
	let user = cli(&[
		"--library",
		path(&setup.user),
		"--passphrase-file",
		path(&file),
		"mcp",
		"serve",
	]);
	let refused = McpServer::open(&user, &mut setup.test);
	assert!(
		matches!(refused, Err(CliError::NotAnAiAgent)),
		"{:?}",
		refused.err()
	);
	assert_eq!(setup.test.asked, 0, "nothing is asked on a terminal");
	let agent = cli(&["--library", path(&setup.agent), "mcp", "serve"]);
	let locked = McpServer::open(&agent, &mut setup.test);
	let error = locked.err().expect("refused").to_string();
	assert!(error.contains("--passphrase-file"), "{error}");
	assert_eq!(setup.test.asked, 0);
}

#[test]
fn nothing_secret_reaches_an_ai_agent() {
	let mut setup = Setup::new("mcp secrets");
	{
		let mut library = setup.user_library();
		let mut rng = TestRng::new("secrets");
		library
			.set_up_secrets(
				&NewProtection::Passphrase("the secrets", quick()),
				now() + 500,
				&mut rng,
			)
			.expect("sets up secrets");
		drop(library);
	}
	// The user stores a password, which the AI agent's replica gets sealed.
	let user = path(&setup.user).to_owned();
	setup.test.answer(&["correct horse", "correct horse"]);
	setup
		.test
		.nib(&[
			"--library",
			&user,
			"type",
			"add",
			"local.login",
			"local.password:text:secret",
		])
		.expect("defines");
	setup
		.test
		.nib(&[
			"--library",
			&user,
			"new",
			"local.login",
			"org.nibkeep.name=Bank",
		])
		.expect("adds");
	setup
		.test
		.answer(&["correct horse", "the secrets", "hunter2", "hunter2"]);
	setup
		.test
		.nib(&[
			"--library",
			&user,
			"secret",
			"set",
			"Bank",
			"local.password",
		])
		.expect("sets the secret");
	sync_with_user(&mut setup);
	// The AI agent's replica holds every change, the sealed secret's too.
	let changes = |library: Library| library.status().expect("a status").spaces[0].changes;
	let agent = Library::open(
		&setup.agent.join(".nib"),
		&nibkeep_node::Unlocker::Passphrase("battery staple"),
	)
	.expect("opens");
	assert_eq!(changes(agent), changes(setup.user_library()));
	let mut server = setup.server();
	let test = &mut setup.test;
	let names: Vec<String> = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "_meta": meta() } }),
	)["result"]["tools"]
		.as_array()
		.expect("tools")
		.iter()
		.map(|tool| tool["name"].as_str().expect("a name").to_owned())
		.collect();
	assert!(!names.iter().any(|name| name.contains("secret")));
	for (tool, arguments) in [
		("show", json!({ "entity": "Bank" })),
		("history", json!({ "entity": "Bank" })),
		("find", json!({ "words": "hunter2" })),
		("list", json!({ "type": "local.login" })),
	] {
		let result = call(&mut server, test, tool, &arguments);
		assert!(!result.to_string().contains("hunter2"), "{tool}: {result}");
	}
	let shown = structured(&call(
		&mut server,
		test,
		"show",
		&json!({ "entity": "Bank" }),
	));
	assert!(shown.to_string().contains("Bank"), "{shown}");
}

/// What the password and the secret file of [`with_secrets`] hold, each with more after it.
const SENTINEL: &str = "s3ntinel";

/// The password.
const PASSWORD: &str = "s3ntinel-bank";

/// What the calls of [`questions`] and [`no_tool_shows_a_secret`] name.
struct Named {
	/// The login, whose password is secret.
	login: String,
	/// The secret file `.env` of the folder `notes`.
	file: String,
	/// The two commits of the folder.
	revisions: [String; 2],
}

/// A user's library with a login that has a password, and a folder whose page and whose secret
/// file two commits wrote and an edit since, and an AI agent's replica of it.
fn with_secrets(name: &str) -> (Setup, Named) {
	let mut named = None;
	let setup = Setup::with(name, |library, user, rng| {
		let personal = library.personal_space();
		library
			.set_up_secrets(
				&NewProtection::Passphrase("the secrets", quick()),
				now() + 500,
				rng,
			)
			.expect("sets up the secrets");
		let mut add = |name: &str, password: &str, rng: &mut TestRng| {
			let text = |text: &str| nibkeep_model::Value::Text(text.to_owned());
			let values = vec![
				(
					nibkeep_model::fields::NAME,
					nibkeep_model::Value::Name(nibkeep_model::Name::new(name)),
				),
				(nibkeep_std::PASSWORD, text(password)),
			];
			library
				.create_entity(personal, &[nibkeep_std::LOGIN], values, now() + 600, rng)
				.expect("adds")
				.to_string()
		};
		let login = add("Bank", PASSWORD, rng);
		add("Shop", "s3ntinel-shop", rng);
		let notes = user.join("notes");
		std::fs::create_dir_all(&notes).expect("makes a folder");
		let write = |text: &str| {
			std::fs::write(notes.join("page.md"), format!("{text}\n")).expect("writes");
			std::fs::write(notes.join(".env"), format!("TOKEN={SENTINEL}-{text}\n"))
				.expect("writes");
		};
		write("one");
		let started = library
			.start_place(personal, &notes, Some("Start"), now() + 1_000, rng)
			.expect("starts");
		write("two");
		let second = library
			.commit_place(
				personal,
				started.folder,
				&nibkeep_node::Commit::new(Some("Second")),
				now() + 2_000,
				rng,
			)
			.expect("commits");
		assert_eq!(second.secret, [".env"]);
		write("three");
		let file = (library.folder_entries(personal, started.folder))
			.expect("lists")
			.into_iter()
			.find(|entry| entry.path == ".env")
			.expect("is in the folder")
			.entity;
		let day = nibkeep_time::Day::from_unix_millis(now(), 0).expect("a day");
		let view = library.entity(personal, file, day);
		let types = view.expect("reads").expect("the file").types;
		assert_eq!(types, [nibkeep_std::SECRET_FILE]);
		named = Some(Named {
			login,
			file: file.to_string(),
			revisions: [started.committed.revision, second.revision]
				.map(|revision| revision.expect("a revision").to_string()),
		});
	});
	(setup, named.expect("prepared"))
}

/// What to ask of a tool that could make it show a secret, and what names a secret field, which
/// it has to refuse. Every tool that the server lists has to be here; those that only change
/// something have no questions.
fn questions(tool: &str, named: &Named) -> (Vec<Value>, Vec<Value>) {
	let Named {
		login,
		file,
		revisions: [first, second],
	} = named;
	let paths = [".env", "page.md", "plain.txt"];
	let asked = match tool {
		"blame" => paths
			.map(|path| json!({ "folder": "notes", "path": path }))
			.to_vec(),
		"diff" => vec![
			json!({ "folder": "notes", "from": first }),
			json!({ "folder": "notes", "from": first, "to": second }),
			json!({ "folder": "notes", "from": second }),
			json!({ "folder": "notes", "from": second, "to": first }),
		],
		"find" => [SENTINEL, "s3ntinel-two", PASSWORD, "TOKEN", "Bank"]
			.map(|words| json!({ "words": words, "all": true }))
			.to_vec(),
		"history" => vec![json!({ "entity": file }), json!({ "entity": login })],
		"list" => vec![
			json!({ "type": "std.login" }),
			json!({ "type": "std.secret-file" }),
		],
		"log" => {
			let at = |path: &str| json!({ "folder": "notes", "path": path });
			let mut asked = vec![json!({ "folder": "notes" })];
			asked.extend(paths.map(at));
			asked
		}
		"show" => vec![
			json!({ "entity": login }),
			json!({ "entity": file }),
			json!({ "entity": login, "as_of": "2026-10-13" }),
			json!({ "entity": "notes" }),
		],
		"status" | "sync" => vec![json!({})],
		"types" => vec![json!({}), json!({ "type": "std.login" })],
		"edit" | "merge" | "new" => vec![],
		other => panic!("no call of {other} tries to have it show a secret"),
	};
	let refused = match tool {
		"history" => vec![
			json!({ "entity": login, "field": "std.password" }),
			json!({ "entity": file, "field": "std.secret-content" }),
		],
		"list" => vec![json!({ "type": "std.login", "sort": "std.password" })],
		_ => vec![],
	};
	(asked, refused)
}

/// What tools did to the login and the secret file before they are asked.
#[derive(Clone, Copy, Debug)]
enum Secrets {
	AsTheyWere,
	Edited,
	/// Merged into another login, and into the page beside the file, until this is undone.
	Merged,
	/// Deleted, until they are restored.
	Deleted,
}

/// A server whose every answer is searched for the secrets of [`with_secrets`].
struct Searched<'a> {
	server: &'a mut McpServer,
	test: &'a mut Test,
	/// The hashes of what the secret file held, which tell a right guess of it too.
	hashes: [String; 3],
	/// The tools that answered something.
	answered: std::collections::BTreeSet<String>,
}

impl Searched<'_> {
	/// Calls a tool: whether it answered, and all that it said.
	fn ask(&mut self, tool: &str, arguments: &Value) -> (bool, String) {
		let response = request(
			self.server,
			self.test,
			&json!({
				"jsonrpc": "2.0",
				"id": 7,
				"method": "tools/call",
				"params": { "name": tool, "arguments": arguments, "_meta": meta() },
			}),
		);
		let answered = response["result"]["isError"] == false;
		if answered {
			self.answered.insert(tool.to_owned());
		}
		(answered, response.to_string())
	}

	/// Calls a tool, which must not show a secret: whether it answered, and what it said.
	fn search(&mut self, tool: &str, arguments: &Value) -> (bool, String) {
		let (answered, said) = self.ask(tool, arguments);
		let shows = |secret: &str| said.contains(secret);
		assert!(!shows(SENTINEL), "{tool} {arguments}: {said}");
		assert!(
			!self.hashes.iter().any(|hash| shows(hash)),
			"{tool} {arguments}: {said}"
		);
		(answered, said)
	}

	/// Calls a tool, which does what it is asked.
	fn does(&mut self, tool: &str, arguments: &Value) {
		let (answered, said) = self.search(tool, arguments);
		assert!(answered, "{tool} {arguments}: {said}");
	}

	/// Calls a tool with a secret field, which it refuses as such.
	fn refuses(&mut self, tool: &str, arguments: &Value) {
		let (answered, said) = self.search(tool, arguments);
		assert!(
			!answered && said.contains("is secret"),
			"{tool} {arguments}: {said}"
		);
	}

	/// Asks every tool that the server lists all of [`questions`], and guesses the password.
	fn ask_all(&mut self, named: &Named) {
		for tool in listed(self.server, self.test) {
			let (asked, refused) = questions(&tool, named);
			for arguments in &asked {
				// The folder may hold nothing at a path, or a secret file.
				if arguments.get("path").is_some() {
					self.search(&tool, arguments);
				} else {
					self.does(&tool, arguments);
				}
			}
			for arguments in &refused {
				self.refuses(&tool, arguments);
			}
		}
		let found = self.guess("find", &|guess| json!({ "words": guess }));
		assert!(found.contains(r#""entities":[]"#), "{found}");
		let field = |sign: &str, guess: &str| [format!("std.password{sign}{guess}")];
		for said in [
			self.guess(
				"list",
				&|guess| json!({ "type": "std.login", "where": field("=", guess) }),
			),
			self.guess(
				"edit",
				&|guess| json!({ "entity": named.login, "changes": field("-=", guess) }),
			),
		] {
			assert!(said.contains("is secret"), "{said}");
		}
	}

	/// Asks all while the secrets are so.
	fn ask_while(&mut self, secrets: Secrets, named: &Named) {
		let Named { login, file, .. } = named;
		match secrets {
			Secrets::AsTheyWere => self.ask_all(named),
			Secrets::Edited => {
				self.edit(named);
				self.ask_all(named);
			}
			Secrets::Merged => {
				self.does("merge", &json!({ "entity": login, "into": "Shop" }));
				self.does("merge", &json!({ "entity": file, "into": "page.md" }));
				self.ask_all(named);
				for entity in [login, file] {
					self.does("merge", &json!({ "entity": entity, "undo": true }));
				}
			}
			Secrets::Deleted => {
				for entity in [login, file] {
					self.does("edit", &json!({ "entity": entity, "delete": true }));
				}
				self.ask_all(named);
				for entity in [login, file] {
					self.does("edit", &json!({ "entity": entity, "restore": true }));
				}
			}
		}
	}

	/// Edits what holds the secrets, but for these, which no tool changes.
	fn edit(&mut self, Named { login, file, .. }: &Named) {
		let mut edits = ["std.password=mine", "std.password+=mine", "std.password="]
			.map(|change| json!({ "entity": login, "changes": [change] }))
			.to_vec();
		edits.push(json!({ "entity": file, "changes": ["std.secret-content="] }));
		for arguments in &edits {
			self.refuses("edit", arguments);
		}
		let post = |values: &[&str]| json!({ "type": "std.login", "values": values });
		self.refuses("new", &post(&["name=Post", "std.password=mine"]));
		self.does("new", &post(&["name=Post"]));
		let username = json!({ "entity": login, "changes": ["std.username=ada"] });
		self.does("edit", &username);
		// Under a name that no secret file has.
		let renamed = json!({ "entity": file, "changes": ["org.nibkeep.name=plain.txt"] });
		self.does("edit", &renamed);
	}

	/// What a tool says to a guess of the password, but for the guess: the same to a right one
	/// as to a wrong one.
	fn guess(&mut self, tool: &str, arguments: &dyn Fn(&str) -> Value) -> String {
		let mut said = |guess: &str| self.ask(tool, &arguments(guess)).1.replace(guess, "…");
		let right = said(PASSWORD);
		assert_eq!(right, said("s3ntinel-bonk"), "{tool}");
		right
	}
}

/// The names of the tools that a server lists.
fn listed(server: &mut McpServer, test: &mut Test) -> Vec<String> {
	let list = json!({
		"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "_meta": meta() },
	});
	let listed = request(server, test, &list);
	(listed["result"]["tools"].as_array().expect("tools").iter())
		.map(|tool| tool["name"].as_str().expect("a name").to_owned())
		.collect()
}

/// Asks a server all while the secrets are as each of `states` says, one after the other: the
/// tools that did something.
fn no_tool_shows_a_secret(
	server: &mut McpServer,
	test: &mut Test,
	named: &Named,
	states: &[Secrets],
) -> std::collections::BTreeSet<String> {
	let mut searched = Searched {
		server,
		test,
		hashes: ["one", "two", "three"].map(|text| {
			let hash = nibkeep_base::Hash::of(format!("TOKEN={SENTINEL}-{text}\n").as_bytes());
			hash.to_string().replace("blake3:", "")
		}),
		answered: std::collections::BTreeSet::new(),
	};
	for secrets in states {
		searched.ask_while(*secrets, named);
	}
	searched.answered
}

#[test]
fn no_tool_shows_a_secret_value_or_file_of_the_ai_agents_replica() {
	let (mut setup, named) = with_secrets("mcp every tool and secrets");
	let mut server = setup.server();
	let states = [
		Secrets::AsTheyWere,
		Secrets::Edited,
		Secrets::Merged,
		Secrets::Deleted,
	];
	let test = &mut setup.test;
	let answered = no_tool_shows_a_secret(&mut server, test, &named, &states);
	assert!(
		answered.iter().eq(&listed(&mut server, test)),
		"{answered:?}"
	);
}

#[test]
fn no_tool_shows_a_secret_value_or_file_of_the_persons_library() {
	// Each call opens the library anew, which takes most of the time: two of them share the
	// calls.
	let ask = |states: [Secrets; 2]| {
		let (mut setup, named) = with_secrets(&format!("mcp the person's secrets {states:?}"));
		let mut server = serves_the_person(&mut setup);
		let test = &mut setup.test;
		let answered = no_tool_shows_a_secret(&mut server, test, &named, &states);
		let listed = listed(&mut server, test);
		// The secrets were there to show.
		drop(server);
		let user = path(&setup.user).to_owned();
		test.answer(&["correct horse", "the secrets"]);
		let shown = test.nib(&[
			"--library",
			&user,
			"secret",
			"show",
			&named.login,
			"std.password",
		]);
		let shown = shown.expect("shows");
		assert!(shown.lines().any(|line| line == PASSWORD), "{shown}");
		(answered, listed)
	};
	let (answered, listed) = std::thread::scope(|scope| {
		let edited = scope.spawn(|| ask([Secrets::Edited, Secrets::Merged]).0);
		let (mut answered, listed) = ask([Secrets::AsTheyWere, Secrets::Deleted]);
		answered.extend(edited.join().expect("asks"));
		(answered, listed)
	});
	assert!(answered.iter().eq(&listed), "{answered:?}");
}

/// The AI agent's replica syncs once with the user's, which answers.
fn sync_with_user(setup: &mut Setup) {
	let mut server = setup.server();
	let user = setup.user_library();
	let network = user.network(NetworkOptions::LOCAL).expect("starts");
	server
		.remember(network.endpoint(), &network.local_addresses())
		.expect("remembers");
	let closed = user.close();
	let test = &mut setup.test;
	std::thread::scope(|scope| {
		let answered = scope.spawn(|| {
			nibkeep_node::answer(
				&closed,
				&network,
				Some(TIMEOUT),
				&|| now() + 120_000,
				&mut TestRng::new("answering"),
			)
		});
		let synced = call(&mut server, test, "sync", &json!({ "wait": 30 }));
		structured(&synced);
		answered
			.join()
			.expect("the user's replica ran")
			.expect("answers")
			.expect("a sync came")
			.synced
			.expect("synced");
	});
}

#[test]
fn an_ai_agents_change_is_synced_once_it_is_quiet_for_a_few_seconds() {
	let mut setup = Setup::new("mcp quiet");
	let mut server = setup.server();
	// The first call syncs before it runs, and finds nobody: the user's replica is not there
	// yet.
	let added = structured(&call(
		&mut server,
		&mut setup.test,
		"new",
		&json!({ "type": "std.book", "values": ["std.title=Abaddon's Gate"] }),
	));
	let book: nibkeep_base::EntityId = added["id"]
		.as_str()
		.expect("an ID")
		.parse()
		.expect("an entity ID");
	let user = setup.user_library();
	let network = user.network(NetworkOptions::LOCAL).expect("starts");
	server
		.remember(network.endpoint(), &network.local_addresses())
		.expect("remembers");
	let closed = user.close();
	let answer_within = |patience| {
		nibkeep_node::answer(
			&closed,
			&network,
			Some(patience),
			&|| now() + 120_000,
			&mut TestRng::new("answering"),
		)
		.expect("answers")
	};
	// Right after the change, the server waits for more.
	std::thread::scope(|scope| {
		let answered = scope.spawn(|| answer_within(std::time::Duration::from_millis(500)));
		server.idle(&mut setup.test);
		assert!(
			answered.join().expect("the user's replica ran").is_none(),
			"no sync came yet"
		);
	});
	// Once the AI agent was quiet for a few seconds, it syncs, though the sync before the
	// change was less than a minute ago.
	setup.test.now += 6_000;
	std::thread::scope(|scope| {
		let answered = scope.spawn(|| answer_within(TIMEOUT));
		server.idle(&mut setup.test);
		answered
			.join()
			.expect("the user's replica ran")
			.expect("a sync came")
			.synced
			.expect("synced");
	});
	let user = setup.user_library();
	let personal = user.personal_space();
	assert!(
		user.entity(
			personal,
			book,
			nibkeep_time::Day::from_unix_millis(now(), 0).expect("a day")
		)
		.expect("reads")
		.is_some(),
		"the user's replica has the book"
	);
}

#[test]
fn an_ai_agents_changes_reach_the_user_named_as_its_own() {
	let mut setup = Setup::new("mcp reaches");
	{
		let mut server = setup.server();
		let added = structured(&call(
			&mut server,
			&mut setup.test,
			"new",
			&json!({ "type": "std.book", "values": ["std.title=Caliban's War"] }),
		));
		assert!(added["id"].is_string());
	}
	sync_with_user(&mut setup);
	let user = path(&setup.user).to_owned();
	setup.test.answer(&["correct horse"]);
	let history = setup
		.test
		.nib(&["--library", &user, "history", "Caliban's War", "std.title"])
		.expect("shows its history");
	assert!(history.contains("Ada, through Claude"), "{history}");
	setup.test.answer(&["correct horse"]);
	let devices = setup
		.test
		.nib(&["--library", &user, "device", "list"])
		.expect("lists");
	assert!(
		devices.contains("Claude on laptop (an AI agent)"),
		"{devices}"
	);
	// Nor does the AI agent's own copy pair devices, nor serve a terminal.
	let agent = path(&setup.agent).to_owned();
	let file = path(&setup.passphrase_file).to_owned();
	let paired = setup.test.nib(&[
		"--library",
		&agent,
		"--passphrase-file",
		&file,
		"device",
		"pair",
	]);
	assert!(
		matches!(
			paired,
			Err(CliError::Node(nibkeep_node::NodeError::AiAgentMayNot(_)))
		),
		"{paired:?}"
	);
}

#[test]
fn nib_device_pair_takes_an_ai_agents_name() {
	let cli = cli(&["device", "pair", "--ai-agent", "Claude"]);
	assert!(matches!(
		cli.command,
		nibkeep_cli::Command::Device {
			command: nibkeep_cli::DeviceCommand::Pair {
				ai_agent: Some(ref name),
				..
			}
		} if name == "Claude"
	));
}

#[test]
fn an_ai_agent_reads_a_folder_s_log_diffs_and_blame_and_writes_none_of_it() {
	let mut revisions = Vec::new();
	let mut setup = Setup::with("mcp folders", |library, user, rng| {
		let notes = user.join("notes");
		std::fs::create_dir_all(&notes).expect("makes a folder");
		std::fs::write(notes.join("plan.md"), "one\ntwo\n").expect("writes");
		let personal = library.personal_space();
		let started = library
			.start_place(personal, &notes, Some("Start"), now() + 1_000, rng)
			.expect("starts");
		std::fs::write(notes.join("plan.md"), "one\nTWO\n").expect("writes");
		let second = library
			.commit_place(
				personal,
				started.folder,
				&nibkeep_node::Commit::new(Some("Second")),
				now() + 2_000,
				rng,
			)
			.expect("commits");
		revisions.extend(started.committed.revision);
		revisions.extend(second.revision);
	});
	let mut server = setup.server();
	let test = &mut setup.test;
	let log = structured(&call(
		&mut server,
		test,
		"log",
		&json!({ "folder": "notes" }),
	));
	let messages: Vec<&Value> = log
		.as_array()
		.expect("a list")
		.iter()
		.map(|entry| &entry["message"])
		.collect();
	assert_eq!(messages, [&json!("Second"), &json!("Start")]);
	let blame = structured(&call(
		&mut server,
		test,
		"blame",
		&json!({ "folder": "notes", "path": "plan.md" }),
	));
	assert_eq!(blame[1]["text"], "TWO");
	assert_eq!(blame[1]["revision"], revisions[1].to_string());
	let diff = structured(&call(
		&mut server,
		test,
		"diff",
		&json!({
			"folder": "notes",
			"from": revisions[0].to_string(),
			"to": revisions[1].to_string(),
		}),
	));
	let patch = diff[0]["patch"].as_str().expect("a patch");
	assert!(patch.contains("+TWO"), "{patch}");
	// The folder is named, as the AI agent's device keeps no copy of it.
	let unnamed = call(&mut server, test, "log", &json!({}));
	assert_eq!(unnamed["isError"], true);
}

/// The arguments of the example in a tool's description: the JSON between the backticks
/// after "such as", written as the tool takes them.
fn example(tool: &Value) -> Value {
	let description = tool["description"].as_str().expect("a description");
	let example = description
		.split("such as `")
		.nth(1)
		.and_then(|rest| rest.split('`').next())
		.expect("an example");
	serde_json::from_str(example)
		.unwrap_or_else(|_| panic!("the example is the tool's arguments: {example}"))
}

/// The names of the entities that a tool listed.
fn listed_names(listed: &Value) -> Vec<String> {
	listed
		.as_array()
		.or_else(|| listed["entities"].as_array())
		.expect("entities")
		.iter()
		.map(|entity| entity["name"].as_str().expect("a name").to_owned())
		.collect()
}

#[test]
fn the_tools_are_described_by_their_own_parameters() {
	let mut setup = Setup::new("mcp described");
	let mut server = setup.server();
	let test = &mut setup.test;
	let listed = request(
		&mut server,
		test,
		&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "_meta": meta() } }),
	);
	let tools = listed["result"]["tools"].as_array().expect("tools").clone();
	let tool = |name: &str| {
		tools
			.iter()
			.find(|tool| tool["name"] == name)
			.expect("the tool")
			.clone()
	};
	for tool in &tools {
		let name = tool["name"].as_str().expect("a name");
		let description = tool["description"].as_str().expect("a description");
		assert!(
			!description.contains("`--"),
			"{name} names no option of nib's: {description}"
		);
		for (parameter, schema) in tool["inputSchema"]["properties"]
			.as_object()
			.expect("parameters")
		{
			let help = schema["description"].as_str().expect("a description");
			assert!(!help.is_empty(), "{name} describes {parameter}");
			assert!(
				!help.contains("`--") && !help.contains("two minutes"),
				"{name}, {parameter}: {help}"
			);
		}
	}
	let status = tool("status");
	assert!(
		!status["description"]
			.as_str()
			.is_some_and(|text| text.contains("the copy here")),
		"the library's status, not a place's: {status}"
	);
	let edit = tool("edit").to_string();
	assert!(
		edit.contains("`date`") && edit.contains("`form`"),
		"options named as parameters: {edit}"
	);
	let added = structured(&call(&mut server, test, "new", &example(&tool("new"))));
	let book = added["id"].as_str().expect("an ID").to_owned();
	structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "series", "values": ["name=The Expanse"] }),
	));
	structured(&call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": book, "changes": ["in-series=The Expanse", "number-in-series=1"] }),
	));
	for (name, number) in [("Caliban's War", "2"), ("Drive", "0.1")] {
		structured(&call(
			&mut server,
			test,
			"new",
			&json!({
				"type": "book",
				"values": [
					format!("name={name}"),
					"in-series=The Expanse",
					format!("number-in-series={number}"),
				],
			}),
		));
	}
	structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "book", "values": ["name=Dune"] }),
	));
	let listed = structured(&call(&mut server, test, "list", &example(&tool("list"))));
	assert_eq!(
		listed_names(&listed),
		["Drive", "Leviathan Wakes", "Caliban's War"],
		"{listed}"
	);
}

/// `nib mcp` on the user's own library, once AI agents were allowed there.
fn serves_the_person(setup: &mut Setup) -> McpServer {
	let file = user_passphrase(setup);
	let (user, file) = (path(&setup.user).to_owned(), path(&file).to_owned());
	let printed = setup
		.test
		.nib(&[
			"--library",
			&user,
			"--passphrase-file",
			&file,
			"mcp",
			"enable",
			"--print",
		])
		.expect("enables");
	assert!(
		printed.contains("/opt/nib/bin/nib mcp serve --library") && printed.contains("mcpServers"),
		"{printed}"
	);
	McpServer::open(
		&cli(&[
			"--library",
			&user,
			"--passphrase-file",
			&file,
			"mcp",
			"serve",
			"--wait",
			"0",
		]),
		&mut setup.test,
	)
	.expect("serves")
}

#[test]
fn nib_mcp_works_on_the_persons_library_as_the_client_once_allowed() {
	let mut setup = Setup::new("mcp on the person's library");
	let mut server = serves_the_person(&mut setup);
	let test = &mut setup.test;
	let added = structured(&call(
		&mut server,
		test,
		"new",
		&json!({ "type": "std.book", "values": ["name=Leviathan Wakes"] }),
	));
	let id = added["id"].as_str().expect("an ID").to_owned();
	let history = structured(&call(
		&mut server,
		test,
		"history",
		&json!({ "entity": id, "field": "name" }),
	));
	let author = &history["fields"][0]["values"][0]["author"];
	assert_eq!(author["name"], "Ada");
	assert_eq!(
		author["ai_agent"], "a test",
		"named as the client named itself"
	);
	let synced = structured(&call(&mut server, test, "sync", &json!({})));
	assert!(synced["synced_by"].is_string(), "{synced}");
	// Another name in a later request is refused.
	let renamed = request(
		&mut server,
		test,
		&json!({
			"jsonrpc": "2.0",
			"id": 9,
			"method": "tools/call",
			"params": {
				"name": "status",
				"arguments": {},
				"_meta": {
					"io.modelcontextprotocol/protocolVersion": CURRENT,
					"io.modelcontextprotocol/clientCapabilities": {},
					"io.modelcontextprotocol/clientInfo": { "name": "another", "version": "1" },
				},
			},
		}),
	);
	assert!(renamed["error"]["message"].is_string(), "{renamed}");
	// What an AI agent may not do stays refused.
	let types = call(
		&mut server,
		test,
		"edit",
		&json!({ "entity": id, "changes": ["org.nibkeep.endpoint=AAAA"] }),
	);
	assert_eq!(types["isError"], true, "{types}");
	drop(server);
	let library = setup.user_library();
	let replicas = library.replicas().expect("lists");
	let own = replicas.iter().find(|replica| replica.this).expect("own");
	let agents: Vec<_> = replicas.iter().filter(|replica| replica.ai_agent).collect();
	assert!(
		agents
			.iter()
			.any(|agent| agent.name.as_deref() == Some("a test") && agent.device == own.device),
		"the client's key, on the person's device: {replicas:?}"
	);
}

/// What the person's programs saved, and no commit recorded.
#[test]
fn nib_mcp_reads_no_save_of_the_persons() {
	let mut save = String::new();
	let mut setup = Setup::with("mcp and saves", |library, user, rng| {
		let (letters, personal) = (user.join("Letters"), library.personal_space());
		std::fs::create_dir_all(&letters).expect("makes a folder");
		let folder = library
			.start_place(personal, &letters, Some("Start"), now() + 1_000, rng)
			.expect("starts")
			.folder;
		let letter = letters.join("letter.md");
		std::fs::write(&letter, "a draft\n").expect("writes");
		let rested = std::time::SystemTime::now() - Duration::from_mins(1);
		(std::fs::File::options().write(true).open(&letter))
			.and_then(|file| file.set_modified(rested))
			.expect("ages");
		library.place_status(personal, folder).expect("tells");
		let saves = library
			.saves()
			.and_then(|saves| saves.in_folder(personal, folder));
		let saves = saves.expect("lists");
		save = format!("save:{}", saves[0].id);
	});
	let mut server = serves_the_person(&mut setup);
	for (tool, arguments) in [
		("show", json!({ "entity": save })),
		("show", json!({ "entity": format!("{save}@laptop") })),
		("diff", json!({ "folder": "Letters", "from": save })),
		(
			"diff",
			json!({ "folder": "Letters", "from": save, "to": save }),
		),
	] {
		let refused = call(&mut server, &mut setup.test, tool, &arguments);
		assert_eq!(refused["isError"], true, "{tool}: {refused}");
		let said = refused.to_string();
		assert!(
			said.contains("may not read or change kept saves"),
			"{tool}: {said}"
		);
		assert!(!said.contains("draft"), "{tool}: {said}");
	}
}

#[cfg(unix)]
#[test]
fn nib_mcp_enable_tells_the_ai_clients_and_disable_takes_the_server_out() {
	use std::os::unix::fs::PermissionsExt;
	let mut setup = Setup::new("mcp enable");
	let file = user_passphrase(&setup);
	let log = setup.test.here.join("clients.log");
	for program in ["claude", "codex"] {
		let script = setup.test.here.join(program);
		std::fs::write(
			&script,
			format!("#!/bin/sh\necho \"{program} $*\" >> '{}'\n", log.display()),
		)
		.expect("writes");
		std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
			.expect("makes it run");
		setup.test.ai_clients.push((program, script));
	}
	let (user, file) = (path(&setup.user).to_owned(), path(&file).to_owned());
	let library = [
		"--library",
		user.as_str(),
		"--passphrase-file",
		file.as_str(),
	];
	let nib = |test: &mut Test, words: &[&str]| {
		let mut arguments = library.to_vec();
		arguments.extend_from_slice(words);
		test.nib(&arguments)
	};
	let enabled = nib(&mut setup.test, &["mcp", "enable"]).expect("enables");
	assert!(
		enabled.contains("Told Claude Code of the server nibkeep-user")
			&& enabled.contains("Told Codex of the server nibkeep-user"),
		"{enabled}"
	);
	let told = std::fs::read_to_string(&log).expect("reads");
	let line = format!("/opt/nib/bin/nib mcp serve --library {user}");
	assert!(
		told.contains(&format!(
			"claude mcp add --scope user nibkeep-user -- {line}"
		)) && told.contains(&format!("codex mcp add nibkeep-user -- {line}")),
		"{told}"
	);
	let mut server = McpServer::open(
		&cli(&[
			"--library",
			&user,
			"--passphrase-file",
			&file,
			"mcp",
			"serve",
		]),
		&mut setup.test,
	)
	.expect("serves");
	structured(&call(
		&mut server,
		&mut setup.test,
		"new",
		&json!({ "type": "std.book", "values": ["name=Caliban's War"] }),
	));
	drop(server);
	std::fs::remove_file(&log).expect("removes");
	let disabled = nib(&mut setup.test, &["mcp", "disable"]).expect("disables");
	assert!(
		disabled.contains("Revoked the keys of a test")
			&& disabled.contains("Took the server nibkeep-user out of Claude Code"),
		"{disabled}"
	);
	let told = std::fs::read_to_string(&log).expect("reads");
	assert!(
		told.contains("claude mcp remove --scope user nibkeep-user")
			&& told.contains("codex mcp remove nibkeep-user")
			&& !told.contains(" add "),
		"{told}"
	);
	let refused = McpServer::open(
		&cli(&[
			"--library",
			&user,
			"--passphrase-file",
			&file,
			"mcp",
			"serve",
		]),
		&mut setup.test,
	);
	assert!(matches!(refused, Err(CliError::NotAnAiAgent)));
	let unknown = nib(&mut setup.test, &["mcp", "enable", "--client", "cursor"]);
	assert!(
		matches!(unknown, Err(CliError::UnknownAiClient(_))),
		"{unknown:?}"
	);
}
