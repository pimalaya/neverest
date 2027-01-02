//! # Graph contacts
//!
//! The contacts half of [`GraphClient`]: contact folders as collections,
//! contacts as vCards through io-msgraph's `vcard` projection.
//!
//! The delta round lists handles and `changeKey`s only: Graph returns a
//! contact's stash (its UID and every line it has no slot for) only through
//! `$expand` ([`MSGRAPH_CONTACT_STASH_EXPAND`]), which every body read carries,
//! so a card is never projected from a trimmed row and loses no identity.
//!
//! Graph has no conditional write for contacts, so an `If-Match` from the
//! engine is checked against the server's current `changeKey` right before
//! the write: a contact edited on Graph since the last sync is refused, the
//! next run enumerating the edit, as a DAV server's 412 would make it.

use std::{
    collections::VecDeque,
    io::{Read, Write},
};

use anyhow::{Context, Result, bail};
use io_msgraph::v1::{
    client::MsgraphRun,
    rest::users::{
        contact_folders::{MsgraphContactFolder, list::MsgraphContactFolderListParams},
        contacts::{
            MsgraphContact,
            delta::{MsgraphContactDelta, MsgraphContactDeltaResponse},
            vcard::MSGRAPH_CONTACT_STASH_EXPAND,
        },
    },
};
use log::{debug, trace, warn};

use crate::{
    client::{EnumEntry, Enumeration, WrittenItem},
    collection::Collection,
    msgraph::client::{
        GraphClient, chain_not_found, decode_checkpoint, deleted_or_gone, encode_checkpoint,
        is_expired_link,
    },
};

/// The collection id of the default Contacts folder, which the folders
/// endpoint does not list and Graph addresses by omitting the folder segment.
pub const CONTACTS_FOLDER: &str = "contacts";

/// The `$select` of the contacts delta: the handle and the revision, a body
/// being read separately with its stash expanded.
const DELTA_SELECT: &str = "id,changeKey";

/// The contacts a delta page holds at most (`Prefer: odata.maxpagesize`):
/// Graph pages ten by default, and a page of ids and change keys is small.
const CONTACTS_PAGE_SIZE: u32 = 1000;

/// The page size requested when listing contact folders.
const FOLDER_PAGE_SIZE: u32 = 100;

impl GraphClient {
    /// Lists the default Contacts folder and every contact folder at any depth.
    ///
    /// Every page of each listing is read, keyed by folder id, named by
    /// display name: a folder left out would read as deleted.
    pub(super) fn list_contact_folders(&mut self) -> Result<Vec<Collection>> {
        debug!("begin graph contact folder listing");

        let mut walk = ContactFolderWalk::new();
        while let Some(parent) = walk.parents.pop_front() {
            let mut skip = 0;
            loop {
                let params = MsgraphContactFolderListParams {
                    top: Some(FOLDER_PAGE_SIZE),
                    skip: (skip > 0).then_some(skip),
                    ..Default::default()
                };
                let page = match &parent {
                    None => self
                        .op(|client| {
                            client
                                .app
                                .msgraph_contact_folder_list(&mut client.session, &params)
                        })
                        .context("List contact folders error")?,
                    Some(id) => self
                        .op(|client| {
                            client.app.msgraph_contact_child_folder_list(
                                &mut client.session,
                                id,
                                &params,
                            )
                        })
                        .with_context(|| format!("List child folders of {id} error"))?,
                };

                skip += page.value.len() as u32;
                if !walk.fold(&page.value, page.next_link.is_some()) {
                    break;
                }
            }
        }

        debug!("end of graph contact folder listing");
        trace!("contact folders: {}", walk.collections.len());
        Ok(walk.collections)
    }

    /// Enumerates a contact folder through one delta round: handles and
    /// `changeKey`s, the removals of a resumed round as vanished.
    pub(super) fn enumerate_contacts(
        &mut self,
        collection: &str,
        cursor: Option<&[u8]>,
    ) -> Result<Enumeration> {
        let link = cursor.and_then(decode_checkpoint);
        let (rows, fresh, delta_link) = self.contacts_delta_round(collection, link)?;

        let mut items = Vec::new();
        let mut vanished = Vec::new();
        for row in rows {
            if row.contact.id.is_empty() {
                continue;
            }
            if row.removed.is_some() {
                vanished.push(row.contact.id);
            } else {
                items.push(EnumEntry::bare(
                    row.contact.id,
                    Default::default(),
                    row.contact.change_key,
                ));
            }
        }

        Ok(Enumeration {
            items,
            vanished,
            complete: fresh,
            checkpoint: Some(encode_checkpoint(&delta_link)),
            ..Default::default()
        })
    }

    /// Runs one contacts delta round, resuming from the saved link and
    /// falling back to a fresh round on an expired one (HTTP 410).
    fn contacts_delta_round(
        &mut self,
        collection: &str,
        link: Option<String>,
    ) -> Result<(Vec<MsgraphContactDelta>, bool, String)> {
        debug!("begin graph contacts delta round");
        trace!("collection: {collection}, resumed: {}", link.is_some());

        let folder = folder(collection).map(str::to_owned);
        let fresh_round = |client: &mut Self| {
            client
                .op(|graph| {
                    graph.app.msgraph_contact_delta_with_page_size(
                        &mut graph.session,
                        folder.as_deref(),
                        Some(DELTA_SELECT),
                        Some(CONTACTS_PAGE_SIZE),
                    )
                })
                .with_context(|| format!("Start contacts delta of {collection} error"))
        };

        let mut fresh = link.is_none();
        let mut page = match link {
            None => fresh_round(self)?,
            Some(link) => match self.op(|graph| {
                graph.app.msgraph_contact_delta_from_link_with_page_size(
                    &mut graph.session,
                    &link,
                    Some(CONTACTS_PAGE_SIZE),
                )
            }) {
                Ok(page) => page,
                Err(err) if is_expired_link(&err) => {
                    warn!("graph contacts delta link of {collection} expired, restarting");
                    fresh = true;
                    fresh_round(self)?
                }
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context(format!("Resume contacts delta of {collection} error")));
                }
            },
        };

        let mut rows = Vec::new();
        loop {
            let MsgraphContactDeltaResponse {
                value,
                next_link,
                delta_link,
                count: _,
            } = page;
            rows.extend(value);

            if let Some(delta) = delta_link {
                debug!("end of graph contacts delta round");
                trace!("rows: {}", rows.len());
                return Ok((rows, fresh, delta));
            }
            let next = next_link.with_context(|| {
                format!("Contacts delta page of {collection} carries no paging link")
            })?;
            page = self
                .op(|graph| {
                    graph.app.msgraph_contact_delta_from_link_with_page_size(
                        &mut graph.session,
                        &next,
                        Some(CONTACTS_PAGE_SIZE),
                    )
                })
                .with_context(|| format!("Page contacts delta of {collection} error"))?;
        }
    }

    /// Reads one contact with its stash, the only read a projection trusts.
    fn contact(&mut self, id: &str) -> Result<MsgraphContact> {
        self.op(|graph| {
            graph.app.msgraph_contact_get(
                &mut graph.session,
                id,
                Some(MSGRAPH_CONTACT_STASH_EXPAND),
            )
        })
        .with_context(|| format!("Get contact {id} error"))
    }

    /// Streams the vCards of an id set, one read per contact.
    ///
    /// Each is committed with the `changeKey` it was projected from; answers
    /// the contacts Graph answered 404, gone since they were listed.
    pub(super) fn fetch_contacts<S: Write>(
        &mut self,
        ids: &[&str],
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        let mut gone = Vec::new();
        for id in ids {
            let contact = match self.contact(id) {
                Ok(contact) => contact,
                Err(err) if chain_not_found(&err) => {
                    debug!("contact {id} gone before it was read");
                    gone.push(id.to_string());
                    continue;
                }
                Err(err) => return Err(err),
            };
            let mut sink = open(id).with_context(|| format!("Open body sink for {id} error"))?;
            sink.write_all(contact.to_vcard().as_bytes())
                .with_context(|| format!("Store contact {id} error"))?;
            done(id, contact.change_key.as_deref(), sink)
                .with_context(|| format!("Commit contact {id} error"))?;
        }
        Ok(gone)
    }

    /// Streams one contact's vCard into `sink`, returning its `changeKey`.
    pub(super) fn get_contact_stream(
        &mut self,
        id: &str,
        mut sink: impl Write,
    ) -> Result<Option<String>> {
        let contact = self.contact(id)?;
        sink.write_all(contact.to_vcard().as_bytes())
            .with_context(|| format!("Stream contact {id} error"))?;
        Ok(contact.change_key)
    }

    /// Creates a contact from a vCard in a folder.
    ///
    /// The contact is read back with its stash: one whose UID was lost would
    /// come back under an identity minted from its Graph id, a second person,
    /// so it is deleted again and the write refused rather than recorded.
    pub(super) fn add_contact(
        &mut self,
        collection: &str,
        mut source: impl Read,
    ) -> Result<WrittenItem> {
        let vcard = read_vcard(&mut source)?;
        let contact = MsgraphContact::create_from_vcard(&vcard)?;
        let uid = contact.stashed_uid();

        let created = self
            .create(|graph| {
                graph
                    .app
                    .msgraph_contact_create(&mut graph.session, folder(collection), &contact)
            })
            .with_context(|| format!("Create contact in {collection} error"))?;
        let stored = self.contact(&created.id)?;

        if uid.is_some() && stored.stashed_uid() != uid {
            if let Err(err) = self.op(|graph| {
                graph
                    .app
                    .msgraph_contact_delete(&mut graph.session, &created.id)
            }) {
                warn!(
                    "cannot delete contact {} that lost its UID: {err}",
                    created.id
                );
            }
            bail!(
                "Graph did not keep the UID of the contact created in {collection}, \
                 so it would read back as another person"
            );
        }

        Ok(WrittenItem {
            id: stored.id,
            revision: stored.change_key,
        })
    }

    /// Replaces a contact from a vCard, sending only what changed against
    /// the server copy, which also serves the `If-Match` check.
    pub(super) fn update_contact(
        &mut self,
        id: &str,
        mut source: impl Read,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        let vcard = read_vcard(&mut source)?;
        let current = self.contact(id)?;
        check_revision(id, &current, if_match)?;

        let patch = MsgraphContact::update_from_vcard(&vcard, &current.to_vcard())?;
        let updated = self
            .op(|graph| {
                graph
                    .app
                    .msgraph_contact_update(&mut graph.session, id, &patch)
            })
            .with_context(|| format!("Update contact {id} error"))?;

        Ok(updated.change_key)
    }

    /// Deletes a contact, conditionally on `if_match`; one gone from the
    /// server already counts as deleted.
    pub(super) fn delete_contact(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        let deleted = self.delete_contact_once(id, if_match);
        deleted_or_gone(deleted, &format!("contact {id}"))
    }

    fn delete_contact_once(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        if if_match.is_some() {
            let current = self.contact(id)?;
            check_revision(id, &current, if_match)?;
        }

        self.op(|graph| graph.app.msgraph_contact_delete(&mut graph.session, id))
            .with_context(|| format!("Delete contact {id} error"))?;
        Ok(())
    }
}

/// The folder segment of a collection id, `None` for the default folder.
fn folder(collection: &str) -> Option<&str> {
    (collection != CONTACTS_FOLDER).then_some(collection)
}

/// The breadth-first walk of contact folders: the collections listed so far,
/// the default Contacts first, and the folders to descend (`None`: top level).
struct ContactFolderWalk {
    collections: Vec<Collection>,
    parents: VecDeque<Option<String>>,
}

impl ContactFolderWalk {
    /// The walk before any listing: the default folder, the top level to
    /// list.
    fn new() -> Self {
        let default = Collection {
            id: CONTACTS_FOLDER.to_owned(),
            name: String::from("Contacts"),
            total: None,
            unread: None,
            role: Some(String::from("default")),
            takes_tasks: None,
            presentation: None,
        };

        Self {
            collections: vec![default],
            parents: VecDeque::from([None]),
        }
    }

    /// Folds a page of `folders`, each listed then walked; answers whether
    /// a next page follows: the page states a link and holds a folder.
    fn fold(&mut self, folders: &[MsgraphContactFolder], next_link: bool) -> bool {
        for folder in folders {
            push_folder(&mut self.collections, folder);
            if !folder.id.is_empty() {
                self.parents.push_back(Some(folder.id.clone()));
            }
        }

        next_link && !folders.is_empty()
    }
}

/// Appends a listed contact folder, keyed by id, skipping a nameless one.
fn push_folder(collections: &mut Vec<Collection>, folder: &MsgraphContactFolder) {
    if folder.id.is_empty() {
        return;
    }
    collections.push(Collection {
        id: folder.id.clone(),
        name: folder.display_name.clone(),
        total: None,
        unread: None,
        role: None,
        takes_tasks: None,
        presentation: None,
    });
}

/// Reads a whole vCard body as UTF-8 text.
fn read_vcard(source: &mut impl Read) -> Result<String> {
    let mut vcard = String::new();
    source
        .read_to_string(&mut vcard)
        .context("Read the vCard to push to Graph error")?;
    Ok(vcard)
}

/// Refuses a write when the contact moved on Graph since `if_match` was
/// synced, as a DAV server answers 412.
fn check_revision(id: &str, current: &MsgraphContact, if_match: Option<&str>) -> Result<()> {
    match if_match {
        Some(expected) if current.change_key.as_deref() != Some(expected) => bail!(
            "Contact {id} changed on Graph since the last sync, \
             the next run picks the edit up"
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use crate::msgraph::client::contacts::*;

    /// A page of contact folders: `ids`.
    fn folders(ids: &[&str]) -> Vec<MsgraphContactFolder> {
        let value: Vec<_> = ids
            .iter()
            .map(|id| json!({ "id": id, "displayName": id }))
            .collect();
        serde_json::from_value(json!(value)).unwrap()
    }

    /// A folder on a second page, and one three levels down, are the
    /// account's too: left out of the listing, they would read as deleted.
    #[test]
    fn every_page_and_depth_of_contact_folders_is_listed() {
        let mut walk = ContactFolderWalk::new();
        let mut asked = Vec::new();
        let mut pages = vec![
            (folders(&["f1"]), true),
            (folders(&["f2"]), false),
            (folders(&["f1a"]), false),
            (folders(&[]), false),
            (folders(&["f1a1"]), false),
            (folders(&[]), false),
        ]
        .into_iter();

        while let Some(parent) = walk.parents.pop_front() {
            asked.push(parent);
            for (page, next) in pages.by_ref() {
                if !walk.fold(&page, next) {
                    break;
                }
            }
        }

        let listed: BTreeSet<String> = walk.collections.into_iter().map(|f| f.id).collect();
        let all = [CONTACTS_FOLDER, "f1", "f2", "f1a", "f1a1"];
        assert_eq!(listed, all.into_iter().map(String::from).collect());
        let f = |id: &str| Some(String::from(id));
        assert_eq!(asked, [None, f("f1"), f("f2"), f("f1a"), f("f1a1")]);
    }

    /// A page with a link and no folder ends the listing: the link would
    /// answer it again.
    #[test]
    fn an_empty_page_ends_a_listing_whatever_its_link() {
        let mut walk = ContactFolderWalk::new();
        assert!(!walk.fold(&[], true));
        assert!(walk.fold(&folders(&["f1"]), true));
        assert!(!walk.fold(&folders(&["f2"]), false));
    }

    #[test]
    fn the_default_folder_is_addressed_by_omitting_the_segment() {
        assert_eq!(folder(CONTACTS_FOLDER), None);
        assert_eq!(folder("AAMkADc0"), Some("AAMkADc0"));
    }

    #[test]
    fn a_write_against_a_moved_contact_is_refused() {
        let current = MsgraphContact {
            change_key: Some(String::from("v2")),
            ..Default::default()
        };

        assert!(check_revision("c1", &current, Some("v2")).is_ok());
        assert!(check_revision("c1", &current, None).is_ok());
        assert!(check_revision("c1", &current, Some("v1")).is_err());
    }
}
