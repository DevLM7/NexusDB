FROM rust:1.100-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p nexus

FROM debian:bookworm-slim
RUN groupadd --system --gid 10001 nexus \
    && useradd --system --uid 10001 --gid nexus --home-dir /data nexus \
    && install -d -m 0700 -o nexus -g nexus /data
COPY --from=build /src/target/release/nexus /usr/local/bin/nexus
ENV NEXUS_DB=/data/main.nexus
EXPOSE 7432
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/nexus"]
CMD ["server", "start"]
