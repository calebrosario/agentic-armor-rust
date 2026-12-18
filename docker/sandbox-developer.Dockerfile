FROM alpine:latest
RUN addgroup -g 1001 opencode && \
    adduser -D -u 1001 -G opencode opencode && \
    apk add --no-cache ca-certificates git curl openssh-client python3 nodejs npm build-base && \
    mkdir -p /workspace /home/opencode && \
    chown -R opencode:opencode /workspace /home/opencode
