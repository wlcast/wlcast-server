#!/usr/bin/env sh
# Helper wrapper for BROWSER / xdg-open inside a Seam remote session.
# Routes http(s) links to the local seam-client browser by default, keeping
# localhost and configured --remote-url-domain patterns in the remote browser.
if [ "$#" -lt 1 ] || [ -z "$1" ]; then
    echo "usage: $0 <url>" >&2
    exit 2
fi
exec seam-server --open-url "$1"
