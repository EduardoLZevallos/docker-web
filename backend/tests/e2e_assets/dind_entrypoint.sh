#!/bin/sh
#
# Run the private Docker fixture using the upstream image's BusyBox shell.
set -eu

# Docker retains /var/run across restarts but assigns a fresh PID namespace.
# Let the official entry point clear stale daemon PIDs and set up iptables.
# Pass dockerd explicitly to avoid its default TCP listener.
rm -f /e2e/docker.sock

# The daemon creates the socket with restrictive root ownership inside the
# container. The host test process and sibling backend share the bind-mounted
# directory, so make the socket reachable once the daemon has created it.
(
  until [ -S /e2e/docker.sock ]; do
    sleep 0.2
  done
  chmod 666 /e2e/docker.sock
  echo E2E_DOCKER_READY
) &

# Prefer a public pull-through mirror to avoid anonymous Docker Hub rate limits.
# Docker falls back to Docker Hub when the mirror is unavailable.
# IPv6 is enabled only for user-defined networks so dual-stack fixture
# coverage exercises real Docker IPv4/IPv6 attachments and host bindings.
exec /usr/local/bin/dockerd-entrypoint.sh dockerd \
  --host=unix:///e2e/docker.sock \
  --data-root=/var/lib/docker \
  --ipv6 \
  --fixed-cidr-v6=fd00:dead:beef::/64 \
  --registry-mirror=https://mirror.gcr.io
