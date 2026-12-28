# Minimal container for running keen as a read-only stdio MCP server (Glama / Docker compatible).
FROM alpine:3.21

ARG KEEN_VERSION=v0.8.2

RUN set -eu; \
    apk add --no-cache ca-certificates; \
    apk add --no-cache --virtual .download-deps curl xz; \
    curl -fsSL "https://github.com/bsbofmusic/keen/releases/download/$KEEN_VERSION/keen-cli-installer.sh" -o /tmp/keen-install.sh; \
    KEEN_CLI_UNMANAGED_INSTALL=/usr/local/bin sh /tmp/keen-install.sh; \
    keen --version; \
    rm /tmp/keen-install.sh; \
    apk del .download-deps; \
    mkdir -p /etc/keen /data/vault /data/index; \
    printf '[provider]\nkind = "none"\n\n[reranker]\nenabled = false\n\n[search]\nfull_blood = true\n\n[[collections]]\nname = "vault"\npath = "/data/vault"\ninclude_by_default = true\nembed = false\n' > /etc/keen/config.toml

ENV KEEN_CONFIG=/etc/keen/config.toml \
    KEEN_INDEX_DIR=/data/index

ENTRYPOINT ["/usr/local/bin/keen", "mcp"]
