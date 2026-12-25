use anyhow::{Context, Result, ensure};
use slint::{Model, ModelRc, VecModel};

use crate::{
    Action, Display, Exchange, Page, Panel, Person, SessionRow, Ui,
    api::{Client, Node, Turn},
    presentation::{citations, entry, model, search_results, size, timestamp},
    transfer::{Source, Transfer},
};

// A shared folder can be a root even when it has a parent on the server.
// Track the visible path, never follow an inaccessible parent_id on Back.
#[derive(Clone, Default)]
struct Trail(Vec<(String, String)>);

impl Trail {
    fn id(&self) -> Option<&str> {
        self.0.last().map(|(id, _)| id.as_str())
    }

    fn name(&self) -> &str {
        self.0.last().map_or("", |(_, name)| name)
    }

    fn up(&self) -> Self {
        let mut path = self.clone();
        path.0.pop();
        path
    }

    fn enter(&self, node: Node) -> Self {
        let mut path = self.clone();
        path.0.push((node.id, node.name));
        path
    }
}

pub struct Drive {
    pub api: Client,
    user: String,
    page: Page,
    path: Trail,
    selected: Option<Node>,
    destination: Trail,
    source: Option<Source>,
    transfer: Option<Transfer>,
    scope: Option<String>,
    history: Vec<Turn>,
}

pub fn clear_answers(ui: &Ui<'_>) {
    ui.set_scope(Default::default());
    ui.set_last_query(Default::default());
    ui.set_question(Default::default());
    ui.set_search_results(ModelRc::default());
    ui.set_conversation(ModelRc::new(VecModel::default()));
}

impl Drive {
    pub fn new(api: Client, user: String) -> Self {
        Self {
            api,
            user,
            page: Page::Files,
            path: Trail::default(),
            selected: None,
            destination: Trail::default(),
            source: None,
            transfer: None,
            scope: None,
            history: Vec::new(),
        }
    }

    fn selection(&self) -> Result<&Node> {
        self.selected
            .as_ref()
            .context("Select a file or folder first.")
    }

    fn listing(&mut self, display: &Display, page: Page, path: Trail) -> Result<()> {
        let mut nodes = self.api.list(path.id())?;
        if path.0.is_empty() {
            nodes.retain(|n| (n.owner_id == self.user) == (page == Page::Files));
        }
        let reset = self.page != page || path.id() != self.path.id();
        self.page = page;
        self.path = path;
        let user = self.user.clone();
        let name = self.path.name().to_owned();
        let parent = self
            .path
            .0
            .iter()
            .rev()
            .nth(1)
            .map(|p| p.1.clone())
            .unwrap_or_else(|| {
                if page == Page::Files {
                    "My files"
                } else {
                    "Shared"
                }
                .to_owned()
            });
        nodes.sort_by_key(|n| n.kind != "folder");
        let indexing = nodes
            .iter()
            .any(|n| matches!(n.index_status.as_str(), "queued" | "processing"));
        display.update(move |ui| {
            ui.set_page(page);
            ui.set_folder_name(name.into());
            ui.set_parent_name(parent.into());
            if reset {
                ui.set_filter(Default::default());
            }
            ui.set_indexing(indexing);
            ui.set_entries(model(nodes.into_iter().map(|n| entry(n, &user))));
        });
        Ok(())
    }

    fn refresh(&mut self, display: &Display) -> Result<()> {
        match self.page {
            Page::Files | Page::Shared => self.listing(display, self.page, self.path.clone()),
            Page::Account => self.sessions(display),
            Page::Search | Page::Chat => Ok(()),
        }
    }

    fn changed(&mut self, display: &Display, message: &'static str) -> Result<()> {
        display.update(|ui| ui.set_panel(Panel::None));
        display.message(message);
        self.refresh(display)
            .context("Changes saved, but the list could not be refreshed")
    }

    fn details(&mut self, display: &Display, node: Node) -> Result<()> {
        let offset = if !node.complete {
            Some(size(self.api.offset(&node.id)?))
        } else {
            None
        };
        self.selected = Some(node.clone());
        let user = self.user.clone();
        display.update(move |ui| {
            let mut selected = entry(node, &user);
            if let Some(offset) = offset {
                selected.offset = offset.into();
            }
            ui.set_selected(selected);
            ui.set_panel(Panel::Info);
        });
        Ok(())
    }

    fn move_picker(&mut self, display: &Display, action: Action, id: String) -> Result<()> {
        let path = match action {
            Action::MoveUp => self.destination.up(),
            _ if id.is_empty() => Trail::default(),
            _ => self.destination.enter(self.api.details(&id)?),
        };
        let mut nodes = self.api.list(path.id())?;
        let selected = self.selection()?;
        nodes.retain(|n| n.kind == "folder" && n.owner_id == self.user && n.id != selected.id);
        let root = path.id().is_none();
        let name = if root { "My files" } else { path.name() }.to_owned();
        self.destination = path;
        display.update(move |ui| {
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

    fn shares(&mut self, display: &Display, id: &str) -> Result<()> {
        let recipients = self.api.shares(id)?;
        display.update(move |ui| {
            ui.set_recipients(model(recipients.into_iter().map(|r| Person {
                id: r.user_id.into(),
                name: r.username.into(),
            })));
            ui.set_panel(Panel::Share);
        });
        Ok(())
    }

    fn sessions(&mut self, display: &Display) -> Result<()> {
        let sessions = self.api.sessions()?;
        self.page = Page::Account;
        display.update(move |ui| {
            ui.set_page(Page::Account);
            ui.set_sessions(model(sessions.into_iter().map(|s| SessionRow {
                id: s.session_id.into(),
                current: s.current,
                created: timestamp(&s.created_at, "%b %-d, %Y, %H:%M"),
                expires: timestamp(&s.expires_at, "%b %-d, %Y, %H:%M"),
            })));
        });
        Ok(())
    }

    fn research(&mut self, display: &Display, action: Action) -> Result<()> {
        let page = match action {
            Action::Chat | Action::ChatFile => Page::Chat,
            Action::Search | Action::SearchFile => Page::Search,
            _ => self.page,
        };
        if action == Action::NewChat {
            self.history.clear();
            display.update(|ui| {
                ui.set_question(Default::default());
                ui.set_conversation(ModelRc::new(VecModel::default()));
            });
            return Ok(());
        }
        let scope = match action {
            Action::SearchFile | Action::ChatFile => {
                let node = self.selection()?;
                Some((node.id.clone(), node.name.clone()))
            }
            _ => None,
        };
        let reset = scope.as_ref().map(|s| &s.0) != self.scope.as_ref();
        if reset {
            self.scope = scope.as_ref().map(|s| s.0.clone());
            self.history.clear();
        }
        let switch = self.page != page;
        self.page = page;
        display.update(move |ui| {
            if reset {
                clear_answers(&ui);
            } else if switch {
                ui.set_question(if page == Page::Search {
                    ui.get_last_query()
                } else {
                    Default::default()
                });
            }
            ui.set_scope(scope.map(|s| s.1).unwrap_or_default().into());
            ui.set_panel(Panel::None);
            ui.set_page(page);
        });
        Ok(())
    }

    pub fn submit(&mut self, query: String, limit: u8, display: &Display) -> Result<()> {
        ensure!(!query.trim().is_empty(), "Enter a question or phrase.");
        ensure!(query.len() <= 4096, "Questions can be at most 4096 bytes.");
        if self.page == Page::Chat {
            let reply = self
                .api
                .chat(&query, self.scope.as_deref(), limit, &self.history)?;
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
                    sources: citations(reply.sources),
                });
            });
        } else {
            let hits = self.api.search(&query, self.scope.as_deref(), limit)?;
            display.update(move |ui| {
                ui.set_last_query(query.into());
                ui.set_search_results(search_results(hits));
            });
        }
        Ok(())
    }

    fn pick(&mut self, display: &Display, path: String, resume: bool) -> Result<()> {
        let Some(source) = Source::pick(path)? else {
            return Ok(());
        };
        if resume {
            let node = self.selection()?;
            ensure!(
                Some(source.size) == node.size,
                "Select the original file. Its size must match the incomplete upload."
            );
            self.transfer = Some(Transfer::Upload(node.clone(), source));
            return self.run_transfer(display);
        }
        let method = if (1..=32 * 1024 * 1024).contains(&source.size) {
            self.api.index_method(&source.name)?
        } else {
            None
        };
        let name = source.name.clone();
        let length = size(source.size);
        self.source = Some(source);
        display.update(move |ui| {
            ui.set_upload_name(name.into());
            ui.set_upload_size(length.into());
            ui.set_upload_method(method.unwrap_or_default().into());
            ui.set_panel(Panel::Upload);
        });
        Ok(())
    }

    fn run_transfer(&mut self, display: &Display) -> Result<()> {
        let transfer = self.transfer.as_mut().context("Choose a file first.")?;
        if transfer.run(&mut self.api, display)? {
            let upload = matches!(transfer, Transfer::Upload(..));
            self.transfer = None;
            if upload {
                return self.changed(display, "File uploaded.");
            }
            display.update(|ui| ui.set_panel(Panel::None));
            display.message("Download saved.");
        }
        Ok(())
    }

    pub fn perform(&mut self, action: Action, value: String, display: &Display) -> Result<()> {
        match action {
            Action::Files | Action::Shared => {
                let page = if action == Action::Files {
                    Page::Files
                } else {
                    Page::Shared
                };
                self.listing(display, page, Trail::default())
            }
            Action::Account => self.sessions(display),
            Action::Refresh => self.refresh(display),
            Action::Up => self.listing(display, self.page, self.path.up()),
            Action::Details | Action::Open => {
                let node = self.api.details(&value)?;
                if action == Action::Open && node.kind == "folder" {
                    self.listing(display, self.page, self.path.enter(node))
                } else {
                    self.details(display, node)
                }
            }
            Action::Folder => {
                self.api.folder(self.path.id(), &value)?;
                self.changed(display, "Folder created.")
            }
            Action::Move | Action::MoveUp => self.move_picker(display, action, value),
            Action::Rename | Action::MoveHere | Action::Remove | Action::Index => {
                let node = self.selection()?;
                let id = node.id.clone();
                let message = match action {
                    Action::Rename => {
                        self.api.rename(&id, &value)?;
                        "Renamed."
                    }
                    Action::MoveHere => {
                        ensure!(
                            node.parent_id.as_deref() != self.destination.id(),
                            "Already in this folder."
                        );
                        self.api.move_to(&id, self.destination.id())?;
                        "Moved."
                    }
                    Action::Remove => {
                        self.api.delete(&id)?;
                        "Deleted."
                    }
                    _ => {
                        self.api.index(&id)?;
                        "Indexing requested."
                    }
                };
                if self.scope.as_ref() == Some(&id)
                    || matches!(self.page, Page::Search | Page::Chat)
                {
                    self.scope = None;
                    self.history.clear();
                    display.update(|ui| clear_answers(&ui));
                }
                self.changed(display, message)
            }
            Action::Shares | Action::Grant | Action::Unshare => {
                let id = self.selection()?.id.clone();
                match action {
                    Action::Grant => {
                        let recipient = self
                            .api
                            .share(&id, value.trim())
                            .context("Could not share. Check the username")?;
                        display.message(format!("Shared with {}.", recipient.username));
                    }
                    Action::Unshare => {
                        self.api.unshare(&id, &value)?;
                        display.message("Access removed.");
                    }
                    _ => (),
                }
                self.shares(display, &id)
            }
            Action::Pick | Action::PickResume => {
                self.pick(display, value, action == Action::PickResume)
            }
            Action::Upload | Action::UploadIndexed => {
                let source = self.source.as_ref().context("Select a file.")?;
                let node = self.api.create_file(
                    self.path.id(),
                    &source.name,
                    source.size,
                    action == Action::UploadIndexed,
                )?;
                self.transfer = Some(Transfer::Upload(node, self.source.take().unwrap()));
                self.run_transfer(display)
            }
            Action::Save => {
                if let Some(download) = Transfer::download(self.selection()?, value)? {
                    self.transfer = Some(download);
                    self.run_transfer(display)?;
                }
                Ok(())
            }
            Action::Resume => self.run_transfer(display),
            Action::Discard => {
                self.source = None;
                let upload = matches!(self.transfer.take(), Some(Transfer::Upload(..)));
                display.update(|ui| ui.set_panel(Panel::None));
                if upload {
                    self.refresh(display)?;
                }
                Ok(())
            }
            Action::Search
            | Action::Chat
            | Action::SearchFile
            | Action::ChatFile
            | Action::ClearScope
            | Action::NewChat => self.research(display, action),
            Action::Revoke => {
                self.api.revoke_session(&value)?;
                self.changed(display, "Session revoked.")
            }
            Action::Logout | Action::Health => unreachable!(),
        }
    }
}
