//! The Windows common item dialogs have a modal message loop. Each
//! dialog gets its own STA so the application can still stop the script
//! or close the window that asked for it. Only the answer crosses threads.

use std::cell::OnceCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use winsafe::{self as w, co, prelude::*, IFileDialog, HWND};

use super::{Answer, Kind, Parent, Request, Shown};

pub(super) fn platform_show(
    request: &Request,
    parent: Parent,
    send: mpsc::Sender<Answer>,
    wake: impl Fn() + Send + 'static,
) -> Option<Shown> {
    let Parent::Win32(id) = parent else {
        return None;
    };
    let owner_thread = w::GetCurrentThreadId();
    let cancel = Arc::new(AtomicBool::new(false));
    let dropped = cancel.clone();
    let request = request.clone();
    std::thread::Builder::new()
        .name("file panel".into())
        .spawn(move || {
            let answer = ask(&request, owner_thread, id, dropped).unwrap_or(Answer::Unavailable);
            let _ = send.send(answer);
            wake();
        })
        .ok()?;
    Some(Shown { cancel })
}

// Get a safe handle from the UI thread's windows. A window that closed
// while the panel was starting must not leave an unowned dialog.
fn owner(thread: u32, id: isize) -> Option<HWND> {
    let mut found = None;
    let _ = w::EnumThreadWindows(thread, |hwnd| {
        if hwnd.ptr() as isize == id {
            found = Some(hwnd);
            return false;
        }
        true
    });
    found
}

fn ask(request: &Request, thread: u32, id: isize, cancel: Arc<AtomicBool>) -> Option<Answer> {
    let _com =
        w::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE).ok()?;
    let class = match request.kind {
        Kind::Open => &co::CLSID::FileOpenDialog,
        Kind::Save => &co::CLSID::FileSaveDialog,
    };
    let panel =
        w::CoCreateInstance::<IFileDialog>(class, None::<&w::IUnknown>, co::CLSCTX::INPROC_SERVER)
            .ok()?;
    let flags = co::FOS::FORCEFILESYSTEM
        | co::FOS::NOCHANGEDIR
        | co::FOS::PATHMUSTEXIST
        | co::FOS::DONTADDTORECENT
        | match request.kind {
            Kind::Open => co::FOS::FILEMUSTEXIST,
            // Naming the file must leave creation to the application's
            // exclusive create, even if the user accepts an existing name.
            Kind::Save => {
                co::FOS::OVERWRITEPROMPT | co::FOS::NOTESTFILECREATE | co::FOS::STRICTFILETYPES
            }
        };
    panel.SetOptions(panel.GetOptions().ok()? | flags).ok()?;
    panel.SetTitle(&request.title).ok()?;
    if let Some(folder) = request
        .folder
        .as_deref()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty())
    {
        if let Ok(item) =
            w::SHCreateItemFromParsingName::<w::IShellItem>(folder, None::<&w::IBindCtx>)
        {
            let _ = panel.SetFolder(&item);
        }
    }
    if !request.name.is_empty() {
        panel.SetFileName(&request.name).ok()?;
    }
    if let Some(extension) = request.extension {
        let pattern = format!("*.{extension}");
        let label = format!("FileMaker Files ({pattern})");
        panel.SetFileTypes(&[(label, pattern)]).ok()?;
        panel.SetDefaultExtension(extension).ok()?;
    } else if request.pictures {
        panel.SetFileTypes(PICTURES).ok()?;
    } else {
        panel.SetFileTypes(&[ALL]).ok()?;
    }
    panel.SetFileTypeIndex(1).ok()?;

    // Sample the modifier at acceptance. Shift may already have been
    // released by the time Show returns.
    let asking = Arc::new(AtomicBool::new(false));
    let events = w::IFileDialogEvents::new_impl();
    let cookie = if request.modifiers {
        let held = asking.clone();
        events.OnFileOk(move |_| {
            held.store(
                w::GetAsyncKeyState(co::VK::SHIFT) || w::GetAsyncKeyState(co::VK::MENU),
                Ordering::Relaxed,
            );
            Ok(())
        });
        Some(panel.Advise(&events).ok()?)
    } else {
        None
    };
    let parent = owner(thread, id)?;
    if cancel.load(Ordering::Relaxed) {
        return Some(Answer::Canceled);
    }
    CANCEL.with(|flag| flag.set(cancel)).ok()?;
    let timer = HWND::NULL.SetTimer(0, 100, Some(check_cancel)).ok()?;
    let result = panel.Show(&parent);
    let _ = HWND::NULL.KillTimer(timer);
    if let Some(cookie) = cookie {
        let _ = panel.Unadvise(cookie);
    }
    if !result.ok()? {
        return Some(Answer::Canceled);
    }
    let path = panel
        .GetResult()
        .ok()?
        .GetDisplayName(co::SIGDN::FILESYSPATH)
        .ok()?;
    // A lossy UTF-16 conversion must never select a different file.
    if path.is_empty() || path.contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    Some(Answer::Chosen {
        path: PathBuf::from(path),
        asking: asking.load(Ordering::Relaxed),
    })
}

// Each panel has its own thread. Show dispatches timers in its modal
// loop. Sending the dialog's Cancel command there also handles nested
// prompts, one at a time. IFileDialog::Close returned success but left
// the panel open in the Windows probe.
thread_local! {
    static CANCEL: OnceCell<Arc<AtomicBool>> = const { OnceCell::new() };
}

extern "system" fn check_cancel(_: HWND, _: co::WM, _: usize, _: u32) {
    if !CANCEL.with(|slot| slot.get().is_some_and(|flag| flag.load(Ordering::Relaxed))) {
        return;
    }
    let mut active = None;
    let _ = w::EnumThreadWindows(w::GetCurrentThreadId(), |hwnd| {
        if hwnd.IsWindowVisible()
            && hwnd.IsWindowEnabled()
            && hwnd.GetClassName().is_ok_and(|name| name == "#32770")
        {
            active = Some(hwnd);
            return false;
        }
        true
    });
    if let Some(dialog) = active {
        dialog.SendCommand(w::AccelMenuCtrl::Menu(co::DLGID::CANCEL.raw()));
    }
}

const ALL: (&str, &str) = ("All Files", "*.*");
const PICTURES: &[(&str, &str)] = &[
    ("All Pictures", "*.jpg;*.jpeg;*.jfif;*.jpe;*.gif;*.png;*.bmp;*.dib;*.tif;*.tiff;*.wmf;*.emf;*.eps;*.epsf;*.webp;*.avif"),
    ALL,
    ("JPEG", "*.jpg;*.jpeg;*.jfif;*.jpe"),
    ("GIF", "*.gif"),
    ("Portable Network Graphics", "*.png"),
    ("Windows Bitmap", "*.bmp;*.dib"),
    ("TIFF", "*.tif;*.tiff"),
    ("Windows Metafile", "*.wmf"),
    ("Enhanced Metafile", "*.emf"),
    ("Encapsulated PostScript", "*.eps;*.epsf"),
    ("WebP", "*.webp"),
    ("AVIF", "*.avif"),
];
