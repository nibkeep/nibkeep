# Serving a library from a NAS

A NAS at home, or any Linux computer that stays on, can keep a copy of your library and sync with your other devices while nobody is logged in to it. `nibsync --service` does that, as a systemd service. It serves one library. To serve two, run it twice, each on a port of its own.

Nobody types a passphrase on a NAS, so a *key file* unlocks the library there: a file of random text that `nib` makes when the NAS joins. Anyone who can read the key file, or a backup of the NAS's disk that holds it, has the library's keys and can read your data. Only the service's own user may read it. It never unlocks your passwords and other secrets, which a NAS never holds.

This page uses the folder `/var/lib/nibkeep`, a library named `family`, and a computer that already holds the library, called the laptop here. Run the commands on the NAS as an administrator, with `sudo`.

## Install nib and nibsync

Put `nib` and `nibsync` in `/usr/local/bin`. Each [release](https://github.com/nibkeep/nibkeep/releases) has them built for Linux on x86_64. For another processor, such as the ARM of many NAS, build them with a current stable [Rust](https://rustup.rs/) toolchain:

```sh
cargo install --locked nibkeep-cli
sudo install -m 755 ~/.cargo/bin/nib ~/.cargo/bin/nibsync /usr/local/bin/
```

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

Copy [`nibsync@.service`](https://github.com/nibkeep/nibkeep/blob/main/apps/nib/service/nibsync@.service) to `/etc/systemd/system/`. Copy [`nibsync@.conf.example`](https://github.com/nibkeep/nibkeep/blob/main/apps/nib/service/nibsync@.conf.example) to `/etc/nibkeep/family.conf`, and set the library's folder, its key file and its port there. Then start it, now and at every boot:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now nibsync@family
journalctl -u nibsync@family
```

The journal says what it does:

```text
nibsync 0.3.0 serves the library in /var/lib/nibkeep/family.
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

Forward the same UDP port on your router to the NAS, so that devices away from home can reach it. NibKeep does not sync over the Internet yet: until it does, your devices sync with the NAS at home.

## Stop or update it

`sudo systemctl stop nibsync@family` stops it once the syncs under way end. To update `nib` and `nibsync`, replace both in `/usr/local/bin`, then `sudo systemctl restart nibsync@family`.
