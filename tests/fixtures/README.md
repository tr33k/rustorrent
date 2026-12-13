Test-only TLS fixtures for tests/https.rs. The keys here protect nothing: they were generated for the tests and are published with the source. Never trust `ca.pem` anywhere.

- `ca.pem` / `ca.der` - the CA the tests trust (the same certificate in both encodings)
- `localhost.p12` - valid server certificate for `localhost` / 127.0.0.1, signed by `ca.pem`
- `wronghost.p12` - signed by `ca.pem` but only valid for `other.example`
- `untrusted.p12` - valid for `localhost` but signed by `rogue-ca.pem`, which the tests do not trust
- `expired.p12` - signed by `ca.pem`, valid for `localhost`, but expired in January 2020

PKCS#12 password for all of them: `test`. Valid until 2119, except `expired.p12`.
Regenerate them with `make_certs.sh`.
