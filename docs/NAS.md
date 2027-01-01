# Serving a library from a NAS

A NAS at home, or any Linux computer that stays on, can keep a copy of your library and sync with your other devices while nobody is logged in to it. `nibsync --service` does that, as a systemd service. It serves one library. To serve two, run it twice, each on a port of its own.

Nobody types a passphrase on a NAS, so a *key file* unlocks the library there: a file of random text that `nib` makes when the NAS joins. Anyone who can read the key file, or a backup of the NAS's disk that holds it, has the library's keys and can read your data. Only the service's own user may read it. It never unlocks your passwords and other secrets, which a NAS never holds.

This page uses the folder `/var/lib/nibkeep`, a library named `family`, and a computer that already holds the library, called the laptop here. Run the commands on the NAS as an administrator, with `sudo`.

## Install nib and nibsync

Put `nib` and `nibsync` in `/usr/local/bin`. Each [release](https://github.com/nibkeep/nibkeep/releases) has static builds that run on any Linux: `x86_64-unknown-linux-musl` for x86_64, and `aarch64-unknown-linux-musl` for 64-bit ARM, such as many NAS and the Raspberry Pi. Download the archive for the NAS's processor, [check it](Development.md#verifying-a-release), and install both programs. The archive also holds, in `service/`, the files that the steps below use:

```sh
mkdir nibkeep && tar -xzf nibkeep-cli-vX.Y.Z-aarch64-unknown-linux-musl.tar.gz -C nibkeep
sudo install -m 755 nibkeep/nib nibkeep/nibsync /usr/local/bin/
```

For another processor, build them with a current stable [Rust](https://rustup.rs/) toolchain: `cargo install --locked nibkeep-cli`. A NAS that runs containers can run [the image](Development.md#the-image-for-containers) instead.

## Make a user for it

The service runs as a user of its own, `nibkeep`, whose folder holds the library and its key file:

```sh
sudo useradd --system --home-dir /var/lib/nibkeep --shell /usr/sbin/nologin nibkeep
sudo install -d -o nibkeep -g nibkeep -m 700 /var/lib/nibkeep /var/lib/nibkeep/family
```

## Join the library with a key file

With the NAS and the laptop on the same home network, ask for a code on the laptop:

```console
$ nib device pair
On the new device, in the folder for the library, run:

    nib init --join 35-143-454
```

Then join on the NAS, as the user `nibkeep`, adding `--key-file`:

```sh
sudo -u nibkeep -H nib --library /var/lib/nibkeep/family init --join 35-143-454 \
    --device nas --key-file /var/lib/nibkeep/family.key
```

`nib` makes the key file, readable by `nibkeep` alone. It never replaces a file that is there, which might unlock another library.

On the laptop, mark the NAS as an archive node, so that policies count the copies of files that it keeps:

```sh
nib device mark nas --archive
```

## Start the service

Copy [`nibsync@.service`](https://github.com/nibkeep/nibkeep/blob/main/apps/nib/service/nibsync@.service), from the archive's `service/` folder, to `/etc/systemd/system/`. Copy [`nibsync@.conf.example`](https://github.com/nibkeep/nibkeep/blob/main/apps/nib/service/nibsync@.conf.example) to `/etc/nibkeep/family.conf`, and set the library's folder, its key file and its port there. Then start it, now and at every boot:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now nibsync@family
journalctl -u nibsync@family
```

The journal says what it does:

```text
nibsync X.Y.Z serves the library in /var/lib/nibkeep/family.
Syncing the library with your other devices.
Taking connections at UDP port 53300.
```

On the laptop, `nib sync` now syncs with it, and `nib device list` shows it.

The unit lets the service write in `/var/lib/nibkeep` alone. For a library elsewhere, such as on a data disk, add that folder with `sudo systemctl edit nibsync@family`:

```ini
[Service]
ReadWritePaths=/srv/nibkeep
```

## Open the port

The service takes connections on one UDP port, 53300 unless `family.conf` names another, and on no other. If another program has the port, it says so in the journal and ends, and systemd starts it again every 10 seconds until the port is free. If the NAS has a firewall, let in that port, and UDP port 5353 for finding devices at home.

## Reach it from away

At home, your devices find the NAS on the network by themselves. Away from home, they reach it at an address that the NAS states: your router's public address, or a DNS name for it, and the port that the router forwards to the NAS.

1. On the router, forward the service's UDP port to the NAS.
2. Find the router's public address on its status page. If your provider changes it now and then, use a name from a dynamic DNS service that follows it, such as `home.example.org`.
3. State the address on the NAS, as the user `nibkeep`:

   ```sh
   sudo -u nibkeep -H nib --library /var/lib/nibkeep/family \
       --key-file /var/lib/nibkeep/family.key device address home.example.org:53300
   ```

Your devices learn the address as they sync, at home or with another device that has it. On the laptop, `nib sync`, then `nib device list` shows the NAS as reached at that address. Away from home, a device that does not find the NAS on its network connects to it there. Give up to four addresses, such as an IPv4 address and an IPv6 address; `nib device address --clear` takes them away.

Every member of a space that the NAS holds sees the address, and so learns where your home is on the Internet.

## Reach it through a relay

Some providers share one public address among many homes. Their routers forward no port from the Internet: if the address on the router's status page is not the one that websites see, or is in `100.64.0.0/10`, your devices cannot reach the NAS at an address. Give the NAS a relay instead, a server on the Internet that passes on what your devices send it, such as one that `nibrelay` serves on a rented server or at a relative's:

```sh
sudo -u nibkeep -H nib --library /var/lib/nibkeep/family \
    --key-file /var/lib/nibkeep/family.key device address https://relay.example.org
```

Give the relay's port after a colon if it is not 443, such as `https://relay.example.org:8443`. The NAS keeps a connection to the relay, and your devices that do not find it at home connect to it through there. A NAS that has an address too states both, such as `device address home.example.org:53300 https://relay.example.org`, and your devices try both at once. The journal says when the service reached the relay, when the relay does not forward for it, as one that forwards only for the devices that its operator lists, and when it could not reach the relay for 30 seconds, with why if it knows.

The relay passes on what your devices send, sealed between them, and cannot read it. It learns the IP addresses of your devices and of the NAS, which of them talk to each other, when and how much. Choose one that you run, or whose operator you trust with that. Every member of a space that the NAS holds sees the relay too.

A device of yours away from home pairs through the NAS's relay too: `nib device pair --link`, on a device at home, shows a link to it beside the code ([Getting started](Getting-started.md#pair-away-from-home)).

A NAS that is online most of the time syncs your other devices as they come and go. Devices that sync with none that is online, such as a relative's phone in another house, need a mailbox on the relay, where they leave their changes for each other ([Syncing through a mailbox](Mailboxes.md)).

## Stop or update it

`sudo systemctl stop nibsync@family` stops it once the syncs under way end. To update `nib` and `nibsync`, replace both in `/usr/local/bin`, then `sudo systemctl restart nibsync@family`.
