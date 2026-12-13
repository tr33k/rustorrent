#!/usr/bin/env bash
# Regenerates the TLS fixtures for tests/https.rs (OpenSSL 3.4 or later). Run from this directory.
# The certificates are dated 2019 on purpose: Apple refuses server certificates issued after 1 July 2019 that
# last longer than 825 days, and these must not expire.
set -euo pipefail
export MSYS_NO_PATHCONV=1 # Git Bash would rewrite "/CN=..." into a path
work=$(mktemp -d ./work.XXXXXX)
from=20190101000000Z
to=21190101000000Z

ca() { # name, common name
    openssl req -x509 -newkey rsa:2048 -nodes -sha256 -keyout "$work/$1.key" -out "$1.pem" -subj "/CN=$2" \
        -not_before $from -not_after $to \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
}
leaf() { # name, issuer, names, expiry
    cat > "$work/ext" <<X
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=$3
X
    openssl req -new -newkey rsa:2048 -nodes -keyout "$work/$1.key" -out "$work/$1.csr" -subj "/CN=leaf"
    local key="$work/$2.key"
    openssl x509 -req -sha256 -in "$work/$1.csr" -CA "$2.pem" -CAkey "$key" -CAcreateserial \
        -CAserial "$work/serial" -not_before $from -not_after "$4" -extfile "$work/ext" -out "$work/$1.pem"
    openssl pkcs12 -export -inkey "$work/$1.key" -in "$work/$1.pem" -certfile "$2.pem" -out "$1.p12" \
        -passout pass:test
}

ca ca "rustorrent test CA"
ca rogue-ca "rustorrent test rogue CA"
openssl x509 -in ca.pem -outform der -out ca.der
good="DNS:localhost,IP:127.0.0.1"
leaf localhost ca "$good" $to
leaf wronghost ca "DNS:other.example" $to
leaf untrusted rogue-ca "$good" $to
leaf expired ca "$good" 20200101000000Z
rm -r "$work"
