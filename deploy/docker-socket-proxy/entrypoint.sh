#!/bin/sh
#
# Start nginx with the proxy socket permissions using Wolfi's BusyBox shell.
set -eu

readonly PROXY_DIR='/run/docker-api'
readonly PROXY_SOCKET="${PROXY_DIR}/docker.sock"

if [ ! -S /var/run/docker.sock ]; then
  echo 'docker-socket-proxy: /var/run/docker.sock is not a socket' >&2
  exit 1
fi

mkdir -p "${PROXY_DIR}"
if [ -e "${PROXY_SOCKET}" ] || [ -L "${PROXY_SOCKET}" ]; then
  if [ ! -S /run/docker-api/docker.sock ]; then
    echo 'docker-socket-proxy: refusing to remove non-socket at proxy path' >&2
    exit 1
  fi
  rm -f "${PROXY_SOCKET}"
fi
chmod 0710 "${PROXY_DIR}"

umask 007
/usr/bin/nginx -e stderr -g 'daemon off;' &
nginx_pid=$!

trap 'kill -TERM "$nginx_pid" 2>/dev/null || true' TERM INT

attempts=0
while [ ! -S /run/docker-api/docker.sock ] && [ "$attempts" -lt 100 ]; do
  sleep 0.05
  attempts=$((attempts + 1))
done

attempts=0
while [ "$attempts" -lt 100 ]; do
  if [ -S "${PROXY_SOCKET}" ] \
    && [ "$(stat -c '%u:%g' "${PROXY_SOCKET}")" = '0:10001' ]; then
    chmod 0660 "${PROXY_SOCKET}"
    if curl --fail --silent --show-error --max-time 2 \
      --unix-socket "${PROXY_SOCKET}" \
      http://localhost/_ping >/dev/null; then
      break
    fi
  fi
  sleep 0.05
  attempts=$((attempts + 1))
done

if [ "$attempts" -ge 100 ]; then
  echo 'docker-socket-proxy: socket readiness or permissions check failed' >&2
  kill -TERM "$nginx_pid" 2>/dev/null || true
  wait "$nginx_pid" || true
  exit 1
fi

wait "$nginx_pid"
