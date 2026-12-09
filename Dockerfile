# Minimal container for running keen as a read-only stdio MCP server (Glama / Docker compatible).
FROM alpine:3.21

ARG KEEN_VERSION=v0.4.3

RUN apk add --no-cache ca-certificates curl \
    && curl -fsSL "https://github.com/bsbofmusic/keen/releases/download/${KEEN_VERSION}/keen-linux-x86_64" -o /usr/local/bin/keen \
    && curl -fsSL "https://github.com/bsbofmusic/keen/releases/download/${KEEN_VERSION}/keen-linux-x86_64.sha256" -o /tmp/keen.sha256 \
    && (cd /usr/local/bin && awk '{print $1 "  keen"}' /tmp/keen.sha256 | sha256sum -c -) \
    && rm -f /tmp/keen.sha256 \
    && chmod 755 /usr/local/bin/keen \
    && mkdir -p /etc/keen /data/vault /data/index \
    && printf '[provider]\nkind = "none"\n\n[reranker]\nenabled = false\n\n[search]\nfull_blood = true\n\n[[collections]]\nname = "vault"\npath = "/data/vault"\ninclude_by_default = true\nembed = false\n' > /etc/keen/config.toml

ENV KEEN_CONFIG=/etc/keen/config.toml \
    KEEN_INDEX_DIR=/data/index

ENTRYPOINT ["/usr/local/bin/keen", "mcp"]
