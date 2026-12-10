#!/bin/sh
#
# Run the private Docker fixture using the upstream image's BusyBox shell.
set -eu

# Docker retains /var/run across restarts but assigns a fresh PID namespace.
# Let the official entry point clear stale daemon PIDs and set up iptables.
# Pass dockerd explicitly to avoid its default TCP listener.
SOCKET_NAME=${E2E_SOCKET_NAME:-docker.sock}
rm -f "/e2e/${SOCKET_NAME}"

# The daemon creates and initializes the socket itself. Wait until its API is
# answering before setting final permissions, so dockerd cannot overwrite them.
: "${E2E_SOCKET_OWNER:?E2E_SOCKET_OWNER must name the host test user as uid:gid}"

(
  until [ -S "/e2e/${SOCKET_NAME}" ] && docker --host "unix:///e2e/${SOCKET_NAME}" info >/dev/null 2>&1; do
    sleep 0.2
  done
  # Give it to the user that runs the host test process and sibling backend
  # container, and prevent other local users controlling the privileged daemon.
  chown "${E2E_SOCKET_OWNER}" "/e2e/${SOCKET_NAME}"
  chmod 0600 "/e2e/${SOCKET_NAME}"
  echo E2E_DOCKER_READY
) &

# Prefer a public pull-through mirror to avoid anonymous Docker Hub rate limits.
# Docker falls back to Docker Hub when the mirror is unavailable.
# IPv6 is enabled only for user-defined networks so dual-stack fixture
# coverage exercises real Docker IPv4/IPv6 attachments and host bindings.
exec /usr/local/bin/dockerd-entrypoint.sh dockerd \
  --host="unix:///e2e/${SOCKET_NAME}" \
  --data-root=/var/lib/docker \
  --ipv6 \
  --fixed-cidr-v6=fd00:dead:beef::/64 \
  --registry-mirror=https://mirror.gcr.io
