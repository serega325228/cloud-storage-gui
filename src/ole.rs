//! Windows drag source. COM can call the data object from Explorer after the
//! modal drag loop exits. Neither the worker nor its staging belongs to the loop.
#![allow(non_snake_case)]

use std::{
    os::windows::io::AsRawHandle,
    sync::{
        Arc, OnceLock,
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
mod stream;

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
}

static DRAGGING: AtomicBool = AtomicBool::new(false);
struct DragGuard;
impl Drop for DragGuard {
    fn drop(&mut self) {
        DRAGGING.store(false, SeqCst);
    }
}

pub(crate) fn start(
    items: Vec<(String, u64)>,
    folders: bool,
    fetch: impl Fn(Option<usize>) -> anyhow::Result<Arc<Staged>> + Send + Sync + 'static,
    finish: impl Fn(bool) + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let transfer = Transfer::new(items, folders, Box::new(fetch), Box::new(finish));
    anyhow::ensure!(
        !DRAGGING.swap(true, SeqCst),
        "A drag is already in progress."
    );
    let _guard = DragGuard;
    anyhow::ensure!(
        !transfer.items.is_empty() && transfer.items.len() <= i32::MAX as usize,
        "Invalid export selection."
    );
    if !folders {
        crate::export::validate_names(transfer.items.iter().map(|(name, _)| name.as_str()))?;
    }
    STA.with(|sta| sta.as_ref().map(|_| ()).map_err(Clone::clone))?;
    let object: IDataObject = Data {
        transfer: transfer.clone(),
        formats: data::Formats::new()?,
    }
    .into();
    let source: IDropSource = Source {
        transfer: transfer.clone(),
    }
    .into();
    let mut effect = DROPEFFECT_NONE;
    let result = unsafe { DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect) };
    if result == DRAGDROP_S_DROP && effect == DROPEFFECT_COPY {
        transfer.dropped.store(true, SeqCst);
    } else if result != DRAGDROP_S_DROP {
        transfer.failed.store(true, SeqCst);
    }
    result.ok()?;
    Ok(())
}

#[implement(IDropSource)]
struct Source {
    transfer: Arc<Transfer>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.transfer.failed.load(SeqCst) {
            self.transfer.failed.store(true, SeqCst);
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            self.transfer.released.store(true, SeqCst);
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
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
    dropped: AtomicBool,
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
            dropped: AtomicBool::new(false),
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

    fn complete(&self) -> bool {
        // This only permits *verification*. HDROP has no per-file receipt,
        // so the worker must still check the real destination before removal.
        self.slots.iter().all(|slot| slot.extracted.load(SeqCst))
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        let verified = self.dropped.load(SeqCst)
            && self.operation.load(SeqCst) == ENDED
            && !self.failed.load(SeqCst)
            && self.complete();
        (self.finish)(verified);
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Data {
    transfer: Arc<Transfer>,
    formats: data::Formats,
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
        if !t.async_mode.load(SeqCst)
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
        if t.operation.swap(ENDED, SeqCst) != RUNNING
            || status != S_OK
            || effect != DROPEFFECT_COPY.0
            || !t.complete()
        {
            t.failed.store(true, SeqCst);
        }
        Ok(())
    }
}
