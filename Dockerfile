# Minimal container for running keen as a read-only stdio MCP server (Glama / Docker compatible).
FROM alpine:3.21

ARG KEEN_VERSION=v0.5.0
ARG TARGETARCH

RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) arch=x86_64 ;; \
        arm64) arch=aarch64 ;; \
        *) echo "Unsupported Docker architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    apk add --no-cache ca-certificates; \
    apk add --no-cache --virtual .download-deps curl xz; \
    cd /tmp; \
    stem="keen-cli-${arch}-unknown-linux-musl"; \
    archive="$stem.tar.xz"; \
    base="https://github.com/bsbofmusic/keen/releases/download/$KEEN_VERSION"; \
    curl -fsSLO "$base/$archive" -fsSLO "$base/$archive.sha256"; \
    sha256sum -c "$archive.sha256"; \
    tar -xJf "$archive" -C /usr/local/bin --strip-components=1 "$stem/keen"; \
    rm "$archive" "$archive.sha256"; \
    apk del .download-deps; \
    mkdir -p /etc/keen /data/vault /data/index; \
    printf '[provider]\nkind = "none"\n\n[reranker]\nenabled = false\n\n[search]\nfull_blood = true\n\n[[collections]]\nname = "vault"\npath = "/data/vault"\ninclude_by_default = true\nembed = false\n' > /etc/keen/config.toml

ENV KEEN_CONFIG=/etc/keen/config.toml \
    KEEN_INDEX_DIR=/data/index

ENTRYPOINT ["/usr/local/bin/keen", "mcp"]
