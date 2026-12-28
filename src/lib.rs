use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use anyhow::{Result, ensure};
use slint::{ComponentHandle, ModelRc, VecModel};

#[cfg(target_os = "android")]
mod android;
mod api;
mod clipboard;
mod drive;
#[cfg(windows)]
mod explorer;
#[cfg(any(windows, test))]
mod export;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod native_drop;
#[cfg(windows)]
mod ole;
mod presentation;
mod selection;
mod transfer;
mod vault;

slint::include_modules!();

enum Request {
    Restore(Option<String>),
    Forget,
    #[cfg(windows)]
    Explorer(explorer::Command),
    Connect {
        server: String,
        username: String,
        password: String,
        register: bool,
        remember: bool,
    },
    Perform(Action, String),
    DropFiles(Vec<std::path::PathBuf>, Option<String>),
    PreviewFile(String, i32),
    Batch(Batch, Vec<String>, Option<String>),
    RemoveSelection(Vec<drive::DeleteRoot>),
    CopyHere(bool),
    CreateLink(i32, String, LinkCreation),
    Submit(String, api::SourceLimit),
}

struct Display {
    window: slint::Weak<App>,
    paused: Arc<AtomicBool>,
}

impl Display {
    fn update(&self, apply: impl FnOnce(Ui<'_>) + Send + 'static) {
        let _ = self
            .window
            .upgrade_in_event_loop(move |app| apply(app.global::<Ui>()));
    }

    fn message(&self, text: impl Into<String>) {
        let text = text.into();
        self.update(move |ui| {
            ui.set_error(false);
            ui.set_notice(text.into());
        });
    }

    fn clear(&self) {
        self.update(|ui| {
            ui.set_username(Default::default());
            ui.set_user_id(Default::default());
            ui.set_remembered(false);
            ui.set_exporting(false);
            ui.set_initial(Default::default());
            ui.set_panel(Panel::None);
            ui.set_deletion_needs_refresh(false);
            ui.set_page(Page::Files);
            ui.set_tab(0);
            ui.set_filter(Default::default());
            ui.set_folder_name(Default::default());
            ui.set_folder_id(Default::default());
            ui.set_parent_name(Default::default());
            ui.set_nested(false);
            ui.set_dragging(false);
            ui.set_limit_value(5);
            ui.set_resuming(false);
            ui.set_copying(false);
            ui.set_valid_destination(false);
            ui.set_destination_root(false);
            ui.set_entries(ModelRc::default());
            ui.set_visible_entries(ModelRc::default());
            ui.invoke_mark_ids(Default::default());
            ui.set_copy_jobs(ModelRc::default());
            ui.set_copy_error(Default::default());
            ui.set_active_copies(0);
            ui.set_link_url(Default::default());
            ui.set_link_rows(ModelRc::default());
            ui.set_links_stale(false);
            ui.set_link_creation(LinkCreation::Unknown);
            ui.set_source_count(0);
            ui.set_moving(false);
            drive::text::clear_preview(&ui);
            ui.set_progress_label(Default::default());
            ui.set_progress(0.);
            ui.set_upload_items(Default::default());
            ui.set_upload_rejected(Default::default());
            ui.set_upload_eligible(0);
            ui.set_upload_summary(Default::default());
            ui.set_upload_progress(Default::default());
            ui.set_upload_files(0);
            ui.set_scanning(false);
            ui.set_notice(Default::default());
            ui.set_indexing(false);
            ui.set_selected(Entry::default());
            ui.set_sessions(ModelRc::default());
            ui.set_recipients(ModelRc::default());
            ui.set_destinations(ModelRc::default());
            ui.set_destination(Default::default());
            ui.set_revoke_id(Default::default());
            ui.set_upload_destination(Default::default());
            ui.set_transfer_title(Default::default());
            drive::clear_answers(&ui);
        });
    }
}

fn session_ended_notice(warning: Option<&str>) -> slint::SharedString {
    match warning {
        Some(warning) => format!("Your session ended. Sign in again. {warning}").into(),
        None => "Your session ended. Sign in again.".into(),
    }
}

fn initialize(
    drive: &mut Option<drive::Drive>,
    mut api: api::Client,
    account: api::Account,
    display: &Display,
) -> Result<()> {
    api.load_capabilities();
    let server = api.address().to_owned();
    let user = account.user_id.clone();
    display.update(move |ui| {
        ui.set_server(server.into());
        ui.set_initial(
            account
                .username
                .chars()
                .take(1)
                .collect::<String>()
                .to_uppercase()
                .into(),
        );
        ui.set_username(account.username.into());
        ui.set_user_id(user.into());
        ui.set_conversation(ModelRc::new(VecModel::default()));
    });
    let active = drive.insert(drive::Drive::new(api, account.user_id));
    active.perform(Action::Files, String::new(), display)
}

// A single owner serializes refresh token rotation and file mutations. Only UI
// updates cross back into the event loop; pickers, hashing and HTTP never do.
fn worker(rx: mpsc::Receiver<Request>, display: Display) {
    let mut drive: Option<drive::Drive> = None;
    #[cfg(windows)]
    let mut drag = explorer::Drag::default();
    #[cfg(windows)]
    export::cleanup();
    loop {
        let request = match drive.as_ref().and_then(drive::Drive::copy_timeout) {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let active = drive.as_mut().unwrap();
                    active.poll_copies(&display);
                    let warning = active.api.storage_warning();
                    if !active.api.signed_in() {
                        drive = None;
                        #[cfg(windows)]
                        {
                            drag = explorer::Drag::default();
                        }
                        display.clear();
                        display.update(move |ui| {
                            ui.set_busy(false);
                            ui.set_error(true);
                            ui.set_notice(session_ended_notice(warning));
                        });
                    } else {
                        let remembered = active.api.remembered();
                        display.update(move |ui| {
                            ui.set_remembered(remembered);
                            if let Some(message) = warning {
                                ui.set_notice(message.into());
                                ui.set_error(true);
                            }
                        });
                    }
                    continue;
                }
            },
            None => match rx.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        let result = (|| -> Result<()> {
            match request {
                Request::Restore(configured) => {
                    if let Some((api, account)) = api::Client::restore(configured.as_deref())? {
                        initialize(&mut drive, api, account, &display)?;
                    }
                    Ok(())
                }
                Request::Forget => {
                    if let Some(active) = &mut drive {
                        active.api.forget()?;
                    } else {
                        api::Client::forget_saved()?;
                    }
                    display.message("Saved sign-in removed from this device.");
                    Ok(())
                }
                #[cfg(windows)]
                Request::Explorer(command) => drag.handle(command, drive.as_mut(), &display),
                Request::Connect {
                    server,
                    username,
                    password,
                    register,
                    remember,
                } => {
                    ensure!(
                        !username.trim().is_empty() && !password.is_empty(),
                        "Enter a username and password."
                    );
                    let mut api = api::Client::new(server.trim())?;
                    let account = api.authenticate(username.trim(), &password, register)?;
                    drop(password);
                    api.remember(remember);
                    initialize(&mut drive, api, account, &display)
                }
                Request::Perform(Action::Health, server) => {
                    api::Client::new(server.trim())?.health()?;
                    display.message("Server is reachable.");
                    Ok(())
                }
                _ => {
                    let Some(active) = &mut drive else {
                        return Ok(());
                    };
                    match request {
                        Request::Perform(action @ (Action::Logout | Action::LogoutAll), _) => {
                            let all_devices = action == Action::LogoutAll;
                            let result = active.api.logout(if all_devices {
                                api::LogoutScope::AllDevices
                            } else {
                                api::LogoutScope::CurrentDevice
                            });
                            drive = None;
                            #[cfg(windows)]
                            {
                                drag = explorer::Drag::default();
                            }
                            display.clear();
                            if all_devices && result.is_ok() {
                                display.message("Signed out on all devices");
                            }
                            result
                        }
                        Request::Perform(action, value) => active.perform(action, value, &display),
                        Request::DropFiles(paths, parent) => {
                            display.update(|ui| {
                                ui.set_scanning(true);
                                ui.set_panel(Panel::Transfer);
                            });
                            let result = transfer::validate_drop(paths, &display.paused)
                                .and_then(|tree| active.review_uploads(&display, parent, tree));
                            let canceled = display.paused.load(Ordering::Relaxed);
                            let close = result.is_err() || canceled;
                            display.update(move |ui| {
                                ui.set_scanning(false);
                                if close {
                                    ui.set_panel(Panel::None);
                                }
                            });
                            if canceled {
                                if result.is_ok() {
                                    active.perform(Action::Discard, String::new(), &display)?;
                                }
                                display.message("Upload review canceled.");
                                return Ok(());
                            }
                            result
                        }
                        Request::PreviewFile(id, revision) => {
                            active.preview_file(&display, &id, revision)
                        }
                        Request::Submit(query, limit) => active.submit(query, limit, &display),
                        Request::Batch(operation, ids, target) => {
                            active.batch(&display, operation, ids, target)
                        }
                        Request::RemoveSelection(roots) => active.remove_selection(&display, roots),
                        Request::CopyHere(copy_index) => {
                            active.confirm_destination(&display, Some(copy_index))
                        }
                        Request::CreateLink(days, password, capability) => {
                            active.create_link(&display, days, password, capability)
                        }
                        Request::Connect { .. } | Request::Forget | Request::Restore(_) => {
                            unreachable!()
                        }
                        #[cfg(windows)]
                        Request::Explorer(_) => unreachable!(),
                    }
                }
            }
        })();
        let expired = drive.as_ref().is_some_and(|d| !d.api.signed_in());
        let warning = drive.as_mut().and_then(|d| d.api.storage_warning());
        if expired {
            drive = None;
            #[cfg(windows)]
            {
                drag = explorer::Drag::default();
            }
            display.clear();
        }
        let remembered = drive.as_ref().is_some_and(|d| d.api.remembered());
        #[cfg(windows)]
        let exporting = drag.running();
        #[cfg(not(windows))]
        let exporting = false;
        display.update(move |ui| {
            ui.set_remembered(remembered);
            ui.set_exporting(exporting);
            ui.set_busy(exporting);
            ui.set_tab(match ui.get_page() {
                Page::Files => 0,
                Page::Shared => 1,
                Page::Search => 2,
                Page::Chat => 3,
                Page::Account => 4,
            });
            if expired {
                ui.set_error(true);
                ui.set_notice(session_ended_notice(warning));
            } else if let Err(err) = result {
                ui.set_error(true);
                ui.set_notice(format!("{err:#}").into());
            } else if let Some(message) = warning {
                ui.set_error(true);
                ui.set_notice(message.into());
            }
        });
    }
}

pub fn run() -> Result<(), slint::PlatformError> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    native_drop::configure()?;
    let window = App::new()?;
    #[cfg(target_os = "linux")]
    native_drop::bind(&window);
    #[cfg(windows)]
    let _drop_target = native_drop::bind(&window);
    let ui = window.global::<Ui>();
    let mobile = cfg!(any(target_os = "android", target_os = "ios"));
    ui.set_mobile(mobile);
    let default = if mobile { "" } else { "http://127.0.0.1:3000" };
    let configured = std::env::var("CLOUD_STORAGE_URL").ok();
    ui.set_server(configured.as_deref().unwrap_or(default).into());
    let (tx, rx) = mpsc::channel();
    let paused = Arc::new(AtomicBool::new(false));
    let display = Display {
        window: window.as_weak(),
        paused: paused.clone(),
    };
    thread::spawn(move || worker(rx, display));
    #[cfg(windows)]
    explorer::bind(&window, tx.clone(), paused.clone());

    let weak = window.as_weak();
    let stop = paused.clone();
    let send = move |request| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if ui.get_busy() {
            return;
        }
        stop.store(false, Ordering::Relaxed);
        ui.set_notice(Default::default());
        ui.set_busy(true);
        if tx.send(request).is_err() {
            ui.set_busy(false);
            ui.set_error(true);
            ui.set_notice("The connection worker stopped. Restart the app.".into());
        }
    };
    send(Request::Restore(configured));
    let forget = send.clone();
    ui.on_forget(move || forget(Request::Forget));
    selection::bind(&window, send.clone());
    let dropped = send.clone();
    let weak = window.as_weak();
    ui.on_file_drop(move |data, target, commit| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if mobile
            || ui.get_busy()
            || ui.get_page() != Page::Files
            || ui.get_username().is_empty()
            || ui.get_panel() != Panel::None
            || ui.get_dragging()
            || ui.get_sweeping()
            || data.user_data().is_some()
            || !data.has_file_paths()
        {
            return false;
        }
        if commit {
            let paths = data
                .file_paths()
                .map(|paths| paths.map(std::path::Path::to_owned).collect::<Vec<_>>());
            match paths {
                Ok(paths) if !paths.is_empty() => {
                    dropped(Request::DropFiles(
                        paths,
                        (!target.is_empty()).then(|| target.into()),
                    ));
                }
                _ => {
                    ui.set_error(true);
                    ui.set_notice("Could not read the dropped files. Try Upload instead.".into());
                    return false;
                }
            }
        }
        true
    });
    ui.on_word_at(clipboard::word_at);
    ui.on_selected_text(clipboard::selected_text);
    let weak = window.as_weak();
    ui.on_clear_preview(move || drive::text::clear_preview(&weak.unwrap().global::<Ui>()));
    let preview = send.clone();
    ui.on_preview_file(move |id, revision| preview(Request::PreviewFile(id.into(), revision)));
    let copy = send.clone();
    ui.on_copy_here(move |copy_index| copy(Request::CopyHere(copy_index)));
    let create = send.clone();
    ui.on_create_link(move |days, password, capability| {
        create(Request::CreateLink(days, password.into(), capability))
    });
    let connect = send.clone();
    ui.on_connect(move |server, name, password, register, remember| {
        connect(Request::Connect {
            server: server.into(),
            username: name.into(),
            password: password.into(),
            register,
            remember,
        })
    });
    let perform = send.clone();
    let weak = window.as_weak();
    ui.on_perform(move |action, value| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        match action {
            Action::LogoutAll if ui.get_panel() != Panel::LogoutAll => return,
            Action::Remove
                if ui.get_panel() != Panel::Remove
                    || ui.get_deletion_needs_refresh()
                    || ui.get_selected().id != value =>
            {
                return;
            }
            _ => {}
        }
        perform(Request::Perform(action, value.into()));
    });
    let weak = window.as_weak();
    ui.on_submit(
        move |question, value| match api::SourceLimit::try_from(value) {
            Ok(limit) => send(Request::Submit(question.into(), limit)),
            Err(message) => {
                let app = weak.unwrap();
                let ui = app.global::<Ui>();
                ui.set_error(true);
                ui.set_notice(message.into());
            }
        },
    );
    let stop = paused.clone();
    ui.on_pause(move || {
        stop.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        ole::cancel();
    });
    let result = window.run();
    paused.store(true, Ordering::Relaxed);
    result
}
