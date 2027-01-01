# Export

- **Version:** 3

An export holds the data of a space in ordinary files that stay useful without NibKeep ([P3](../Design.md#p3-your-data-outlives-nibkeep)): JSON that any program reads, the files a person added, unchanged, and SHA-256 sums that standard tools check. It is a way out, a second picture of the data to check the library against, and a way to carry data across a change of format by importing it again. Data is changed in NibKeep, not in an export: an edited export does not import as an edit.

An export is not encrypted. Anyone who can read the folder can read everything in it.

## 1. Layout

An export is a folder:

| Path | Holds |
| --- | --- |
| `README.txt` | What the folder is, in plain words, and how to check it |
| `manifest.json` | The format, its version, the space, and what the export holds (section 2) |
| `entities.jsonl` | The entities, one per line (section 3) |
| `changes.jsonl` | In a full export, the changes that recorded its values, one per line (section 4) |
| `files/blake3/<digest>` | Each file that a value or qualifier of the export refers to and the replica holds, as it was added, named by the hexadecimal digest of its BLAKE3 hash |
| `SHA256SUMS` | The SHA-256 sum of every other file of the export (section 6) |

Text files are UTF-8, and every line ends with a line feed, the last included. Paths use `/`. The keys of every JSON object are sorted by their text, so the same data always exports to the same bytes.

## 2. The manifest

`manifest.json` holds one JSON object:

| Key | Value |
| --- | --- |
| `"format"` | `"nibkeep-export"` |
| `"version"` | `3` |
| `"space"` | An object: the space's `"id"`, and its `"name"`, or `null` |
| `"as_of"` | When the space's last change was recorded, changes to secret values aside, as a moment (section 5); `null` for a space without changes |
| `"history"` | `true` for a full export, `false` for one of current values (section 3) |
| `"entities"` | How many lines `entities.jsonl` holds |
| `"files"` | How many files `files/` holds |
| `"missing_files"` | The hashes, in text form, of the files that values refer to but the replica did not hold or could not read, sorted by their text |
| `"secrets"` | `"left out"`: this version does not export secret values |

The export describes the space as recorded at `"as_of"`. So exporting a space that has not changed since gives the same files, byte for byte.

An export of version 1 has none of the keys `"replaces"`, `"removed_apart"` and `"edits"` (section 3), and writes edits made apart each as the statement it is. Version 3 adds the kind `"bytes"`, and says where each file is (section 3). An engine reads exports of its own version and every earlier one, and refuses one of a later version.

## 3. Entities

`entities.jsonl` holds one JSON object per line for each entity, sorted by entity ID as text:

| Key | Value |
| --- | --- |
| `"id"` | The entity's ID |
| `"types"` | The types it has, sorted by name: those of the entity, or of the entity it was merged into |
| `"name"` | The name to show for it, or `null`: the first of its forms, not chosen by a reader's languages. Like `"types"`, a convenience for readers, as the statements of `"fields"` give it too |
| `"fields"` | Its fields, sorted by name, each an object of its `"name"` and its `"values"` |

The values of a field are the entity's own statements. Entities merged into it have lines of their own. Each value is an object:

| Key | Value |
| --- | --- |
| `"statement"` | The statement's ID |
| `"kind"`, `"value"` | The value (section 5) |
| `"qualifiers"` | An object from qualifier names to values, each an object of its `"kind"` and `"value"`; left out if there are none |
| `"change"` | The change that recorded it, or the purge that stated it again: the number of the change's line in `changes.jsonl`, from 0 |
| `"recorded"` | For a value that a purge stated again, when it was first recorded, as a moment. Left out otherwise, as the value was recorded when its change was |
| `"replaced"` | When it was replaced, corrected or removed, as a moment; left out while it is current |
| `"replaces"` | The IDs of the statements of the line that it replaced ([Data model](model.md#5-operations)), sorted: those its assertion superseded, and through a statement that the replica does not hold, such as a purged one, what that one replaced, as a history passes through it. Left out if there are none |
| `"removed_apart"` | `true` if a retraction took the statement away while an edit of its value, still current, was made apart from it, as on another device offline: the value is in conflict with its removal ([Data model](model.md#6-current-values)). Left out otherwise |
| `"edits"` | Of a merge of edits made apart, in an export of current values, the IDs of the edits, sorted (below). Left out otherwise |

A file or folder also has the key `"path"`, its path from the top of the space ([Files and folders](files.md#2-where-a-file-is)), left out while it has none. One that is deleted, itself or with its folder, has the key `"deleted"`, `true`. A convenience for readers, as its names and homes give it too. A file's `std.pack` values are left out, as `files/` holds the contents themselves.

Statements are sorted by when they were recorded, then by ID. Who recorded a value, and when, is given once per change, not per value.

**A full export** holds every entity of the space, including deleted ones and those that define types, with every statement, current and replaced. It has no key `"edits"`.

**An export of current values** is for giving a collection to someone. It holds only the current values, including dated values that held in the past. It has none of the keys `"change"`, `"recorded"`, `"replaced"`, `"replaces"` and `"removed_apart"`, and no `changes.jsonl`. It leaves out deleted entities, and NibKeep's own records of users, devices, replicas and spaces.

**Edits made apart.** Current statements of a field that share history are edits of one value, made apart, as on two devices offline ([Data model](model.md#6-current-values)). A full export writes each edit as the statement it is, with what it replaced, so that an import builds the history again, and the edits merge or clash as they did. An export of current values holds no history. It writes their merge as one value, as every reader shows it, with the edits' IDs in `"edits"`, so it holds no text that the merge took out. The merge sorts as the first of its edits. Its ID is its own, the same in every export: the first 16 bytes of the BLAKE3 key derived with the context `nibkeep 2026-11 exported merges` from the canonical encoding of `[entity, field, edits, value, qualifiers]`, as a version 4 UUID, where `edits` is the array of the edits' IDs, sorted by their bytes, and `value` and `qualifiers` are the merge's. Edits that clash are written as values of their own, and so are edits that another value of the line names as what it is another form of, by `org.nibkeep.alternative` ([Data model](model.md#4-qualifiers)), so that the form stays one of a value the export holds.

Both leave out the values of secret fields, purged values, which no longer exist, and thumbnails (`std.thumbnail`), which are made again from the originals ([technical design](../Technical-design.md#98-thumbnails)).

## 4. Changes

`changes.jsonl` holds one JSON object per line for each change that a value of `entities.jsonl` names. They are numbered from 0, in the order that `entities.jsonl` first names them:

| Key | Value |
| --- | --- |
| `"recorded"` | When the change was recorded, as a moment |
| `"replica"` | The ID of the replica that signed it |
| `"user"` | The ID of the user who holds that replica, as the space's rules decide |
| `"person"` | The ID of the person linked to that user in the space, as its rules decide; left out if there is none |
| `"ai_agent"` | `true` if the replica is an AI agent's; left out otherwise |

A change whose signer the space does not know holds only `"recorded"`. The keys say who made a change as the space's rules decide it ([Identity](identity.md#1-users-people-devices-and-replicas)). A reader could not always tell this from the statements alone: in a space with members, a member can claim anyone's key on a replica record of their own.

Names are not repeated: the lines of the person, the user and the replica in `entities.jsonl` give them, in every form, with a changed name as a replaced value. So a change by an AI agent names the agent's replica, whose line gives the agent's name, and the user it works for.

## 5. Values and moments

A value is written as two keys:

| Kind | `"kind"` | `"value"` |
| --- | --- | --- |
| Text | `"text"` | A string |
| Integer | `"integer"` | A number, or for integers beyond ±(2⁵³ − 1), a string of its decimal digits ([Encoding](encoding.md#4-json)) |
| Boolean | `"boolean"` | `true` or `false` |
| Date | `"date"` | The EDTF text ([Time](time.md)) |
| Reference | `"reference"` | The ID of the entity |
| Blob | `"blob"` | The hash in its text form, such as `"blake3:…"`; the file is in `files/`, and its length is the file's |
| Bytes | `"bytes"` | The bytes in base64url without padding |
| Decimal | `"decimal"` | Its text form, such as `"12.99"` or `"15e2"` ([Encoding](encoding.md#4-json)) |
| Quantity | `"quantity"` | An object of its `"number"`, a decimal's text form, and its `"unit"` in UCUM |
| Name | `"name"` | An object from part names to strings, `"full"` among them |

A value that this version cannot read, of an unknown kind or with a payload it cannot parse, has the kind's number as `"kind"`. Its payload goes in `"cbor"` instead of `"value"`, as canonical CBOR in base64url without padding.

A moment is the UTC time of a timestamp, as `YYYY-MM-DDTHH:MM:SS.sssZ` with milliseconds. The timestamps' counters are left out, and statements stay in the timestamps' order.

## 6. Sums

`SHA256SUMS` lists every other file of the export, one per line, sorted by path: the SHA-256 sum in lowercase hexadecimal, two spaces, and the path. This is the format of `sha256sum` and `shasum -a 256`, so

```sh
sha256sum -c SHA256SUMS
```

checks every file of the export. `nib verify --export` checks the sums too, and compares:

- the export with what an export of its library's space as of `"as_of"` holds, in the export's version, so changes made since do not count;
- the manifest's counts with what the export holds.

Values purged since, and types changed since in what is secret or what names an entity, make an export differ.

## 7. Importing

Importing an export into a space adds what the export holds and the space lacks. So importing it twice changes nothing, and importing it into the library it came from adds nothing:

- An export whose sums do not match its files is refused, and nothing of it is imported.
- The files of `files/` come first, each checked against the hash it is named by.
- Each statement keeps its ID, its entity's ID, its value and its qualifiers. Of a value, an import reads only these, whether `"replaced"` holds a moment, and the keys `"replaces"`, `"removed_apart"` and `"edits"`. It ignores the other keys, and `changes.jsonl`. It refuses an export with a statement's ID that no program gives ([Data model](model.md#6-current-values)). A statement that the space holds already is not asserted again. One that it lacks is asserted superseding the statements of its line that its `"replaces"` names, so that its history is as it was, and edits made apart are one value again. One that the export shows as replaced, and that no statement the import asserts replaces, is retracted, after it is asserted if it was missing. One that the space holds as replaced stays replaced.
- A statement marked `"removed_apart"` is retracted in a change of its own, after the change that asserts the statements of its entity, if the space holds no retraction of it, even where a statement that replaces it is there already. The edits do not build on that change, so the value is in conflict with its removal, as it was.
- A merge with `"edits"` is not imported where the space holds any of the edits, as the space merges them itself.
- An export of version 1 has none of these three keys. Its statements come in with no history, so edits made apart compete as values of their own.
- A definition of a type that the space already defines with entities of its own ([Data model](model.md#8-types)), as in a library whose definitions took random IDs, is not imported with its IDs. The space adds to its own definition what the export's holds and its own lacks, as defining the type again does. It leaves out a type it cannot take as it is, such as one with a field that the space defines with another kind. The definitions of the type's fields go with it.
- NibKeep's own records of users, devices, replicas and spaces are left out, with every statement of their entities. So are the fields that govern a space, its replicas' signing keys and their owners. So an import never lets another library's replica write to the space.
- What says that something is on the importing device, which the import would sign as that device, is left out too: every statement of an origin, checkout or place that names its device. So are the approvals of plugins, from any device. So an export that someone changed makes the importing device neither read, write nor delete a file of its own, nor run a plugin.
- In an export of one user, the person linked to the export's user becomes the importing user's own in the personal space, as a library made anew from its export needs. The user is linked to that person instead, and the person the user was linked to is deleted. That person must hold only a name, never changed, as a new library makes it, and nothing but the user's link may refer to it. A person whom the user described, or whom the data refers to, stays the user's, beside the export's.
- What a folder's deletion takes depends on what it was made after ([Files and folders](files.md#3-deletions)), and an import writes everything after what the space holds. So it leaves out the statements that delete files and folders, and deletes, after all else, what has the key `"deleted"` in the export and is not deleted in the space, in changes of their own. It leaves out what the space holds the export's statement of deletion of, as it was restored there, and what has a statement of its shape in the space that the export lacks, as it was edited there. It deletes a folder, if everything that the space then holds in it is to be deleted too, and otherwise each thing in it that is.
- Commits ([Files and folders](files.md#8-commits)) are left out, as they name changes of the library that the export came from, and the import says how many it left.
- The statements are recorded as imported, at the time of the import and by the importing replica. The export keeps when and by whom they were first recorded.

An export of current values imports its values as they are. A full export also imports the replaced values, as replaced.
