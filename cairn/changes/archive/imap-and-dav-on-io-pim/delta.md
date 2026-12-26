---
cairn: delta
change: imap-and-dav-on-io-pim
---

Target: cairn/spec/sync.md.

## ADDED Requirements

*IMAP and DAV go through io-pim*: folded, see the spec.

## MODIFIED Requirements

*Neverest is an io-free host*: DAV has its own catalogue, and the bodies of both come through io-pim's requests. *A DAV key keeps the segment the server served*: a member never held is keyed escaped.

## REMOVED Requirements

None.
