# opencode-sandbox-base — the image agentic-armor's hardcoded container user expects (uid 1001 - must match the server's tmpfs uid=1001 mounts).
# The server runs containers as user `opencode` (uid 1000) with writable
# /workspace/ and /home/opencode/ (the allowed upload/download roots).
# Build: docker build -t opencode-sandbox-base:latest -f docker/sandbox-base.Dockerfile .
FROM alpine:latest
RUN addgroup -g 1001 opencode && \
    adduser -D -u 1001 -G opencode opencode && \
    mkdir -p /workspace /home/opencode && \
    chown -R opencode:opencode /workspace /home/opencode
