#!/bin/sh
#
# Start nginx with the proxy socket permissions using Wolfi's BusyBox shell.
set -eu

readonly PROXY_DIR='/run/docker-api'
readonly PROXY_SOCKET="${PROXY_DIR}/docker.sock"
readonly RATE="${DOCKER_PROXY_RATE_PER_SECOND:-10}"
readonly BURST="${DOCKER_PROXY_RATE_BURST:-20}"
readonly METRICS_RATE="${DOCKER_PROXY_METRICS_RATE_PER_SECOND:-2}"
readonly METRICS_BURST="${DOCKER_PROXY_METRICS_RATE_BURST:-1}"
readonly CONFIG='/tmp/nginx.conf'

validate_setting() {
  setting="$1"
  value="$2"
  case "$value" in
    ''|*[!0-9]*) echo "docker-socket-proxy: ${setting} must be a positive integer of up to four digits" >&2; exit 1 ;;
  esac
  if [ "${#value}" -gt 4 ] || [ "$value" -eq 0 ]; then
    echo "docker-socket-proxy: ${setting} must be a positive integer of up to four digits" >&2
    exit 1
  fi
}
validate_setting DOCKER_PROXY_RATE_PER_SECOND "${RATE}"
validate_setting DOCKER_PROXY_RATE_BURST "${BURST}"
validate_setting DOCKER_PROXY_METRICS_RATE_PER_SECOND "${METRICS_RATE}"
validate_setting DOCKER_PROXY_METRICS_RATE_BURST "${METRICS_BURST}"

sed -e "s/\${DOCKER_PROXY_RATE_PER_SECOND}/${RATE}/g" \
    -e "s/\${DOCKER_PROXY_RATE_BURST}/${BURST}/g" \
    -e "s/\${DOCKER_PROXY_METRICS_RATE_PER_SECOND}/${METRICS_RATE}/g" \
    -e "s/\${DOCKER_PROXY_METRICS_RATE_BURST}/${METRICS_BURST}/g" \
    /etc/nginx/nginx.conf > "${CONFIG}"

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
/usr/bin/nginx -c "${CONFIG}" -e stderr -g 'daemon off;' &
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
