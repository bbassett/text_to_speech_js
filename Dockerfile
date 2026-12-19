# ponytail: one cargo build layer, so every code change recompiles the deps (~2-3 min in CI);
# split out a deps-only layer if build time starts to matter
FROM rust:1-slim-trixie AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release

FROM gcr.io/distroless/cc-debian13
# Kamal only deploys images whose service label matches config/deploy.yml
LABEL service="text-to-speech"
COPY --from=build /app/target/release/voicewhip /voicewhip
EXPOSE 3000
CMD ["/voicewhip"]
