#!/bin/sh
set -eu

raw=${DOCKER_WEB_FRAME_ANCESTORS-}
if [ -z "$raw" ]; then
    printf '%s\n' 'add_header X-Frame-Options DENY always;' > /tmp/frame-headers.conf
else
    if ! LC_ALL=C awk '
        function valid_host(host, parts, n, i) {
            if (length(host) > 253 || host == "") return 0
            n = split(host, parts, ".")
            for (i = 1; i <= n; i++) {
                if (length(parts[i]) < 1 || length(parts[i]) > 63 ||
                    parts[i] !~ /^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?$/) return 0
            }
            return 1
        }
        function ends_in_number(label) {
            return label ~ /^[0-9]+$/ || label ~ /^0[xX][[:xdigit:]]*$/
        }
        BEGIN {
            raw = ENVIRON["DOCKER_WEB_FRAME_ANCESTORS"]
            if (raw ~ /[^A-Za-z0-9.\/: \t-]/ || raw ~ /\n/ || raw ~ /\r/) exit 1
            count = split(raw, origins, /[ \t]+/)
            valid_count = 0
            for (i = 1; i <= count; i++) {
                token = origins[i]
                if (token == "") continue
                if (token !~ /^https:\/\//) exit 1
                token = substr(token, 9)
                if (token ~ /:/) {
                    n = split(token, port_parts, ":")
                    if (n != 2 || port_parts[2] !~ /^[0-9]+$/ ||
                        port_parts[2] + 0 < 1 || port_parts[2] + 0 > 65535) exit 1
                    token = port_parts[1]
                }
                if (!valid_host(token)) exit 1
                n = split(token, host_parts, ".")
                if (ends_in_number(host_parts[n])) exit 1
                origins[++valid_count] = origins[i]
            }
            if (valid_count == 0) exit 1
            printf "add_header Content-Security-Policy \"frame-ancestors"
            for (i = 1; i <= valid_count; i++) printf " %s", origins[i]
            print "\" always;"
        }
    ' > /tmp/frame-headers.conf; then
        echo 'DOCKER_WEB_FRAME_ANCESTORS must be space-separated HTTPS DNS origins with optional valid ports' >&2
        exit 64
    fi
fi
exec /usr/bin/nginx -e stderr -g 'daemon off;' "$@"
