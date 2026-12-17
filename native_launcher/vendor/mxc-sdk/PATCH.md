# Ducky's patches to mxc-sdk 1.2.0

This folder is Microsoft's `mxc-sdk` 1.2.0 exactly as published on crates.io
(checksum `9695730d086729b71f47c68f1b16d2589669ead7c425b5cf718ce0d318097230`,
upstream commit `d666552e8d88074f337ac522973341221f5f15cb`, path `src/mxc-sdk`),
plus the changes below. The workspace builds with it through `[patch.crates-io]` in
`native_launcher/Cargo.toml`. Licence: MIT (`license` in `Cargo.toml` and the header
of every source file; the published package holds no separate licence file).

## What changed

Three files, one patch each, every one closing a sandbox escape Ducky's live cases found:

| File | Section below | Closes |
|---|---|---|
| `src/backends/seatbelt/common/profile_builder.rs` | Seatbelt (macOS) | E9 |
| `src/backends/bubblewrap/common/bwrap_command.rs` (commit `3bd78a83f`) | Bubblewrap: traverse-only folders | E03, E06 |
| `src/backends/bubblewrap/common/proxy_network.rs` | Bubblewrap: LAN resolver | name lookups on WSL / LAN resolvers |

An upgrade must carry or replace each one: dropping a file's patch silently reopens its
escape. Check every "Remove when" below.

## Seatbelt: outbound allows addresses, not every Unix socket

`src/backends/seatbelt/common/profile_builder.rs`.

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

This change is Seatbelt only; the bubblewrap changes are below.

## Bubblewrap: folders made only to hold a grant are traverse-only

`src/backends/bubblewrap/common/bwrap_command.rs` (commit `3bd78a83f`, +43/-3): each
folder bubblewrap creates only to hold a grant (`/home`, `/home/<user>`, the sandboxes
folder, a sandbox's own folder) gets `--chmod 0111` after the mounts, so a walled program
can pass through it but can't list it or write in it (Ducky's live escape cases E03 and
E06: the real home and the sandboxes folder were listable and writable). The same commit
takes `SandboxEntry` / `sandbox_layout` out of `cfg(target_os = "linux")`, so Ducky's tests
build those arguments on any OS.

## Bubblewrap: a LAN resolver is pinned to slirp's forwarder too

`src/backends/bubblewrap/common/proxy_network.rs` `resolvers_are_loopback_only`: a
nameserver in a private range (WSL's `10.255.255.254`, a router's `192.168.x.1`) counts
like a loopback one, so the sandbox's `/etc/resolv.conf` points at `10.0.2.3`. Ducky's
walls deny the LAN ranges on the way out (except `10.0.2.3`), so without the pin no name
resolved inside them on such a PC. Test: `a_private_range_resolver_is_pinned`.

## Remove when

This folder (and the `[patch.crates-io]` entry) goes only when a new mxc-sdk needs none
of the three patches. Check each one:

- **Seatbelt:** build a profile with `egress.default: allow` and look for a line that is
  exactly `(allow network-outbound)`. None: upstream fixed it. Ducky's test
  `sandbox::walls::macos::tests::the_profile_allows_outbound_to_addresses_the_resolver_and_the_sandboxs_own_sockets_only`
  fails on any build whose profile has the bare rule.
- **Bubblewrap traverse-only folders:** build the arguments for a grant under
  `/home/<user>/...` and check that `/home`, `/home/<user>`, the sandboxes folder and the
  sandbox's own folder each get `--chmod 0111` (or upstream makes them neither listable nor
  writable some other way). Ducky's test
  `sandbox::walls::linux::tests::nothing_above_a_grant_can_be_listed_or_written` fails
  without it.
- **Bubblewrap LAN resolver:** `resolvers_are_loopback_only` must count a private-range
  nameserver (`10.255.255.254`, `192.168.x.1`) like a loopback one. The vendored test
  `a_private_range_resolver_is_pinned` (in `proxy_network.rs`) shows the rule; carry it
  forward, as upstream has no such test.

Ducky's tests reach SDK internals to check these: `walls/linux.rs` calls
`mxc_sdk::bwrap_common::bwrap_command::build_args`, `walls/macos.rs` calls the Seatbelt
`profile_builder`. A new version that renames or hides them breaks the build before any
test runs: fix the call, never drop the test.

## Unused files kept as published

`assets/mxc-wslc-gateway-aarch64.tar`, `assets/mxc-wslc-gateway-x86_64.tar` and
`build/wslc_common/Microsoft.WSL.Containers.3.0.5.nupkg` are used only by the `wslc`
feature, which Ducky never enables (`crates/backend/Cargo.toml` asks for `mxc-sdk = "=1.2.0"`
with no features). They stay so the folder matches the published crate byte for byte; nothing
builds or ships them.
