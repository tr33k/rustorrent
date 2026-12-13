# Security

rustorrent parses untrusted input from the network (bencode, peer messages, tracker and DHT replies, `.torrent` and
magnet data) and writes files from it, so malformed input is a security matter here, not just a bug.

## Reporting

Please **do not open a public issue** for a vulnerability. Use the private vulnerability reporting of the repository's
hosting platform (a private security advisory), or contact the maintainers privately, and include a reproducer if you can.
You should get an acknowledgement; fixes are released with a changelog entry and credit if you want it.

## What is defended on purpose

* Path traversal and absolute paths in `.torrent` file lists are rejected (`metainfo`).
* The bencode decoder is depth-limited and strict about integers; wire frames and extension payloads have size caps.
* Peer exchange lists, DHT replies and tracker replies are decoded defensively and capped.
* HTTPS trackers verify the certificate chain, its validity dates and the host name, always; a request is not sent over a
  connection that failed verification. A custom CA is *added* to the system roots, never a replacement for verification.
* Files are limited to the download folder, under names that cannot be confused with devices or each other.
* What one peer or one address can make the engine hold is bounded: request batches, stalled writes and accepted
  connections per address.
* Text from torrents, trackers, DHT nodes and routers is stripped of terminal control codes and direction overrides.
* Trackers on this machine or its link are only ever asked to announce, and web seeds there are refused.
* Behind a proxy, names are resolved by the proxy, and whatever cannot go through it is off rather than direct.
* Local discovery ignores announcements from addresses outside private and link-local ranges.
* Web seed data is checked against the torrent's hashes like any peer's.
* The crate contains no `unsafe` code.

## What is not

There has been no independent audit and no coverage-guided fuzzing. Peer encryption (MSE/PE) is obfuscation: it
authenticates nobody and does not hide your address. The DHT does not bind node ids to IPs (BEP 42), so it is exposed
to the usual Sybil-style attacks, and it has no rate limit. The **Security** section of the README lists the other
accepted risks.
