use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use slint::{Model, ModelRc, SharedString, VecModel};

use super::{Drive, Trail};
use crate::{
    Action, Display, Exchange, Location, Page, Panel, Ui,
    api::{Client, Node, SourceLimit, Turn},
    presentation::Groups,
};

#[derive(Default)]
pub(super) struct Scopes {
    search: Search,
    chat_file: Option<String>,
    picker: Option<Picker>,
    continuation: Option<Continuation>,
}

struct Continuation {
    query: String,
    limit: SourceLimit,
    cursor: String,
}

// Even a single marked location is a scoped search, not the legacy file action.
#[derive(Default)]
enum Search {
    #[default]
    All,
    File(Location),
    Marked(Vec<Location>),
}

impl Search {
    fn locations(&self) -> &[Location] {
        match self {
            Self::All => &[],
            Self::File(file) => std::slice::from_ref(file),
            Self::Marked(items) => items,
        }
    }

    fn summary(&self) -> SharedString {
        match self.locations() {
            [] => SharedString::default(),
            [item] => item.name.clone(),
            items => format!("{} locations", items.len()).into(),
        }
    }

    fn draft(&self) -> Picker {
        Picker {
            chosen: self.locations().to_vec(),
            browser: None,
        }
    }
}

struct Picker {
    chosen: Vec<Location>,
    browser: Option<Browser>,
}

struct Browser {
    shared: bool,
    trail: Trail,
    rows: Vec<Location>,
}

fn path_label(shared: bool, trail: &Trail) -> String {
    let mut path = String::from(if shared { "Shared with me" } else { "My files" });
    for (_, name) in &trail.0 {
        path.push_str(" / ");
        path.push_str(name);
    }
    path
}

fn location(node: Node, user: &str, path: &SharedString, marked: bool) -> Location {
    // Two identically named direct grants can even have the same owner. Do not
    // follow their parent IDs: the parent may not be visible to this account.
    let detail = if node.owner_id == user {
        path.clone()
    } else {
        let owner = node
            .owner_username
            .as_deref()
            .unwrap_or("Owner unavailable");
        format!("{path} · {owner} · Item {:.8}", node.id).into()
    };
    Location {
        id: node.id.into(),
        name: node.name.into(),
        folder: node.kind == "folder",
        detail,
        marked,
    }
}

fn validate(items: &[Location]) -> Result<()> {
    ensure!((1..=100).contains(&items.len()), "Choose 1–100 locations.");
    for (index, item) in items.iter().enumerate() {
        ensure!(
            !item.id.is_empty() && !items[..index].iter().any(|other| other.id == item.id),
            "Choose distinct locations."
        );
    }
    Ok(())
}

impl Picker {
    fn navigate(&self, action: Action, id: &str) -> Result<Option<(bool, Trail)>> {
        match action {
            Action::ScopeHome => Ok(None),
            Action::ScopeFiles | Action::ScopeShared => {
                Ok(Some((action == Action::ScopeShared, Trail::default())))
            }
            Action::ScopeUp | Action::ScopeOpen => {
                let browser = self.browser.as_ref().context("Choose a location first.")?;
                if action == Action::ScopeUp {
                    return Ok(browser
                        .trail
                        .id()
                        .map(|_| (browser.shared, browser.trail.up())));
                }
                let folder = browser
                    .rows
                    .iter()
                    .find(|row| row.id == id && row.folder)
                    .context("Choose a visible folder.")?;
                let mut trail = browser.trail.clone();
                trail
                    .0
                    .push((folder.id.to_string(), folder.name.to_string()));
                Ok(Some((browser.shared, trail)))
            }
            _ => unreachable!(),
        }
    }

    fn browse(
        &mut self,
        shared: bool,
        trail: Trail,
        mut nodes: Vec<Node>,
        user: &str,
    ) -> SharedString {
        if trail.id().is_none() {
            nodes.retain(|node| (node.owner_id != user) == shared);
        }
        nodes.sort_by_key(|node| node.kind != "folder");
        let path: SharedString = path_label(shared, &trail).into();
        let rows = nodes
            .into_iter()
            .map(|node| {
                let marked = self.chosen.iter().any(|item| item.id == node.id.as_str());
                location(node, user, &path, marked)
            })
            .collect();
        self.browser = Some(Browser {
            shared,
            trail,
            rows,
        });
        path
    }

    fn remove(&mut self, id: &str) -> Result<()> {
        let index = self
            .chosen
            .iter()
            .position(|item| item.id == id)
            .context("Location is no longer selected.")?;
        self.chosen.remove(index);
        Ok(())
    }

    fn toggle(&mut self, id: &str) -> Result<(usize, Location)> {
        let browser = self.browser.as_mut().context("Choose a location first.")?;
        let (index, item) = browser
            .rows
            .iter_mut()
            .enumerate()
            .find(|(_, item)| item.id == id)
            .context("Choose a visible item.")?;
        if item.marked {
            self.chosen.retain(|other| other.id != id);
            item.marked = false;
        } else {
            ensure!(
                self.chosen.len() < 100,
                "Choose up to 100 locations. Remove one before adding another."
            );
            item.marked = true;
            self.chosen.push(item.clone());
        }
        Ok((index, item.clone()))
    }
}

fn clear_picker(ui: &Ui<'_>) {
    ui.set_scope_path(Default::default());
    ui.set_scope_rows(ModelRc::default());
    ui.set_scope_chosen(ModelRc::default());
}

fn clear_results(ui: &Ui<'_>) {
    ui.set_has_more(false);
    ui.set_restart_search(false);
    ui.set_last_query(Default::default());
    ui.set_search_results(ModelRc::default());
}

fn clear_chat(ui: &Ui<'_>) {
    ui.set_question(Default::default());
    ui.set_conversation(ModelRc::new(VecModel::default()));
}

pub fn clear_answers(ui: &Ui<'_>) {
    clear_picker(ui);
    clear_results(ui);
    clear_chat(ui);
    ui.set_scope(Default::default());
    ui.set_search_query(Default::default());
    ui.set_search_scope(Default::default());
}

impl Drive {
    pub(super) fn invalidate_search(&mut self, display: &Display) {
        self.scope.continuation = None;
        // A move may change membership anywhere under a marked folder. Never
        // drop a missing location and thereby silently expand the next query.
        display.update(|ui| clear_results(&ui));
    }

    fn apply_search(&mut self, display: &Display, search: Search) {
        let summary = search.summary();
        self.scope.search = search;
        self.scope.continuation = None;
        self.scope.picker = None;
        self.page = Page::Search;
        display.update(move |ui| {
            clear_results(&ui);
            clear_picker(&ui);
            ui.set_search_scope(summary);
            ui.set_panel(Panel::None);
            ui.set_page(Page::Search);
        });
    }

    pub(super) fn search_selected(&mut self, display: &Display, nodes: Vec<Node>) -> Result<()> {
        ensure!(
            (1..=100).contains(&nodes.len()),
            "Select 1–100 files or folders to search."
        );
        let path = path_label(self.page == Page::Shared, &self.path).into();
        let chosen: Vec<_> = nodes
            .into_iter()
            .map(|node| location(node, &self.user, &path, true))
            .collect();
        validate(&chosen)?;
        self.apply_search(display, Search::Marked(chosen));
        Ok(())
    }

    pub(super) fn scope_action(
        &mut self,
        display: &Display,
        action: Action,
        value: String,
    ) -> Result<()> {
        ensure!(self.page == Page::Search, "Open Content search first.");
        if action == Action::ChooseScope {
            let picker = self.scope.search.draft();
            let chosen = picker.chosen.clone();
            self.scope.picker = Some(picker);
            display.update(move |ui| {
                ui.set_scope_chosen(ModelRc::new(VecModel::from(chosen)));
                ui.set_panel(Panel::Scope);
            });
            return Ok(());
        }
        let picker = self
            .scope
            .picker
            .as_mut()
            .context("Choose locations first.")?;
        match action {
            Action::ScopeCancel => {
                self.scope.picker = None;
                display.update(|ui| {
                    clear_picker(&ui);
                    ui.set_panel(Panel::None);
                });
            }
            Action::ScopeApply => {
                validate(&picker.chosen)?;
                let chosen = std::mem::take(&mut picker.chosen);
                self.apply_search(display, Search::Marked(chosen));
            }
            Action::ScopeToggle | Action::ScopeRemove => {
                let row = if action == Action::ScopeRemove {
                    picker.remove(&value)?;
                    None
                } else {
                    Some(picker.toggle(&value)?)
                };
                let chosen = picker.chosen.clone();
                display.update(move |ui| {
                    if let Some((index, item)) = row {
                        ui.get_scope_rows().set_row_data(index, item);
                    }
                    ui.set_scope_chosen(ModelRc::new(VecModel::from(chosen)));
                });
            }
            _ => {
                let path = if let Some((shared, trail)) = picker.navigate(action, &value)? {
                    let nodes = self.api.list(trail.id()).map_err(|error| {
                        if Client::status(&error) == Some(StatusCode::NOT_FOUND) {
                            anyhow::anyhow!(
                                "Folder no longer available. Review your chosen locations."
                            )
                        } else {
                            error
                        }
                    })?;
                    picker.browse(shared, trail, nodes, &self.user)
                } else {
                    picker.browser = None;
                    SharedString::default()
                };
                let rows = picker
                    .browser
                    .as_ref()
                    .map(|browser| browser.rows.clone())
                    .unwrap_or_default();
                display.update(move |ui| {
                    ui.set_scope_path(path);
                    ui.set_scope_rows(ModelRc::new(VecModel::from(rows)));
                });
            }
        }
        Ok(())
    }

    pub(super) fn research(&mut self, display: &Display, action: Action) -> Result<()> {
        match action {
            Action::SearchFile => {
                let node = self.selection()?;
                let shared = node.owner_id != self.user;
                let path = if matches!(self.page, Page::Shared | Page::Files) {
                    path_label(shared, &self.path)
                } else {
                    path_label(shared, &Trail::default())
                };
                let file = location(node.clone(), &self.user, &path.into(), true);
                self.apply_search(display, Search::File(file));
                return Ok(());
            }
            Action::ClearScope if self.page == Page::Search => {
                self.apply_search(display, Search::All);
                return Ok(());
            }
            Action::Search => self.page = Page::Search,
            Action::Chat => self.page = Page::Chat,
            Action::NewChat => {
                self.history.clear();
                display.update(|ui| clear_chat(&ui));
                return Ok(());
            }
            Action::ChatFile | Action::ClearScope => {
                let (file, label) = if action == Action::ChatFile {
                    let node = self.selection()?;
                    (Some(node.id.clone()), node.name.clone())
                } else {
                    (None, String::new())
                };
                let changed = self.scope.chat_file != file;
                if changed {
                    self.scope.chat_file = file;
                    self.history.clear();
                }
                self.page = Page::Chat;
                display.update(move |ui| {
                    if changed {
                        clear_chat(&ui);
                    }
                    ui.set_scope(label.into());
                });
            }
            _ => unreachable!(),
        }
        let page = self.page;
        display.update(move |ui| {
            ui.set_panel(Panel::None);
            ui.set_page(page);
        });
        Ok(())
    }

    pub fn submit(&mut self, query: String, limit: SourceLimit, display: &Display) -> Result<()> {
        if self.page == Page::Search {
            self.invalidate_search(display);
        }
        ensure!(!query.trim().is_empty(), "Enter a question or phrase.");
        ensure!(query.len() <= 4096, "Questions can be at most 4096 bytes.");
        if self.page == Page::Chat {
            let reply = self.api.chat(
                &query,
                self.scope.chat_file.as_deref(),
                limit,
                &self.history,
            )?;
            if self.history.len() == 8 {
                self.history.remove(0);
            }
            self.history.push(Turn {
                question: query.clone(),
                answer: reply.answer.clone(),
            });
            display.update(move |ui| {
                ui.set_question(Default::default());
                let lines = ui.get_conversation();
                let messages = lines.as_any().downcast_ref::<VecModel<Exchange>>().unwrap();
                messages.push(Exchange {
                    question: query.into(),
                    answer: reply.answer.into(),
                    sources: Groups::from_hits(reply.sources),
                    context_limited: reply.context_limited,
                });
            });
        } else {
            ensure!(self.page == Page::Search, "Open Content search first.");
            return self.search_page(display, query, limit);
        }
        Ok(())
    }

    pub(super) fn load_more(&mut self, display: &Display) -> Result<()> {
        ensure!(self.page == Page::Search, "Open Content search first.");
        let page = self
            .scope
            .continuation
            .as_ref()
            .context("Run the search again.")?;
        self.search_page(display, page.query.clone(), page.limit)
    }

    // The single request worker serializes all scope changes and pages. Leave
    // the cursor untouched on transport failure so Load more retries that page.
    fn search_page(&mut self, display: &Display, query: String, limit: SourceLimit) -> Result<()> {
        let cursor = self.scope.continuation.as_ref().map(|p| p.cursor.as_str());
        let append = cursor.is_some();
        let response = match &self.scope.search {
            Search::All => self.api.search(&query, None, limit, cursor),
            Search::File(file) => self
                .api
                .search(&query, Some(file.id.as_str()), limit, cursor),
            Search::Marked(items) => {
                let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
                self.api.search_scoped(&query, &ids, limit, cursor)
            }
        };
        let page = match response {
            Ok(page) => page,
            Err(error) => match Client::status(&error) {
                Some(StatusCode::CONFLICT) if append => {
                    self.scope.continuation = None;
                    display.update(move |ui| {
                        clear_results(&ui);
                        ui.set_last_query(query.into());
                        ui.set_restart_search(true);
                    });
                    return Ok(());
                }
                Some(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) => {
                    self.invalidate_search(display);
                    anyhow::bail!(
                        "A file or folder is no longer available. Review Choose locations before searching again."
                    );
                }
                _ => return Err(error),
            },
        };

        let has_more = page.next_cursor.is_some();
        self.scope.continuation = page.next_cursor.map(|cursor| Continuation {
            query: query.clone(),
            limit,
            cursor,
        });
        display.update(move |ui| {
            if append {
                if ui.get_last_query() != query.as_str() || !ui.get_has_more() {
                    return;
                }
                let results = ui.get_search_results();
                if let Some(groups) = results.as_any().downcast_ref::<Groups>() {
                    groups.append(page.hits);
                }
            } else {
                ui.set_search_results(Groups::from_hits(page.hits));
                ui.set_last_query(query.into());
            }
            ui.set_has_more(has_more);
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, owner: &str, folder: bool) -> Node {
        Node {
            id: id.into(),
            owner_id: owner.into(),
            owner_username: None,
            folder_size_bytes: None,
            parent_id: Some("private-parent".into()),
            name: if folder { "Reports" } else { "notes.txt" }.into(),
            kind: if folder { "folder" } else { "file" }.into(),
            size: None,
            complete: true,
            created_at: String::new(),
            index_method: None,
            index_status: "disabled".into(),
            index_error: None,
        }
    }

    #[test]
    fn direct_grants_show_names_and_distinguish_same_owner_duplicates() {
        let path = "Shared with me".into();
        let mut file = node("first", "secret-id", false);
        let legacy = location(file.clone(), "me", &path, false);
        assert_eq!(
            legacy.detail,
            "Shared with me · Owner unavailable · Item first"
        );
        file.owner_username = Some("María".into());
        let first = location(file.clone(), "me", &path, true);
        assert_eq!(first.detail, "Shared with me · María · Item first");
        file.id = "second".into();
        assert_ne!(first.detail, location(file, "me", &path, true).detail);
    }

    #[test]
    fn visible_shared_trail_keeps_overlapping_marks_without_exposing_hidden_parent() {
        let mut picker = Search::All.draft();
        let root = node("root", "other", true);
        let direct = node("first", "other", false);
        picker.browse(
            true,
            Trail::default(),
            vec![root, direct.clone(), node("own", "me", false)],
            "me",
        );
        assert!(picker.toggle("own").is_err());
        picker.toggle("root").unwrap();
        picker.toggle("first").unwrap();
        let (shared, path) = picker.navigate(Action::ScopeOpen, "root").unwrap().unwrap();
        assert!(shared);
        assert_eq!(path.id(), Some("root"));
        let label = picker.browse(
            shared,
            path,
            vec![direct, node("second", "other", false)],
            "me",
        );
        assert_eq!(label, "Shared with me / Reports");
        assert!(picker.browser.as_ref().unwrap().rows[0].marked);
        picker.toggle("second").unwrap();
        assert_eq!(picker.chosen.len(), 3);
        assert_ne!(picker.chosen[1].detail, picker.chosen[2].detail);
        let (_, path) = picker.navigate(Action::ScopeUp, "").unwrap().unwrap();
        assert!(path.id().is_none());
        picker.browse(true, path, vec![], "me");
        assert!(picker.navigate(Action::ScopeUp, "").unwrap().is_none());
        assert_eq!(picker.chosen.len(), 3);
    }

    #[test]
    fn cancellation_and_empty_drafts_cannot_broaden_an_applied_search() {
        let selected = location(node("id", "me", false), "me", &"My files".into(), true);
        for search in [
            Search::File(selected.clone()),
            Search::Marked(vec![selected]),
        ] {
            let mut draft = search.draft();
            draft.remove("id").unwrap();
            assert!(validate(&draft.chosen).is_err());
            assert_eq!(search.locations()[0].id, "id");
        }
    }

    #[test]
    fn draft_limit_never_drops_an_existing_mark() {
        let mut picker = Search::All.draft();
        let nodes = (0..101)
            .map(|id| node(&id.to_string(), "me", false))
            .collect();
        picker.browse(false, Trail::default(), nodes, "me");
        for id in 0..100 {
            picker.toggle(&id.to_string()).unwrap();
        }
        assert!(picker.toggle("100").is_err());
        validate(&picker.chosen).unwrap();
        picker.toggle("0").unwrap();
        picker.toggle("100").unwrap();
        assert_eq!(picker.chosen.len(), 100);
        assert_eq!(picker.chosen.last().unwrap().id, "100");
        picker.chosen[0] = picker.chosen[1].clone();
        assert!(validate(&picker.chosen).is_err());
    }
}
