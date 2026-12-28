//! Winit 0.30 delivers one event per path, without cursor coordinates. Feed
//! Slint's normal DropArea hit testing, just as the Qt backend does directly.
use std::{cell::RefCell, rc::Rc, time::Duration};

use i_slint_core::{
    input::BackendDragEvent,
    items::{AllowedDragActions, DragAction, DropEvent},
    window::WindowInner,
};
use slint::{
    ComponentHandle, DataTransfer, LogicalPosition, Timer, TimerMode, Window,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};

#[cfg(target_os = "linux")]
pub fn configure() -> Result<(), slint::PlatformError> {
    use slint::winit_030::{
        SlintEvent,
        winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11},
    };
    // Winit 0.30 supports native file drops on X11/XWayland, not Wayland.
    if std::env::var_os("DISPLAY").is_some() && std::env::var_os("SLINT_BACKEND").is_none() {
        let mut builder = EventLoop::<SlintEvent>::with_user_event();
        builder.with_x11();
        slint::BackendSelector::new()
            .with_winit_event_loop_builder(builder)
            .select()?;
    }
    Ok(())
}

// Winit canonicalizes Xdnd paths, silently replacing a symlink with its
// target. Use the original local URI list for this native drop only.
#[cfg(target_os = "linux")]
fn original_paths(window: &Window) -> Option<Vec<std::path::PathBuf>> {
    use x11rb::protocol::xproto::ConnectionExt;
    let id = window.with_winit_window(|w| u64::from(w.id()))?;
    let (connection, _) = x11rb::connect(None).ok()?;
    let atom = |name| Some(connection.intern_atom(true, name).ok()?.reply().ok()?.atom);
    let list = connection
        .get_property(
            false,
            id.try_into().ok()?,
            atom(b"XdndSelection")?,
            atom(b"text/uri-list")?,
            0,
            1024 * 1024,
        )
        .ok()?
        .reply()
        .ok()?;
    if list.bytes_after != 0 || list.format != 8 {
        return None;
    }
    local_files(std::str::from_utf8(&list.value).ok()?)
}

#[cfg(target_os = "linux")]
fn local_files(list: &str) -> Option<Vec<std::path::PathBuf>> {
    list.lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let path = line.strip_prefix("file://")?;
            if !path.starts_with('/') || path.contains(['?', '#']) {
                return None;
            }
            let decoded = percent_encoding::percent_decode_str(path)
                .decode_utf8()
                .ok()?;
            (!decoded.contains('\0')).then(|| std::path::PathBuf::from(decoded.as_ref()))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn cursor(window: &Window) -> Option<LogicalPosition> {
    use x11rb::{protocol::xproto::ConnectionExt, rust_connection::RustConnection};
    thread_local! { static CONNECTION: Option<RustConnection> = x11rb::connect(None).ok().map(|(connection, _)| connection); }
    let id = window.with_winit_window(|w| u64::from(w.id()))?;
    CONNECTION.with(|connection| {
        let p = connection
            .as_ref()?
            .query_pointer(id.try_into().ok()?)
            .ok()?
            .reply()
            .ok()?;
        Some(
            slint::PhysicalPosition::new(p.win_x.into(), p.win_y.into())
                .to_logical(window.scale_factor()),
        )
    })
}

#[cfg(target_os = "windows")]
fn cursor(window: &Window) -> Option<LogicalPosition> {
    use windows_sys::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
    let mut p = POINT::default();
    // SAFETY: p is writable for the duration of this synchronous call.
    if unsafe { GetCursorPos(&mut p) } == 0 {
        return None;
    }
    let origin = window.with_winit_window(|w| w.inner_position().ok())??;
    Some(
        slint::PhysicalPosition::new(p.x - origin.x, p.y - origin.y)
            .to_logical(window.scale_factor()),
    )
}

fn dispatch(window: &Window, position: LogicalPosition, data: DataTransfer, commit: bool) {
    let mut event = DropEvent::default();
    event.data = data;
    event.position = position;
    event.proposed_action = DragAction::Copy;
    let allowed = AllowedDragActions {
        copy: true,
        move_: false,
        link: false,
    };
    WindowInner::from_pub(window).process_drag_event(if commit {
        BackendDragEvent::Drop { event, allowed }
    } else {
        BackendDragEvent::Move { event, allowed }
    });
}

pub fn bind(app: &crate::App) {
    let hover = Timer::default();
    let files = Rc::new(RefCell::new(Vec::new()));
    let weak = app.as_weak();
    app.window().on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::HoveredFile(path) if !hover.running() => {
                let mut data = DataTransfer::default();
                data.set_file_paths([path]);
                let weak = weak.clone();
                hover.start(TimerMode::Repeated, Duration::from_millis(32), move || {
                    if let Some(app) = weak.upgrade()
                        && let Some(p) = cursor(app.window())
                    {
                        dispatch(app.window(), p, data.clone(), false);
                    }
                });
            }
            WindowEvent::HoveredFileCancelled => {
                hover.stop();
                WindowInner::from_pub(window).process_drag_event(BackendDragEvent::Leave);
            }
            WindowEvent::DroppedFile(path) => {
                hover.stop();
                files.borrow_mut().push(path.clone());
                if files.borrow().len() == 1 {
                    let files = files.clone();
                    let weak = weak.clone();
                    let position = cursor(window);
                    // All paths in one native drop are delivered synchronously.
                    Timer::single_shot(Duration::ZERO, move || {
                        let paths = std::mem::take(&mut *files.borrow_mut());
                        let Some(app) = weak.upgrade() else { return };
                        #[cfg(target_os = "linux")]
                        let Some(paths) =
                            original_paths(app.window()).filter(|v| v.len() == paths.len())
                        else {
                            let ui = app.global::<crate::Ui>();
                            ui.set_error(true);
                            ui.set_notice(
                                "Could not verify the dropped file paths. Use Upload instead."
                                    .into(),
                            );
                            WindowInner::from_pub(app.window())
                                .process_drag_event(BackendDragEvent::Leave);
                            return;
                        };
                        if let Some(p) = position {
                            let mut data = DataTransfer::default();
                            data.set_file_paths(paths);
                            dispatch(app.window(), p, data, true);
                        } else {
                            let ui = app.global::<crate::Ui>();
                            ui.set_error(true);
                            ui.set_notice(
                                "Could not locate the drop. Drop the items again over My files."
                                    .into(),
                            );
                        }
                        WindowInner::from_pub(app.window())
                            .process_drag_event(BackendDragEvent::Leave);
                    });
                }
            }
            _ => (),
        }
        EventResult::Propagate
    });
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn native_drop_only_accepts_local_file_lists() {
    let paths = local_files("file:///tmp/one%20two\r\nfile:///tmp/%CE%B2.txt\r\n").unwrap();
    assert_eq!(paths[0], std::path::Path::new("/tmp/one two"));
    assert_eq!(paths[1], std::path::Path::new("/tmp/β.txt"));
    for input in [
        "file://other/tmp/a",
        "file:///tmp/a%00",
        "https://example.org",
        "/tmp/a",
    ] {
        assert!(local_files(input).is_none());
    }
}
