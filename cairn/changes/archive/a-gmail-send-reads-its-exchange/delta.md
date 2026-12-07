---
cairn: delta
change: a-gmail-send-reads-its-exchange
---

# Delta

## ADDED Requirements

None.

## MODIFIED Requirements

### Requirement: A send that may have been delivered is never sent again

Its first paragraph: over Gmail `messages.send`, as over Graph `sendMail`, once the request was written whole and flushed and no answer read whole (none, one cut short, one that does not parse), or when 500, 502, 503 or 504 answered; a request that did not go whole (refused before any octet left, a connection that could not be opened, a write that failed) is not taken and stays pending.

## REMOVED Requirements

None.
