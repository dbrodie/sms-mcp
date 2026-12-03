# syntax=docker/dockerfile:1.7
#
# sms-mcp: headless Phone Link SMS service as an MCP server. See docs/DOCKER.md.

# ---- build ---------------------------------------------------------------------------------
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The engine is a git dependency; crates and the git dep are fetched here (build-time network only).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin sms-mcp \
 && install -D -m 0755 target/release/sms-mcp /out/sms-mcp \
 && strip /out/sms-mcp \
 # Empty volume mount points, owned by the runtime user (distroless "nonroot" = 65532), mode 0700.
 && install -d -m 0700 -o 65532 -g 65532 /out/state /out/data

# ---- runtime -------------------------------------------------------------------------------
# distroless/cc: glibc + libgcc only, no shell, no package manager. No ca-certificates needed:
# all TLS is rustls with the compiled-in webpki-roots (no rustls-native-certs / OpenSSL in the
# dependency graph), and SQLite is bundled.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/sms-mcp /usr/local/bin/sms-mcp
COPY --from=build --chown=65532:65532 /out/state /state
COPY --from=build --chown=65532:65532 /out/data /data
ENV SMS_MCP_STATE_DIR=/state \
    SMS_MCP_DATA_DIR=/data \
    SMS_MCP_DEVICE_NAME=sms-mcp
USER 65532:65532
VOLUME ["/state", "/data"]
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/sms-mcp"]
CMD ["serve"]
