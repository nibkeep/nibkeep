# The image of nibsync, which serves one library from a container, such as on a NAS
# (docs/Development.md, Releases). It takes the static builds of nib and nibsync, for
# linux/amd64 from target/image/amd64 and for linux/arm64 from target/image/arm64, where the
# release workflow puts them. .dockerignore leaves everything else out of the build.

# The programs need nothing of the system. This base holds only CA certificates, time zones
# and the user nonroot (65532). Dependabot moves the digest when the tag moves.
FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS base

FROM base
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
