#!/bin/sh
set -eu

if [ ! -S /var/run/docker.sock ]; then
    echo "docker-socket-proxy: /var/run/docker.sock is not a socket" >&2
    exit 1
fi

mkdir -p /run/docker-api
if [ -e /run/docker-api/docker.sock ] || [ -L /run/docker-api/docker.sock ]; then
    if [ ! -S /run/docker-api/docker.sock ]; then
        echo "docker-socket-proxy: refusing to remove non-socket at socket path" >&2
        exit 1
    fi
    rm -f /run/docker-api/docker.sock
fi
chmod 0710 /run/docker-api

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
    if [ -S /run/docker-api/docker.sock ] && [ "$(stat -c '%u:%g' /run/docker-api/docker.sock)" = "0:10001" ]; then
        chmod 0660 /run/docker-api/docker.sock
        if curl --fail --silent --show-error --max-time 2 --unix-socket /run/docker-api/docker.sock http://localhost/_ping >/dev/null; then
            break
        fi
    fi
    sleep 0.05
    attempts=$((attempts + 1))
done

if [ "$attempts" -ge 100 ]; then
    echo "docker-socket-proxy: socket did not become ready with expected ownership and permissions" >&2
    kill -TERM "$nginx_pid" 2>/dev/null || true
    wait "$nginx_pid" || true
    exit 1
fi

wait "$nginx_pid"
