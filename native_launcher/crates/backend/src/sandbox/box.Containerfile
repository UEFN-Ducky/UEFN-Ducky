# The image every VM sandbox box starts from. Pinned to the multi-arch
# manifest list (OCI index) so x64 and ARM64 hosts both resolve it.
FROM docker.io/library/debian:stable-slim@sha256:09afc6087a444deec19abd798c3329eb75ced50e45e37455e4fe638ef4bc84db
RUN for try in 1 2 3; do apt-get update -o Acquire::Retries=3 && apt-get install -o Acquire::Retries=3 -y --no-install-recommends bash ca-certificates curl git netcat-openbsd openssh-server procps && break; [ $try = 3 ] && exit 1; sleep 15; done && rm -rf /var/lib/apt/lists/* && rm -f /etc/ssh/ssh_host_*
LABEL ducky.box=1
WORKDIR /sandbox/work
