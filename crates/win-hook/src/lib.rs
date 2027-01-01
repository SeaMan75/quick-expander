//! Low-level Windows OS integration layer (`WH_KEYBOARD_LL`, `SendInput`, clipboard listener).
//!
//! # Architecture Overview
//! Windows requires low-level keyboard hooks (`SetWindowsHookExW`) and clipboard listeners
//! (`AddClipboardFormatListener`) to run on a thread with an active Win32 message loop
//! (`GetMessageW` / `DispatchMessageW`).
//!
//! To prevent Windows from silently unhooking a slow keyboard callback (`LowLevelHooksTimeout`),
//! the `WH_KEYBOARD_LL` procedure strictly translates virtual keys to Unicode characters and
//! pushes lightweight [`HookInputEvent`] messages into a lock-free `crossbeam-channel`.
//! All database lookups, trigger matching, and `SendInput` playback execute on a separate
//! worker thread.

//************************ */
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use domain::{EngineCommand, EngineEvent};
use engine::{evaluate_snippet, ActionStep, RenderOutcome, TriggerMatcher, VirtualKeySpec};
use storage::Database;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, GetKeyboardState, MapVirtualKeyExW, SendInput,
    ToUnicodeEx, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_ESCAPE, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RETURN, VK_RIGHT,
    VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, PostThreadMessageW, RegisterClassW, SetForegroundWindow,
    SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, HHOOK, HWND_MESSAGE,
    KBDLLHOOKSTRUCT, MSG, SW_RESTORE, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WM_CLIPBOARDUPDATE,
    WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN, WNDCLASSW,
};

/// Standard Win32 clipboard format identifier for UTF-16LE Unicode text (`CF_UNICODETEXT`).
const CF_UNICODETEXT_FORMAT: u32 = 13;

/// Marker placed in `KEYBDINPUT.dwExtraInfo` so our own `WH_KEYBOARD_LL` callback ignores
/// synthetic keystrokes injected by `SendInput`.
const SYNTHETIC_EXTRA_INFO: usize = 0x5145_5850; // "QEXP"

/// Global flag used by the hook callback to suppress processing during synthetic playback
/// or when the user pauses expansion.
static IS_PAUSED: AtomicBool = AtomicBool::new(false);

/// Flag set temporarily while `quick-expander` writes to the system clipboard so the
/// `WM_CLIPBOARDUPDATE` listener does not record our own pasted snippets into history.
static IGNORE_NEXT_CLIPBOARD: AtomicBool = AtomicBool::new(false);

/// Thread ID of the hidden Win32 message-loop thread (used to post `WM_QUIT` on shutdown).
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Main GUI window handle (`HWND`) stored so tray and hotkey threads can unhide it via Win32.
static MAIN_WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);

/// Records the main GUI window `HWND` while it is focused.
pub fn register_main_window_hwnd(hwnd: isize) {
    if hwnd != 0 {
        MAIN_WINDOW_HWND.store(hwnd, Ordering::SeqCst);
    }
}

/// Captures the current foreground window `HWND` (used by `app-gui` on startup).
pub fn current_foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Unhides and brings the main GUI window to the foreground even when `eframe` is sleeping.
pub fn show_main_window_os() {
    let hwnd = MAIN_WINDOW_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let h = HWND(hwnd as *mut _);
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
        }
    }
}

/// Global sender cloned into the `WH_KEYBOARD_LL` C callback.
static HOOK_TX: std::sync::OnceLock<Sender<HookInputEvent>> = std::sync::OnceLock::new();

/// Lightweight input event forwarded from the real-time hook callback to the worker thread.
#[derive(Debug, Clone)]
enum HookInputEvent {
    /// A printable Unicode character was typed.
    CharTyped { ch: char, hwnd: isize },
    /// `Backspace` was pressed (updates the rolling trigger buffer).
    Backspace { hwnd: isize },
    /// Navigation or context-reset key (`Enter`, `Tab`, `Esc`, arrows) was pressed.
    ResetContext,
    /// Global chord pressed (`Ctrl+Space+Up`) to summon the quick snippet search popup.
    OpenSnippetSearchHotkey { hwnd: isize },
    /// Global hotkey pressed (`Ctrl+Space+Down`) to summon the clipboard overlay.
    OpenClipboardHotkey { hwnd: isize },

    /// OS clipboard content changed (`WM_CLIPBOARDUPDATE`).
    ClipboardChanged { hwnd: isize },
}

/// Handle returned to `app-gui` for controlling the background Windows engine threads.
pub struct WindowsEngineHandle {
    /// Channel for sending commands (`ReloadSnippets`, `SubmitForm`, etc.) to the worker.
    pub cmd_tx: Sender<EngineCommand>,
    /// Channel for receiving UI notifications (`OpenFormPrompt`, `ClipboardUpdated`, etc.).
    pub event_rx: Receiver<EngineEvent>,
}

impl WindowsEngineHandle {
    /// Signals the Win32 message loop to exit cleanly.
    pub fn shutdown(&self) {
        let tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Starts the background Win32 hook/clipboard thread and the database-backed engine worker.
///
/// # Parameters
/// - `db_path`: Path to the SQLite database file (opened on the worker thread).
/// - `on_ui_wake`: Callback invoked whenever an [`EngineEvent`] is pushed (typically calls
///   `egui::Context::request_repaint()` so the GUI wakes immediately).
pub fn start_windows_engine<F>(db_path: PathBuf, on_ui_wake: F) -> Result<WindowsEngineHandle>
where
    F: Fn() + Send + Sync + 'static,
{
    let (hook_tx, hook_rx) = unbounded::<HookInputEvent>();
    let (cmd_tx, cmd_rx) = unbounded::<EngineCommand>();
    let (event_tx, event_rx) = unbounded::<EngineEvent>();

    let _ = HOOK_TX.set(hook_tx);

    // 1. Spawn the dedicated Win32 message-pump thread for WH_KEYBOARD_LL + WM_CLIPBOARDUPDATE.
    thread::Builder::new()
        .name("win32-hook-loop".into())
        .spawn(move || {
            if let Err(err) = run_win32_message_loop() {
                eprintln!("[win-hook] Message loop terminated with error: {err:#}");
            }
        })
        .context("Failed to spawn win32-hook-loop thread")?;

    // 2. Spawn the engine worker thread owning its own SQLite connection and TriggerMatcher.
    thread::Builder::new()
        .name("engine-worker".into())
        .spawn(move || {
            if let Err(err) = run_engine_worker(db_path, hook_rx, cmd_rx, event_tx, on_ui_wake) {
                eprintln!("[win-hook] Engine worker terminated with error: {err:#}");
            }
        })
        .context("Failed to spawn engine-worker thread")?;

    Ok(WindowsEngineHandle { cmd_tx, event_rx })
}

// =============================================================================
// ENGINE WORKER THREAD
// =============================================================================

/// Main event loop coordinating trigger matching, template expansion, and clipboard persistence.
fn run_engine_worker<F>(
    db_path: PathBuf,
    hook_rx: Receiver<HookInputEvent>,
    cmd_rx: Receiver<EngineCommand>,
    event_tx: Sender<EngineEvent>,
    on_ui_wake: F,
) -> Result<()>
where
    F: Fn() + Send + Sync + 'static,
{
    let db = Database::open(&db_path)?;
    let mut matcher = TriggerMatcher::default();
    matcher.reload(db.list_active_triggers()?);

    let last_hwnd = AtomicIsize::new(0);

    loop {
        crossbeam_channel::select! {
            recv(hook_rx) -> msg => {
                let Ok(event) = msg else { break; };
                handle_hook_event(event, &db, &mut matcher, &last_hwnd, &event_tx, &on_ui_wake)?;
            }
            recv(cmd_rx) -> msg => {
                let Ok(cmd) = msg else { break; };
                handle_engine_command(cmd, &db, &mut matcher)?;
            }
        }
    }

    Ok(())
}

/// Processes a single keyboard or clipboard event from the hook thread.
fn handle_hook_event<F>(
    event: HookInputEvent,
    db: &Database,
    matcher: &mut TriggerMatcher,
    last_hwnd: &AtomicIsize,
    event_tx: &Sender<EngineEvent>,
    on_ui_wake: &F,
) -> Result<()>
where
    F: Fn(),
{
    match event {
        HookInputEvent::ResetContext => {
            matcher.clear_history();
        }
        HookInputEvent::Backspace { hwnd } => {
            if last_hwnd.swap(hwnd, Ordering::Relaxed) != hwnd {
                matcher.clear_history();
            } else {
                matcher.handle_backspace();
            }
        }
        HookInputEvent::CharTyped { ch, hwnd } => {
            if last_hwnd.swap(hwnd, Ordering::Relaxed) != hwnd {
                matcher.clear_history();
            }

            let active_app = get_process_exe_name(HWND(hwnd as *mut _));
            let mut matches = matcher.push_char(ch, active_app.as_deref());
            if matches.len() == 1 {
                let matched = matches.remove(0);
                run_matched_snippet(
                    db,
                    &matched.snippet,
                    matched.chars_to_erase,
                    hwnd,
                    event_tx,
                    on_ui_wake,
                )?;
            } else if matches.len() > 1 {
                let chars_to_erase = matches[0].chars_to_erase;
                let trigger_label = matches[0].matched_trigger.clone();
                let candidates = matches.into_iter().map(|m| m.snippet).collect();

                send_backspaces(chars_to_erase);
                let _ = event_tx.send(EngineEvent::OpenSnippetPicker {
                    trigger: trigger_label,
                    candidates,
                    target_hwnd: hwnd,
                });
                show_main_window_os();
                on_ui_wake();
            }
        }
        HookInputEvent::OpenSnippetSearchHotkey { hwnd } => {
            let _ = event_tx.send(EngineEvent::OpenSnippetSearch { target_hwnd: hwnd });
            show_main_window_os();
            on_ui_wake();
        }
        HookInputEvent::OpenClipboardHotkey { hwnd } => {
            let _ = event_tx.send(EngineEvent::OpenClipboardOverlay { target_hwnd: hwnd });
            show_main_window_os();
            on_ui_wake();
        }

        HookInputEvent::ClipboardChanged { hwnd } => {
            if IGNORE_NEXT_CLIPBOARD.swap(false, Ordering::SeqCst) {
                return Ok(());
            }
            if let Some(text) = read_clipboard_text() {
                if !text.is_empty() {
                    let source_app = get_process_exe_name(HWND(hwnd as *mut _));
                    let entry_id = db.record_clipboard_text(&text, source_app.as_deref())?;
                    let _ = db.prune_clipboard_history(500);
                    let _ = event_tx.send(EngineEvent::ClipboardUpdated(entry_id));
                    on_ui_wake();
                }
            }
        }
    }

    Ok(())
}

/// Processes commands sent from `app-gui` (reloading triggers, submitting forms, multi-paste).
/// Evaluates a single matched snippet and either executes its steps or opens a form prompt.
fn run_matched_snippet<F>(
    db: &Database,
    snippet: &domain::Snippet,
    chars_to_erase: usize,
    hwnd: isize,
    event_tx: &Sender<EngineEvent>,
    on_ui_wake: &F,
) -> Result<()>
where
    F: Fn(),
{
    let outcome = evaluate_snippet(snippet, None, |offset| {
        db.get_clipboard_by_offset(offset)
            .ok()
            .flatten()
            .and_then(|e| e.text_content)
    });

    match outcome {
        Ok(RenderOutcome::RequiresForm { fields }) => {
            send_backspaces(chars_to_erase);
            let _ = event_tx.send(EngineEvent::OpenFormPrompt {
                snippet_id: snippet.id,
                title: snippet.title.clone(),
                fields,
                target_hwnd: hwnd,
            });
            show_main_window_os();
            on_ui_wake();
        }

        Ok(RenderOutcome::Ready {
            steps,
            restore_clipboard,
        }) => {
            send_backspaces(chars_to_erase);
            execute_action_steps(&steps, restore_clipboard)?;
        }
        Err(err) => {
            eprintln!("[engine] Template evaluation error: {err}");
        }
    }
    Ok(())
}

/// Processes commands sent from `app-gui` (reloading triggers, submitting forms, multi-paste).
fn handle_engine_command(
    cmd: EngineCommand,
    db: &Database,
    matcher: &mut TriggerMatcher,
) -> Result<()> {
    match cmd {
        EngineCommand::ReloadSnippets => {
            let active = db.list_active_triggers()?;
            matcher.reload(active);
        }
        EngineCommand::ExecuteSnippet {
            snippet_id,
            target_hwnd,
        } => {
            if let Some(snippet) = db.get_snippet(snippet_id)? {
                let outcome = evaluate_snippet(&snippet, None, |offset| {
                    db.get_clipboard_by_offset(offset)
                        .ok()
                        .flatten()
                        .and_then(|e| e.text_content)
                })?;

                match outcome {
                    RenderOutcome::Ready {
                        steps,
                        restore_clipboard,
                    } => {
                        refocus_window(target_hwnd);
                        execute_action_steps(&steps, restore_clipboard)?;
                    }
                    RenderOutcome::RequiresForm { .. } => {
                        // Handled directly by GUI opening the form modal for `snippet`.
                    }
                }
            }
        }

        EngineCommand::SetPaused(paused) => {
            IS_PAUSED.store(paused, Ordering::SeqCst);
            if paused {
                matcher.clear_history();
            }
        }
        EngineCommand::SubmitForm {
            snippet_id,
            values,
            target_hwnd,
        } => {
            if let Some(snippet) = db.get_snippet(snippet_id)? {
                let value_map: HashMap<String, String> = values.into_iter().collect();
                let outcome = evaluate_snippet(&snippet, Some(&value_map), |offset| {
                    db.get_clipboard_by_offset(offset)
                        .ok()
                        .flatten()
                        .and_then(|e| e.text_content)
                })?;

                if let RenderOutcome::Ready {
                    steps,
                    restore_clipboard,
                } = outcome
                {
                    refocus_window(target_hwnd);
                    execute_action_steps(&steps, restore_clipboard)?;
                }
            }
        }
        EngineCommand::PasteClipboardEntries {
            entry_ids,
            separator,
            target_hwnd,
        } => {
            let entries = db.get_clipboard_entries_ordered(&entry_ids)?;
            let combined: String = entries
                .into_iter()
                .filter_map(|e| e.text_content)
                .collect::<Vec<_>>()
                .join(&separator);

            if !combined.is_empty() {
                refocus_window(target_hwnd);
                paste_text_via_clipboard(&combined, true)?;
            }
        }
    }
    Ok(())
}

// =============================================================================
// WIN32 MESSAGE LOOP, KEYBOARD HOOK, AND CLIPBOARD LISTENER
// =============================================================================

/// Initializes the hidden message-only window (`HWND_MESSAGE`) for clipboard events,
/// installs `WH_KEYBOARD_LL`, and runs the blocking `GetMessageW` loop.
fn run_win32_message_loop() -> Result<()> {
    unsafe {
        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        HOOK_THREAD_ID.store(tid, Ordering::SeqCst);

        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name: Vec<u16> = OsString::from("QuickExpanderMessageWindow")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let wc = WNDCLASSW {
            lpfnWndProc: Some(message_window_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinstance,
            None,
        )?;

        AddClipboardFormatListener(hwnd).context("AddClipboardFormatListener failed")?;

        let hook: HHOOK =
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hinstance, 0)
                .context("SetWindowsHookExW(WH_KEYBOARD_LL) failed")?;

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWindowsHookEx(hook);
    }

    Ok(())
}

/// Window procedure for the hidden `HWND_MESSAGE` window receiving `WM_CLIPBOARDUPDATE`.
unsafe extern "system" fn message_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        if let Some(tx) = HOOK_TX.get() {
            let fg = GetForegroundWindow();
            let _ = tx.send(HookInputEvent::ClipboardChanged {
                hwnd: fg.0 as isize,
            });
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Low-level keyboard hook callback (`WH_KEYBOARD_LL`).
///
/// # Extension Point
/// Customize global hotkeys here (currently `Ctrl+Shift+V` triggers `OpenClipboardHotkey`).
unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && !IS_PAUSED.load(Ordering::Relaxed) {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);

        // Ignore synthetic keystrokes generated by our own `SendInput` playback.
        if kb.dwExtraInfo != SYNTHETIC_EXTRA_INFO {
            let msg = wparam.0 as u32;
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if let Some(tx) = HOOK_TX.get() {
                    let vk = VIRTUAL_KEY(kb.vkCode as u16);
                    let fg = GetForegroundWindow();
                    let hwnd_val = fg.0 as isize;

                    let is_down = |vk: VIRTUAL_KEY| -> bool {
                        (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0
                    };

                    let ctrl_down = is_down(VK_CONTROL) || is_down(VK_LCONTROL);
                    let shift_down = is_down(VK_SHIFT) || is_down(VK_LSHIFT);
                    let alt_down = is_down(VK_MENU) || is_down(VK_LMENU);
                    let win_down = is_down(VK_LWIN) || is_down(VK_RWIN);
                    let space_down = is_down(VK_SPACE);

                    let mut key_state = [0u8; 256];
                    let _ = GetKeyboardState(&mut key_state);
                    if shift_down {
                        key_state[VK_SHIFT.0 as usize] = 0x80;
                    }

                    // Global hotkey: Ctrl + Shift + Down -> Open quick snippet search overlay.
                    if ctrl_down && shift_down && !alt_down && !win_down && vk == VK_DOWN {
                        let _ = tx.send(HookInputEvent::OpenSnippetSearchHotkey { hwnd: hwnd_val });
                        // Swallow the Down keystroke so the active window doesn't select text downward.
                        return LRESULT(1);
                    }

                    // Global chord: Ctrl + Space + Down -> Open multi-clip paste overlay.
                    if ctrl_down
                        && space_down
                        && !shift_down
                        && !alt_down
                        && !win_down
                        && vk == VK_DOWN
                    {
                        let _ = tx.send(HookInputEvent::OpenClipboardHotkey { hwnd: hwnd_val });
                        // Swallow the Down keystroke so the active window doesn't scroll.
                        return LRESULT(1);
                    }

                    if vk == VK_BACK {
                        let _ = tx.send(HookInputEvent::Backspace { hwnd: hwnd_val });
                    } else if matches!(
                        vk,
                        VK_RETURN
                            | VK_TAB
                            | VK_ESCAPE
                            | VK_LEFT
                            | VK_RIGHT
                            | VK_UP
                            | VK_DOWN
                            | VK_DELETE
                    ) {
                        let _ = tx.send(HookInputEvent::ResetContext);
                    } else if !ctrl_down && !alt_down && !win_down {
                        // Translate virtual key using the foreground thread's active keyboard layout
                        // so Cyrillic / Latin characters are resolved accurately.
                        let fg_thread = GetWindowThreadProcessId(fg, None);
                        let layout = GetKeyboardLayout(fg_thread);
                        let mut utf16_buf = [0u16; 4];

                        let count = ToUnicodeEx(
                            kb.vkCode,
                            kb.scanCode,
                            &key_state,
                            &mut utf16_buf,
                            0,
                            layout,
                        );

                        if count > 0 {
                            if let Ok(text) = String::from_utf16(&utf16_buf[..count as usize]) {
                                for ch in text.chars() {
                                    if !ch.is_control() {
                                        let _ = tx
                                            .send(HookInputEvent::CharTyped { ch, hwnd: hwnd_val });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    CallNextHookEx(None, code, wparam, lparam)
}

// =============================================================================
// INPUT INJECTION & CLIPBOARD HELPERS
// =============================================================================

/// Executes a compiled sequence of [`ActionStep`] instructions.
fn execute_action_steps(steps: &[ActionStep], restore_clipboard: bool) -> Result<()> {
    for step in steps {
        match step {
            ActionStep::InsertText(text) => {
                // For short single-line strings, Unicode SendInput is instant and avoids
                // touching the clipboard; for multi-line or long blocks, Ctrl+V is much faster.
                if text.len() <= 32 && !text.contains('\n') && !text.contains('\r') {
                    send_unicode_text(text);
                } else {
                    paste_text_via_clipboard(text, restore_clipboard)?;
                }
            }
            ActionStep::KeyPress(spec) => {
                send_virtual_key_spec(spec);
            }
            ActionStep::DelayMs(ms) => {
                thread::sleep(Duration::from_millis(*ms));
            }
        }
    }
    Ok(())
}

/// Sends `count` synthetic `Backspace` keystrokes to erase the typed trigger abbreviation.
fn send_backspaces(count: usize) {
    if count == 0 {
        return;
    }
    let mut inputs = Vec::with_capacity(count * 2);
    for _ in 0..count {
        inputs.push(make_vk_input(VK_BACK, false));
        inputs.push(make_vk_input(VK_BACK, true));
    }
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
    // Brief yield so the target application processes the backspaces before text arrives.
    thread::sleep(Duration::from_millis(12));
}

/// Injects UTF-16 characters directly via `KEYEVENTF_UNICODE` (layout-independent).
fn send_unicode_text(text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return;
    }

    let mut inputs = Vec::with_capacity(utf16.len() * 2);
    for code_unit in utf16 {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: code_unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: SYNTHETIC_EXTRA_INFO,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: code_unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: SYNTHETIC_EXTRA_INFO,
                },
            },
        });
    }

    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Pastes text via `CF_UNICODETEXT` + `Ctrl+V`, optionally restoring previous clipboard contents.
fn paste_text_via_clipboard(text: &str, restore_previous: bool) -> Result<()> {
    let previous = if restore_previous {
        read_clipboard_text()
    } else {
        None
    };

    write_clipboard_text(text)?;
    thread::sleep(Duration::from_millis(15));

    // Send Ctrl + V.
    let paste_inputs = [
        make_vk_input(VK_CONTROL, false),
        make_vk_input(VK_V, false),
        make_vk_input(VK_V, true),
        make_vk_input(VK_CONTROL, true),
    ];
    unsafe {
        SendInput(&paste_inputs, std::mem::size_of::<INPUT>() as i32);
    }

    if let Some(prev_text) = previous {
        // Wait for the target application to consume WM_PASTE before restoring the clipboard.
        thread::sleep(Duration::from_millis(80));
        let _ = write_clipboard_text(&prev_text);
    }

    Ok(())
}

/// Translates a [`VirtualKeySpec`] into Win32 key down/up events.
fn send_virtual_key_spec(spec: &VirtualKeySpec) {
    match spec {
        VirtualKeySpec::Enter => tap_vk(VK_RETURN),
        VirtualKeySpec::Tab => tap_vk(VK_TAB),
        VirtualKeySpec::Escape => tap_vk(VK_ESCAPE),
        VirtualKeySpec::Backspace => tap_vk(VK_BACK),
        VirtualKeySpec::Delete => tap_vk(VK_DELETE),
        VirtualKeySpec::Up => tap_vk(VK_UP),
        VirtualKeySpec::Down => tap_vk(VK_DOWN),
        VirtualKeySpec::Left => tap_vk(VK_LEFT),
        VirtualKeySpec::Right => tap_vk(VK_RIGHT),
        VirtualKeySpec::Combo(combo) => send_key_combo(combo),
    }
}

/// Parses and sends a chord such as `"Ctrl+Shift+S"` or `"Alt+Tab"`.
fn send_key_combo(combo: &str) {
    let mut modifiers = Vec::new();
    let mut main_key: Option<VIRTUAL_KEY> = None;

    for part in combo.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers.push(VK_CONTROL),
            "shift" => modifiers.push(VK_SHIFT),
            "alt" | "menu" => modifiers.push(VK_MENU),
            "win" | "super" => modifiers.push(VK_LWIN),
            single if single.len() == 1 => {
                let ch = single.chars().next().unwrap().to_ascii_uppercase();
                if ch.is_ascii_alphanumeric() {
                    main_key = Some(VIRTUAL_KEY(ch as u16));
                }
            }
            "enter" | "return" => main_key = Some(VK_RETURN),
            "tab" => main_key = Some(VK_TAB),
            "esc" | "escape" => main_key = Some(VK_ESCAPE),
            "space" => main_key = Some(VIRTUAL_KEY(0x20)),
            _ => {}
        }
    }

    let mut inputs = Vec::new();
    for &m in &modifiers {
        inputs.push(make_vk_input(m, false));
    }
    if let Some(k) = main_key {
        inputs.push(make_vk_input(k, false));
        inputs.push(make_vk_input(k, true));
    }
    for &m in modifiers.iter().rev() {
        inputs.push(make_vk_input(m, true));
    }

    if !inputs.is_empty() {
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// Presses and releases a single virtual key.
fn tap_vk(vk: VIRTUAL_KEY) {
    let inputs = [make_vk_input(vk, false), make_vk_input(vk, true)];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Helper building a Win32 `INPUT` struct for a virtual key press or release.
fn make_vk_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyExW(vk.0 as u32, MAPVK_VK_TO_VSC, None) } as u16;
    let flags = if key_up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_EXTRA_INFO,
            },
        },
    }
}

/// Restores focus to the original target window before pasting form results or clipboard items.
fn refocus_window(target_hwnd: isize) {
    if target_hwnd != 0 {
        unsafe {
            let _ = SetForegroundWindow(HWND(target_hwnd as *mut _));
        }
        thread::sleep(Duration::from_millis(35));
    }
}

/// Reads UTF-16 text from the Windows clipboard (`CF_UNICODETEXT`).
fn read_clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT_FORMAT).ok()?;
            let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Writes UTF-16 text to the Windows clipboard (`CF_UNICODETEXT`), setting `IGNORE_NEXT_CLIPBOARD`
/// so our listener does not duplicate internal paste operations into history.
fn write_clipboard_text(text: &str) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        OpenClipboard(None).context("Failed to open Windows clipboard")?;
        let write_res: Result<()> = (|| {
            EmptyClipboard().context("EmptyClipboard failed")?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len).context("GlobalAlloc failed")?;
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                anyhow::bail!("GlobalLock returned null (err={:?})", GetLastError());
            }
            ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
            let _ = GlobalUnlock(hmem);

            IGNORE_NEXT_CLIPBOARD.store(true, Ordering::SeqCst);
            SetClipboardData(
                CF_UNICODETEXT_FORMAT,
                windows::Win32::Foundation::HANDLE(hmem.0),
            )
            .context("SetClipboardData failed")?;
            Ok(())
        })();
        let _ = CloseClipboard();
        write_res
    }
}

/// Resolves the lowercase executable filename (e.g., `"notepad.exe"`) for a window handle.
fn get_process_exe_name(hwnd: HWND) -> Option<String> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(proc_handle);

        if !ok || size == 0 {
            return None;
        }
        let full_path = OsString::from_wide(&buf[..size as usize]);
        std::path::Path::new(&full_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_ascii_lowercase())
    }
}
