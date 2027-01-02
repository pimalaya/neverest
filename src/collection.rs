//! # Collection
//!
//! The collection shape shared across all protocols and kinds. Each adapter
//! keeps its own protocol vocabulary behind the seam (an IMAP mailbox stays
//! a mailbox) and converts at the edge.

use serde::{Deserialize, Serialize};

/// A collection of items: a mailbox, an address book, a calendar.
///
/// Strict least-common-denominator: protocol-specific data (IMAP delimiter
/// and SPECIAL-USE, JMAP rights, DAV privileges) is absent; only the role it
/// states, in a protocol-neutral vocabulary, is kept.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    /// Backend-specific identifier: a JMAP id, a DAV href, the name on IMAP.
    pub id: String,
    /// Human-readable collection name.
    pub name: String,
    /// Total number of items; `None` when not asked or not cheap to answer.
    #[serde(default)]
    pub total: Option<u64>,
    /// Number of unread items, when the caller requested counts.
    ///
    /// `None` when not asked, not cheap to answer, or the kind has no
    /// notion of unread (every kind but mail).
    #[serde(default)]
    pub unread: Option<u64>,
    /// What the server states the collection is for (pimdir STORAGE §14).
    ///
    /// A mail role (`inbox`, `sent`, `drafts`, `trash`, `junk`, `archive`,
    /// `all`, `flagged`, `important`), or `default` for the calendar or
    /// address book a new item goes to; never guessed from a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Whether the server states the collection takes tasks (VTODO).
    ///
    /// A CalDAV calendar's `supported-calendar-component-set` (RFC 4791
    /// §5.2.3) naming `VTODO` or not. `None` where no set is stated, which
    /// takes any component, and for every other backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takes_tasks: Option<bool>,
    /// Backend-reported collection presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<CollectionPresentation>,
}

/// 集合展示信息
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionPresentation {
    /// 集合颜色
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// 集合描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
