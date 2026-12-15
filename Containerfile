# The images of nibsync, which serves one library from a container, such as on a NAS, and of
# nibrelay, NibKeep's relay (docs/Development.md, Releases). Each is a stage: --target
# nibrelay builds the relay's, and the last stage, nibsync's, is built by default. They take
# the static builds of nib, nibsync and nibrelay, for linux/amd64 from target/image/amd64 and
# for linux/arm64 from target/image/arm64, where the release workflow puts them.
# .dockerignore leaves everything else out of the build.

# The programs need nothing of the system. This base holds only CA certificates, time zones
# and the user nonroot (65532). Dependabot moves the digest when the tag moves.
FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS base

# The relay, which holds no keys. Its volume keeps the certificate from Let's Encrypt, with
# NIBKEEP_RELAY_ACME_CACHE=/data, or holds a certificate's files and a list of devices; and
# the mailboxes, with NIBKEEP_RELAY_MAILBOXES=/data/mailboxes.
FROM base AS nibrelay
ARG TARGETARCH
COPY --chmod=0755 target/image/${TARGETARCH}/nibrelay /usr/local/bin/
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/nibkeep/
COPY --from=base --chown=65532:65532 /home/nonroot /data

LABEL org.opencontainers.image.title="nibrelay" \
	org.opencontainers.image.description="NibKeep's relay, which forwards connections between devices and holds no keys" \
	org.opencontainers.image.source="https://github.com/nibkeep/nibkeep" \
	org.opencontainers.image.licenses="MIT OR Apache-2.0"

# HTTPS, HTTP, QUIC address discovery, and the mailboxes. The user 65532 binds ports 443 and
# 80 where the container's network lets every user bind them, as Docker's does; Podman's
# needs --sysctl net.ipv4.ip_unprivileged_port_start=80.
ENV HOME=/data
VOLUME /data
EXPOSE 443/tcp 80/tcp 7842/udp 53340/udp
USER 65532:65532
WORKDIR /data
ENTRYPOINT ["nibrelay"]

FROM base AS nibsync
ARG TARGETARCH
COPY --chmod=0755 target/image/${TARGETARCH}/nib target/image/${TARGETARCH}/nibsync /usr/local/bin/
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/nibkeep/
# The volume, owned by the user that runs the programs, so that a new volume is theirs too.
# The user's empty home is copied, as the base has no shell to make a folder with.
COPY --from=base --chown=65532:65532 /home/nonroot /data

LABEL org.opencontainers.image.title="nibsync" \
	org.opencontainers.image.description="NibKeep's nibsync, which serves one library from a container" \
	org.opencontainers.image.source="https://github.com/nibkeep/nibkeep" \
	org.opencontainers.image.licenses="MIT OR Apache-2.0"

# The library, the file whose key unlocks it, and the UDP port that it takes calls on. The
# home folder is the volume too, so that it is writable by whichever user runs the image.
ENV NIBKEEP_LIBRARY=/data/library \
	NIBKEEP_KEY_FILE=/data/key \
	NIBKEEP_PORT=53300 \
	HOME=/data
VOLUME /data
EXPOSE 53300/udp
USER 65532:65532
WORKDIR /data
ENTRYPOINT ["nibsync", "--service"]
