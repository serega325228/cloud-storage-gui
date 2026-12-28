use std::{collections::HashSet, sync::atomic::Ordering};

use anyhow::{Result, ensure};

use super::{Drive, Trail};
use crate::{
    Batch, Display, Page, Panel, Person,
    api::{Client, Node},
    presentation::model,
};

#[derive(Default)]
pub(super) struct Picker {
    sources: Vec<String>,
    parent: Option<String>,
    path: Trail,
    copying: bool,
}

impl Picker {
    fn allows_path(&self, path: &Trail) -> bool {
        !path.0.iter().any(|(id, _)| self.sources.contains(id))
    }

    fn valid(&self) -> bool {
        self.allows_path(&self.path) && (self.copying || self.parent.as_deref() != self.path.id())
    }
}

#[derive(Default)]
struct Outcome {
    succeeded: usize,
    failed: Vec<String>,
    uncertain: usize,
    remaining: Vec<String>,
}

enum Status {
    Succeeded,
    Failed,
    Uncertain,
}

fn run_batch(ids: Vec<String>, mut attempt: impl FnMut(&str) -> Option<Status>) -> Outcome {
    let mut result = Outcome::default();
    let mut iter = ids.into_iter();
    while let Some(id) = iter.next() {
        match attempt(&id) {
            Some(Status::Succeeded) => result.succeeded += 1,
            Some(status) => {
                if matches!(status, Status::Uncertain) {
                    result.uncertain += 1;
                }
                result.failed.push(id);
            }
            None => {
                result.remaining.push(id);
                result.remaining.extend(iter);
                break;
            }
        }
    }
    result
}

impl Drive {
    pub(crate) fn batch(
        &mut self,
        display: &Display,
        operation: Batch,
        ids: Vec<String>,
        drop_target: Option<String>,
    ) -> Result<()> {
        ensure!(
            matches!(self.page, Page::Shared | Page::Files) && !ids.is_empty(),
            "Select items first."
        );
        // Re-read membership before a retry. A lost PATCH response could mean
        // that an item has already left the source folder.
        let mut visible = self.api.list(self.path.id())?;
        let requested: HashSet<_> = ids.iter().map(String::as_str).collect();
        visible.retain(|node| requested.contains(node.id.as_str()));
        ensure!(
            requested.len() == ids.len() && visible.len() == ids.len(),
            "Some items moved or are unavailable. Refresh and review the selection."
        );
        if operation == Batch::Search {
            return self.search_selected(display, visible);
        }
        if operation == Batch::Remove {
            ensure!(
                self.page == Page::Files
                    && visible.iter().all(|node| node.owner_id == self.user
                        && node.parent_id.as_deref() == self.path.id()),
                "Only items you own in this folder can be deleted."
            );
            let mut stop = false;
            let result = run_batch(ids, |id| {
                if stop || !self.api.signed_in() {
                    return None;
                }
                Some(match self.api.delete(id) {
                    Ok(()) => Status::Succeeded,
                    Err(error) if Client::status(&error).is_some_and(|s| s.is_client_error()) => {
                        Status::Failed
                    }
                    Err(_) => {
                        // Do not retry an ambiguous destructive request.
                        stop = true;
                        Status::Uncertain
                    }
                })
            });
            self.selected = None;
            display.update(|ui| ui.set_selected(Default::default()));
            return self.finish_batch(display, result, operation);
        }
        let path = match drop_target.as_deref() {
            None | Some("") => Trail::default(),
            Some("..") if self.path.id().is_some() => self.path.up(),
            Some(target) => {
                let node = self.api.details(target)?;
                ensure!(
                    node.parent_id.as_deref() == self.path.id()
                        && node.owner_id == self.user
                        && node.kind == "folder",
                    "Choose an owned folder in this list."
                );
                self.path.enter(node)
            }
        };
        self.begin_destination(display, operation == Batch::Copy, visible, path)
    }

    pub(super) fn begin_destination(
        &mut self,
        display: &Display,
        copying: bool,
        nodes: Vec<Node>,
        path: Trail,
    ) -> Result<()> {
        ensure!(
            !nodes.is_empty() && (!copying || nodes.len() <= 100),
            "Choose 1–100 shared items to copy."
        );
        let parent = nodes[0].parent_id.clone();
        ensure!(
            nodes.iter().all(|node| node.complete
                && (node.owner_id != self.user) == copying
                && (copying || node.parent_id == parent)),
            "Review the selection. Items must be complete and have the same access."
        );
        self.picker = Picker {
            sources: nodes.into_iter().map(|n| n.id).collect(),
            parent,
            copying,
            path: Trail::default(),
        };
        self.destination(display, path)
    }

    pub(super) fn navigate_destination(
        &mut self,
        display: &Display,
        id: Option<&str>,
    ) -> Result<()> {
        let path = if let Some(id) = id {
            let node = self.api.details(id)?;
            ensure!(
                node.kind == "folder"
                    && node.owner_id == self.user
                    && node.parent_id.as_deref() == self.picker.path.id(),
                "Destination unavailable. Choose another folder."
            );
            self.picker.path.enter(node)
        } else {
            self.picker.path.up()
        };
        self.destination(display, path)
    }

    fn destination(&mut self, display: &Display, path: Trail) -> Result<()> {
        let picker = &mut self.picker;
        ensure!(picker.allows_path(&path), "A folder cannot contain itself.");
        let mut nodes = self.api.list(path.id())?;
        nodes.retain(|n| {
            n.kind == "folder" && n.owner_id == self.user && !picker.sources.contains(&n.id)
        });
        let root = path.id().is_none();
        let name = if root { "My files" } else { path.name() }.to_owned();
        picker.path = path;
        let valid = picker.valid();
        let count = picker.sources.len() as i32;
        let copying = picker.copying;
        display.update(move |ui| {
            ui.set_copying(copying);
            ui.set_source_count(count);
            ui.set_valid_destination(valid);
            ui.set_destination_root(root);
            ui.set_destination(name.into());
            ui.set_destinations(model(nodes.into_iter().map(|n| Person {
                id: n.id.into(),
                name: n.name.into(),
            })));
            ui.set_panel(Panel::Move);
        });
        Ok(())
    }

    pub(crate) fn confirm_destination(
        &mut self,
        display: &Display,
        copy_index: Option<bool>,
    ) -> Result<()> {
        ensure!(
            self.picker.copying == copy_index.is_some(),
            "Review the operation and choose whether to copy search indexes."
        );
        ensure!(
            self.picker.valid() && !self.picker.sources.is_empty(),
            "Choose a different destination."
        );
        let parent = self.picker.path.id().map(str::to_owned);
        if let Some(copy_index) = copy_index {
            self.start_copy(display, self.picker.sources.clone(), parent, copy_index)?;
            self.picker = Picker::default();
            return Ok(());
        }
        // The confirmation sheet can outlive a move from another device.
        // Revalidate the entire displayed lineage, not just its leaf: a
        // previously valid target might now be a descendant of a source.
        let mut expected_parent = None;
        for (id, _) in &self.picker.path.0 {
            let node = self.api.details(id)?;
            ensure!(
                node.id == *id
                    && node.kind == "folder"
                    && node.owner_id == self.user
                    && node.parent_id.as_deref() == expected_parent,
                "The destination moved or is unavailable. Choose it again."
            );
            expected_parent = Some(id.as_str());
        }
        let visible = self.api.list(self.picker.parent.as_deref())?;
        let owned: HashSet<_> = visible
            .iter()
            .filter(|node| {
                node.complete && node.owner_id == self.user && node.parent_id == self.picker.parent
            })
            .map(|node| node.id.as_str())
            .collect();
        ensure!(
            self.picker
                .sources
                .iter()
                .all(|id| owned.contains(id.as_str())),
            "Some items moved or are unavailable. Refresh and review the selection."
        );
        display.update(|ui| ui.set_moving(true));
        let ids = std::mem::take(&mut self.picker.sources);
        let result = run_batch(ids, |id| {
            if display.paused.load(Ordering::Relaxed) || !self.api.signed_in() {
                return None;
            }
            let status = match self.api.move_to(id, parent.as_deref()) {
                Ok(node) if node.id == id && node.parent_id == parent => Status::Succeeded,
                Err(err) if Client::status(&err).is_some_and(|s| s.is_client_error()) => {
                    Status::Failed
                }
                _ => match self.api.details(id) {
                    Ok(node) if node.parent_id == parent => Status::Succeeded,
                    Ok(_) => Status::Failed,
                    Err(_) => Status::Uncertain,
                },
            };
            Some(status)
        });
        self.finish_batch(display, result, Batch::Move)
    }

    fn finish_batch(&mut self, display: &Display, result: Outcome, operation: Batch) -> Result<()> {
        display.update(|ui| {
            ui.set_moving(false);
            ui.set_panel(Panel::None);
        });
        if result.succeeded > 0 || result.uncertain > 0 {
            self.invalidate_search(display);
        }
        let refresh = self.refresh(display);
        let error = !result.failed.is_empty() || !result.remaining.is_empty() || refresh.is_err();
        let mut message = if operation == Batch::Remove && !error {
            format!(
                "Deleted {} {}.",
                result.succeeded,
                if result.succeeded == 1 {
                    "item"
                } else {
                    "items"
                }
            )
        } else {
            let verb = if operation == Batch::Remove {
                "deleted"
            } else {
                "moved"
            };
            format!(
                "{} {verb}, {} failed, {} unattempted.",
                result.succeeded,
                result.failed.len() - result.uncertain,
                result.remaining.len()
            )
        };
        if result.uncertain > 0 {
            message.push_str(&format!(
                " {} unconfirmed. Refresh before retrying.",
                result.uncertain
            ));
        }
        if refresh.is_err() {
            message.push_str(" Refresh failed. Check the folder before retrying.");
        }
        display.update(move |ui| {
            if error && matches!(ui.get_page(), Page::Files | Page::Shared) {
                ui.invoke_mark_ids(model(
                    result
                        .failed
                        .into_iter()
                        .chain(result.remaining)
                        .map(Into::into),
                ));
            }
            ui.set_error(error);
            ui.set_notice(message.into());
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_and_unchanged_parent_are_not_destinations() {
        let mut picker = Picker {
            sources: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        assert!(!picker.valid());
        picker.path.0.push(("b".into(), "B".into()));
        assert!(!picker.valid());
        picker.path.0.push(("child".into(), "C".into()));
        assert!(!picker.valid());
        picker.path.0.remove(0);
        assert!(picker.valid());
        picker.path.0.clear();
        picker.parent = Some("old".into());
        assert!(picker.valid());
    }

    #[test]
    fn partial_move_stops_on_cancel_and_retains_unresolved_ids() {
        let result = run_batch(
            ["moved", "conflict", "revoked", "lost", "cancel", "not sent"]
                .map(String::from)
                .into(),
            |id| match id {
                "moved" => Some(Status::Succeeded),
                "conflict" | "revoked" => Some(Status::Failed),
                "lost" => Some(Status::Uncertain),
                "cancel" => None,
                _ => panic!("sent after cancellation"),
            },
        );
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, ["conflict", "revoked", "lost"]);
        assert_eq!(result.uncertain, 1);
        assert_eq!(result.remaining, ["cancel", "not sent"]);
    }
}
