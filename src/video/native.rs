use super::*;
use crate::capture::Button;
use anyhow::bail;
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
pub struct Viewer {
    pub hwnd: HWND,
    focused: bool,
    fullscreen: Option<RECT>,
    hotkey: bool,
    buttons: u8,
    desktop: bool,
    requested: bool,
}
fn key(vk: u16, down: bool) -> Input {
    Input::Key {
        vk,
        scan: 0,
        extended: false,
        down,
    }
}
fn point(p: POINT, r: RECT) -> Input {
    let n = |x: i32, max: i32| {
        (i64::from(x.clamp(0, (max - 1).max(0))) * 65535 / i64::from((max - 1).max(1))) as u16
    };
    Input::MouseAbs {
        x: n(p.x, r.right),
        y: n(p.y, r.bottom),
    }
}
impl Drop for Viewer {
    fn drop(&mut self) {
        unsafe {
            if self.hotkey {
                UnregisterHotKey(self.hwnd, 8);
            }
            if GetCapture() == self.hwnd {
                ReleaseCapture();
            }
            DestroyWindow(self.hwnd);
        }
    }
}
impl Viewer {
    pub fn new(desktop: bool, bench: bool) -> Result<Self> {
        unsafe {
            let instance =
                windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
            let class = windows_sys::w!("OnePC.Video.Flip");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class,
                ..Default::default()
            };
            ensure!(RegisterClassW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS);
            let h = CreateWindowExW(
                if bench {
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
                } else {
                    0
                },
                class,
                windows_sys::w!("OnePC · F8 свой ПК / удалённый · F11 весь экран · F12 выход"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                32,
                72,
                if bench { 320 } else { 1280 },
                if bench { 180 } else { 760 },
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            );
            ensure!(!h.is_null(), "Не удалось создать окно");
            let hotkey = !bench && RegisterHotKey(h, 8, MOD_NOREPEAT, 0x77) != 0;
            Ok(Self {
                hwnd: h,
                focused: false,
                fullscreen: None,
                hotkey,
                buttons: 0,
                desktop,
                requested: false,
            })
        }
    }
    pub fn title(&self, status: &str) {
        let title: Vec<_> = crate::i18n::trs(format!(
            "OnePC · {status} · {}F11 весь экран · F12 выход{}\0",
            if self.hotkey {
                crate::i18n::tr("F8 сменить ПК · ")
            } else {
                ""
            },
            if self.desktop {
                crate::i18n::tr(" · F6 отправить текст · F7 получить · F9 Win · F10 Alt+Tab")
            } else {
                ""
            }
        ))
        .encode_utf16()
        .collect();
        unsafe {
            SetWindowTextW(self.hwnd, title.as_ptr());
        }
    }
    fn fullscreen(&mut self) {
        unsafe {
            let (style, r) = if let Some(r) = self.fullscreen.take() {
                (WS_OVERLAPPEDWINDOW, r)
            } else {
                let mut r = RECT::default();
                let mut m = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetWindowRect(self.hwnd, &mut r) == 0
                    || GetMonitorInfoW(
                        MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
                        &mut m,
                    ) == 0
                {
                    return;
                }
                self.fullscreen = Some(r);
                (WS_POPUP, m.rcMonitor)
            };
            SetWindowLongW(self.hwnd, GWL_STYLE, (style | WS_VISIBLE) as i32);
            SetWindowPos(
                self.hwnd,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_NOZORDER,
            );
        }
    }
    pub fn receive_text(&mut self, s: String) -> Result<()> {
        if std::mem::take(&mut self.requested)
            && self.desktop
            && unsafe { GetForegroundWindow() == self.hwnd }
        {
            paste(s)?;
        }
        Ok(())
    }
    pub(super) fn pump(&mut self, mut send: impl FnMut(Control) -> Result<()>) -> Result<bool> {
        unsafe {
            let mut events = vec![];
            let mut msg = MSG::default();
            let h = self.hwnd;
            if IsWindow(h) == 0 {
                return Ok(false);
            }
            let focus = GetForegroundWindow() == h && IsIconic(h) == 0;
            if self.focused && !focus {
                if GetCapture() == h {
                    ReleaseCapture();
                }
                self.buttons = 0;
                self.requested = false;
                events.push(Input::ReleaseAll);
            }
            self.focused = focus;
            while events.len() < 56 && PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return Ok(false);
                }
                if msg.hwnd != h {
                    DispatchMessageW(&msg);
                    continue;
                }
                let vk = msg.wParam as u16;
                match msg.message {
                    WM_CLOSE | WM_DESTROY => return Ok(false),
                    WM_HOTKEY if self.hotkey && msg.wParam == 8 => {
                        events.push(Input::ReleaseAll);
                        if focus {
                            ShowWindow(h, SW_MINIMIZE);
                        } else {
                            ShowWindow(h, SW_RESTORE);
                            SetForegroundWindow(h);
                        }
                        break;
                    }
                    WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP if focus => {
                        let down = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
                        if (self.desktop && vk == 0x78)
                            || (vk == 0x7a
                                || vk == 0x7b
                                || self.desktop && matches!(vk, 0x75 | 0x76 | 0x79))
                                && GetKeyState(VK_CONTROL as i32) >= 0
                                && GetKeyState(VK_MENU as i32) >= 0
                        {
                            if vk == 0x78 {
                                events.push(key(91, down));
                                continue;
                            }
                            if !down || msg.lParam & (1 << 30) != 0 {
                                continue;
                            }
                            match vk {
                                0x7b => return Ok(false),
                                0x7a => self.fullscreen(),
                                0x75 => send(Control::WriteText(clipboard()?))?,
                                0x76 => {
                                    self.requested = true;
                                    send(Control::ReadText)?;
                                }

                                0x79 => events.extend([
                                    key(18, true),
                                    key(9, true),
                                    key(9, false),
                                    key(18, false),
                                ]),
                                _ => (),
                            }
                        } else if (8..=254).contains(&vk) && !matches!(vk, 0xe5 | 0xe7) {
                            let extended = msg.lParam & (1 << 24) != 0;
                            let vk = match vk {
                                17 if extended => 163,
                                18 if extended => 165,
                                16 if msg.lParam >> 16 & 255 == 54 => 161,
                                _ => vk,
                            };
                            events.push(Input::Key {
                                vk,
                                scan: 0,
                                extended,
                                down,
                            });
                        }
                    }
                    WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN
                    | WM_MBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_XBUTTONDOWN
                    | WM_XBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
                        if focus =>
                    {
                        let mut r = RECT::default();
                        ensure!(GetClientRect(h, &mut r) != 0);
                        let mut p = POINT {
                            x: msg.lParam as i16 as i32,
                            y: (msg.lParam >> 16) as i16 as i32,
                        };
                        let wheel = matches!(msg.message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL);
                        if wheel {
                            ScreenToClient(h, &mut p);
                        }
                        let pos = point(p, r);
                        if matches!(events.last(), Some(Input::MouseAbs { .. })) {
                            events.pop();
                        }
                        events.push(pos);
                        let data = (msg.wParam >> 16) as i16 as i32;
                        if wheel {
                            events.push(if msg.message == WM_MOUSEWHEEL {
                                Input::Wheel { dx: 0, dy: data }
                            } else {
                                Input::Wheel { dx: data, dy: 0 }
                            });
                        } else if msg.message != WM_MOUSEMOVE {
                            let down = matches!(
                                msg.message,
                                WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN | WM_XBUTTONDOWN
                            );
                            let btn = match msg.message {
                                WM_LBUTTONDOWN | WM_LBUTTONUP => Button::L,
                                WM_MBUTTONDOWN | WM_MBUTTONUP => Button::M,
                                WM_RBUTTONDOWN | WM_RBUTTONUP => Button::R,
                                _ if data == 1 => Button::X1,
                                _ => Button::X2,
                            };
                            if down {
                                self.buttons |= 1 << (btn as u8);
                                SetCapture(h);
                            } else {
                                self.buttons &= !(1 << (btn as u8));
                                if self.buttons == 0 {
                                    ReleaseCapture();
                                }
                            }
                            events.push(Input::Button { btn, down });
                        }
                    }
                    _ => {
                        DispatchMessageW(&msg);
                    }
                }
            }
            if events.len() > 64 {
                bail!("Слишком много событий")
            }
            if !events.is_empty() {
                send(Control::Input(crate::capture::micros(), events))?;
            }
            Ok(true)
        }
    }
}
