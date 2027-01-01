# Files and folders

- **Version:** 1

This specification describes the files and folders of a space: where each one is, what deleting one takes, the versions of a file, how old versions are stored, commits, and the places where a device keeps a folder ([technical design](../Technical-design.md#15-files-and-folders)). Every file has the same shape, whether a program keeps its folder in step by itself or a person commits to it. The statements are those of the [data model](model.md), and structures are in canonical CBOR ([Encoding](encoding.md)).

A *replica* is said to *hold* a change once it accepted it ([Log](log.md#2-accepting-changes)). Only changes that count ([Log](log.md#8-which-changes-count)) take part in what follows, and what a purge states again counts as the change it came from.

## 1. Files, folders and what else is in them

| Type | What it is |
| --- | --- |
| `std.folder` | A folder |
| `std.file` | A file |
| `std.secret-file` | A file whose content only the space's secrets open ([below](#secret-files)) |
| `std.symbolic-link` | A symbolic link, never followed |
| `std.git-repository` | A Git repository that a folder holds, as a reference ([below](#git-repositories)) |

They have these fields. How many values each has is its multiplicity ([Data model](model.md#8-types)). The *shape* of an entity is what the fields marked so say.

| Field | Kind | Values | Shape | Meaning |
| --- | --- | --- | --- | --- |
| `org.nibkeep.name` | Name | One | Yes | Its name, such as `Letter.odt`. Its full form counts |
| `std.parent-folder` | Reference | Last writer wins | Yes | The one folder it is in, its *home*, or the top of the space (reverse name `std.folder-files`) |
| `std.also-in` | Reference | Many | No | Folders that show it besides its home, as albums show a photo (reverse name `std.also-shows`) |
| `std.content` | Blob | One | Yes | Of a file: its content, with its length ([section 4](#4-versions)) |
| `std.link-target` | Text | One | Yes | Of a symbolic link: its target |
| `std.executable` | Boolean | One | Yes | Of a file: whether it is executable. Left out of a new file that is not |
| `std.pack` | Blob | Many | No | Of a file: packs of its versions ([section 6](#6-packs)) |

**The top** of a space is named, wherever a folder may be, by a reference to the entity whose ID is the space's. That is only a name, and is not the space's own entity ([Identity](identity.md#2-a-new-library)). Nothing that a statement says of it counts, so nothing deletes, moves or merges the top, and nothing is merged into it.

A folder, for these rules, is the top, or an entity that any statement, current or past, gave the type `std.folder`.

A file is known by its ID, never by its content. Two files with one content are two files, whose content is stored once.

`std.in-folder` puts other records, such as logins, in folders, and may name several. On the types above it is an earlier shape of `std.parent-folder` and `std.also-in`, which the migration `std.one-home` replaces ([Data model](model.md#12-migrations)). The home that an entity has already stays its home. If it has none, the statement recorded first, then the one with the smallest ID, names its home. Each other folder also shows it.

### Secret files

A secret file's content is in `std.secret-content`, a secret field ([Data model](model.md#9-secret-fields)). Its name, home and executable bit are ordinary. So is its size, `std.size`, which each version states again and which is part of its shape, so that a replica without the secrets knows of the version.

- An entity that any statement, current or past, gave the type `std.secret-file` is a secret file for good, whatever its types are now.
- A new file is secret, unless the person names it as ordinary, if:
  - a built-in name, in Git's syntax for `.gitignore`, matches its path: `.env` and `.env.*`, but not `.env.example`, `.env.sample` or `.env.template`; `.envrc`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa`, `id_dsa`, `id_ecdsa`, `id_ed25519`, `id_ecdsa_sk`, `id_ed25519_sk` and `.netrc`. The names count in any case, as `SERVER.KEY` does, but those that are not secret only as they are spelled here;
  - or a line of a `.nibsecret` file in the place matches it, whatever the case of that file's name, read as Git reads a `.gitignore` file: of the lines that match a path, the last one of the nearest file decides, and all in a secret folder is secret, whatever a line says of it by itself. A line and a path are each read in two ways, as they are spelled and with every letter in one case, in every language, and the line matches if any reading of it matches any of the path; one that begins with `!` matches only as both are spelled. One that cannot be read, is no text or has more than 64 KiB makes every new file beside and below it secret;
  - or a secret file has or had its path.

### Git repositories

A folder that holds a Git repository is recorded as a reference to it: its name and home, its remotes, its branch (`std.git-branch`), the remote its branch follows (`std.git-upstream`), the branch's name there (`std.git-upstream-branch`) only if it is another, and its commit (`std.git-commit`) only if the person pinned it. Each remote is one value of `std.git-remote`: the remote's name, a space and its address, with no credential. `std.git-upstream-branch` is the branch's own name, a space and its name on the remote, and counts only while the first is the branch recorded. Nothing inside the repository is recorded.

## 2. Where a file is

**The home.** Where every file and folder is follows from the statements of `std.parent-folder` that a set of changes holds, current or replaced:

1. Everything starts at the top of the space.
2. The statements are taken in the order they were recorded, and each moves its entity to the folder it names. Of those recorded at one time, as by an import, the one with the smallest ID goes first, but none before a statement that it replaced.
3. One that would put a folder into itself or into a folder that is inside it by then is skipped, and so is one after which it, or a folder that is inside it by then, would be in a folder that is in more than 256 folders.
4. One that names an entity that is no folder moves its entity to the top.

What is attached to a record, by a current value of `std.attached-to`, is in no folder, not even at the top, unless some statement, current or past, named a home for it. So a place of a whole space writes no plain copy of a scan that belongs to a login, unless the person put it in a folder.

So the move recorded last counts, two folders moved into each other apart make no loop, and every replica skips the same move. A retraction moves nothing: a program that moves something to the top names the top. References lead to the entity that another was merged into ([Data model](model.md#7-entities)).

**The name** is the current value of `org.nibkeep.name` recorded last, and of those recorded at once, the one with the greatest ID. Names of these types are never competing values nor conflicts ([Data model](model.md#6-current-values)): of two names given apart, the later one counts, and history keeps both.

**The path** of a file in a folder is the names of the folders from there down, and its own, joined by `/`. It is stored nowhere. So one change renames, moves or deletes a folder, however much is in it. What is in more than 256 folders has no path, nor has what has no name, or one that is empty, `.` or `..`, or that holds `/` or a zero byte. A path is at most 4,096 bytes long in UTF-8, in composed form (NFC): what would have a longer one has none. Programs list these apart, a folder without the things in it.

**Folders of one name.** Folders that have the same name and the same home, made apart, are shown as one, with what all of them hold, and so are the folders in them. Names are compared in composed form (NFC). Nothing is written until a person changes something:

- renaming, moving or deleting the folder shown writes a change for each of the folders behind it;
- what is put in it goes to the one whose type was recorded first, then the one with the smallest ID.

**Files at one path.** Of several files, links and repositories at one path, the path is that of the one whose type was recorded first, then the one with the smallest ID. A folder at the path goes before them all.

- Another with the same content, of the same kind, secret or not, is one file with it. The next change that a program writes for the path deletes the other.
- Any other stays a file of its own, and a place shows it as [section 9](#9-places) says.

**Albums.** A folder also shows what names it in `std.also-in`, while that is not deleted. Moving or deleting the folder moves and deletes nothing of that. Places do not write it: on disk, a file is in its home.

## 3. Deletions

Something is deleted by the statement `org.nibkeep.deleted` on it, and restored by retracting the statement ([Data model](model.md#7-entities)). A folder's deletion takes what is in it too, but only what whoever deleted it could know of.

**What a deletion takes.** A current deletion of an entity takes a file or folder, the entity itself or one inside it at any depth, if the deletion's change builds on every change that made a statement of the shape of

- that file or folder,
- and each folder on the way from it up to the deleted entity, that one included.

The statements that count are the current ones and those that a retraction took away. One that another replaced does not, as whoever replaced it had seen it. Here a change builds on itself too. Of several changes that made one statement, one is enough. In place of a statement that a migration wrote, or that settled versions apart ([section 4](#4-versions)), count the statements that its note names ([Data model](model.md#12-migrations)), of which one that the replica does not hold, as one purged, counts as seen. What some deletion takes is deleted, and everything else stays, with the folders on its way, as if they were not deleted.

So an edit, a move or a new file made apart from a deletion keeps its file, and a later change to something deleted brings it back. A deletion is therefore never in conflict with an edit.

What a deletion takes is hidden wherever the space's entities are listed, searched or counted, as if it were deleted itself, and what stays is not. A list of what can be restored may show the deleted folder alone, for all that went with it. What went with a folder that stays is listed by itself, or nobody would find it.

**Restoring one of them.** Something that went with a folder has no deletion of its own to retract. To bring it back alone, a program states again the folder it is in, `std.parent-folder`: this is newer than the deletion, so it stays, with what is in it and the folders on its way.

**A program deletes only what it showed.** A deletion builds on all that the replica holds, also on what the person has not seen, such as an edit that a place has not taken in yet ([section 9](#9-places)) or a part of a commit that is not whole. So before it deletes something, the program looks for changes to its shape that it did not show:

- a file or link with such a change is not deleted, but shown or written as it is now;
- a folder is deleted in one change only if everything that the replica holds in it was shown. Otherwise the program deletes what was shown one by one, each in a change of its own, and leaves the folder.

**Moved to another space.** What moved to a space that the replica holds too ([Identity](identity.md#8-spaces-of-ones-own)) is shown there, and is no longer in its folder here, as if it were deleted.

## 4. Versions

A *version* of a file is one statement of its `std.content`. Recording a version is one change that holds that statement alone, which supersedes the versions it was made from. The change that makes the file also states its type, name, home and media type.

**The value** is a blob with its length, `[5, [hash, length]]` ([Data model](model.md#2-values)): the BLAKE3 hash of the whole content, and how many bytes it has. The hash alone says what the content is. How its bytes are stored is no part of the statement, and may change at any time ([section 5](#5-where-a-content-comes-from)). A version from before gives the hash alone, and the file's `std.size` its length, which the next version takes away. An origin states the content that was found the same way. So does a checkout, which keeps the size of the copy apart in `std.size` too: once a purge took the content away, a copy that comes back with its drive is told by its size and time.

**When it was modified.** If the file was last modified more than a minute before the version is recorded, as its file system says, the statement says when in the qualifier `std.modified`, a date and time. Otherwise the version's own time counts. It is a note like that of a migration: values compare without it.

**Versions made apart** are branches of the file. Its content or link target, and its executable bit, each merge apart, as the edits of a value do ([Data model](model.md#6-current-values)): in the order of their statements' IDs, each from where it splits from those before it, bases merged first, taking the base's side where they clash.

- Contents that are text in all three, their first 8,000 bytes holding no zero byte, merge as [Merging text](merge.md) says.
- Other contents, and targets, merge whole, and clash where both sides changed them apart. So do more than 16 branches.
- An executable bit that no statement set is false, so bits never clash.

The merge is what every replica shows. It is not written until someone changes the file, and that version supersedes every branch. The current versions of these types are not competing values: this rule takes the place of the data model's.

**Settling apart.** Where the branches clash and nobody is asked, as in a live place ([section 9](#9-places)), a program keeps each as a file:

- The version with the smallest ID stays the file's. It is stated again, in place of all the branches.
- Every other becomes a file of its own beside it, with the same home, its content, and the file's name with a space and `(edited on DEVICE)` before its extension.

Versions of one content or target are one version here, the one with the smallest ID.

**The name.** `DEVICE` is the name, in this space, of the device that made the version. Of a version that settling stated again, it is the device that made it first, which the note leads to. In it, control characters and `/ \ : * ? " < > |` become `-`, and it is cut to 64 bytes; a device without a name is `another device`. The extension is what follows the last dot, with the dot, if something other than dots comes before it, and if it has at most 16 bytes and no space. What comes before the extension is cut so that the whole name has at most 255 bytes.

Devices that settle at once write the same, as the IDs are derived. A program writes both as a migration of the name `std.settled-apart` does, with its rules for derived IDs, IDs taken already, and notes ([Data model](model.md#12-migrations)):

- The statement that the file keeps comes from all the branches: they are what it replaces, and it is the first statement written from them. The second, of a secret file, is its `std.size`, that of the version it keeps. Any other file's `std.size` is taken away, as by every new version.
- Both this statement and that of a version in another file keep the version's `std.modified`.
- The entity of another file is made for the file, with the ID of the version it holds, in text form, as its label. Its statements come from that version alone, in this order, leaving out what the file has none of: type, name, home, media type, size, content, executable bit. They supersede nothing.

The changes of the other files come before the file's own, so that a sync cut short between them leaves the clash, and not one version alone. A replica that settles such a clash writes no statement of another file again that the space holds already under its derived ID, with the same entity, field and value.

An AI agent's replica settles nothing apart, as it may write no note.

## 5. Where a content comes from

A replica reads a content from any of these that it holds:

1. **a blob of its own,** sealed whole ([Log](log.md#6-blob-keys));
2. **a recipe,** kept beside the change that made the version;
3. **a pack** of the file's versions ([section 6](#6-packs)).

Whichever it reads, it checks the whole content against the hash that the version states. Only a reader that reads a part of a blob relies on the blob's own tags ([Cryptography](crypto.md#6-sealed-blobs)). A source that does not give the content counts as holding nothing.

Any device of the space can make a key that says that some sealed blob holds a content, and any that may edit the space can state a content beside a recipe, or in a pack, that gives something else. So where a replica has several sources of a content by their word, it reads each whole and takes the first that gives the content: blobs of its own first, then a pack, then a recipe. A pack that it read back needs no such reading, nor does the only source. It may bound that work. Then it takes one that it did not check, and a reader of the whole content finds out.

**Recipes.** A recipe says how a content is put together. It is the CBOR array `[contents, pieces]`:

| Item | Content |
| --- | --- |
| `contents` | The hashes of the contents that pieces are taken from, in the order in which the pieces first name them, without duplicates |
| `pieces` | An array of the pieces, in order. A piece is a byte string, which is new text itself, or `[content, start, length]`: a number of bytes from a place in a content of `contents`, given by its position there from 0. No piece is empty |

For example, a line added in the middle of a file is `[[H], [[0, 0, 5000], h'…', [0, 5000, 7000]]]`, where `H` is the hash of the content that the blob holds.

- **It names only contents that have a blob of their own** in the space: those of versions of the same file, or new text sealed for one of them (below). One that names a content which only something else in the space holds, as another file, gives nothing. What a change that is set aside states of the file counts here too: a device may have made its version on one of a phone's before it learned that another device had revoked the phone. It never names a version that is itself only a recipe. A reader takes the contents that it names from a blob or a pack, never through another recipe. So nothing is read through a chain.
- **The program that records the version holds those contents,** in blobs or packs, and reads the content back from the recipe before it saves it. It may lack one only if it left that out because a place on the device held the file, once other disks had proven their copies ([Storage policies](policies.md#6-what-a-replica-keeps)). Otherwise it seals the version whole.
- **Bounds.** The pieces' lengths add up to the length that the version states. A recipe is at most 1 MiB, holds at most 65,536 pieces, and takes no piece from past the end of a content. One that breaks these rules holds nothing.
- **Much new text.** A program whose recipe would hold more than 4 KiB of new text seals that text as a blob, one for the whole recipe, and names that among the contents.
- **Secret files have none.** Each version of one is a blob of its own.

A recipe is sealed under a key that comes from its change's key, and travels with the change ([Log](log.md#5-payloads-and-secret-fields)). The change's header names it, as it is sealed, by a digest. So its author vouches for it, a replica tells another recipe from it even while it holds none of the contents or no key of the space, and both sides of a sync know whether one is lacking. It can be dropped once a pack holds the content. The digest then tells nothing about the content.

**New text in a blob of its own** is sealed as any content, and its wrapped key names the version it was made for ([Log](log.md#6-blob-keys)). The key is saved in the transaction that saves the version's change, so none is left without one.

**Saving a version.** A program that records a version chooses its source. A new file is a blob. A later version is a recipe, or a blob where the pieces since the last blob would take more than the blob ([technical design](../Technical-design.md#152-versions)). A replica that can read a current version only through a pack, as one made offline on a blob that was packed meanwhile, seals it whole, so that a device without the pack can open it.

## 6. Packs

A *pack* holds versions of one file together, each piece of text once. Making one changes no version, as a version states only a hash.

**The statement.** The file refers to a pack with a value of `std.pack`, a blob with its length, and the qualifier `std.holds`, a byte string ([Data model](model.md#2-values)): for each version that the pack holds, the first 8 bytes of the digest of the ID of a change that asserted it, sorted, without duplicates. The pack *covers* those versions: the file's versions that a change asserted which the pack's change builds on and whose ID starts so, but none that was current there. If two of the changes that the pack's change builds on start alike, it covers neither's. Of a change that asserted several versions, as a move to another space writes ([Identity](identity.md#8-spaces-of-ones-own)), it covers each whose content it holds.

**The content** of a pack is these, one after another:

1. the canonical CBOR array `[1, contents]`, where `contents` is an array of `[content hash, length, size]`: each content that the pack holds, once, its length, and the size of its list of pieces in bytes;
2. the lists of pieces, in the order of `contents`;
3. the text that the pieces are taken from.

The contents are those of the versions that the pack covers, and the new texts that were sealed for these versions, which the recipe of a version made apart may name.

A list of pieces is a sequence of pairs of numbers, the start of a piece in the text and its length, each an unsigned LEB128 in its shortest form. No piece is empty. The content is its pieces, joined. A content has at most 1,048,576 pieces. A pack holds at most 262,144 contents, and their lists take at most 64 MiB together.

A pack of another number than `1`, or whose array or lists do not read so, holds nothing. A pack does not hold a content whose list does not read so, gives another length, or takes a piece from past the end of the text.

A pack is sealed as any blob, compressed in blocks of 1 MiB ([Cryptography](crypto.md#6-sealed-blobs)). Its wrapped key is saved in the transaction that saves the change that states it.

**Reading a pack back.** A replica that holds a pack finds out once which of the versions that it covers *come back* from it: those for which it gives a content with the length and the hash that the version states. Where the replica recorded the version itself, holds its recipe and the blobs that this names, and found once that these hold the contents that their keys claim, it may compare the two piece by piece instead of hashing the version. It hashes a version that another device recorded, as that device's recipe may give something else. It hashes at most 64 GiB for one pack, and may bound the work of comparing as well. A version that did not come back, or was not looked at, keeps its other sources on that replica, whatever the pack's statement says.

**What a pack makes spare.** On a replica that holds a pack and read it back, these are *spare*:

- the recipe of a version that came back;
- a blob that was there for such versions alone: it holds the content of one, or new text made for one;
- a pack, if some versions came back from it, and each of them also came back from a pack that goes before it, for every file that states it. Packs of a file go in the order of how many versions they cover, most first, then of their content hashes, smallest first.

But no blob is spare while anything else needs its content: a recipe of a version that did not come back names it, or a statement, current or past, of any field and entity states it, other than those versions and, for a pack, a value of `std.pack`. What an origin or a checkout says that a plain copy held, or a thumbnail that it was made of, only names a content, and needs none. Nor is one whose keys disagree on what it holds. Before it deletes a spare blob, a replica opens it and checks that it holds the content that all this was decided for, as the hash in a blob's key is only a claim ([Log](log.md#6-blob-keys)).

A replica deletes what is spare as [Storage policies](policies.md#7-removing-copies) says. It drops nothing for a pack that it does not hold, or did not read back. Of the sealed blobs whose keys say that they hold a pack, it reads back one that does, as reading it whole shows first, also where it gives every version: once anything found its key wrong, they would come back no more. It reads none of another length than the pack's statement gives, and drops the keys that it finds wrong ([Log](log.md#6-blob-keys)).

**Who makes one, and of what.** Any replica that may edit the file. It leaves out the current versions and the blobs that they are read from, versions that another pack covers, and purged ones. When it does so is the engine's choice ([technical design](../Technical-design.md#153-packing)). A pack is never written again: later versions get a pack of their own. It counts by any statement of it, current or replaced, so only a purge takes it away.

## 7. Purging versions

Purging a file, or all of its content, purges the changes that made its versions, and its blobs and packs ([Log](log.md#7-purging-values)). Two files with one content are two files, so a content that another file states stays readable there, and its blob stays. The program names those files first, for the person to purge the content there too.

A person may also purge some versions of a file and keep the others, as after a password was pasted into a long note. What is purged may then be in blobs that other versions are read from.

**The purge** is one change, however many versions it takes, which names in its header

- the changes that made the purged versions, whose recipes go with their keys;
- the sealed hashes of every blob key that the replica opened for a purged version's content, or for new text made for one, unless a value that stays states the content that the blob holds;
- those of every pack that a statement of the file, current or replaced, says holds a purged version, by any change that asserted it, whether the version came back from it or not. But if a statement of another field than `std.pack` states the same content, it is something else, and stays.

**What stays readable.** A replica takes no source of a version away before it gave the version another. So before a purge, whether it makes the purge or received it, it makes a source for each version that stays and would lose its own:

- one pack for the old versions of a file, in a change that comes before the purge. It may hold versions that another pack covers too;
- a blob for a version that is current or the only one, or whose content something else than a file's version states.

A recipe that names a content of a version which the purge takes from the file is a source no more, also where the content itself stays, as something else states it.

A recipe that takes nothing from what the purge destroys counts as a source only once the replica read the version whole by it, as another device may have stated the version beside a recipe that gives something else. The replica may bound that work, and then makes a source.

Text that another version also holds is not only in what was purged, so it stays.

**The replica that purges** refuses to, before it makes anything, if it can no longer read one of these versions. Another replica that can read it makes the purge.

**A replica that receives the purge** may read versions from what the purge destroys that the purging replica did not know, as one recorded offline. So it takes such a purge in last, as the sync of the space ends, when the sources that the purging replica made have usually come. Where the space's blobs move over a connection of their own ([Synchronization](sync.md#3-syncing)), it holds the purge back until that connection ends, and notes it, so that a purge waits once: at the next sync it takes the purge in, whatever came. It reads the packs back, and makes a source itself for each version that still has none and that it could read before. One that only an unchanged copy in a place gives, it seals whole. A replica that may make no pack, as a viewer's or an AI agent's, seals each version whole. If it cannot make a source, as on a full disk, it does not take the purge, which comes again at the next sync.

A purge that was set aside may come to count by a change that governs the space, which cannot wait. The replica makes the sources before it takes that change in, or makes it.

The same holds for every purge after which a version would lose a source, such as one that takes away only the statement of a pack.

So no version is lost because the purging device disappeared before its pack was passed on.

**Recipes that name a purged content** give nothing any more, and the hash in one would confirm a guess of that content. So a replica deletes them in the transaction that takes the purge in, as their versions have other sources by then. A recipe that comes later goes as the sync ends, if it names a content that no blob key and no pack gives, once each version that its change states has a blob key. The replica notes both ([Storage](storage.md#2-the-log-file)), and takes no such recipe again while the purge counts. If the purge is set aside later, the replica needs the recipes again of the versions without a blob key, as the pack made with the purge may be set aside too. A change that the replica cannot read, as its space key comes later or its payload is none, states nothing until it reads, and stops neither a purge nor a sync. The replica judges its recipe once the key came.

**Purges made apart.** A pack that was made apart from a purge may still hold what that took. A replica that holds a pack finds this out by three things:

- its `std.holds` names a change that was purged;
- no change that states the pack builds on that purge, nor the purge on it;
- it holds a content that is neither one of a version that it covers, nor new text made for one.

A replica that finds such a pack, and may purge what others stated, purges it as above, with a pack of the versions left. The same content made again by a version from a replica that had not seen the purge needs a purge of its own, as for any value.

## 8. Commits

A *commit* names the state of a folder. It is an entity of the type `std.revision`, made by one change, whose ID names the commit:

| Field | Kind | Meaning |
| --- | --- | --- |
| `std.revision-of` | Reference | The folder, or the top for the whole space |
| `std.message` | Text | The message, if it has one |
| `std.parts` | Integer | How many *parts* the commit has: the changes that its author made for it |
| `std.builds-on` | Byte strings | The commits whose states it builds on, each by the ID of its change. One counts only if this commit's change builds on it |
| `std.up-to` | Byte strings | The IDs of changes that it builds on. One counts only if the commit's change builds on it |

Only what that change states counts, whatever is stated of the commit later, but for its message, and for `std.parts` as below.

**Its parts** follow it: the next changes of the same author in the order of their times, as many as `std.parts` says, whether each counts or not. Each is an ordinary change about one entity, which records a new file or folder, a version, a move, a deletion or a repository, and says nothing of the commit. A replica saves a commit and its parts in one transaction, so nothing of its own comes between them. A replica's changes build on one another, so another replica that lacks some of the parts lacks the last ones.

**Whole.** A commit is *whole* in a set of changes if all its parts are in it. A change whose payload a replica still waits for counts as one that it lacks. What a set of changes *shows* is what all of them say but the parts of commits that are not whole in it. So a commit that a sync brought in part, or a moment between two of its parts ([Log](log.md#3-history)), shows nothing of it.

A person may take what arrived of a commit whose rest does not come. The program then states on it, in `std.parts`, how many parts it has. In a set that lacks some of the commit's parts, the commit counts as whole if one such smaller number is stated there and at least as many parts are in the set. Once the rest arrives, the first number holds again, so nothing is lost by taking a commit too early.

**Its state** is a set of changes:

- those that its `std.up-to` names and all that they build on, less the parts of commits that are not whole in those;
- the states of the commits that its `std.builds-on` names;
- its own change and its parts.

If it names neither, it builds on all that its first change builds on, less the parts of commits that are not whole there. A program leaves both out where it can: they are needed only when the replica held changes that the committed folder did not show yet.

What the folder held is what these changes say, by sections [2](#2-where-a-file-is) to [4](#4-versions), so a commit lists no files. A purge takes a version out of every state that holds it, and leaves the commits.

**A commit without parts** names a state and records nothing else, as in a folder whose every save is recorded already.

## 9. Places

A *place* is where a device keeps a folder of a space, or the whole space, on its disk. It is an entity of the type `std.folder-place`:

| Field | Kind | Meaning |
| --- | --- | --- |
| `std.place-of` | Reference | The folder, or the top for the whole space |
| `std.on-device` | Reference | The device |
| `std.path` | Text | The full path of the folder on the device |
| `std.place-mode` | Text | A code: `live`, `on-demand` or `commits` |

A place counts only on the replica that recorded it, which keeps a list of its own ([Storage](storage.md#15-places)). Another replica's statements, or a purge that states one again, never make a replica read or write a folder. A mode that a replica does not know counts as `commits`, which writes nothing unasked. What this section says of a live place holds for one on demand too, which [differs](#places-on-demand) in what it writes.

| | `live` | `commits` |
| --- | --- | --- |
| A save on disk | Is recorded as a version by itself, once the file rests | Is recorded by a commit |
| What other replicas recorded | Is written by itself | Is written when the person pulls |
| Versions that clash | Are settled apart ([section 4](#4-versions)) | Are a conflict, for the person to settle |
| Another file at the path | Gets a name of its own | Is a conflict |

- Both modes write only what the replica's changes *show* ([section 8](#8-commits)), so never a part of a commit alone.
- **Files at one path in a live place.** The path's own file ([section 2](#2-where-a-file-is)) keeps its name. Each other file or link there, and each whose path a folder has, gets a name that is free in its folder, stated in a change of its own: its name with a space and `(2)` before the extension, or the first number from there on that is free. A number from 2 to 999 that its name already has there gives way to the new one. Files that are one file by section 2 get one name. So every place of the folder shows the same files, one by commits too. An editor's or an admin's replica does this, and no AI agent's. Another leaves such a file out of its place, and lists it.
- **What a place has taken in** is a set of changes: in a live place, all that the replica held when it last brought the place in step; in a place by commits, those of its last pull and the commits made in it since. The place's next commit builds on these. What it has not taken in is what a deletion of a folder must not take unseen ([section 3](#3-deletions)).
- **A folder with a place of its own, in another place of the device.** A folder has one place on a device. Where the folder is in another place too, that one holds, in its stead, a link of the file system to the folder's own place: a junction on Windows, a symbolic link elsewhere.
  - What is in the folder is recorded from its own place, and written there. The other place records nothing of it.
  - The link is no link of the space, and is never recorded. It stands for the folder: where a person moves or renames it, the folder's home or name changes, and where those change, the link moves.
  - A link that is gone, alone or with the folder it was in, deletes nothing. The replica makes it again. The person deletes the folder in its own place, or in the space.
  - A place that held a copy of the folder before it got a place of its own goes on recording what was saved in the copy. Once nothing in the copy is left to record, the link takes its place.
- A place holds what [section 2](#2-where-a-file-is) puts in the folder. It never records a `.nib` or `.git`, nor the inside of a Git repository, nor what is not recorded yet and its `.nibignore` files name, in Git's syntax, in any case of its letters on Windows and macOS, as Git reads them there.
- **A live place leaves out what programs write for a while,** as nobody there says what to record: a file that is not recorded yet and whose name, in any case,
  - starts with `~$`, `.~lock.` or `.#`, as the lock files of office programs and editors do;
  - ends in `.tmp`, `.part`, `.partial` or `.crdownload`, as temporary files and unfinished downloads do;
  - starts with a full stop and ends in `.swp` or `.swo`, as Vim's do;
  - is `desktop.ini`, `Thumbs.db` or `.DS_Store`.

  A recorded file that is renamed to such a name stays recorded. A commit in a place by commits takes such files.
- **A folder of other records alone** is not written. Such a folder holds a record of another type, such as a login, by `std.in-folder`, or another such folder, and nothing else that is there. Of folders shown as one, each is such a folder. An empty folder is written.
- A name that is empty, `.` or `..`, or that holds `/` or a zero byte, is never written, nor is one that the device's file system cannot hold or takes for another's. Nor are the names that NibKeep gives its own files and folders beside a person's: `.nib.replaced`, and `.nib-`, a word, `-` and 16 hexadecimal digits, in any spelling that a file system takes for them. The replica lists these.
- A place never destroys the last copy of a version. Before it overwrites or deletes a copy of whose content the replica keeps no sealed copy ([Storage policies](policies.md#6-what-a-replica-keeps)), other disks prove theirs as for a removal ([Storage policies](policies.md#7-removing-copies)), or the replica seals it first.
- A place writes nothing after which its disk would have less than 1 GiB free.

How a place is read and written safely is in the [technical design](../Technical-design.md#151-places). What the replica remembers of its places is in [Storage](storage.md#15-places), and is never synced.

### Places on demand

A place on demand is a live place whose files take no space on the disk until a program opens them. A *placeholder* stands for each: the system shows its name, size and time, and asks an app for the content when a program reads it. The app registers the folder with the system for that.

- **What is a placeholder.** A replica writes a file there as one, whether or not it holds the content. It writes whole:
  - a secret file;
  - a text that it merged from branches, as no version holds that;
  - a `.nibignore` or `.nibsecret` file, in any case of its name, as programs read these unasked;
  - an empty file, as it has no content to ask for; one whose hash is not that of nothing is not empty, whatever length its version states;
  - a file that the person keeps on the device, if the replica holds its content.
- **The name of a placeholder** says what it stands for, so that no program reads one to find out. It is text in three lines, with a line feed between them: `nibkeep-files/1`, the entity's ID, and the content hash of the version. The last line is empty for a folder, and for a file whose content only the disk or the space's secrets have.
- **A file that was saved there** is a file as any, until its version is recorded. Then it gets its name, and may give its space back.
- **A placeholder that was not edited holds the content of its name.** A replica records one at a new path, or one that names another version, without its content, if the space has an ordinary blob key, a recipe or a pack for that content. Otherwise it reads the file.
- **What goes with the app is no deletion.** A system may take the placeholders away once no app shows the folder. So a replica records no deletion there while more files go, nor once no app has the folder registered.
- **An emptied folder deletes nothing.** Where every file is gone from a registered folder at once, the replica writes them again. A person who means to delete all of them does it in the space.
- **It asks for no content.** The files of such a place are not among those that a device keeps for its places ([Storage policies](policies.md#6-what-a-replica-keeps)).

For example, the version with the content `abc` of the file `0190a5c4-7f00-7000-8000-000000000001`:

```text
nibkeep-files/1
0190a5c4-7f00-7000-8000-000000000001
blake3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85
```

## 10. Test vectors

**Settling apart** ([section 4](#4-versions)). In the space whose ID's 16 bytes are 0, 1, …, 15, the file whose ID's bytes are 16, 17, …, 31 has two versions that clash, whose statements' IDs' bytes are 32, 33, …, 47 and 48, 49, …, 63. Settling them apart:

- writes the file's version again as the statement `2ce6ce65-60c9-4888-949d-94e7d17ae2d8`;
- makes the entity `81d61228-ecc9-47da-889d-6b6237c0559a` for the second version;
- writes that entity's type as the statement `4923edd3-bc33-44bf-85f1-3449488a733d`.

To be added: a recipe, its sealed form and the header that names it, and a pack of three versions.
