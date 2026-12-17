//! The copies of a space's files: how they meet its policies, the files as a table, the
//! copies of one file, and files pinned to the person's devices.

use nibkeep_app::held;
use serde_json::{Value as Json, json};

use crate::fetching::{add, nas_and_laptop};
use crate::{ask, folder, made, turn};

/// The names of the files in a page of the table.
fn names(table: &Json) -> Vec<String> {
	table["files"]
		.as_array()
		.unwrap_or_else(|| panic!("no files: {table}"))
		.iter()
		.map(|file| file["name"].as_str().expect("a name").to_owned())
		.collect()
}

/// The ID of this device, as the list of devices gives it.
fn this_device() -> String {
	let devices = ask(&json!({"op": "devices"}));
	devices["devices"][0]["id"]
		.as_str()
		.unwrap_or_else(|| panic!("no device: {devices}"))
		.to_owned()
}

/// Whether a file is pinned to each device, by the devices' names.
fn pins(id: &str) -> Vec<(String, bool)> {
	let shown = ask(&json!({"op": "file_copies", "id": id}));
	shown["file"]["pins"]
		.as_array()
		.unwrap_or_else(|| panic!("no pins: {shown}"))
		.iter()
		.map(|pin| {
			(
				pin["name"].as_str().expect("a name").to_owned(),
				pin["pinned"].as_bool().expect("pinned or not"),
			)
		})
		.collect()
}

/// Makes a library under `name` with three files in its personal space: the library's
/// folder, the ID of the notes, and the personal space's ID.
fn three_files(name: &str) -> (String, String, String) {
	let library = made(name);
	let files = folder(&format!("{name}, its files"));
	std::fs::write(files.join("notes.txt"), "Plant the tulips.").expect("writes");
	std::fs::write(files.join("film.mkv"), vec![7; 30_000]).expect("writes");
	std::fs::write(files.join("draft.txt"), "Dear Sam,").expect("writes");
	let notes = add(&files, "notes.txt");
	add(&files, "film.mkv");
	add(&files, "draft.txt");
	let personal =
		held::with_open(|library| Ok(library.personal_space().to_string())).expect("reads");
	(library, notes, personal)
}

#[test]
fn copies_of_a_space_count_by_policy_and_of_a_file_name_its_disks_and_pins() {
	let _turn = turn();
	let (_, notes, personal) = three_files("copies");
	// Every policy's files, on the one disk here, which holds the space's changes too.
	let copies = ask(&json!({"op": "space_copies", "space": personal}));
	let policies = copies["policies"]
		.as_array()
		.unwrap_or_else(|| panic!("no policies: {copies}"));
	let counted: u64 = policies
		.iter()
		.map(|policy| policy["files"].as_u64().expect("a count"))
		.sum();
	assert_eq!(counted, 3, "{copies}");
	assert!(
		policies
			.iter()
			.all(|policy| policy["needs"]["copies"].is_u64()),
		"{copies}"
	);
	let disks = copies["disks"].as_array().expect("disks");
	assert_eq!(disks.len(), 1, "{copies}");
	assert_eq!(disks[0]["here"], true);
	assert_eq!(disks[0]["devices"], json!(["laptop"]));
	assert_eq!(disks[0]["backups"], json!([]));
	assert_eq!(copies["changes"]["disks"], 1, "{copies}");
	// A space that is not here is refused.
	let elsewhere = ask(&json!({"op": "space_copies", "space": "Family"}));
	assert_eq!(
		elsewhere,
		json!({"error": "no space Family", "kind": "request"})
	);
	// One file: the disk that holds it, its policy, and that it is pinned nowhere.
	let shown = ask(&json!({"op": "file_copies", "space": personal, "id": notes}));
	let one = &shown["file"];
	assert_eq!(one["here"], true, "{shown}");
	let copies = one["copies"].as_array().expect("copies");
	assert_eq!(copies.len(), 1, "{shown}");
	assert_eq!(
		(&copies[0]["here"], &copies[0]["held"], &copies[0]["counts"]),
		(&json!(true), &json!("sealed"), &json!(true)),
		"{shown}"
	);
	assert_eq!(copies[0]["devices"], json!(["laptop"]));
	assert!(copies[0]["checked"].is_null() || copies[0]["checked"].is_u64());
	assert!(one["policy"].is_string(), "{shown}");
	assert!(one["needs"]["copies"].is_u64(), "{shown}");
	assert!(one["lacks"].is_array(), "{shown}");
	let laptop = this_device();
	assert_eq!(
		one["pins"],
		json!([{"device": laptop, "name": "laptop", "this": true, "pinned": false}])
	);
	// What is no file has no copies to show.
	assert_eq!(
		ask(&json!({"op": "file_copies", "id": laptop})),
		json!({"file": null})
	);
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}

#[test]
fn copies_of_a_space_list_its_files_sorted_and_paged() {
	let _turn = turn();
	let (library, _, personal) = three_files("copied files");
	// The table, by name unless asked otherwise, of a check made now.
	let table = ask(&json!({"op": "copied_files"}));
	assert_eq!(table["total"], 3, "{table}");
	assert_eq!(names(&table), ["draft.txt", "film.mkv", "notes.txt"]);
	let film = &table["files"][1];
	assert_eq!(film["size"], 30_000, "{table}");
	assert!(film["policy"].is_string(), "{table}");
	assert_eq!(film["copies"], 1, "{table}");
	assert!(film["needs"].as_u64().is_some_and(|needs| needs >= 1));
	assert!(film["lacks"].is_array(), "{table}");
	assert_eq!(film["unchecked"], false, "{table}");
	assert!(film.get("picture").is_none(), "{table}");
	let sorted = |sort: &str, descending: bool| {
		names(&ask(&json!({
			"op": "copied_files", "space": personal, "sort": sort, "descending": descending,
		})))
	};
	assert_eq!(sorted("name", true), ["notes.txt", "film.mkv", "draft.txt"]);
	assert_eq!(
		sorted("size", false),
		["draft.txt", "notes.txt", "film.mkv"]
	);
	assert_eq!(sorted("size", true), ["film.mkv", "notes.txt", "draft.txt"]);
	// Alike in copies, they go by name.
	assert_eq!(
		sorted("copies", true),
		["draft.txt", "film.mkv", "notes.txt"]
	);
	// A page of them, also once the library was locked meanwhile, which forgot the check.
	for locked in [false, true] {
		if locked {
			assert_eq!(ask(&json!({"op": "lock"})), json!({}));
			assert_eq!(ask(&json!({"op": "copied_files"}))["kind"], "locked");
			let unlocked = ask(&json!({
				"op": "unlock", "folder": library, "passphrase": "correct horse",
			}));
			assert!(unlocked["seconds"].is_number(), "{unlocked}");
		}
		let page = ask(&json!({"op": "copied_files", "offset": 1, "limit": 1}));
		assert_eq!(
			(names(&page), &page["total"]),
			(vec!["film.mkv".to_owned()], &json!(3))
		);
		let past = ask(&json!({"op": "copied_files", "offset": 7}));
		assert_eq!((names(&past).len(), &past["total"]), (0, &json!(3)));
	}
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}

#[test]
fn copies_of_files_are_pinned_to_this_device_and_unpinned_several_at_once() {
	let _turn = turn();
	made("pins");
	let files = folder("pins, its files");
	for (name, text) in [("a.txt", "A"), ("b.txt", "B"), ("c.txt", "C")] {
		std::fs::write(files.join(name), text).expect("writes");
	}
	let [a, b, c] = ["a.txt", "b.txt", "c.txt"].map(|name| add(&files, name));
	let laptop = this_device();
	let unpinned = vec![("laptop".to_owned(), false)];
	let pinned = vec![("laptop".to_owned(), true)];
	// Several to this device, which a request names by none.
	assert_eq!(
		ask(&json!({"op": "pin_file", "ids": [a, b]})),
		json!({}),
		"pins"
	);
	assert_eq!(
		(pins(&a), pins(&b), pins(&c)),
		(pinned.clone(), pinned.clone(), unpinned.clone())
	);
	// One, by `id`, to the device named.
	assert_eq!(
		ask(&json!({"op": "pin_file", "id": c, "device": laptop})),
		json!({})
	);
	assert_eq!(pins(&c), pinned);
	// Unpinned, several at once; again, nothing changes.
	for _ in 0..2 {
		assert_eq!(
			ask(&json!({"op": "pin_file", "ids": [a, c], "pinned": false})),
			json!({})
		);
	}
	assert_eq!(
		(pins(&a), pins(&b), pins(&c)),
		(unpinned.clone(), pinned, unpinned)
	);
	// Only files are pinned, to a device, and a request names some.
	let device = ask(&json!({"op": "pin_file", "id": laptop}));
	assert_eq!(device["kind"], "engine", "{device}");
	// A list with one that is no file pins none of them.
	let mixed = ask(&json!({"op": "pin_file", "ids": [a, laptop]}));
	assert_eq!(mixed["kind"], "engine", "{mixed}");
	assert_eq!(pins(&a), vec![("laptop".to_owned(), false)]);
	let none = ask(&json!({"op": "pin_file", "ids": []}));
	assert_eq!(none["kind"], "request", "{none}");
	for ids in [json!(a), json!([a, 7])] {
		let refused = ask(&json!({"op": "pin_file", "ids": ids}));
		assert_eq!(refused["kind"], "request", "{refused}");
	}
	assert_eq!(pins(&a), vec![("laptop".to_owned(), false)]);
	let nowhere = ask(&json!({"op": "pin_file", "id": a, "device": "the attic"}));
	assert_eq!(nowhere["kind"], "request", "{nowhere}");
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	assert_eq!(ask(&json!({"op": "pin_file", "id": a}))["kind"], "locked");
}

#[test]
fn copies_are_pinned_to_another_device_that_the_list_of_devices_names() {
	let _turn = turn();
	let root = folder("pins elsewhere");
	let laptop = root.join("laptop").to_str().expect("UTF-8").to_owned();
	nas_and_laptop(&root, &laptop);
	let unlocked = ask(&json!({
		"op": "unlock", "folder": laptop, "passphrase": "correct horse",
	}));
	assert!(unlocked["seconds"].is_number(), "{unlocked}");
	// This device first, which keeps no file but those opened, then the NAS, an archive node,
	// with what this device's records of syncing say of it.
	let devices = ask(&json!({"op": "devices"}));
	let listed = devices["devices"].as_array().expect("devices");
	assert_eq!(listed.len(), 2, "{devices}");
	let (here, nas) = (&listed[0], &listed[1]);
	assert_eq!(
		(
			&here["name"],
			&here["this"],
			&here["role"],
			&here["keeps"],
			&here["keeps_now"]
		),
		(
			&json!("laptop"),
			&json!(true),
			&json!("everyday"),
			&json!(0),
			&json!(0)
		),
		"{devices}"
	);
	assert_eq!(here["apps"], json!(["Example"]), "{devices}");
	assert_eq!(
		(&nas["name"], &nas["this"], &nas["role"], &nas["away"]),
		(
			&json!("nas"),
			&json!(false),
			&json!("archive"),
			&json!(false)
		),
		"{devices}"
	);
	assert_eq!(
		(&nas["keeps"], &nas["keeps_now"]),
		(&Json::Null, &Json::Null)
	);
	assert_eq!(nas["apps"], json!(["nib"]), "{devices}");
	assert_eq!(nas["replicas"].as_array().map(Vec::len), Some(1));
	assert_eq!(
		(&nas["present"], &nas["unreadable"]),
		(&json!(false), &json!(false)),
		"{devices}"
	);
	assert!(
		nas["synced"].is_null() || nas["synced"].is_u64(),
		"{devices}"
	);
	let nas_id = nas["id"].as_str().expect("an ID").to_owned();
	// Kept away from home from now on; what is not given stays.
	assert_eq!(
		ask(&json!({"op": "mark_device", "id": nas_id, "away": true})),
		json!({})
	);
	let nas = &ask(&json!({"op": "devices"}))["devices"][1];
	assert_eq!(
		(&nas["role"], &nas["away"]),
		(&json!("archive"), &json!(true)),
		"{nas}"
	);
	// Files pinned to the NAS, which the laptop's list of pins says.
	let files = root.join("to add");
	std::fs::create_dir_all(&files).expect("makes");
	std::fs::write(files.join("lease.txt"), "Ten years.").expect("writes");
	std::fs::write(files.join("will.txt"), "To Sam.").expect("writes");
	let [lease, will] = ["lease.txt", "will.txt"].map(|name| add(&files, name));
	assert_eq!(
		ask(&json!({"op": "pin_file", "ids": [lease, will], "device": nas_id})),
		json!({})
	);
	let pinned_to_nas = vec![("laptop".to_owned(), false), ("nas".to_owned(), true)];
	assert_eq!(pins(&lease), pinned_to_nas);
	assert_eq!(pins(&will), pinned_to_nas);
	assert_eq!(
		ask(&json!({"op": "pin_file", "id": will, "device": nas_id, "pinned": false})),
		json!({})
	);
	assert_eq!(
		pins(&will),
		vec![("laptop".to_owned(), false), ("nas".to_owned(), false)]
	);
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}
