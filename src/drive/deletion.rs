use std::collections::HashMap;

use anyhow::{Result, bail, ensure};
use reqwest::StatusCode;

use super::{Drive, text};
use crate::{
    Display, Page, Panel,
    api::{Client, Node},
    presentation::model,
};

pub(crate) struct DeleteRoot {
    pub id: String,
    pub folder: bool,
}

impl DeleteRoot {
    fn from_details(selected: &Node, id: String) -> Result<Self> {
        ensure!(
            selected.id == id && matches!(selected.kind.as_str(), "file" | "folder"),
            "The selected item changed. Open Details again before deleting."
        );
        Ok(Self {
            id,
            folder: selected.kind == "folder",
        })
    }

    fn kind(&self) -> &'static str {
        if self.folder { "folder" } else { "file" }
    }
}

fn matches_listing(roots: &[DeleteRoot], nodes: &[Node], user: &str, parent: Option<&str>) -> bool {
    let mut expected: HashMap<_, _> = roots
        .iter()
        .map(|root| (root.id.as_str(), root.kind()))
        .collect();
    if expected.len() != roots.len() {
        return false;
    }
    for node in nodes {
        if node.owner_id == user
            && node.parent_id.as_deref() == parent
            && let Some(kind) = expected.remove(node.id.as_str())
            && node.kind != kind
        {
            return false;
        }
    }
    expected.is_empty()
}

enum Reply {
    Acknowledged,
    Rejected(StatusCode),
    Unconfirmed,
}

impl Reply {
    fn failed(status: Option<StatusCode>) -> Self {
        match status {
            Some(
                status @ (StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::CONFLICT
                | StatusCode::UNPROCESSABLE_ENTITY
                | StatusCode::TOO_MANY_REQUESTS
                | StatusCode::NOT_IMPLEMENTED),
            ) => Self::Rejected(status),
            _ => Self::Unconfirmed,
        }
    }
}

#[derive(Default)]
struct Outcome {
    deleted: usize,
    failed: usize,
    unconfirmed: bool,
    review: bool,
    upgrade: bool,
    unresolved: Vec<DeleteRoot>,
}

impl Outcome {
    fn unattempted(&self) -> usize {
        self.unresolved.len() - self.failed - usize::from(self.unconfirmed)
    }
}

fn delete_roots(
    roots: Vec<DeleteRoot>,
    mut send: impl FnMut(&DeleteRoot) -> Option<Reply>,
) -> Outcome {
    let mut outcome = Outcome::default();
    let mut remaining = roots.into_iter();
    while let Some(root) = remaining.next() {
        match send(&root) {
            Some(Reply::Acknowledged) => outcome.deleted += 1,
            Some(Reply::Rejected(status)) => {
                outcome.failed += 1;
                outcome.review |= matches!(status, StatusCode::NOT_FOUND | StatusCode::CONFLICT);
                outcome.upgrade |= root.folder
                    && matches!(
                        status,
                        StatusCode::CONFLICT
                            | StatusCode::BAD_REQUEST
                            | StatusCode::METHOD_NOT_ALLOWED
                            | StatusCode::UNPROCESSABLE_ENTITY
                            | StatusCode::NOT_IMPLEMENTED
                    );
                outcome.unresolved.push(root);
            }
            reply @ (Some(Reply::Unconfirmed) | None) => {
                // A lost response might mean the server already deleted this subtree.
                outcome.unconfirmed = reply.is_some();
                outcome.unresolved.push(root);
                outcome.unresolved.extend(remaining);
                break;
            }
        }
    }
    outcome
}

impl Drive {
    pub(super) fn remove_details(&mut self, display: &Display, id: String) -> Result<()> {
        match self
            .selection()
            .and_then(|node| DeleteRoot::from_details(node, id))
        {
            Ok(root) => self.remove_selection(display, vec![root]),
            Err(error) => {
                self.clear_removal(display);
                Err(error)
            }
        }
    }

    pub(crate) fn remove_selection(
        &mut self,
        display: &Display,
        roots: Vec<DeleteRoot>,
    ) -> Result<()> {
        if self.deletion_needs_refresh || self.page != Page::Files || roots.is_empty() {
            display.update(|ui| ui.set_panel(Panel::None));
            if self.deletion_needs_refresh {
                bail!("Refresh the folder before deleting again.");
            }
            bail!("Only items you own in My files can be deleted.");
        }

        let nodes = self.api.list(self.path.id());
        match nodes {
            Err(_) => {
                self.clear_removal(display);
                self.finish_removal(
                    display,
                    Outcome {
                        unresolved: roots,
                        ..Outcome::default()
                    },
                    Some("Could not check the selection. No deletion requests were sent."),
                    false,
                );
            }
            Ok(nodes) if !matches_listing(&roots, &nodes, &self.user, self.path.id()) => {
                self.clear_removal(display);
                self.publish_listing(display, self.page, self.path.clone(), nodes);
                self.finish_removal(
                    display,
                    Outcome {
                        unresolved: roots,
                        ..Outcome::default()
                    },
                    Some(
                        "Some items changed or are unavailable. Review the selection before deleting.",
                    ),
                    true,
                );
            }
            Ok(_) => {
                let outcome = delete_roots(roots, |root| {
                    if !self.api.signed_in() {
                        return None;
                    }
                    let result = if root.folder {
                        self.api.delete_folder(&root.id)
                    } else {
                        self.api.delete(&root.id)
                    };
                    Some(match result {
                        Ok(()) => Reply::Acknowledged,
                        Err(error) => Reply::failed(Client::status(&error)),
                    })
                });
                self.clear_removal(display);
                let refreshed = self.refresh(display).is_ok();
                self.finish_removal(display, outcome, None, refreshed);
            }
        }
        Ok(())
    }

    fn clear_removal(&mut self, display: &Display) {
        self.selected = None;
        self.invalidate_search(display);
        display.update(|ui| {
            ui.set_panel(Panel::None);
            ui.set_selected(Default::default());
            ui.invoke_mark_ids(Default::default());
            text::clear_preview(&ui);
        });
    }

    fn finish_removal(
        &mut self,
        display: &Display,
        outcome: Outcome,
        preflight_error: Option<&'static str>,
        refreshed: bool,
    ) {
        self.deletion_needs_refresh = !refreshed;
        let error = !outcome.unresolved.is_empty() || !refreshed;
        let mut message = if let Some(reason) = preflight_error {
            reason.to_owned()
        } else if outcome.unresolved.is_empty() {
            let item = if outcome.deleted == 1 {
                "item"
            } else {
                "items"
            };
            format!("Deleted {} {item}.", outcome.deleted)
        } else {
            format!(
                "{} deleted, {} failed, {} unattempted.",
                outcome.deleted,
                outcome.failed,
                outcome.unattempted()
            )
        };
        if outcome.unconfirmed {
            message.push_str(
                " One deletion was not confirmed. Check which items remain before trying again.",
            );
        }
        if outcome.review {
            message.push_str(
                " Some items changed or are unavailable. Review the folder before trying again.",
            );
        }
        if outcome.upgrade {
            message.push_str(
                " If this server cannot delete nonempty folders, upgrade it before trying again.",
            );
        }
        if !refreshed {
            message.push_str(" The folder could not be refreshed. Refresh before deleting again.");
        }
        display.update(move |ui| {
            ui.set_deletion_needs_refresh(!refreshed);
            if !outcome.unresolved.is_empty() {
                ui.invoke_mark_ids(model(
                    outcome.unresolved.into_iter().map(|root| root.id.into()),
                ));
            }
            ui.set_error(error);
            ui.set_notice(message.into());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(id: &str, folder: bool) -> DeleteRoot {
        DeleteRoot {
            id: id.into(),
            folder,
        }
    }

    fn node() -> Node {
        Node {
            id: "root".into(),
            owner_id: "me".into(),
            owner_username: None,
            parent_id: Some("parent".into()),
            name: "root".into(),
            kind: "folder".into(),
            size: None,
            folder_size_bytes: None,
            complete: true,
            created_at: String::new(),
            index_method: None,
            index_status: "disabled".into(),
            index_error: None,
        }
    }

    #[test]
    fn deletion_revalidates_frozen_kind_owner_parent_and_distinct_roots() {
        let mut listed = [node()];
        let frozen = [DeleteRoot::from_details(&listed[0], "root".into()).unwrap()];
        assert!(DeleteRoot::from_details(&listed[0], "other".into()).is_err());
        assert!(matches_listing(&frozen, &listed, "me", Some("parent")));
        assert!(!matches_listing(&frozen, &listed, "other", Some("parent")));
        assert!(!matches_listing(&frozen, &listed, "me", None));
        assert!(!matches_listing(&frozen, &[], "me", Some("parent")));
        assert!(!matches_listing(
            &[root("root", true), root("root", true)],
            &listed,
            "me",
            Some("parent")
        ));
        listed[0].kind = "file".into();
        assert!(!matches_listing(&frozen, &listed, "me", Some("parent")));
        let file = [DeleteRoot::from_details(&listed[0], "root".into()).unwrap()];
        assert!(matches_listing(&file, &listed, "me", Some("parent")));
        listed[0].kind = "folder".into();
        assert!(!matches_listing(&file, &listed, "me", Some("parent")));
    }

    #[test]
    fn deletion_stops_after_lost_reply_and_retains_unresolved_roots() {
        for ambiguous in [
            None,
            Some(StatusCode::REQUEST_TIMEOUT),
            Some(StatusCode::BAD_GATEWAY),
        ] {
            let result = delete_roots(
                vec![
                    root("file", false),
                    root("old-server", true),
                    root("lost", true),
                    root("later", false),
                ],
                |root| {
                    Some(match root.id.as_str() {
                        "file" => Reply::Acknowledged,
                        "old-server" => Reply::failed(Some(StatusCode::CONFLICT)),
                        "lost" => Reply::failed(ambiguous),
                        _ => panic!("sent after an unconfirmed deletion"),
                    })
                },
            );
            assert_eq!(result.deleted, 1);
            assert_eq!(result.failed, 1);
            assert!(result.review && result.upgrade && result.unconfirmed);
            assert_eq!(result.unattempted(), 1);
            assert_eq!(
                result
                    .unresolved
                    .iter()
                    .map(|root| root.id.as_str())
                    .collect::<Vec<_>>(),
                ["old-server", "lost", "later"]
            );
        }
    }
}
