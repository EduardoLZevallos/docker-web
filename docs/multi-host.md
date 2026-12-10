# Multiple Docker hosts

Docker Web can read from a list of named Docker Engines and combines their
containers, networks, and membership edges into one topology. The configured
id is the stable identity for a host; IDs must be unique. When docker_hosts
is omitted or empty, the existing docker_socket_path configuration remains
the single-host connection.

Local socket example:

    docker_hosts:
      - id: nas
        name: NAS
        endpoint: unix:///var/run/docker.sock
        lan_address: 192.168.1.10
        lan_subnets:
          - 192.168.1.0/24

Remote Engines must use mutual TLS:

    docker_hosts:
      - id: build-server
        name: Build server
        endpoint: https://build-server.example.net:2376
        lan_address: 192.168.1.20
        lan_subnets:
          - 192.168.1.0/24
        tls:
          ca_cert: /run/docker-certs/ca.pem
          client_cert: /run/docker-certs/cert.pem
          client_key: /run/docker-certs/key.pem

Mount the certificate directory read-only into the Docker Web container and
restrict access to the private key. Issue a dedicated client certificate for
Docker Web. The application only sends Docker API read operations (list,
inspect, logs, and ping); do not reuse a general administrator credential.
Docker TLS authenticates the client but does not by itself make a Docker API
credential read-only. Deploy an authorization plugin or an enforcing proxy
that allows the read-only API methods and denies mutations.

The host selector filters the combined topology by configured engine. Each
host card reports whether that engine is reachable, its last successful
topology refresh, and configured LAN address/subnets. Published port rows show
the Docker-reported host binding and distinguish wildcard, specific-address,
and loopback bindings. This is Docker metadata: routing and firewall rules
determine actual reachability.

Example Compose mount:

    services:
      docker-web:
        volumes:
          - ./docker-certs:/run/docker-certs:ro

See config/config.yaml for the complete application configuration.
