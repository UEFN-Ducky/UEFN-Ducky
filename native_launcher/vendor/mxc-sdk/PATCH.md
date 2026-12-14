# Ducky's patch to mxc-sdk 1.2.0

This folder is Microsoft's `mxc-sdk` 1.2.0 exactly as published on crates.io
(checksum `9695730d086729b71f47c68f1b16d2589669ead7c425b5cf718ce0d318097230`,
upstream commit `d666552e8d88074f337ac522973341221f5f15cb`, path `src/mxc-sdk`),
plus one change. The workspace builds with it through `[patch.crates-io]` in
`native_launcher/Cargo.toml`. Licence: MIT (`license` in `Cargo.toml` and the header
of every source file; the published package holds no separate licence file).

## What changed

One file: `src/backends/seatbelt/common/profile_builder.rs`.

Upstream, `write_outbound_allow_rules` (line 527) writes, when
`network.egress.default` is `allow`:

```
(allow network-outbound)
```

Patched, it writes the new `OUTBOUND_ALLOW`:

```
(allow network-outbound (remote ip "*:*"))
(allow network-outbound (literal "/private/var/run/mDNSResponder"))
```

The file's own tests that looked for the bare rule look for the first line instead
(18 string literals, same assertions).

## Why

On macOS a Unix-socket `connect()` is a `network-outbound` operation filtered by the
socket's path. The bare rule has no filter, so it allowed a walled program to connect
to every Unix socket on the Mac: a container engine's API socket, an ssh or gpg agent,
an editor's IPC socket. Found by Ducky's live escape case E9 on GitHub's Macs.

- `(remote ip "*:*")` is every network address, IPv4 and IPv6, and no Unix socket.
- `/private/var/run/mDNSResponder` is the system resolver's socket: without it no
  name lookup works.
- Sockets inside a read-write grant keep working: `write_filesystem_allow` already
  writes `network-bind network-outbound` on each read-write path.
- No other socket is opened. Add one here by name, with the tool that needs it.

Only the Seatbelt backend changes: Windows and Linux compile the same code as upstream.

## Remove when

mxc-sdk ships an outbound allow that does not cover Unix sockets. Check a new
version with: build a profile with `egress.default: allow` and look for a line that
is exactly `(allow network-outbound)`. If there is none, delete this folder and the
`[patch.crates-io]` entry and take the new version. Ducky's test
`sandbox::walls::macos::tests::the_profile_allows_outbound_to_addresses_the_resolver_and_the_sandboxs_own_sockets_only`
fails on any build whose profile has the bare rule.
