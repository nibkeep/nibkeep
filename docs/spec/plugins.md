# Plugins

- **Version:** 2

This specification describes a plugin's package, which its author signs, and a person's approval of it, which pins one package. The reasons for the choices are in the [technical design](../Technical-design.md#171-plugins). The plugin itself is a WebAssembly component, whose world the app it is for defines.

## 1. Packages

A package is one file, whose name ends in `.nibplugin` by convention. It is the canonical CBOR encoding ([Encoding](encoding.md#1-canonical-cbor)) of the array `[2, contents, author, signature]`:

- `2` is the version of the format. Version 1, whose authors' keys were Ed25519's alone, is no longer read.
- `contents` is a map of three keys:
  - `manifest`, what the plugin is and asks for (section 2);
  - `component`, the bytes of the WebAssembly component, which begin with the magic bytes `00 61 73 6d` and the component model's version and layer, `0d 00 01 00`;
  - `files`, a map from a path to the bytes of a file of the plugin's, such as an icon. A path is names joined by `/`, at most 1,024 bytes; no name is empty, `.` or `..`, or holds `\`, `:` or a control character.
- `author` is the author's verifying key, `[2, ed25519, ml-dsa]` ([Cryptography](crypto.md#4-signatures)).
- `signature` is the author's signature of both halves, `[2, ed25519, ml-dsa]`, with the context `nibkeep plugin package`, of the 32-byte BLAKE3 digest of the canonical encoding of `contents`.

A package is at most 64 MiB. Its identity is the BLAKE3 hash of the whole file ([Encoding](encoding.md#3-hashes)), which an approval pins.

A reader refuses a package of another version, one whose signature its author's key does not verify, and one that holds a key this version does not know, at any level: its host could neither show what that key asks for nor enforce it.

## 2. The manifest

The manifest is a map of text keys, every one present:

| Key | Value |
| --- | --- |
| `id` | The plugin's ID among its author's plugins: 1 to 64 lowercase letters, digits, `-` and `.`, beginning with a letter or a digit |
| `name` | The plugin's name, as a person sees it: 1 to 100 characters, not all spaces, no control characters |
| `version` | Its version, as its author names it: 1 to 64 such characters |
| `app` | The ID of the app it is for, such as `org.example.notes`: 1 to 255 letters, digits, `-`, `.` and `_`, beginning with a letter or a digit |
| `extension-points` | The app's names of the extension points it uses |
| `capabilities` | What it asks for: a map, every key present |

The capabilities:

| Key | Value |
| --- | --- |
| `read` | The types whose entities it reads, such as `std.book` |
| `write` | The types whose entities it writes, and may delete |
| `network` | The network hosts it reaches, by name |
| `background` | Whether it runs while its app is not open: true or false |
| `window` | The app's names of the parts of its window it adds to |
| `secrets` | Whether it reads and writes the secret fields it is given: true or false |
| `app` | Capabilities that only its app grants, by the app's names |

Every list is of names of up to 255 lowercase letters, digits and `-`, `.`, `_` (types) or `:` (the app's names), beginning with a letter or a digit; hosts take lowercase letters, digits, `-` and `.`. A list is sorted by its bytes, with no name twice, so that one manifest has one encoding.

An update asks for more than a package before it when any list holds a name that the earlier one's does not, or a flag is true that was false.

## 3. Approvals

A person's approval of a plugin is an entity of their personal space, of the standard type `std.plugin-approval` ([Data model](model.md#10-relationships)):

| Field | Value |
| --- | --- |
| `org.nibkeep.name` | The plugin's name |
| `std.app` | The ID of the app it is for |
| `std.plugin-id` | Its ID |
| `std.author-key` | Its author's verifying key, in its text form of 2,646 characters ([Cryptography](crypto.md#4-signatures)) |
| `std.version` | Its version |
| `std.package` | The package, as a blob of the space |
| `std.granted-space` | Each space whose entities it may read and write as it asks, by its ID in text form |

A plugin is its app, its author's key and its ID: an approval of a package of the same three is updated to pin the new one, and a package by another author is another plugin. Revoking an approval removes its package and deletes it. An approval once deleted, as its history shows, is revoked for good, even when a device brings it back: approving the plugin again makes a new one.

The app that runs plugins enforces approvals; no replica's rule checks them. An app runs the plugin of an approval when the package it pins is its plugin's, and:

- this replica's own key signed every value the approval holds; or
- the person let the app receive plugins on this device, a setting the app keeps outside the library, and no AI agent wrote a value it holds.

An approval with a field of one value that holds none or several is not one.
