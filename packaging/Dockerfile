# Runtime image for an already-built save_audio_stream binary — nothing is
# compiled here. The build context holds that one file, web UI included:
#
#   docker build -f packaging/Dockerfile target/release
#
# The base's glibc has to be at least what the binary needs: the release binaries,
# built on the ubuntu-26.04 runners, need 2.38, and trixie has 2.41. The release
# workflow runs ldd in each image before pushing it, which catches a mismatch.
FROM debian:trixie-slim

LABEL org.opencontainers.image.source=https://github.com/andrewtheguy/save_audio_stream

# ca-certificates for HTTPS stream sources: TLS is rustls, compiled into the
# binary, and it verifies servers against the system CA store. `ldd` on the
# release binary shows only libc, libm and libgcc_s, all in the base image.
#
# tini because save_audio_stream does not install a SIGTERM handler: as PID 1 it
# would inherit the default "ignore" disposition, and `docker stop` would time
# out after 10s and SIGKILL it mid-write. SQLite's WAL wants a cleaner close
# than that.
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates tini \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/save_audio_stream/etc /opt/save_audio_stream/data/recordings

# Config comes from outside — bind-mount it read-only, it holds credentials:
#
#   docker run -p 17000:17000 \
#     -v ./record.toml:/opt/save_audio_stream/etc/record.toml:ro \
#     -v ./credentials.toml:/opt/save_audio_stream/etc/credentials.toml:ro \
#     -v sas-data:/opt/save_audio_stream/data \
#     ghcr.io/andrewtheguy/save_audio_stream:vX.Y.Z record
#
# Passwords can come from the environment instead of the credentials file
# (CRED_POSTGRES_<PROFILE>_PASSWORD — see
# src/credentials.rs), which is usually the better answer in a container.
ENV SAVE_AUDIO_STREAM_CONFIG_DIR=/opt/save_audio_stream/etc \
    SAVE_AUDIO_STREAM_DATA_DIR=/opt/save_audio_stream/data

COPY save_audio_stream /usr/local/bin/save_audio_stream

# Recordings have to outlive the container, so unlike the config directory this
# one is a declared volume.
VOLUME ["/opt/save_audio_stream/data"]

# 17000 record, 18000 receiver.
EXPOSE 17000 18000

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/save_audio_stream"]
CMD ["record"]
