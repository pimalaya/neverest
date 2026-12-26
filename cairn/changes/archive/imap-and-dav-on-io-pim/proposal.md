---
cairn: change
id: imap-and-dav-on-io-pim
status: landed
created: 2026-12-25
landed: 2026-12-25
---

# IMAP and DAV on io-pim's bindings

## Why

First two connectors of the-connectors-on-io-pim, the furthest apart.

## What

src/imap and src/dav keep a client each, over an io-pim endpoint: opening, enumeration and bodies by the binding, writes by the library's commands. src/pim.rs serves the bodies from the sync's sinks to both. Their catalogue is built around each command, from the parts src/imap/host.rs and src/dav/host.rs keep.
