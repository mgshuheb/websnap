# WebSnap command-line image for CI systems and servers.
#
#   docker build -t websnap .
#   docker run --rm -v "$PWD:/work" -w /work websnap websnap pack dist
#
# The image has no entrypoint so CI systems can run shell scripts in it. It
# contains websnap, the websnap-ci helper, an SSH client and CA certificates.

# Pinned by digest, so a rebuild uses the same compiler and base system;
# the Rust version matches rust-toolchain.toml.
ARG RUST_IMAGE=rust:1.100.1-slim-trixie@sha256:996ea1f6b13cbc7c6af06cca5e109a178aadc9717bfcd58ca64240f9bbc15e7c
ARG BASE_IMAGE=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY benchmarks benchmarks
RUN cargo build --release --locked -p websnap-cli \
 && install -D -m 0755 target/release/websnap /out/websnap

FROM ${BASE_IMAGE}
ARG VERSION=dev
LABEL org.opencontainers.image.title="websnap" \
      org.opencontainers.image.description="Build normally. Ship only what's missing." \
      org.opencontainers.image.source="https://github.com/mgshuheb/websnap" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}"
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-client ca-certificates libnss-wrapper \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/websnap /usr/local/bin/websnap
COPY ci/websnap-ci /usr/local/bin/websnap-ci
# Content store for runs that do not set WEBSNAP_STORE. CI recipes point it
# at a cached directory inside the checkout instead.
ENV WEBSNAP_STORE=/var/cache/websnap
# Writable by any uid: CI systems often run containers as the agent's user.
RUN mkdir -p /var/cache/websnap && chmod 1777 /var/cache/websnap && websnap --version
CMD ["websnap", "--help"]
