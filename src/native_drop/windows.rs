//! Winit's default Windows target exposes paths, but not the OLE data object
//! needed to keep Explorer's drag image visible. Register our own target and
//! let the Shell draw the original preview; Slint still decides where to drop.
#![allow(non_snake_case)]

use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

use slint::{
    ComponentHandle, DataTransfer, PhysicalPosition, PlatformError, Weak,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            event::WindowEvent,
            platform::windows::WindowAttributesExtWindows,
            raw_window_handle::{HasWindowHandle, RawWindowHandle},
        },
    },
};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HWND, POINT, POINTL},
        Graphics::Gdi::ScreenToClient,
        System::{Com::*, Ole::*, SystemServices::MODIFIERKEYS_FLAGS},
        UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper},
    },
    core::{Ref, Result, implement},
};

use crate::App;
use i_slint_core::items::DragAction;

pub(crate) fn configure() -> std::result::Result<(), PlatformError> {
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| attributes.with_drag_and_drop(false))
        .select()
}

pub(crate) struct Registration(HWND);

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.0);
        }
    }
}

pub(crate) fn bind(app: &App) -> Rc<OnceCell<Option<Registration>>> {
    let registration = Rc::new(OnceCell::new());
    let pending = Rc::downgrade(&registration);
    let weak = app.as_weak();
    app.window().on_winit_window_event(move |window, event| {
        if !matches!(event, WindowEvent::Destroyed)
            && let Some(pending) = pending.upgrade()
            && pending.get().is_none()
            && let Some(Some(hwnd)) = window.with_winit_window(|native| {
                let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw() else {
                    return None;
                };
                Some(HWND(handle.hwnd.get() as _))
            })
        {
            let _ = pending.set(match register(hwnd, weak.clone()) {
                Ok(target) => Some(target),
                Err(error) => {
                    eprintln!("Windows file drop is unavailable: {error}");
                    None
                }
            });
        }
        EventResult::Propagate
    });
    registration
}

fn register(hwnd: HWND, app: Weak<App>) -> Result<Registration> {
    crate::ole::initialize()?;
    let target: IDropTarget = Target {
        hwnd,
        app,
        helper: unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok(),
        hovered: RefCell::default(),
    }
    .into();
    // OLE retains the target until the registration guard is dropped.
    unsafe { RegisterDragDrop(hwnd, &target)? };
    Ok(Registration(hwnd))
}

fn file_data(object: &IDataObject) -> Option<DataTransfer> {
    let mut data = DataTransfer::default();
    data.set_file_paths(crate::ole::read_file_paths(object)?);
    Some(data)
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    app: Weak<App>,
    helper: Option<IDropTargetHelper>,
    hovered: RefCell<Option<DataTransfer>>,
}

impl Target {
    fn dispatch(
        &self,
        effect: &mut DROPEFFECT,
        screen: POINT,
        data: Option<DataTransfer>,
        commit: bool,
    ) {
        let copy_allowed = (effect.0 & DROPEFFECT_COPY.0) != 0;
        *effect = DROPEFFECT_NONE;
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let window = app.window();
        let mut client = screen;
        if copy_allowed
            && let Some(data) = data
            && unsafe { ScreenToClient(self.hwnd, &mut client) }.as_bool()
        {
            let position =
                PhysicalPosition::new(client.x, client.y).to_logical(window.scale_factor());
            if super::dispatch(window, position, data, commit) == Some(DragAction::Copy) {
                *effect = DROPEFFECT_COPY;
            }
            if !commit {
                return;
            }
        }
        super::leave(window);
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        object: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        let point = POINT { x: pt.x, y: pt.y };
        let data = object.as_ref().and_then(file_data);
        self.hovered.replace(data.clone());
        self.dispatch(effect, point, data, false);
        if let (Some(helper), Some(object)) = (&self.helper, object.as_ref()) {
            let _ = unsafe { helper.DragEnter(self.hwnd, object, &point, *effect) };
        }
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        let point = POINT { x: pt.x, y: pt.y };
        let data = self.hovered.borrow().clone();
        self.dispatch(effect, point, data, false);
        if let Some(helper) = &self.helper {
            let _ = unsafe { helper.DragOver(&point, *effect) };
        }
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.hovered.take();
        if let Some(helper) = &self.helper {
            let _ = unsafe { helper.DragLeave() };
        }
        if let Some(app) = self.app.upgrade() {
            super::leave(app.window());
        }
        Ok(())
    }

    fn Drop(
        &self,
        object: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        let point = POINT { x: pt.x, y: pt.y };
        let data = self
            .hovered
            .take()
            .and_then(|_| object.as_ref().and_then(file_data));
        self.dispatch(effect, point, data, true);
        if let (Some(helper), Some(object)) = (&self.helper, object.as_ref()) {
            let _ = unsafe { helper.Drop(object, &point, *effect) };
        }
        Ok(())
    }
}
