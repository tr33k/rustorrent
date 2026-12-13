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
    local name=$1 common_name=$2
    openssl req -x509 -newkey rsa:2048 -nodes -sha256 -keyout "$work/$name.key" -out "$name.pem" -subj "/CN=$common_name" \
        -not_before $from -not_after $to \
        -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
}
leaf() { # name, issuer, names, expiry
    local name=$1 issuer=$2 names=$3 expiry=$4
    cat > "$work/ext" <<X
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=$names
X
    openssl req -new -newkey rsa:2048 -nodes -keyout "$work/$name.key" -out "$work/$name.csr" -subj "/CN=leaf"
    local key="$work/$issuer.key"
    openssl x509 -req -sha256 -in "$work/$name.csr" -CA "$issuer.pem" -CAkey "$key" -CAcreateserial \
        -CAserial "$work/serial" -not_before $from -not_after "$expiry" -extfile "$work/ext" -out "$work/$name.pem"
    openssl pkcs12 -export -inkey "$work/$name.key" -in "$work/$name.pem" -certfile "$issuer.pem" -out "$name.p12" \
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
