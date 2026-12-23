# DOWNLOAD STAGE
FROM rust:1.100-alpine3.25 AS sources

WORKDIR /app

# protoc: mumble-protocol-2x, cmake: opusic-sys (libopus)
RUN apk add --no-cache \
    build-base \
    cmake \
    protoc

# Dependencies are only downloaded and compiled again after changing these files
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs && cargo fetch --locked


# LICENSE STAGE
FROM sources AS licenses

# Released binary, as compiling it takes longer than compiling the bot
RUN set -eu; \
    version=0.9.3; \
    case "$(uname -m)" in \
        x86_64) sum=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 ;; \
        aarch64) sum=eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e ;; \
        *) echo "no cargo-about for $(uname -m)" >&2; exit 1 ;; \
    esac; \
    name="cargo-about-$version-$(uname -m)-unknown-linux-musl"; \
    wget -qO /tmp/about.tar.gz "https://github.com/EmbarkStudios/cargo-about/releases/download/$version/$name.tar.gz"; \
    echo "$sum  /tmp/about.tar.gz" | sha256sum -c; \
    tar -xzf /tmp/about.tar.gz -C /usr/local/bin --strip-components=1 "$name/cargo-about"; \
    rm /tmp/about.tar.gz

COPY LICENSE about.toml about.hbs ./
# cargo-about replaces the combined license of aws-lc by generic texts without the copyright notices, so add the original
RUN set -eu; \
    mkdir /licenses; \
    cp LICENSE /licenses/; \
    cargo about generate --frozen --fail -o /licenses/THIRD-PARTY.txt about.hbs; \
    cp "$CARGO_HOME"/registry/src/*/aws-lc-sys-*/LICENSE /licenses/aws-lc.txt; \
    cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" /licenses/rust-std.html


# BUILD STAGE
FROM sources AS builder

RUN cargo build --release --locked && rm -r src

COPY . .

# whitelist.txt is optional, use the example if there is none
RUN [ -f whitelist.txt ] || cp whitelist-example.txt whitelist.txt

# Cargo compares modification times, and the dummy files above may be newer
RUN touch src/main.rs src/lib.rs && cargo build --release --locked


# RUN STAGE
FROM alpine:3.25 AS runtime

WORKDIR /app

RUN apk add --no-cache \
    ca-certificates \
    ffmpeg \
    yt-dlp \
    yt-dlp-ejs

# config.db and playlists/ are kept in /config
RUN adduser -D -u 1000 rumzic && install -d -o rumzic -g rumzic /config

COPY --from=builder /app/target/release/rumzic /usr/local/bin/
COPY --from=builder /app/whitelist.txt ./
COPY --from=licenses /licenses ./licenses

# Only reachable from outside of the container if the port is published
ENV MUMZIC_DATA_DIR=/config \
    MUMZIC_MEDIA_DB=/library/media.db \
    MUMZIC_WEB=0.0.0.0:8080
VOLUME /config
EXPOSE 8080

USER rumzic

ENTRYPOINT ["rumzic"]
