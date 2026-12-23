#!/bin/sh
# Starts/stops a throwaway Mumble server for the ignored tests
set -eu
name=rumzic-test
case "${1:-}" in
start)
    docker run -d --rm --name "$name" \
        -p 127.0.0.1:64799:64738/tcp -p 127.0.0.1:64799:64738/udp \
        -e MUMBLE_SUPERUSER_PASSWORD=supertest \
        -e MUMBLE_CONFIG_SERVERPASSWORD=testpass \
        -e MUMBLE_CONFIG_AUTOBANATTEMPTS=0 \
        "${MUMBLE_IMAGE:-mumblevoip/mumble-server:latest}"
    ;;
stop) docker stop -t 2 "$name" ;;
*)
    echo "usage: $0 start|stop" >&2
    exit 2
    ;;
esac
