use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_TRAYICON: u32 = WM_USER + 200;
const TRAY_ID_OPEN: usize = 1001;
const TRAY_ID_LAUNCH_GUI: usize = 1002;
const TRAY_ID_STOP_WSL: usize = 1003;
const TRAY_ID_EXIT: usize = 1004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TrayAction {
    Open,
    LaunchGui,
    StopWsl,
    Exit,
}

pub struct NativeTray {
    pub rx: Receiver<TrayAction>,
    hwnd: isize,
}

impl Drop for NativeTray {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }
}

pub fn start_native_tray(icon_path: PathBuf, ctx: eframe::egui::Context) -> NativeTray {
    let (action_tx, action_rx) = channel();
    let (hwnd_tx, hwnd_rx) = channel();

    std::thread::spawn(move || unsafe {
        run_tray_loop(icon_path, action_tx, hwnd_tx, ctx);
    });

    let hwnd = hwnd_rx.recv().unwrap_or(0);

    NativeTray {
        rx: action_rx,
        hwnd,
    }
}

struct TrayThreadState {
    tx: Sender<TrayAction>,
    ctx: eframe::egui::Context,
}

pub unsafe fn restore_main_window() {
    let title = encode_wide("WSL Ubuntu Manager");
    let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
    if !hwnd.is_null() {
        ShowWindow(hwnd, SW_RESTORE);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

unsafe fn run_tray_loop(
    icon_path: PathBuf,
    tx: Sender<TrayAction>,
    hwnd_tx: Sender<isize>,
    ctx: eframe::egui::Context,
) {
    let hinstance = GetModuleHandleW(std::ptr::null());
    let class_name = encode_wide("WSLUbuntuTrayClass");

    let wnd_class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: 0 as _,
        hCursor: 0 as _,
        hbrBackground: 0 as _,
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: 0 as _,
    };

    RegisterClassExW(&wnd_class);

    let state = Box::new(TrayThreadState { tx, ctx });
    let state_ptr = Box::into_raw(state);

    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        class_name.as_ptr(),
        0,
        0,
        0,
        0,
        0,
        0 as _,
        0 as _,
        hinstance,
        state_ptr as _,
    );

    if hwnd.is_null() {
        let _ = hwnd_tx.send(0);
        return;
    }
    let _ = hwnd_tx.send(hwnd as isize);

    // Load icon
    let wide_icon = encode_wide(icon_path);
    let hicon = LoadImageW(
        0 as _,
        wide_icon.as_ptr(),
        IMAGE_ICON,
        32,
        32,
        LR_LOADFROMFILE | LR_DEFAULTSIZE,
    ) as HICON;

    let hicon_final = if !hicon.is_null() {
        hicon
    } else {
        LoadIconW(0 as _, IDI_APPLICATION)
    };

    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = hicon_final;

    let tip = encode_wide("WSL Ubuntu Manager");
    for (i, c) in tip.iter().take(127).enumerate() {
        nid.szTip[i] = *c;
    }

    Shell_NotifyIconW(NIM_ADD, &mut nid);

    // Blocking Win32 message loop (0% idle CPU)
    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, 0 as _, 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    // Clean up
    Shell_NotifyIconW(NIM_DELETE, &mut nid);
    if !hicon.is_null() {
        DestroyIcon(hicon);
    }
    DestroyWindow(hwnd);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    static mut STATE: Option<*mut TrayThreadState> = None;

    match msg {
        WM_CREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            STATE = Some(cs.lpCreateParams as *mut TrayThreadState);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            PostQuitMessage(0);
            0
        }
        WM_TRAYICON => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                restore_main_window();
                if let Some(state_ptr) = STATE {
                    (*state_ptr).ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                    (*state_ptr).ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
                    (*state_ptr).ctx.request_repaint();
                    let _ = (*state_ptr).tx.send(TrayAction::Open);
                }
            } else if event == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as usize;
            if let Some(state_ptr) = STATE {
                match id {
                    TRAY_ID_OPEN => {
                        restore_main_window();
                        (*state_ptr).ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                        (*state_ptr).ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
                        (*state_ptr).ctx.request_repaint();
                        let _ = (*state_ptr).tx.send(TrayAction::Open);
                    }
                    TRAY_ID_LAUNCH_GUI => {
                        let _ = (*state_ptr).tx.send(TrayAction::LaunchGui);
                        (*state_ptr).ctx.request_repaint();
                    }
                    TRAY_ID_STOP_WSL => {
                        let _ = (*state_ptr).tx.send(TrayAction::StopWsl);
                        (*state_ptr).ctx.request_repaint();
                    }
                    TRAY_ID_EXIT => {
                        std::process::exit(0);
                    }
                    _ => {}
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);

    let hmenu = CreatePopupMenu();
    let m1 = encode_wide("🖥️ Open Manager");
    let m2 = encode_wide("🚀 Launch GUI (XFCE)");
    let m3 = encode_wide("🛑 Stop WSL (Free RAM)");
    let m4 = encode_wide("❌ Exit");

    AppendMenuW(hmenu, MF_STRING, TRAY_ID_OPEN, m1.as_ptr());
    AppendMenuW(hmenu, MF_STRING, TRAY_ID_LAUNCH_GUI, m2.as_ptr());
    AppendMenuW(hmenu, MF_STRING, TRAY_ID_STOP_WSL, m3.as_ptr());
    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(hmenu, MF_STRING, TRAY_ID_EXIT, m4.as_ptr());

    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        hmenu,
        TPM_BOTTOMALIGN | TPM_RIGHTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(hmenu);
}

fn encode_wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}
