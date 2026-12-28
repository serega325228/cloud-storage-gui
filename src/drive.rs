mod copies;
mod deletion;
mod destination;
mod links;
mod scope;
pub(crate) mod text;
mod uploads;

use anyhow::{Context, Result, ensure};
pub(crate) use deletion::DeleteRoot;
pub use scope::clear_answers;

use crate::{
    Action, Display, Page, Panel, Person, SessionRow,
    api::{Client, Node, Turn},
    presentation::{entry, model, size, timestamp},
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
    deletion_needs_refresh: bool,
    picker: destination::Picker,
    copies: copies::Copies,
    uploads: Option<uploads::Uploads>,
    transfer: Option<Transfer>,
    scope: scope::Scopes,
    history: Vec<Turn>,
}

impl Drive {
    #[cfg(windows)]
    pub(crate) fn export_fetch(
        &mut self,
        export: &mut crate::export::Export,
        index: Option<usize>,
        display: &Display,
    ) -> Result<std::sync::Arc<crate::export::Staged>> {
        export.fetch(&mut self.api, &self.user, index, display)
    }

    #[cfg(windows)]
    pub(crate) fn remove_export(
        &mut self,
        export: &mut crate::export::Export,
        display: &Display,
    ) -> Result<()> {
        let removed = export.remove(&mut self.api, &self.user);
        self.invalidate_search(display);
        let refreshed = self.refresh(display);
        removed?;
        refreshed?;
        display.message("Cloud originals removed.");
        Ok(())
    }

    pub fn new(api: Client, user: String) -> Self {
        Self {
            api,
            user,
            page: Page::Files,
            path: Trail::default(),
            selected: None,
            deletion_needs_refresh: false,
            picker: Default::default(),
            copies: Default::default(),
            uploads: None,
            transfer: None,
            scope: Default::default(),
            history: Vec::new(),
        }
    }

    fn selection(&self) -> Result<&Node> {
        self.selected
            .as_ref()
            .context("Select a file or folder first.")
    }

    fn listing(&mut self, display: &Display, page: Page, path: Trail) -> Result<()> {
        let nodes = self.api.list(path.id())?;
        self.publish_listing(display, page, path, nodes);
        Ok(())
    }

    fn publish_listing(
        &mut self,
        display: &Display,
        page: Page,
        path: Trail,
        mut nodes: Vec<Node>,
    ) {
        self.deletion_needs_refresh = false;
        if path.0.is_empty() {
            nodes.retain(|n| (n.owner_id == self.user) == (page == Page::Files));
        }
        let reset = self.page != page || path.id() != self.path.id();
        self.page = page;
        self.path = path;
        // A background copy may finish while Details is open. Refresh from
        // the same full projection as the list, never a mutation receipt.
        if let Some(selected) = self.selected.as_mut().filter(|n| n.kind == "folder")
            && let Some(current) = nodes
                .iter()
                .find(|n| n.id == selected.id && n.kind == selected.kind)
        {
            selected.clone_from(current);
        }
        let user = self.user.clone();
        let name = self.path.name().to_owned();
        let folder_id = self.path.id().unwrap_or_default().to_owned();
        let nested = self.path.0.len() > 1;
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
            ui.set_folder_id(folder_id.into());
            ui.set_parent_name(parent.into());
            ui.set_nested(nested);
            ui.set_deletion_needs_refresh(false);
            if reset {
                ui.invoke_mark_ids(Default::default());
                ui.set_filter(Default::default());
            }
            ui.set_indexing(indexing);
            if ui.get_panel() == Panel::Info {
                let selected = ui.get_selected();
                if selected.folder
                    && let Some(current) = nodes
                        .iter()
                        .find(|n| n.id == selected.id.as_str() && n.kind == "folder")
                {
                    ui.set_selected(entry(current.clone(), &user));
                }
            }
            ui.set_entries(model(nodes.into_iter().map(|n| entry(n, &user))));
            ui.invoke_find(ui.get_filter());
        });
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

    pub(crate) fn preview_file(
        &mut self,
        display: &Display,
        id: &str,
        revision: i32,
    ) -> Result<()> {
        let node = self.api.details(id)?;
        ensure!(
            node.id == id,
            "The file changed. Refresh the list and try again."
        );
        self.show_node(display, node, Some(revision))
    }

    fn show_node(
        &mut self,
        display: &Display,
        node: Node,
        preview_revision: Option<i32>,
    ) -> Result<()> {
        let preview = preview_revision.map(|revision| (revision, text::read(&mut self.api, &node)));
        let offset = if !node.complete {
            Some(size(self.api.offset(&node.id)?))
        } else {
            None
        };
        self.selected = Some(node.clone());
        let user = self.user.clone();
        display.update(move |ui| {
            if let Some((revision, _)) = &preview
                && !text::current_list(&ui, *revision, &node.id)
            {
                return;
            }
            let mut selected = entry(node, &user);
            if let Some(offset) = offset {
                selected.offset = offset.into();
            }
            ui.set_selected(selected);
            match preview {
                Some((_, Ok(content))) => text::show(&ui, content),
                Some((_, Err(reason))) => {
                    ui.set_error(true);
                    ui.set_notice(format!("{reason:#}").into());
                    ui.set_panel(Panel::Info);
                }
                None => ui.set_panel(Panel::Info),
            }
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
        self.review_uploads(
            display,
            self.path.id().map(str::to_owned),
            crate::transfer::Tree::single(source),
        )
    }

    fn run_transfer(&mut self, display: &Display) -> Result<()> {
        let transfer = self.transfer.as_mut().context("Choose a file first.")?;
        if transfer.run(&mut self.api, display)? {
            let upload = matches!(transfer, Transfer::Upload(..));
            self.transfer = None;
            if upload {
                self.invalidate_search(display);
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
            Action::LoadMore => self.load_more(display),
            Action::ResetSearch => {
                self.invalidate_search(display);
                Ok(())
            }
            Action::Up => self.listing(display, self.page, self.path.up()),
            Action::Details | Action::Open => {
                let node = match self.api.details(&value) {
                    Err(error)
                        if Client::status(&error)
                            .is_some_and(|s| matches!(s.as_u16(), 403 | 404)) =>
                    {
                        self.selected = None;
                        display.update(|ui| {
                            ui.set_selected(Default::default());
                            ui.set_panel(Panel::None);
                        });
                        self.invalidate_search(display);
                        if matches!(self.page, Page::Shared | Page::Files) {
                            let _ = self.refresh(display);
                        }
                        anyhow::bail!(
                            "This item is no longer available. Refresh and check your access."
                        );
                    }
                    result => result?,
                };
                ensure!(
                    node.id == value,
                    "Invalid item returned by the storage server."
                );
                if action == Action::Open && node.kind == "folder" {
                    self.listing(display, self.page, self.path.enter(node))
                } else {
                    self.show_node(display, node, None)
                }
            }
            Action::Folder => {
                self.api.folder(self.path.id(), &value)?;
                self.changed(display, "Folder created.")
            }
            Action::Preview => self.preview(display),
            Action::CopyText => crate::clipboard::copy(value, display),
            Action::ShareUrl => crate::clipboard::share_url(&value),
            Action::Move if !value.is_empty() => self.navigate_destination(display, Some(&value)),
            Action::Move | Action::Copy => {
                let node = self.selection()?.clone();
                self.begin_destination(
                    display,
                    action == Action::Copy,
                    vec![node],
                    Trail::default(),
                )
            }
            Action::MoveUp => self.navigate_destination(display, None),
            Action::MoveHere => self.confirm_destination(display, None),
            Action::ChooseScope
            | Action::ScopeFiles
            | Action::ScopeShared
            | Action::ScopeOpen
            | Action::ScopeUp
            | Action::ScopeHome
            | Action::ScopeToggle
            | Action::ScopeRemove
            | Action::ScopeApply
            | Action::ScopeCancel => self.scope_action(display, action, value),
            Action::RefreshCopies | Action::CancelCopy | Action::RetryCopy | Action::ShowCopy => {
                self.copy_action(action, value, display)
            }
            Action::Links => self.links(display),
            Action::RevokeLink => self.revoke_link(display, &value),
            Action::Remove => self.remove_details(display, value),
            Action::Rename | Action::Index => {
                let node = self.selection()?;
                let id = node.id.clone();
                let message = match action {
                    Action::Rename => {
                        self.api.rename(&id, &value)?;
                        "Renamed."
                    }
                    _ => {
                        self.api.index(&id)?;
                        "Indexing requested."
                    }
                };
                self.invalidate_search(display);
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
                self.start_uploads(display, action == Action::UploadIndexed)
            }
            Action::Save => {
                if let Some(download) = Transfer::download(self.selection()?, value)? {
                    self.transfer = Some(download);
                    self.run_transfer(display)?;
                }
                Ok(())
            }
            Action::Resume if self.uploads.is_some() => self.continue_uploads(display),
            Action::Resume => self.run_transfer(display),
            Action::Discard if self.uploads.is_some() => self.stop_uploads(display),
            Action::Discard => {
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
            Action::Logout | Action::LogoutAll | Action::Health => unreachable!(),
        }
    }
}
