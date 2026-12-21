FROM rust:1.94-slim-trixie AS builder

WORKDIR /usr/src/app

ENV RUSTFLAGS="--cfg fetch_extended_version_info --cfg tokio_unstable"

COPY . .

RUN apt-get update && apt-get install -y \
    build-essential \
    cmake \
    git \
    libssl-dev \
    pkg-config \
    && cargo build --release \
    && cargo build --release --no-default-features --features alternator

# The file system of the image: Debian with its package updates, and the binaries.
FROM debian:trixie-slim AS rootfs

RUN --mount=type=cache,target=/var/cache/apt apt-get update \
    && apt-get upgrade -y \
    && apt-get install -y libssl3 \
    && apt-get autoremove -y \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* /tmp/* /var/tmp/*

COPY --from=builder /usr/src/app/target/release/latte /usr/local/bin/latte
COPY --from=builder /usr/src/app/target/release/latte-alternator /usr/local/bin/latte-alternator

# One layer with that file system. On top of the Debian layer, each file that
# 'apt-get upgrade' replaces is stored twice, in the Debian layer and in its own:
# the older the Debian image, the larger the latte one, by up to 10 MB.
FROM scratch AS production

LABEL org.opencontainers.image.source="https://github.com/scylladb/latte"
LABEL org.label-schema.vcs-url="https://github.com/scylladb/latte"
LABEL org.opencontainers.image.title="ScyllaDB latte benchmarking tool"
LABEL com.scylladb.loader-type="latte"

COPY --from=rootfs / /

# 'scratch' has no PATH; this is the one the Debian image sets.
ENV PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

ENTRYPOINT [ "latte" ]
