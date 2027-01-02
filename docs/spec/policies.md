# Storage policies

- **Version:** 5

Version 2 fits what a replica keeps to files whose contents come from recipes and packs, and to places ([Files and folders](files.md)). It changes no statement, so engines of version 1 read what version 2 writes.

Version 3 lets a replica reached at the addresses or the relay that it states stand for a copy of a file, away from home too, and lets a disk stand as an archive node's, or as away from home, only once its replicas have said so for 30 days (section 7). It changes only what a replica removes of its own copies, so replicas of versions 2 and 3 sync with each other, and each applies its own version to what it removes.

Version 4 has a replica go by a lowered policy, rule or choice only once what a file needs has been less for 30 days, by its own records (section 7). It too changes only what a replica removes of its own copies.

Version 5 counts a mailbox as a copy away from home where its person marks it so (section 5), and lets it stand for one of the copies for which a replica removes its own (section 7). It changes what a replica shows, and what it removes of its own copies.

A storage policy says how many copies the files of a space need, where they must be, and whether a device keeps them in NibKeep's store or where they already are ([6.8](../Design.md#68-device-roles-and-storage-policies)). Policies, and the rules that choose them, are entities of the space whose files they govern, of two types that NibKeep defines ([Data model](model.md#8-types)). The reasons are in the [technical design](../Technical-design.md#93-storage-policies).

## 1. Policies

A policy is an entity of the type `org.nibkeep.storage-policy`:

| Field | Kind | Meaning |
| --- | --- | --- |
| `org.nibkeep.name` | Name | The policy's name |
| `org.nibkeep.policy-copies` | Integer | How many copies its files need; less than 1 counts as 1 |
| `org.nibkeep.policy-away` | Integer | How many of the copies are outside the home |
| `org.nibkeep.policy-archived` | Integer | How many of the copies are on archive nodes |
| `org.nibkeep.policy-kept` | Text | `store`, in NibKeep's store, or `in-place`, where the file already is |

A field without a value needs none of it. A policy that does not say where its files are kept keeps them in the store. Where values compete, the strictest counts: the largest of each number, and `store` unless every value is `in-place`.

## 2. Rules

A rule is an entity of the type `org.nibkeep.storage-rule`:

| Field | Kind | Meaning |
| --- | --- | --- |
| `org.nibkeep.position` | Text | Where the rule stands among the others, as a position key of an ordered list ([Log](log.md#4-ordered-lists)); the key written last counts |
| `org.nibkeep.rule-policy` | Reference | The policy it chooses |
| `org.nibkeep.rule-type` | Text | Condition: the file has this type |
| `org.nibkeep.rule-has` | Text | Condition: the file has a current value of this field |
| `org.nibkeep.rule-folder` | Text | Condition, with `org.nibkeep.rule-device`: every place the file was found is this folder or below it, compared part by part, on that device |
| `org.nibkeep.rule-device` | Reference | The device whose folder `org.nibkeep.rule-folder` names |
| `org.nibkeep.rule-media-type` | Text | Condition: the file's media type starts with this text |
| `org.nibkeep.rule-larger-than` | Integer | Condition: the file's size is larger than this many bytes |
| `org.nibkeep.rule-asks-above` | Integer | Not a condition: adding a file larger than this many bytes that the rule chooses for asks whether the file can be got again |

The places a file was found are the paths of its origins that are not deleted, each on the device the origin names. Checkouts ([Data model](model.md#10-relationships)) are not such places.

A rule chooses for a file when all its conditions hold, so a rule without conditions chooses for every file. A rule with a condition whose value cannot be read, such as a type name that is not one, or a folder without its device, chooses for no file. Where a field of a rule has competing values, the one with the smallest statement ID counts; of competing policies, the strictest. Rules are read in the order of their position keys, rules without a valid key last, and rules with the same key by ID.

## 3. Choosing a policy

A file's policy is, in this order:

1. its own: the policy that its `org.nibkeep.policy` field refers to, or the strictest of several;
2. the policy of the first rule that chooses for it;
3. none: the file then needs 2 copies, 1 on an archive node, kept in the store.

Deleted policies and rules are passed over, and so are policies that are not entities of the type `org.nibkeep.storage-policy`. Policies compare by copies, then copies outside the home, then copies on archive nodes, then `store` above `in-place`.

## 4. The defaults

The first time a space needs policies, it gets:

| Label | Entity | Values |
| --- | --- | --- |
| `critical` | Policy | Critical: 3 copies, 1 outside the home, in the store |
| `standard` | Policy | Standard: 2 copies, 1 on an archive node, in the store |
| `replaceable` | Policy | Replaceable: 1 copy, in place |
| `from a camera` | Rule | Has `std.camera-make`: Standard |
| `downloads DEVICE` | Rule | Found in the device's downloads folder: Replaceable |
| `any other file` | Rule | No conditions: Standard, asking above 1 GiB |

Each has as its ID the first 16 bytes of `BLAKE3-derive-key("nibkeep 2026-10 storage policies", space ID ‖ label)`, taken as a version 4 UUID ([Encoding](encoding.md#2-identifiers)): the space ID as its 16 bytes, and the label in UTF-8, with `DEVICE` as the device's ID in its text form. So devices that install them at once install the same entities. A space has its defaults if its `critical` entity has any statement, current or not, or if it has any entity of the type `org.nibkeep.storage-policy`. A device has its rule if its downloads rule has any statement.

The rules stand in the order of the table, with each device's downloads rule just before the rule for any other file. An answer to the question about a large file adds a rule for the file's folder on the device that asked, just before the rule that asked: Standard if the file cannot be got again, Replaceable if it can. Putting a rule between two rules whose keys leave no room, because they are equal or one is not valid, gives every rule a new key, in order, in the same change.

## 5. Copies

Copies count disks ([Log](log.md#11-accounts-of-copies)). A file's copies are on the disks that hold its current content, and a disk counts once, however many replicas on it hold it. A disk is away from home, or an archive node's, only if every replica on it whose account came says that its device is. The count shows what the accounts say now: the 30 days that a disk waits before it stands for a copy that a replica removes do not apply to it (section 7).

The counting replica counts its own copies as it holds them now, and the other replicas' as their latest accounts say. A copy is a sealed blob of the content, listed with an ordinary key that the counting replica holds, or the blobs that its recipe names, all of them, or a plain copy of the file, or of an entity merged into it, with the current content. A copy counts only if it was checked in the 8 weeks before the count, as the counting replica's records or the other replica's account say: read in full and found intact, sealed, received, or checked as the [technical design](../Technical-design.md#97-checking-and-repair) says. A disk that holds only older copies does not count for the file, and the check names the files that have such a copy.

A file lacks copies when fewer counting disks hold it than its policy's copies, or fewer of them are away or archive nodes' than the policy asks.

A backup ([Storage](storage.md#6-backups)) is a disk too, as its account says ([Log](log.md#11-accounts-of-copies)), unless its record in the personal space is deleted:

- It is an archive node's, and away from home if its head says so. A disk that holds replicas and backups is an archive node's, or away, only if all of them are.
- It holds the sealed blobs that its account lists, checked as the account says, and the changes that its heads are or build on.
- It counts as an archive node's for a file's copies, but not as a device that is an archive node (section 6).

A mailbox ([Mailboxes](mailbox.md)) that the replica syncs the space with is a copy on the disk of its relay, as its account says ([Log](log.md#11-accounts-of-copies)), if its owner marked it as kept away from home ([Identity](identity.md#12-mailboxes)), and as none otherwise:

- It is away from home, and no archive node's.
- It holds the sealed blobs that its account lists, which are those that it keeps for good, checked as the account says, and the changes that its heads are or build on. Its temporary files do not count.

The space's changes count against its `critical` policy, or against 3 copies, 1 of them away, if it has none. A disk holds them all when the heads of an account on it are, or build on, each of the counting replica's heads.

A device holds a copy of a file in its store when it holds a sealed copy of the file's current content. It holds one in place, unless the last check of that copy found other content in it, when:

- an origin of the file on the device names a file that has the modification time the origin records, and the size the origin records, or else the file's size. An origin that records its content must record the current content; or
- a checkout on the device, not deleted, names a copy of the current content that has the size and modification time its checkout records ([technical design](../Technical-design.md#92-checkouts)); or
- a place on the device ([Files and folders](files.md#9-places)) holds the file, with its current content and with the size and modification time that the device last read it with.

Checking a policy counts such copies on its own device.

## 6. What a replica keeps

A replica keeps these sealed blobs of a space, and asks for them in a sync when it lacks them ([Sync](sync.md#3-syncing), [technical design](../Technical-design.md#99-the-planner)). Its device's role, size and pins are as the personal space says ([Identity](identity.md#1-users-people-devices-and-replicas)), and when each file was last opened on its device as the log file says ([Storage](storage.md#2-the-log-file)).

- **Kept by no replica:** a blob that is spare, as nothing needs it but versions that a pack gives, which the replica holds and read back ([Files and folders](files.md#6-packs)).
- **Kept by every replica:** a pack of at most 3 MiB, by the length that its statement gives, which is some 1 MiB sealed; and a blob whose content no file holds, current or not, in its `std.content`, and which is neither a pack nor new text of a version: a thumbnail's, a secret file's, a picture in a field.
- **Kept until it is read back:** a pack of any length, by a replica that holds a blob which the pack could make spare, or whose purge waits for it.
- **While no device of the space is an archive node:** every other blob. A device is an archive node if the latest account of a replica of the space on it says so ([Log](log.md#11-accounts-of-copies)), or, for the replica's own device, if the personal space marks it so.
- **On an archive node:** every other blob except those whose content only files kept in place hold, as their current content, none of which is pinned to the device or in a place on it that is not on demand. Files kept in place are those whose policy (section 3) is kept `in-place`, not deleted and not moved to another space.
- **On an everyday device:** the current content of each file pinned to the device, of each file in a place on the device that is not on demand ([Files and folders](files.md#places-on-demand)), and of each file opened on the device in the last 10 minutes. It leaves out a content of more than 1 MiB that such a place on the device holds, unchanged as above, as long as the device keeps the file there. What it leaves out goes as any copy does, once other disks proved theirs (section 7). Then, of the other files' current contents, each that still fits within the device's size, passing over one that does not, newest first: by the later of when the file was taken (`std.taken`, its start), else when the statement of its content was recorded, and when it was last opened on the device. Each content counts once, by its newest file, and pinned files' contents count first. Files that are deleted or moved to another space are left out. So are the contents that only files kept in place hold, as on an archive node, except those that the device keeps whatever its size. The size is the device's `org.nibkeep.keeps-up-to`; without one, a tenth of the size of the file system that holds the replica, or 0 on a phone.

To keep a content is to keep a blob of it, or, where only a recipe gives it ([Files and folders](files.md#5-where-a-content-comes-from)), every blob that the recipe names, or a pack where they are spare. Every replica keeps the recipes themselves, as it keeps changes, until they are spare.

Of two sealed blobs of one content, a replica asks only for the one with the smallest sealed hash of those that the other side's account lists. It does not ask even for that one if it holds one with a smaller sealed hash still.

A replica also asks for a sealed blob whose damaged copy it keeps aside ([Storage](storage.md#3-blobs)), whether it keeps the blob or not, so that the damaged copy goes.

**A backup** ([Storage](storage.md#6-backups)) keeps, of each space that it holds, what an archive node keeps and every blob that every replica keeps. If its record names policies (`org.nibkeep.backup-policy`), it keeps, of the files' contents, only those of files whose policy is one of them, current or not. Their policy is chosen as section 3 says, a file of no policy counting as of the space's `standard` policy. An update writes what the backup keeps in this order:

1. the blobs that every replica keeps;
2. then those of the files whose policies ask for the most copies, the strictest of a content's files counting;
3. then by the later of when the file was taken, else when the statement of its content was recorded, newest first.

## 7. Removing copies

The program that holds a replica's sync role ([Sync](sync.md#5-the-sync-role)) removes the replica's copies of the sealed blobs that it holds and no longer keeps (section 6). It works in passes ([technical design](../Technical-design.md#99-the-planner)): the first 5 minutes after it takes the role, then every 5 minutes, or 10 seconds after a pass that had more to remove than it had room for. A blob is removed only if all of these hold:

- **What it is.** The replica can tell its content, as all its keys say the same ([Log](log.md#6-blob-keys)), it is not a secret file's, and no other space of the replica holds a wrapped key for it. In a space that the replica drops ([Storage](storage.md#17-dropping-a-space)), only the last of these applies, and a blob whose content the replica cannot tell stands for its content by its sealed hash.
- **The device's wait.** On a device that waits before purging, a pass first found that the replica no longer keeps the blob at least as long ago as the device's wait then, as its sync records say ([Sync](sync.md#5-the-sync-role), [technical design](../Technical-design.md#911-copies-that-wait)). Of two sealed copies of one content, the one with the larger sealed hash goes without waiting, as below.
- **Its policy.** The strictest of the policies (section 3) chosen for the files that hold or held its content, in any version; files of no policy count as Standard. In a space that the replica drops, a content that no file holds or held, such as a thumbnail's or a secret file's, needs one copy, in the store, as every replica keeps it.
- **What was asked before.** No less than was asked for the content in the last 30 days, as this replica's passes found it and its records keep it ([Sync](sync.md#5-the-sync-role)), whatever date the changes bear. Whoever may edit a space can lower what its files need, by a policy, a rule, or what is said of a file. So an infected device that lowers it has the others remove no copy for 30 days, and a person can put it right meanwhile. Of what was asked more than once, the strictest counts: the most copies, the most away from home, the most on archive nodes, and in the store rather than in place. Each pass notes what each policy asks, what is asked of a file that nothing else speaks of, and what each content needs that the replica no longer keeps or that a move waits for. A content that no pass looked at before, as the replica kept it, counts as one of which as much was asked as of any such file. In a space that no pass looked at before, that is what the Standard policy, as NibKeep makes it, asks. A policy that asks for more counts at once.
- **Other disks.** Disks other than the replica's ([Log](log.md#11-accounts-of-copies)), as many as the policy's copies, with as many archive nodes' and as many away from home as it asks, each with a copy checked in the last 8 weeks:
  - a replica found on the network, or that states addresses where it is reached ([Sync](sync.md#1-connections)), whose latest account in the space lists the blob. Its disk is an archive node's, or away from home, as the latest accounts of all the replicas on it say, but only once they have said so for 30 days: from when a pass of this replica first found them all saying so, as its records keep it ([Sync](sync.md#5-the-sync-role)). A disk that one of them stops calling so starts again, and so does a new disk. So a device that an infected device marks as an archive node, or as away, stands for no copy before 30 days;
  - or a backup of the space plugged into this computer ([Storage](storage.md#6-backups)) that holds the blob in a file of its own, checked as its record says. It is an archive node's, and away from home if marked so.

  One of them may be a mailbox of the replica's user that counts (section 5) and whose account lists the blob, as the disk of its relay, away from home and no archive node's. It stands only once it has been marked so for 30 days, as this replica's records keep it, as a disk's marks do above, whatever other mailbox is on that relay. It stands for one copy of a blob at most, whatever mailboxes the user has, and only beside a replica or a backup on another disk that has proven its copy: so neither a relay nor an owner device that turned against its user lets the last good copy go. A pass chooses it only where the other disks that it found fall one short of what the policy asks for. Its user must have it marked still when the copy goes. It stands for nothing in a space that the replica drops, nor for what a move leaves behind.

  Where the policy keeps the content in place, a replica whose account lists an unchanged plain copy of the content, checked in the last 8 weeks, also stands for its disk, as an original kept where it was found, though only an origin's copy can prove it. The replica's own unchanged original of the content, of an origin that recorded the content, counts as one of the copies without proof, if a check found it holding the content in the last 8 weeks. A pass chooses first the disks away from home that the policy asks for, then the archive nodes' that it asks for, then disks with such an original, then archive nodes', then any. On each disk it takes the replica that comes first by its verifying key, an original before a sealed blob.
- **Proven.** Replicas or backups on as many of those disks as the policy asks for, on as many archive nodes' and as many away from home as it asks for, have proven within the last 8 minutes that they hold the blob, or the content in an original. A replica proves it in a sync with this one ([Sync](sync.md#3-syncing)), on the home network or at its addresses. A backup plugged in here proves it by this replica's own reading of its file, against its own copy, as a replica would answer. A mailbox proves it by its relay's answer to a challenge ([Mailboxes](mailbox.md#4-messages)), for which the pass asks it last, once the copies that need no mailbox went, and only of the blobs that all the others asked left one copy short, for 4 minutes in a pass at most, of which each mailbox gets its share. A pass takes at most 256 copies that a mailbox is to stand for, of its 1,024. A mailbox with which the last sync failed, for whatever reason, is not asked. A pass asks a replica on every disk that may stand for the blob, and counts a proven original only while the policy keeps the content in place.
- **Not held.** The replica holds no hold of the blob for another ([Sync](sync.md#5-the-sync-role)). A pass leaves out a blob that the replica holds for another as the pass begins. It marks a blob as being removed in the same transaction that finds no hold, then checks that the proofs stand, deletes the file, and clears the mark, also when the deletion fails.

A pass also removes what is spare ([Files and folders](files.md#6-packs)): recipes in one transaction, and blobs. It needs no proofs, as the disk keeps every content in the pack that it read back. But a blob goes only if the replica opened it, as below, no other space of the replica holds a wrapped key for it, and the last condition holds. It goes at once also on a device that waits before purging, as the replica relies on no other device's word. The policy of a pack, and of new text of a version, is the strictest of those of its file.

A pass also removes a blob that the replica holds beside another ordinary sealed blob of the same content and space, with a smaller sealed hash, which it still holds then. It needs no proofs, as the disk keeps the content in the other blob, but it does so only if no other space of the replica holds a wrapped key for the blob, and as the last condition says. The replica first opens both blobs, reads them whole and finds in each the content that its key claims, as the claim alone may be false ([Log](log.md#6-blob-keys)). A key whose claim is false is dropped, and then neither blob goes. A replica may remember that it opened a blob, and not read it again at the next pass.

The replica opens a blob so too before it removes one that only the content in originals stands for, as an original proves nothing of what the blob holds.

A pass also purges what this replica's moves left behind where that holds content, which the sync after a move leaves to it ([technical design](../Technical-design.md#131-spaces-and-moves)). It purges once for each such content, when the move still counts and, in this pass, replicas on enough other disks have proven their copies of the blob that gives the content in the new space, a sealed blob of its own or a pack ([Files and folders](files.md#6-packs)). This replica still holds that blob there, and has opened it and found in it what its key claims. Enough is as many as make, with this replica's disk, the copies that the strictest policy of the new space's files that hold the content asks for, or asked for in the last 30 days as above, and one at least. Meanwhile this replica removes none of its copies of that content in the new space. Archive nodes' disks count as that policy asks only if this replica's device is an archive node, or a disk of the new space stands as an archive node's, as above; no disk away from home is asked for.

A pass removes at most 1,024 blobs: a window, from a random place, of those that meet the first four conditions and that the replica holds for no other, and of the twin blobs above. It opens no more blobs once it has read 1 GiB of them, twin blobs last; the others wait for the next pass. After a pass that removed blobs, the replica issues its account of the space anew.
