---
cairn: change
id: the-connectors-on-io-pim
status: active
created: 2026-12-25
---

# The connectors on io-pim's bindings

## Why

Neverest reaches its servers through connectors of its own (about 21,000 lines), which Android copies in part. io-pim's change a-sync-on-endpoints (io-pim cairn/changes/a-sync-on-endpoints) gives the bindings what a sync asks, `PimSync`, so that one code serves both.

## What

Each connector becomes a thin client over an io-pim endpoint: the session, the listing and the bodies come from the binding; the writes stay the library's commands on that session. The merge, the store, the `Client` enum and the pools do not move. The behaviour of v1.0.0 is the reference, bugs included: each connector is compared with it before the old code goes, on requests, reports, stores and servers.

IMAP and DAV landed on 2026-12-25 (archive/imap-and-dav-on-io-pim). Gmail, Microsoft Graph, Google Calendar and Google People wait for pacing in io-http and for the planning of a batch by stored sizes, which the contract does not carry yet.
