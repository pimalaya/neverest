---
cairn: log
change: nothing-goes-that-its-server-never-had
landed: 2026-12-26
---

# Nothing goes that its server never had

The data angle of the audit before the merge found seven ways a run lost something, 1.0.0 having them all. Each has a test that failed on the code before.

- **A collection gone from its server** went from the store with the target of a staged move, whose other half then pushed a plain delete: the last copy of the message. `retire_gone` keeps a collection holding what the server never had (`unshared_items`), exit 3 as for a queued row. The guard is not io-pimdir's `delete_collection`, which drops a collection on a person's request, its server's delete performed.
- **A crossed delete** (`collection.delete = true`) took the items the other endpoint never had, which pimdir SYNC forbids. The remaining side is listed first (`check_crossed_delete`), in a dry run too.
- **UIDs listed before a renumbering** named other messages: each command naming UIDs now compares the `UIDVALIDITY` of its `SELECT` with the listing's, shared by the connections of a pool.
- **A queue that did not drain** was drained by the next run over what this one had pulled: it pulls nothing.
- **A queued folder deletion** ran before the pushes of the same run, among them the server-side moves out of the folder of messages with no body held.
- **Two pages naming one DAV member** were summed, a removal winning over the later write.
- **A body empty in a batch** was stored as the message's, where one read alone was refused.

Left: a pair's `one-way` account whose source allows `collection.delete` still has its source's folder deleted when it is deleted on the target, everything in it being shared; a collection listing holding a row that does not decode, or a refused one, still reads as that collection deleted, which loses no item any more.

Capability moved: sync.
