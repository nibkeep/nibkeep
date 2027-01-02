# Syncing through a mailbox

Two devices sync while both are online: on one network, at an address, or through a relay. A phone that is on only while you use it, and a relative's phone in another house, may never be online at the same time. A *mailbox* lets them sync anyway. It is a store on a relay, where your devices leave the changes and files of your spaces for each other, sealed, as on a backup.

The relay holds no keys. It cannot read what your devices leave there, nor tell who is allowed to. Your own devices decide: they tell the mailbox which devices may use each space, and what to destroy. It still sees which devices use it, from where, when and how much they store. Choose a relay that you run, or whose operator you trust with that.

## Open a mailbox

The operator of a relay opens a mailbox for you, of a size that they choose, and gives you a link to it ([Running a relay](Relay.md)). On one of your devices:

```console
$ nib mailbox open 'nibkeep:mailbox/…'
Opened the mailbox 5b0c… at relay.example.org:53340, and put your personal space in it: it keeps files of up to 1 MiB until you release them, larger ones for 30 days at most.
Synced through your mailbox 5b0c… at relay.example.org:53340: sent 214 changes, 3 files (1.2 MB), received nothing.
Your other devices use it once they learn of it, at their next sync with this one. Put a shared space in it with nib mailbox add.
```

Your other devices learn of the mailbox as they sync with this one, then sync with it too. A device that you pair learns of it as it joins, and the device that pairs it names it to the mailbox at once, so it can use the mailbox from its first sync, even with the other away. From then on each of them syncs with the mailbox:

- every five minutes, and a few seconds after a change, while a program syncs it for all, as `nibsync`, `nib sync --serve` or an app that has the library open does;
- each time you run `nib sync`, even with no other device around.

The link opens the mailbox once, until a time that the operator chose: keep it to yourself until you have used it.

Devices reach a mailbox over UDP, at the port that the link names. In a network that blocks UDP, as some guest and company networks do, `nib` says that the mailbox gave no answer in time: use another network, such as your phone's ([known limits](Known-limits.md#relays)).

## Forward alone, and keep nothing

An operator can also give you a link to a mailbox that keeps nothing, if you want a relay to hold none of your data, not even sealed:

```console
$ nib mailbox open 'nibkeep:mailbox/…'
Opened the mailbox 5b0c… at relay.example.org:53340, which keeps nothing: its relay forwards between your devices while they are online together.
```

Your devices then still tell the relay who they are, so that it forwards for them, for a device that you pair later too, and no more for one that you revoke. It is opened, renewed, moved and closed as any other mailbox. Two of your devices sync through it only while both are online.

## Files kept and temporary

A mailbox keeps the changes of each space in it, and its files up to a size: 1 MiB unless you give another with `--keep`, such as `--keep 10MiB`. Documents, notes and small pictures so stay there until you release them, for any device that comes later. A larger file, as most photos and videos are, is temporary: the mailbox keeps it 30 days at most, long enough for your other devices to take it, and lets it go first when it is full.

Once a file has many versions, one of your devices puts the old ones together into one smaller file, a pack. The mailbox then lets go of what the pack replaced, 30 days after one of your devices tells it to; `nib mailbox list` shows such orders. A new device still gets every version from it.

## Count it as a copy

A mailbox on a server far from your home can be the copy that outlives a fire or a theft. `nib` cannot tell where the relay is, so the mailbox counts as no copy until you say so:

```console
$ nib mailbox mark --away
Your mailbox 5b0c… at relay.example.org:53340 is kept away from home: the files that it keeps for good count as copies there, once your devices next sync with it. nib policy check shows them.
```

Say so only of a relay on a computer that is neither in your home nor one of your own devices. A relay on your NAS, or on any computer that holds your library too, keeps its files on a disk that counts already: marked as away, one disk would count as two, and a fire would take both. `nib mailbox mark --home` takes the mark back.

From then on, `nib policy check` counts the mailbox's relay as one more disk, away from home, and `nib file where FILE` names it. What counts:

- the files that it keeps for good, those up to its size (above). With `--keep 20MiB`, most photos count too, and take room in the mailbox's plan;
- the space's changes, all of them.

A temporary file does not count, nor a file that is ordered released, nor anything once the plan ended. The relay reads each file again every 4 weeks, and asks your devices for one that it finds damaged.

**A device may let go of a file because the mailbox has it,** as it does because your NAS has it, if all of this holds: the file's policy is met without the device's copy, the device does not keep the file, as it takes more than the device's size, you marked the mailbox at least 30 days ago, and the relay proves at that moment that it holds the file. One other disk of yours must prove its copy then too: a mailbox is never the only other copy. Mark it `--home` if you do not want this.

A mailbox is no backup of what you delete: a purge reaches it as it reaches your devices. Keep [backups](Getting-started.md) too.

## Share a space through it

Put a shared space in your mailbox, so that its members' devices sync through it too:

```sh
nib mailbox add Household
```

Only an admin of a space may, and a space names two mailboxes at most. `--keep` sets the largest file kept, here too; given again, it changes it. The members' devices use the mailbox while its owner, you here, is a member of the space. What they leave counts against your mailbox's size.

A mailbox that another member put in a space you share is used the same way. `nib mailbox list` says that another person chose it.

`nib mailbox remove Household` takes the space out again. Your devices then stop syncing it there, and the mailbox destroys what it holds of it after its wait (below). Your personal space goes out last, as it is what shows your devices that the mailbox is yours: while another space is in it, `nib mailbox remove` refuses to take the personal space out.

## See how it stands

```console
$ nib mailbox list
Your mailbox 5b0c… at relay.example.org:53340
  Personal: files of up to 1 MiB kept
  Household: files of up to 10 MiB kept
  Kept away from home: the files that it keeps for good count as copies
  Synced 2026-12-15 18:20
  Uses 2.1 GB of 5 GB; waits 30 days before it carries out an order
  Order 4: to destroy what it holds of 7a1e…, due 2027-01-14 18:20
```

It connects to each mailbox to ask how it stands. `--json` gives the same for scripts.

## What a mailbox destroys waits

The relay cannot tell a real purge from a forged one, as it cannot read your spaces. So it destroys nothing because a device asks: your devices order it, and it waits 30 days before it carries out an order. Meanwhile it no longer hands out what the order names. That way, a device of yours that is lost or infected cannot wipe the mailbox at once.

Your devices order by themselves what your spaces decide: a purge, and a space taken out. A device that disagrees with an order, such as with a purge that does not count for it, or that a restore undid, stops it. Yours cancel such an order, and the other members' devices object to it, which holds it until you decide:

- `nib mailbox cancel 4` cancels order 4;
- `nib mailbox lift 4` lifts the objections to it, after which it waits its time again;
- `nib mailbox wait 60` makes the mailbox wait 60 days instead, up to 365.

## When you lose a device

Revoke a lost or stolen device from one of your others, as [always](Getting-started.md): `nib device revoke`. At its next sync, the device that revoked it takes it off the mailbox too, or another of yours that learned of it. From then on:

- the lost device can send nothing to the mailbox, order nothing and name no device there, and the relay forwards for it no more;
- for the wait time, 30 days unless you set more, it can still take what the mailbox holds, sealed, and object to orders, as the mailbox cannot tell which of the two devices is the stolen one;
- it cannot put itself back.

A stolen device that is still unlocked can take your other devices off in the same way. Of two that take each other off, the one that has been yours for longer stays, and puts the others back by itself at its next sync. So revoke from your oldest device if you can; if you revoked from a newer one, revoke the stolen device again from an older one, and sync: then it cannot come back. `nib sync` says when a device took another off, and what to do.

If the stolen device is your oldest, or the only one, you cannot take it off. If you have no other device, first bring your library back with your recovery code (below). Then take the mailbox out with `nib mailbox close`, ask the relay's operator to end it, and open a new one with a new link.

## Come back after you lost every device

A recovery code brings your library back from the mailbox, with no other device and no backup. Make one while you still have a device:

```sh
nib recovery new
```

It shows the code and, with it, a link of your mailbox's relay, which starts with `nibkeep:recover/`. Write down both, on one sheet. The mailbox carries the code from the next sync: `nib recovery list` says so.

On a new computer:

```sh
nib recovery restore 'nibkeep:recover/…'
```

It asks for the code, then takes your spaces from the mailbox, asks which of your devices you still have, and revokes the others. What the mailbox did not keep, such as large files that went after 30 days, does not come back from it. If you have a backup too, recover from the mailbox all the same, as it holds what your devices wrote last, and plug the backup in after: the larger files are there.

If you bring the library back from a backup instead, `nib` joins your mailboxes with the same code. Where a relay is not reached then, run `nib mailbox join` later. A mailbox whose relay only forwards keeps no code, so you cannot join it so: sync the new device directly with another of yours that the mailbox knows, or, if you have none left, ask the relay's operator for a link to a new mailbox.

**Keep the code as safely as a passport.** Whoever finds it and knows the relay can read all that the mailbox holds, with nothing else of yours. If that may have happened, make a new code, or revoke the old one with `nib recovery revoke`, then run `nib sync`. `nib` tells you, for 30 days, when a device that you do not know used your code at the mailbox.

## When its plan ends

A mailbox has a plan, which the relay's operator sets: its size, if it keeps anything, whether the relay forwards for your devices, and when it ends. `nib mailbox list` shows the end, if it has one. Once it ended, the mailbox takes nothing more, and your devices only take from it, so that what it holds still reaches them. A sync says so, and when the relay destroys the mailbox, 30 days later unless its operator says otherwise:

```console
$ nib sync
Synced through your mailbox 5b0c… at relay.example.org:53340: sent nothing, received 3 changes.
Its plan ended 2027-03-01 00:00 UTC: it takes nothing more, and its relay destroys it 2027-03-31 00:00 UTC unless the plan is renewed with nib mailbox renew.
```

The operator renews the plan on the relay, or gives you a link that renews it, which you use on one of your devices:

```console
$ nib mailbox renew 'nibkeep:mailbox/…'
The plan of your mailbox 5b0c… has 50 GiB of storage, forwarding, and ends 2028-03-01 00:00 UTC.
```

It shows the plan as it is afterwards. A link does not change an end that the operator set by hand, such as one that they moved to now: ask them to renew the plan on the relay.

## When it moves

The relay's operator can move your mailbox to another relay, with all it holds. It keeps its ID, and the operator tells you its new place: the relay's endpoint ID, and the host and port of its mailboxes. On one of your devices:

```console
$ nib mailbox move 5b0c --to 86m8kcpyd3z3ozun78mcasx81tt9boffc86pfnibqmww7b1swgpo@relay.example.net:53340
Your mailbox 5b0c… answers at relay.example.net:53340: its records name it there now in Personal, Household.
Left the new records at the old relay too, for your devices that sync only through the mailbox.
```

It checks that the mailbox answers there first. Your other devices, and the members of the spaces that you share through it, sync with it there from their next sync. A space where another admin put your mailbox names the old relay until that admin moves it too, with the same command. If the mailbox counted as a copy, mark it again with `nib mailbox mark --away`, if the new relay is away from home too.

A link that renews the plan works only at the relay that it was made for: after a move, ask for a new one.

## Pair and invite through the relay

A relay that forwards only for the devices that its operator lists refuses a new device. A link to pair a device, or to invite someone to a space, carries a *guest pass* for an hour when its relay also keeps a mailbox that you use: the new device shows the pass to the relay, which then forwards for it. So `nib device pair --link` and `nib space invite --link` work through such a relay without asking its operator first ([Getting started](Getting-started.md#pair-away-from-home)).

## Close it

```sh
nib mailbox close 5b0c
```

It takes the mailbox out of every space that names it, and orders the relay to destroy it, which it does after its wait; `nib mailbox cancel` keeps it until then. Run it on a device that has synced with your others first: a device that still holds a space that names the mailbox cancels the order. In a shared space where you are no longer an admin, ask an admin to take it out first.

What works imperfectly so far is in the [known limits](Known-limits.md#relays).
