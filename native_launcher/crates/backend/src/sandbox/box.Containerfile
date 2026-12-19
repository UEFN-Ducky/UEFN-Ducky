# The image every VM sandbox box starts from. Pinned to the multi-arch
# manifest list (OCI index) so x64 and ARM64 hosts both resolve it.
FROM docker.io/library/debian:stable-slim@sha256:a64d9dbf633e2a2503afac76be521dc25d9b5765150b30d31a3914d4ae969cab
RUN for try in 1 2 3; do apt-get update -o Acquire::Retries=3 && apt-get install -o Acquire::Retries=3 -y --no-install-recommends bash ca-certificates curl git netcat-openbsd procps && break; [ $try = 3 ] && exit 1; sleep 15; done && rm -rf /var/lib/apt/lists/*
WORKDIR /sandbox/work
