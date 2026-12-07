# syntax=docker/dockerfile:1
FROM rust:1.100.1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo test --release --locked && cargo build --release --locked && cp target/release/pintt-catch /out-bin

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out-bin /usr/local/bin/pintt-catch
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/pintt-catch"]
