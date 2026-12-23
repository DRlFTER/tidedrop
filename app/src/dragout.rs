//! Dragging files and text out of the app, to drop wherever they're wanted.

use std::cell::RefCell;
use std::mem::ManuallyDrop;

use anyhow::Context;
use windows::core::HSTRING;
use windows::Win32::Foundation::{GlobalFree, HWND};
use windows::Win32::System::Com::{
    IBindCtx, IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::{
    IDropSource, CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_LINK,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, ILFree, SHCreateDataObject, SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
    SHParseDisplayName,
};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use crate::clipboard::{self, Received};

thread_local! {
    static PENDING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Run `job` straight from the message loop. A drag keeps a loop of its own
/// going until the drop; started inside an event handler, it would leave this
/// app's own windows frozen meanwhile, unable to show where the drop goes.
pub fn from_message_loop(job: impl FnOnce() + 'static) {
    PENDING.with(|pending| *pending.borrow_mut() = Some(Box::new(job)));
    unsafe {
        SetTimer(None, 0, 0, Some(run_pending));
    }
}

unsafe extern "system" fn run_pending(_: HWND, _: u32, timer: usize, _: u32) {
    let _ = KillTimer(None, timer);
    if let Some(job) = PENDING.with(|pending| pending.borrow_mut().take()) {
        job();
    }
}

/// Drag `what` from the window under the pointer. Returns once the user has
/// dropped it or given up. The mouse button must still be down.
pub fn start(hwnd: HWND, what: &Received) -> anyhow::Result<()> {
    let data = match what {
        Received::Files(paths) => files(paths)?,
        Received::Text { text, .. } => Some(self::text(text)?),
    };
    // Moved or deleted since they arrived
    let Some(data) = data else {
        return Ok(());
    };
    // Never a move: the files stay where they are. Windows draws
    // the picture under the pointer itself.
    unsafe {
        SHDoDragDrop(
            Some(hwnd),
            &data,
            None::<&IDropSource>,
            DROPEFFECT_COPY | DROPEFFECT_LINK,
        )
    }
    .context("the drag failed")?;
    Ok(())
}

/// The same object Explorer would drag, so every target that takes files from
/// Explorer takes these. None if none of them are there any more.
fn files(paths: &[String]) -> anyhow::Result<Option<IDataObject>> {
    let ids: Vec<*const ITEMIDLIST> = paths
        .iter()
        .filter_map(|path| {
            let mut id = std::ptr::null_mut();
            let found = unsafe {
                SHParseDisplayName(&HSTRING::from(path), None::<&IBindCtx>, &mut id, 0, None)
            };
            found.ok().map(|()| id.cast_const())
        })
        .collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let data = unsafe {
        let data = SHCreateShellItemArrayFromIDLists(&ids)
            .and_then(|items| items.BindToHandler(None::<&IBindCtx>, &BHID_DataObject));
        for id in &ids {
            ILFree(Some(*id));
        }
        data
    };
    Ok(Some(data.context("couldn't get the files ready to drag")?))
}

fn text(text: &str) -> anyhow::Result<IDataObject> {
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let format = FORMATETC {
        cfFormat: CF_UNICODETEXT.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    unsafe {
        // Empty, and takes whatever format it's given
        let data: IDataObject = SHCreateDataObject(None, None, None::<&IDataObject>)?;
        let memory = clipboard::global(&bytes)?;
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: memory },
            pUnkForRelease: ManuallyDrop::new(None),
        };
        // The object owns the memory from here, unless it refuses it
        if let Err(e) = data.SetData(&format, &medium, true) {
            let _ = GlobalFree(Some(memory));
            return Err(e.into());
        }
        Ok(data)
    }
}
