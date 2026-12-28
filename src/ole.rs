//! Windows drag source. COM can call the data object from Explorer after the
//! modal drag loop exits. Neither the worker nor its staging belongs to the loop.
#![allow(non_snake_case)]

use std::{
    cell::RefCell,
    os::windows::io::AsRawHandle,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
    },
    thread,
};

use windows::Win32::{
    Foundation::*,
    System::{
        Com::*,
        Ole::*,
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
    },
    UI::Shell::{IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl},
};
use windows_core::{BOOL, HRESULT, Ref, Result, implement};

use crate::export::Staged;

mod data;
mod image;
mod stream;

pub(crate) use data::read_file_paths;

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() }
    }
}

// Balance our own initialization on the same thread, not when DoDragDrop
// returns: async targets can still need this STA for marshaled calls.
thread_local! {
    static STA: Result<Apartment> = unsafe { OleInitialize(None) }.map(|_| Apartment);
    static ACTIVE: RefCell<Weak<Transfer>> = const { RefCell::new(Weak::new()) };
}

pub(crate) fn initialize() -> Result<()> {
    STA.with(|sta| sta.as_ref().map(|_| ()).map_err(Clone::clone))
}

// After the drop, a target can be waiting for user input without any download
// in progress. In that case the worker's pause flag alone will never be read.
pub(crate) fn cancel() {
    if let Some(t) = ACTIVE.with_borrow(Weak::upgrade)
        && !t.finished.load(SeqCst)
    {
        t.failed.store(true, SeqCst);
        t.try_finish();
    }
}

pub(crate) fn start(
    items: Vec<(String, u64)>,
    folders: bool,
    icon: &slint::Image,
    tint: slint::Color,
    scale: f32,
    fetch: impl Fn(Option<usize>) -> anyhow::Result<Arc<Staged>> + Send + Sync + 'static,
    finish: impl Fn(bool) + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let transfer = Transfer::new(items, folders, Box::new(fetch), Box::new(finish));
    anyhow::ensure!(
        ACTIVE
            .with_borrow(Weak::upgrade)
            .is_none_or(|t| t.finished.load(SeqCst)),
        "A drag is already in progress."
    );
    ACTIVE.replace(Arc::downgrade(&transfer));
    anyhow::ensure!(
        !transfer.items.is_empty() && transfer.items.len() <= i32::MAX as usize,
        "Invalid export selection."
    );
    if !folders {
        crate::export::validate_names(transfer.items.iter().map(|(name, _)| name.as_str()))?;
    }
    initialize()?;
    let object: IDataObject = Data {
        transfer: transfer.clone(),
        formats: data::Formats::new()?,
    }
    .into();
    let source: IDropSource = Source {
        preview: image::Preview::new(icon, tint, scale, transfer.items.len() > 1).ok(),
        transfer: transfer.clone(),
    }
    .into();
    let mut effect = DROPEFFECT_NONE;
    let result = unsafe { DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect) };
    transfer.drag_returned(result, effect);
    result.ok()?;
    Ok(())
}

#[implement(IDropSource)]
struct Source {
    preview: Option<image::Preview>,
    transfer: Arc<Transfer>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        let cancel = escape.as_bool() || self.transfer.failed.load(SeqCst);
        if !cancel && keys.0 & MK_LBUTTON.0 != 0 {
            return S_OK;
        }
        if let Some(preview) = &self.preview {
            preview.hide();
        }
        if cancel {
            self.transfer.failed.store(true, SeqCst);
            DRAGDROP_S_CANCEL
        } else {
            self.transfer.released.store(true, SeqCst);
            DRAGDROP_S_DROP
        }
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        let Some(preview) = &self.preview else {
            return DRAGDROP_S_USEDEFAULTCURSORS;
        };
        // OLE's default copy cursor includes a dotted drag ghost. The layered
        // preview already supplies the image; set just the pointer feedback.
        preview.follow();
        preview.set_cursor(effect.0 & DROPEFFECT_COPY.0 != 0);
        S_OK
    }
}

#[derive(Default)]
struct Slot {
    staged: OnceLock<Option<Arc<Staged>>>,
    extracted: AtomicBool,
}

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const ENDED: u8 = 2;

type Fetch = dyn Fn(Option<usize>) -> anyhow::Result<Arc<Staged>> + Send + Sync;
struct Transfer {
    ui: thread::ThreadId,
    items: Vec<(String, u64)>,
    folders: bool,
    slots: Vec<Slot>,
    fetch: Box<Fetch>,
    finish: Box<dyn Fn(bool) + Send + Sync>,
    released: AtomicBool,
    returned: AtomicBool,
    dropped: AtomicBool,
    finished: AtomicBool,
    failed: AtomicBool,
    async_mode: AtomicBool,
    operation: AtomicU8,
}

impl Transfer {
    fn new(
        items: Vec<(String, u64)>,
        folders: bool,
        fetch: Box<Fetch>,
        finish: Box<dyn Fn(bool) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ui: thread::current().id(),
            slots: (0..if folders { 1 } else { items.len() })
                .map(|_| Slot::default())
                .collect(),
            items,
            folders,
            fetch,
            finish,
            released: AtomicBool::new(false),
            returned: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            async_mode: AtomicBool::new(true),
            operation: AtomicU8::new(IDLE),
        })
    }

    fn load(&self, index: Option<usize>) -> Result<&Staged> {
        self.slots[index.unwrap_or(0)]
            .staged
            .get_or_init(|| (self.fetch)(index).ok())
            .as_deref()
            .ok_or_else(|| STG_E_READFAULT.into())
    }

    fn stage(self: &Arc<Self>, index: Option<usize>) -> Result<&Staged> {
        // Do not wait on a worker channel or a concurrently initializing
        // OnceLock on the STA. Pump COM and window messages even if the target
        // falls back to synchronous extraction. Nested requests join the same
        // spool off-thread, with no UI locks held across message dispatch.
        let slot = &self.slots[index.unwrap_or(0)];
        if thread::current().id() == self.ui && slot.staged.get().is_none() {
            let transfer = self.clone();
            let job = thread::Builder::new()
                .spawn(move || transfer.load(index).map(|_| ()))
                .map_err(|_| E_FAIL)?;
            unsafe {
                CoWaitForMultipleHandles(
                    COWAIT_DISPATCH_WINDOW_MESSAGES.0 as u32,
                    u32::MAX,
                    &[HANDLE(job.as_raw_handle())],
                )?;
            }
            job.join().map_err(|_| E_FAIL)??;
        }
        self.load(index)
    }

    fn drag_returned(&self, result: HRESULT, effect: DROPEFFECT) {
        if result != DRAGDROP_S_DROP {
            self.failed.store(true, SeqCst);
        }
        self.dropped.store(
            result == DRAGDROP_S_DROP && effect == DROPEFFECT_COPY,
            SeqCst,
        );
        self.returned.store(true, SeqCst);
        self.try_finish();
    }

    // EndOperation can arrive on either side of DoDragDrop's return. Neither
    // implies Release: Explorer can retain streams for previews or indexing.
    // End the worker's busy state once, but let each reader keep its spool.
    fn try_finish(&self) {
        if !self.returned.load(SeqCst) {
            return;
        }
        let operation = self.operation.load(SeqCst);
        if operation == RUNNING && !self.failed.load(SeqCst) {
            return;
        }
        self.notify(operation == ENDED && self.dropped.load(SeqCst) && !self.failed.load(SeqCst));
    }

    fn notify(&self, verified: bool) {
        if !self.finished.swap(true, SeqCst) {
            (self.finish)(verified);
        }
    }

    fn complete(&self) -> bool {
        // This only permits *verification*. HDROP has no per-file receipt,
        // so the worker must still check the real destination before removal.
        self.slots.iter().all(|slot| slot.extracted.load(SeqCst))
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        // Setup failed before the drag started.
        self.notify(false);
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Data {
    transfer: Arc<Transfer>,
    formats: data::Formats,
}

impl Drop for Data {
    fn drop(&mut self) {
        // A target abandoned extraction without EndOperation. Its streams
        // may still be alive, but cannot provide a successful receipt.
        self.transfer.notify(false);
    }
}

impl IDataObjectAsyncCapability_Impl for Data_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        self.transfer.async_mode.store(enabled.as_bool(), SeqCst);
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.transfer.async_mode.load(SeqCst).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        let t = &self.transfer;
        if t.returned.load(SeqCst)
            || !t.async_mode.load(SeqCst)
            || t.operation
                .compare_exchange(IDLE, RUNNING, SeqCst, SeqCst)
                .is_err()
        {
            t.failed.store(true, SeqCst);
            return Err(E_UNEXPECTED.into());
        }
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok((self.transfer.operation.load(SeqCst) == RUNNING).into())
    }
    fn EndOperation(&self, status: HRESULT, _: Ref<IBindCtx>, effect: u32) -> Result<()> {
        let t = &self.transfer;
        // Publish the outcome before ENDED, so a concurrent drag return
        // cannot offer removal for a failed or partial copy.
        if status != S_OK || effect != DROPEFFECT_COPY.0 || !t.complete() {
            t.failed.store(true, SeqCst);
        }
        if t.operation
            .compare_exchange(RUNNING, ENDED, SeqCst, SeqCst)
            .is_err()
        {
            return Err(E_UNEXPECTED.into());
        }
        t.try_finish();
        Ok(())
    }
}
