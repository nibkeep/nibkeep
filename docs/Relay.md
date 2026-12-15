# Running a relay

A relay forwards connections between your devices when they cannot reach each other directly: a NAS behind a router that forwards no port, a laptop or a phone away from home. `nibrelay` is NibKeep's relay. It runs on a server that has a public IP address and a DNS name, such as a small virtual server, and serves any number of devices and libraries.

The relay holds no keys and opens no library. What your devices send through it is sealed between them, so it cannot read your data, and taking it over gives nobody your keys. It still sees which devices talk, from where and how much (below).

This page uses the name `relay.example.org` and a Linux server with systemd. Run the commands there as an administrator, with `sudo`.

## Install nibrelay

Put `nibrelay` in `/usr/local/bin`. Each [release](https://github.com/nibkeep/nibkeep/releases) has static builds that run on any Linux: `nibrelay-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz` for x86_64, and `nibrelay-vX.Y.Z-aarch64-unknown-linux-musl.tar.gz` for 64-bit ARM. Download the archive for the server's processor, [check it](Development.md#verifying-a-release), and install the program. The archive also holds, in `service/`, the files that the steps below use:

```sh
mkdir nibrelay && tar -xzf nibrelay-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz -C nibrelay
sudo install -m 755 nibrelay/nibrelay /usr/local/bin/
```

For another processor, build it with a current stable [Rust](https://rustup.rs/) toolchain: `cargo install --locked nibkeep-relay-cli`. A server that runs containers can run [the image](#in-a-container) instead.

The relay runs as a user of its own, `nibrelay`, which the steps below give its files:

```sh
sudo useradd --system --home-dir /var/lib/nibrelay --shell /usr/sbin/nologin nibrelay
```

## Give it a name

Devices reach the relay by a DNS name, which its certificate names. Point the name at the server's public addresses: an `A` record for its IPv4 address, and an `AAAA` record for its IPv6 address if it has one. An IP address alone does not do, as no certificate that devices trust names one.

## Open the ports

| Port | What for |
| --- | --- |
| TCP 443 | HTTPS, which carries the relay's connections, and Let's Encrypt's check of the name |
| TCP 80 | HTTP, which answers the devices' checks for captive portals |
| UDP 7842 | QUIC address discovery, which tells a device the address it comes from, so that two devices can try to connect directly |

Let the three in through the server's firewall and the hosting provider's. The relay takes them at every address of IPv6 and IPv4; on a server whose IPv6 is turned off, set `NIBKEEP_RELAY_LISTEN=0.0.0.0` for IPv4 alone. `--https-port`, `--http-port` and `--quic-port` change them, but Let's Encrypt checks the name at port 443 alone, and devices look for address discovery at 7842 alone. With another HTTPS port, the relay's URL names it, such as `https://relay.example.org:8443`, and its certificate comes from files (below).

## Choose its certificate

**From Let's Encrypt,** when `NIBKEEP_RELAY_ACME_CACHE` names a folder, as the [example settings](#start-the-service) do: `/var/lib/nibrelay`, the unit's state folder. The relay asks for a certificate when it first starts, by a check on port 443 that Let's Encrypt makes, and renews it before it expires. It keeps the certificate and its account at Let's Encrypt in that folder, so that a restart asks for no new one. Without the folder, or the files below, the relay does not start. Let's Encrypt limits how many certificates a name gets in a week: to try a setup first, set `NIBKEEP_RELAY_ACME_STAGING=true`, which takes one from Let's Encrypt's staging environment that no device trusts. Remove the setting once the relay gets one; the folder keeps the two apart.

**From files,** when another tool, such as Certbot, renews the certificate: `NIBKEEP_RELAY_CERTIFICATE` names the file of the certificate in PEM, followed by those that issued it, and `NIBKEEP_RELAY_KEY` the file of its private key. The relay reads both every 2 seconds. Once they have changed, it serves the new certificate when both have stayed the same for one look more, so that one caught while it is written is not served, and its key matches it; until then, it serves the one it had, and the journal says why. Leave out `NIBKEEP_RELAY_ACME_CACHE` then: the relay takes its certificate from one place, and ends at once if given both. The user `nibrelay` must be able to read both files. With Certbot, make a folder for them, and a hook that Certbot runs after each renewal copies them there, as `/etc/letsencrypt/renewal-hooks/deploy/nibrelay`:

```sh
sudo install -d -g nibrelay -m 750 /etc/nibkeep/relay
```

```sh
#!/bin/sh
install -m 640 -g nibrelay "$RENEWED_LINEAGE/fullchain.pem" "$RENEWED_LINEAGE/privkey.pem" /etc/nibkeep/relay/
```

## Choose whom it forwards for

**Open,** by default: the relay forwards for every device that connects, each connection up to 1024 KiB each second, which `NIBKEEP_RELAY_RATE` changes. Anyone who learns its name can use it, as a device's key costs nothing to make, so an open relay may carry strangers' traffic, at that rate each.

**Listed:** the relay forwards only for the devices that a file lists, with no limit on their rate unless `NIBKEEP_RELAY_RATE` sets one. Set `NIBKEEP_RELAY_ACCESS=listed` and `NIBKEEP_RELAY_LIST=/etc/nibkeep/relay.list`. The list names a device by its endpoint ID in z-base-32, one on each line, as the links that a device shows to pair a device or invite someone name it (`nibkeep:pair/ENDPOINT?…`). `nib device list` shows the endpoint ID of the device it runs on, after the list of devices, and `nib device list --json` gives that of each of your devices, as `endpoint`. A `#` begins a comment:

```text
# The NAS at home
rdsctha8183zxkxm18bkwsymumerhp3zazu6r89cqaeen9c6mqdo
# Anna's phone
t43m8t6eokkjew59qcdctqgamu9bfsuy6po46r9tc4xwkwyi5ryo
```

List every device that uses the relay: the one whose addresses name it, and every device that reaches that one through it. A device that joins a space through a link that names the relay, with `nib space join`, does so from the library it already has, whose endpoint ID `nib device list` shows there: list it first. A new device that pairs through such a link has no endpoint ID until it is paired, so a listed relay refuses it: pair it at home, or through an open relay ([known limits](Known-limits.md#relays)). The relay takes the list again once it has changed and stayed the same for 2 seconds, so that a list caught while it is written is not taken, and then disconnects the devices taken off it; one that it admitted a moment before can stay connected until its connection ends, so restart the relay after taking a device off to be sure ([known limits](Known-limits.md#relays)). A list that it cannot read leaves the devices it listed before, and the journal says which line is wrong. The relay does not start without a list that reads.

## Start the service

Copy [`nibrelay.service`](https://github.com/nibkeep/nibkeep/blob/main/apps/nibrelay/service/nibrelay.service), from the archive's `service/` folder, to `/etc/systemd/system/`. Copy [`nibrelay.conf.example`](https://github.com/nibkeep/nibkeep/blob/main/apps/nibrelay/service/nibrelay.conf.example) to `/etc/nibkeep/relay.conf`, and set the relay's name, its certificate and whom it forwards for there. Then start it, now and at every boot:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now nibrelay
journalctl -u nibrelay
```

The journal says what it does:

```text
nibrelay 0.3.0 forwards for every device, each connection up to 1024 KiB each second.
It gets its certificate for relay.example.org from https://acme-v02.api.letsencrypt.org/directory, and keeps it in /var/lib/nibrelay.
Taking connections for https://relay.example.org: HTTPS at [::]:443, HTTP at [::]:80, QUIC at [::]:7842.
```

Lines that begin with `Certificate` tell how getting the certificate goes. The relay's URL, `https://relay.example.org`, is what your devices state to be reached through it ([sync specification](spec/sync.md#1-connections)): `nib device address https://relay.example.org`, on a device that the others cannot reach directly, such as [a NAS at home](NAS.md#reach-it-through-a-relay), and they reach it through the relay.

The unit runs the relay with a sandbox: it may bind ports 80 and 443 and do nothing else that needs root, write only in `/var/lib/nibrelay`, and keep up to 65,536 files open, about one for each device connected. A failure, such as a port that another program has, starts it again every 10 seconds. Settings that do not hold, or files that they name and that it cannot read, end it with status 2, and it stays stopped: the journal says why. Fix them, then `sudo systemctl restart nibrelay`.

## What the relay sees

- **Who talks to whom.** Each device that connects names itself by its endpoint ID, and the relay sees which device sends to which, from which IP addresses, when and how much. An endpoint ID names no person, but whoever holds a library that lists the device can tell which device it is.
- **Never what they send.** Devices encrypt their connections end to end, with a key exchange against quantum computers, and the relay holds no key that opens them.
- **What it keeps.** It keeps nothing on disk but its certificate and its account at Let's Encrypt, and no record of connections. Its journal leaves out what iroh tells of single connections, which names devices and their addresses: it names a device when a listed relay refuses one, at most once each 10 seconds with a count of the others, and otherwise only in a rare warning of a failure. Every other warning or error from iroh comes at most once each 10 seconds from each place in its code, with a count of those held back, so that strangers cannot fill the journal.
- **Address discovery answers anyone,** as it tells only the address a packet comes from.

## In a container

A release also publishes an image that runs `nibrelay`, for `linux/amd64` and `linux/arm64`: `ghcr.io/nibkeep/nibrelay:X.Y.Z`. It runs as the user 65532, not as root, and keeps its certificate in the volume `/data`:

```sh
docker run -d --name nibrelay --restart unless-stopped \
  -p 443:443 -p 80:80 -p 7842:7842/udp -v nibrelay:/data \
  -e NIBKEEP_RELAY_HOST=relay.example.org -e NIBKEEP_RELAY_ACME_CACHE=/data \
  ghcr.io/nibkeep/nibrelay:X.Y.Z
```

Docker lets every user in a container bind ports 80 and 443. Podman does not: add `--sysctl net.ipv4.ip_unprivileged_port_start=80`, and run it as root, as a user's Podman cannot publish those ports. The variables are those of `relay.conf`; files of a certificate or a list go in through a volume.

## Stop or update it

`sudo systemctl stop nibrelay` stops it, and your devices reach each other at their addresses alone until it is back. To update it, replace `/usr/local/bin/nibrelay`, then `sudo systemctl restart nibrelay`; devices connect again by themselves.
