# syntax=docker/dockerfile:1.7
# graphrt-router, a small static-ish image (distroless, non root).
#
#   docker build -t graphrt-router .
#   docker run --rm -p 8080:8080 -e ROUTER_SERVICE_TOKENS=change-me graphrt-router
#
# The image listens on 0.0.0.0:8080 and ships the built in routing config at
# /etc/graphrt-router/routing.default.json (point ROUTER_ROUTING_CONFIG at another file to change it).
# All settings are environment variables, see README.md.
ARG RUST_IMAGE=rust:1-bookworm
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian12:nonroot

FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS build
ARG TARGETARCH
WORKDIR /src
# Builds natively on the build machine and cross compiles for arm64 (Fargate ARM64), no emulation.
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu; \
             apt-get update; \
             apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
             rm -rf /var/lib/apt/lists/* ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    echo "$triple" > /triple; \
    rustup target add "$triple"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY config ./config
# The commit goes into the binary (build.rs); graphrt-billing infra/scripts/verify-image.sh checks it.
ARG GIT_SHA=unknown
ENV GRAPHRT_GIT_SHA=${GIT_SHA}
# No cache mount for /src/target on purpose: a build directory shared between builds made cargo reuse the binary
# of another commit (it judges freshness by file times), so an image carried the wrong code under its tag.
# Only the downloads are cached (they are keyed by crate and version).
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git \
    cargo build --release --locked --target "$(cat /triple)" --bin graphrt-router \
 && install -D -m 0755 "target/$(cat /triple)/release/graphrt-router" /out/graphrt-router

FROM ${RUNTIME_IMAGE}
COPY --from=build /out/graphrt-router /usr/local/bin/graphrt-router
COPY config/routing.default.json /etc/graphrt-router/routing.default.json
ENV ROUTER_BIND=0.0.0.0:8080
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/graphrt-router"]
