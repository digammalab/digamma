//! Windows sends session notifications straight to the window procedure.
//! They can bypass both the event-loop message filter and CloseRequested.
use super::{AppWindow, TabManager, decode, directory, encode};
use slint::{
    ComponentHandle,
    winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    time::Instant,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};

const WM_ENDSESSION: u32 = 0x0016;
const WM_NCDESTROY: u32 = 0x0082;
type Procedure = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;

#[link(name = "comctl32")]
unsafe extern "system" {
    fn SetWindowSubclass(window: HWND, callback: Procedure, id: usize, data: usize) -> i32;
    fn RemoveWindowSubclass(window: HWND, callback: Procedure, id: usize) -> i32;
    fn DefSubclassProc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT;
}

// One main window per UI thread. Keep Rust pointers out of native message data.
thread_local! {
    static TABS: RefCell<Weak<RefCell<TabManager>>> = const { RefCell::new(Weak::new()) };
}

fn flush(tabs: &mut TabManager) {
    if !tabs.preferences.md_recover_drafts {
        return;
    }
    for session in tabs.sessions_mut() {
        let Some(note) = session.markdown.as_mut().filter(|n| n.dirty()) else {
            continue;
        };
        let tracker = &mut note.draft;
        // A pending writer owns the previous revision. Wait for its commit
        // before taking the next slot, even if the debounce has not expired.
        if tracker.finish().is_ok() && tracker.due.is_none() && tracker.slots.is_some() {
            continue;
        }
        if tracker.due.is_none() {
            tracker.changed(Instant::now());
        }
        let result = tracker
            .snapshot(session.generation, &session.path, &note.text, directory)
            .and_then(|(store, draft)| store.save(&draft, decode, encode));
        if result.is_ok() {
            tracker.due = None;
        }
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    // Let Windows query or cancel immediately. Only the confirmed end is
    // a final checkpoint. Do not dispatch UI events or display dialogs here.
    if message == WM_ENDSESSION && w != 0 {
        let _ = std::panic::catch_unwind(|| {
            if let Ok(Some(state)) = TABS.try_with(|tabs| tabs.borrow().upgrade())
                && let Ok(mut tabs) = state.try_borrow_mut()
            {
                flush(&mut tabs);
            }
        });
    } else if message == WM_NCDESTROY {
        // SAFETY: this is the same subclass and window on the owner thread.
        unsafe { RemoveWindowSubclass(window, procedure, id) };
    }
    // SAFETY: forward the original message to the rest of the subclass chain.
    unsafe { DefSubclassProc(window, message, w, l) }
}

fn attach(window: HWND, state: &Rc<RefCell<TabManager>>) -> bool {
    // SAFETY: called on the thread that owns the live main window. The
    // callback is static and can outlive the application state.
    if unsafe { SetWindowSubclass(window, procedure, 1, 0) } == 0 {
        return false;
    }
    TABS.set(Rc::downgrade(state));
    true
}

pub(crate) fn install_session_end(ui: &AppWindow, state: &Rc<RefCell<TabManager>>) -> bool {
    ui.window()
        .with_winit_window(|native| {
            let Ok(handle) = native.window_handle() else {
                return false;
            };
            let RawWindowHandle::Win32(raw) = handle.as_raw() else {
                return false;
            };
            attach(raw.hwnd.get() as HWND, state)
        })
        .unwrap_or(false)
}
