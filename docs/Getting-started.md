# Getting started

This page takes you through a first session with `nib`, NibKeep's command-line tool: a library on one computer, a few entries in it, a folder with history, and a second computer that syncs with the first. It was written with version 0.3.0, and leaves out some of what the commands print.

> [!WARNING]
> NibKeep is in early development, and nobody outside the project has reviewed its security yet. Try it with data that you also keep elsewhere. Keep your real passwords in the password manager you use now.

## Install

Each [release](https://github.com/nibkeep/nibkeep/releases) has `nib` and `nibsync` built for Linux (x86_64), Windows (x86_64) and macOS (Apple silicon), and static builds for any Linux on x86_64 or 64-bit ARM, such as a NAS. Unpack the archive for your computer, and put both programs in a folder on your `PATH`. `SHA256SUMS` lists the archives' checksums, and GitHub [attests](Development.md#verifying-a-release) where each was built. A NAS can also run `nibsync` from [the image for containers](Development.md#the-image-for-containers).

With a current stable [Rust](https://rustup.rs/) toolchain and a C compiler, you can build them instead:

```sh
cargo install --locked nibkeep-cli
```

Either way, `nib --version` then answers with the version. `nib --help` lists the commands, and `nib COMMAND --help` explains one.

## Make a library

A library is a folder that holds your data in its subfolder `.nib`. The rest of the folder is yours, for files. Make an empty folder on a disk of this computer, not in one that OneDrive, iCloud Drive or a similar service syncs:

```console
$ mkdir nibkeep
$ cd nibkeep
$ nib init --name "Ada Lovelace" --device laptop
Ada Lovelace, on laptop, in /home/ada/nibkeep
Personal: 5 entities, 7 changes
```

`nib` encrypts the library, and puts its key in your system's keystore: Keychain on macOS, Credential Manager on Windows, or the Secret Service on Linux. Where there is none, or with `--passphrase`, it asks you for a passphrase instead.

Run the commands below in this folder, or in one inside it. `nib` looks for the library from the current folder upwards.

## Add something

NibKeep keeps entities, such as people, books and places. Each has a type, which says what fields it may have:

```console
$ nib new book name="Leviathan Wakes" published=2011
Leviathan Wakes
  id                cb770ef0-c3d0-4599-a9f1-db39c3aeba1d
  type              std.book
  org.nibkeep.name  Leviathan Wakes
  std.published     2011
```

Entities refer to each other. Add the book's author, then link the two:

```sh
nib new pen-name name="James S. A. Corey"
nib edit "Leviathan Wakes" author="James S. A. Corey"
```

Searching for one now finds the other too:

```console
$ nib find corey
986fba85  James S. A. Corey  std.pen-name
cb770ef0  Leviathan Wakes    std.book  (via James S. A. Corey)
```

`nib list book` lists the books, `nib type list` the types there are, and `nib type show std.book` the fields of one. You can add types of your own with `nib type add`.

## See what changed

A change replaces nothing for good. NibKeep keeps every value, with who wrote it and when:

```console
$ nib new person name="Grace Hopper"
$ nib edit "Grace Hopper" name="Grace Brewster Hopper"
$ nib history "Grace Brewster Hopper" name
Grace Brewster Hopper
  org.nibkeep.name
    2026-12-12 13:03  Ada Lovelace  Grace Hopper  (replaced 2026-12-12 13:03)
    2026-12-12 13:03  Ada Lovelace  Grace Brewster Hopper
```

`nib show NAME --as-of 2026-12-01` shows an entity as the library had it on a day. To remove a value for good, with its history, use `nib purge`.

## Keep a folder's history

NibKeep can keep a folder by commits, much as Git keeps a repository. Put some files into a folder `recipes`, then:

```sh
nib init recipes -m "Start the recipes"
cd recipes
```

It asks before it adds the folder to your library. Change a file, see what you changed, and commit it:

```console
$ nib status
edited    bread.md
$ nib diff
$ nib commit -m "Use sourdough"
Committed 1 change as revision 98edda5f
  edited    bread.md
$ nib log
$ cd ..
```

Between commits, `nib` keeps what you saved each time it looks at the folder. While `nibsync` or an app syncs in the background, every save is kept. `nib log --saves` lists those saves, and `nib restore save:12` brings one back. Your other computers get the last save of each file that you have not committed, in case this one breaks. They list it as `save:12@laptop`.

For files that need no such history, such as photos, put a folder inside the library and run `nib file add FOLDER`.

## Add a second computer

Both computers must be on the same home network to pair, or reach a relay (below). Afterwards they sync wherever they find each other on a network, and away from home with a device that states an address, such as [a NAS](NAS.md#reach-it-from-away). On the first, ask for a code:

```console
$ nib device pair
On the new device, in the folder for the library, run:

    nib init --join 35-143-454

The code works for 10 minutes; 3 wrong tries end it. Both devices must be on the same network. Waiting…
```

On the second, install `nib`, make an empty folder, and run that command in it:

```console
$ nib init --join 35-143-454 --device desktop
Looking for the device that shows the code…
Joined the library: sent nothing, received 25 changes, 1 key, 1 file (39 bytes).
Ada Lovelace, on desktop, in /home/ada/nibkeep
Personal: 18 entities, 25 changes
```

From then on, both can be changed, also while apart. To sync them, leave one answering:

```console
$ nib sync --serve
Syncing this device with your other devices; stop with Ctrl-C.
```

Then, on the other:

```console
$ nib sync
Looking for your other devices…
Synced with nib on laptop: sent 1 change, received nothing.
```

A folder that you keep by commits is written where you ask for it, with its history:

```sh
nib clone recipes
```

`nib list folder` lists the folders there are, by their paths.

A folder can also stay in step by itself, with no commits and no pulls. Make it live on each computer where you want that, with `nib init --live` or `nib clone --live`, or later in the folder:

```sh
nib mode live
```

What you save there is recorded soon after, and what your other devices record is written there, while a program syncs the library on that computer, as below.

`nib sync --at-login on` syncs a computer whenever you are logged in, so that you need neither command. It needs the library's key in the keystore, not a passphrase, and on macOS it works only while its Terminal is open so far. `nib device list` shows your devices, and `nib device revoke` shuts out a lost one.

If the devices do not find each other, a firewall or the network may keep them apart. NibKeep uses UDP ports 53300 to 53309, and 5353 for finding devices. Guest networks often keep their devices apart.

### Pair away from home

A computer elsewhere, such as at work, pairs through a relay: a server on the Internet that passes on what your devices send it, sealed, such as one that `nibrelay` serves. Ask for a link beside the code, through the relay you use:

```console
$ nib device pair --link --relay https://relay.example.org
On the new device, in the folder for the library, run:

    nib init --join 35-143-454 --link "nibkeep:pair/x5y8…?at=https://relay.example.org"

The code works for 10 minutes; 3 wrong tries end it. The link reaches this device from any network: give it as you like, and the code apart from it, such as by a call. Waiting…
```

Without `--relay`, the link names the relay that this device states with `nib device address`, or else the one that your other devices state, such as [a NAS's](NAS.md#reach-it-through-a-relay). The new device connects where the link says, instead of looking on its network. The link is no secret, and does not hold the code: send it as you like, and say the code apart, so that someone who reads the message cannot use it. `nib space invite --link` and `nib space join CODE --link LINK` invite someone in another house to a space the same way.

`--relay` puts the relay in the link alone. After the first sync, two devices reach each other on one network, or through an address or a relay that one of them states. So that they keep syncing while apart, state the relay on one of them, such as the one that stays at home:

```sh
nib device address https://relay.example.org
```

The other devices then reach it through the relay, once they have synced with it. A device that stays at home behind a router, such as a NAS, does this best, as it is online most often.

Devices that are seldom online at the same time, such as two phones, sync through a mailbox instead: a store on a relay where they leave their changes for each other ([Syncing through a mailbox](Mailboxes.md)).

## Take your data out

An export is a folder of ordinary files, here beside the library: your entities as JSON, your files as you added them, and checksums of them all. Nothing in it needs NibKeep to be read.

```sh
nib export ../nibkeep-export
```

It is not encrypted, and leaves out secret values such as passwords. `nib verify` checks the library itself.

## Where to go next

- **Passwords and other secrets** open with a passphrase of their own: `nib secret --help`.
- **Sharing** with your family: `nib space --help`.
- **Backups** on drives and network shares: `nib backup --help`.
- **Devices that are never online together,** such as phones in two houses: [Syncing through a mailbox](Mailboxes.md).
- **AI agents** that read and add to your library: [Working with AI agents](Agents.md).
- **What works imperfectly** so far: [Known limits](Known-limits.md).
- **What it is all for:** the [design guidelines](Design.md).

Did something not work, or was it hard to follow? Please say so. [CONTRIBUTING.md](https://github.com/nibkeep/nibkeep/blob/main/CONTRIBUTING.md) says where to ask a question and how to report a bug.
