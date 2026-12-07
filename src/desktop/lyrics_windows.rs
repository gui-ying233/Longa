use std::{
    cell::{Cell, RefCell},
    io, ptr,
};

use anyhow::{Context, Result};
use tao::{
    event_loop::EventLoopWindowTarget,
    platform::windows::{WindowBuilderExtWindows, WindowExtWindows},
    window::WindowId,
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            ClientToScreen, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
            DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FW_NORMAL, FW_SEMIBOLD,
            FillRect, FrameRect, HBRUSH, HDC, HFONT, SelectObject, SetBkMode, SetTextColor,
            TRANSPARENT,
        },
        System::SystemServices::{SS_CENTER, SS_CENTERIMAGE, SS_ENDELLIPSIS, SS_NOPREFIX},
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_FOCUS},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                BS_OWNERDRAW, CreateWindowExW, DestroyWindow, GWL_EXSTYLE, GetClientRect,
                GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, HTCLIENT, LWA_ALPHA,
                MoveWindow, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
                SendMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
                SetWindowTextW, ShowWindow, WM_CANCELMODE, WM_CAPTURECHANGED, WM_COMMAND,
                WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
                WM_MOUSEMOVE, WM_NCHITTEST, WM_SETFONT, WM_SIZE, WS_CHILD, WS_EX_APPWINDOW,
                WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_TABSTOP, WS_VISIBLE,
            },
        },
    },
    core::PCWSTR,
    w,
};

use super::{Frame, WindowAction, builder};
use crate::{DesktopEvent, desktop::Desktop};

const BACKGROUND: u32 = 0x141414;
const BORDER: u32 = 0x555555;
const TEXT: u32 = 0xffffff;
const DIM: u32 = 0xbababa;

pub struct Window {
    caption: Box<Caption>,
    host: tao::window::Window,
}

struct Caption {
    hwnd: HWND,
    line: Child,
    translation: Child,
    close: Child,
    background: Brush,
    border: Brush,
    fonts: RefCell<Option<Fonts>>,
    drag: Cell<Option<Drag>>,
    desktop: Desktop,
}

#[derive(Clone, Copy)]
struct Drag {
    cursor: POINT,
    window: RECT,
}

impl Window {
    pub fn open(target: &EventLoopWindowTarget<DesktopEvent>, desktop: Desktop) -> Result<Self> {
        let host = builder(target)
            .with_skip_taskbar(true)
            .with_focused(false)
            .build(target)
            .context("无法打开桌面歌词窗口")?;
        let hwnd = host.hwnd() as HWND;
        let label = SS_CENTER | SS_CENTERIMAGE | SS_NOPREFIX | SS_ENDELLIPSIS;
        let caption = Box::new(Caption {
            hwnd,
            line: Child::new(hwnd, w!("STATIC"), w!("暂无歌词"), label | WS_VISIBLE)?,
            translation: Child::new(hwnd, w!("STATIC"), w!(""), label)?,
            close: Child::new(
                hwnd,
                w!("BUTTON"),
                w!("关闭桌面歌词"),
                BS_OWNERDRAW as u32 | WS_TABSTOP | WS_VISIBLE,
            )?,
            background: Brush::new(BACKGROUND)?,
            border: Brush::new(BORDER)?,
            fonts: RefCell::default(),
            drag: Cell::default(),
            desktop,
        });
        let window = Self { caption, host };

        unsafe {
            let style = (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & !(WS_EX_APPWINDOW as isize))
                | ((WS_EX_TOOLWINDOW | WS_EX_LAYERED) as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style);
            SetLayeredWindowAttributes(hwnd, 0, 235, LWA_ALPHA);
            for handle in window.caption.draggable_windows() {
                if SetWindowSubclass(
                    handle,
                    Some(subclass),
                    0,
                    ptr::from_ref(&*window.caption) as usize,
                ) == 0
                {
                    return Err(io::Error::last_os_error()).context("无法初始化桌面歌词窗口");
                }
            }
        }
        window.caption.layout();
        unsafe { ShowWindow(hwnd, SW_SHOWNA) };
        Ok(window)
    }

    pub fn id(&self) -> WindowId {
        self.host.id()
    }

    pub fn show(&self, frame: &Frame) {
        self.caption.line.set_text(&frame.line);
        self.caption
            .translation
            .set_text(frame.translation.as_deref().unwrap_or(""));
        self.caption.layout();
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let handles = self.caption.draggable_windows();
        unsafe {
            if handles.contains(&GetCapture()) {
                ReleaseCapture();
            }
            for handle in handles {
                RemoveWindowSubclass(handle, Some(subclass), 0);
            }
        }
    }
}

impl Caption {
    fn draggable_windows(&self) -> [HWND; 3] {
        [self.hwnd, self.line.0, self.translation.0]
    }

    fn layout(&self) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
        let resize_fonts = self
            .fonts
            .borrow()
            .as_ref()
            .is_none_or(|current| current.dpi != dpi);
        if resize_fonts && let Ok(next) = Fonts::new(dpi) {
            self.line.set_font(&next.line);
            self.translation.set_font(&next.translation);
            self.close.set_font(&next.line);
            self.fonts.replace(Some(next));
        }

        let mut client = RECT::default();
        unsafe { GetClientRect(self.hwnd, &mut client) };
        let unit = |size| scaled(size, dpi);
        let translated = unsafe { GetWindowTextLengthW(self.translation.0) } > 0;
        let text_height = unit(32);
        let translation_height = if translated { unit(22) } else { 0 };
        let top = ((client.bottom - text_height - translation_height) / 2).max(0);
        let inset = unit(42);
        let width = (client.right - 2 * inset).max(0);
        self.line.place(inset, top, width, text_height);
        self.translation
            .place(inset, top + text_height, width, translation_height);
        unsafe {
            ShowWindow(
                self.translation.0,
                if translated { SW_SHOWNA } else { SW_HIDE },
            )
        };
        self.close
            .place(client.right - unit(34), unit(4), unit(30), unit(30));
    }

    fn begin_drag(&self, target: HWND, position: LPARAM) {
        let Some(cursor) = screen_point(target, position) else {
            return;
        };
        let mut window = RECT::default();
        unsafe {
            if GetWindowRect(self.hwnd, &mut window) != 0 {
                SetCapture(target);
                self.drag.set(Some(Drag { cursor, window }));
            }
        }
    }

    fn move_drag(&self, target: HWND, position: LPARAM, drag: Drag) {
        if let Some(cursor) = screen_point(target, position) {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    ptr::null_mut(),
                    drag.window.left + cursor.x - drag.cursor.x,
                    drag.window.top + cursor.y - drag.cursor.y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
    }

    fn paint_close(&self, item: &DRAWITEMSTRUCT) {
        let fonts = self.fonts.borrow();
        let mut bounds = item.rcItem;
        unsafe {
            FillRect(item.hDC, &bounds, self.background.0);
            if item.itemState & ODS_FOCUS != 0 {
                FrameRect(item.hDC, &bounds, self.border.0);
            }
            SetBkMode(item.hDC, TRANSPARENT as i32);
            SetTextColor(item.hDC, DIM);
            let previous = fonts
                .as_ref()
                .map(|fonts| SelectObject(item.hDC, fonts.line.0));
            DrawTextW(
                item.hDC,
                w!("×"),
                1,
                &mut bounds,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            if let Some(previous) = previous {
                SelectObject(item.hDC, previous);
            }
        }
    }
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    // The window owns the caption for the lifetime of the subclass.
    let caption = unsafe { &*(data as *const Caption) };
    match message {
        WM_NCHITTEST => return HTCLIENT as LRESULT,
        WM_LBUTTONDOWN => {
            caption.begin_drag(hwnd, lparam);
            return 0;
        }
        WM_MOUSEMOVE => {
            if let Some(drag) = caption.drag.get() {
                caption.move_drag(hwnd, lparam, drag);
                return 0;
            }
        }
        WM_LBUTTONUP => {
            caption.drag.set(None);
            if unsafe { GetCapture() } == hwnd {
                unsafe { ReleaseCapture() };
            }
            return 0;
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => caption.drag.set(None),
        WM_CTLCOLORSTATIC => {
            let color = if lparam as HWND == caption.translation.0 {
                DIM
            } else {
                TEXT
            };
            unsafe {
                SetBkMode(wparam as HDC, TRANSPARENT as i32);
                SetTextColor(wparam as HDC, color);
            }
            return caption.background.0 as LRESULT;
        }
        WM_ERASEBKGND => {
            let mut bounds = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut bounds);
                FillRect(wparam as HDC, &bounds, caption.background.0);
                FrameRect(wparam as HDC, &bounds, caption.border.0);
            }
            return 1;
        }
        WM_DRAWITEM if lparam != 0 => {
            let item = unsafe { &*(lparam as *const DRAWITEMSTRUCT) };
            if item.hwndItem == caption.close.0 {
                caption.paint_close(item);
                return 1;
            }
        }
        WM_COMMAND if lparam as HWND == caption.close.0 => {
            caption
                .desktop
                .post(DesktopEvent::LyricsAction(WindowAction::Close));
            return 0;
        }
        WM_SIZE if hwnd == caption.hwnd => caption.layout(),
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn screen_point(hwnd: HWND, position: LPARAM) -> Option<POINT> {
    let mut point = POINT {
        x: position as i16 as i32,
        y: (position >> 16) as i16 as i32,
    };
    (unsafe { ClientToScreen(hwnd, &mut point) } != 0).then_some(point)
}

fn scaled(size: i32, dpi: u32) -> i32 {
    (size * dpi as i32 + 48) / 96
}

struct Child(HWND);

impl Child {
    fn new(parent: HWND, class: PCWSTR, text: PCWSTR, style: u32) -> Result<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class,
                text,
                WS_CHILD | style,
                0,
                0,
                0,
                0,
                parent,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error()).context("无法创建歌词控件");
        }
        Ok(Self(hwnd))
    }

    fn set_text(&self, text: &str) {
        let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
        unsafe { SetWindowTextW(self.0, wide.as_ptr()) };
    }

    fn set_font(&self, font: &Font) {
        unsafe { SendMessageW(self.0, WM_SETFONT, font.0 as WPARAM, 0) };
    }

    fn place(&self, x: i32, y: i32, width: i32, height: i32) {
        unsafe { MoveWindow(self.0, x, y, width, height, 1) };
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

struct Brush(HBRUSH);

impl Brush {
    fn new(color: u32) -> Result<Self> {
        let brush = unsafe { CreateSolidBrush(color) };
        if brush.is_null() {
            return Err(io::Error::last_os_error()).context("无法创建歌词背景");
        }
        Ok(Self(brush))
    }
}

impl Drop for Brush {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

struct Fonts {
    dpi: u32,
    line: Font,
    translation: Font,
}

impl Fonts {
    fn new(dpi: u32) -> Result<Self> {
        Ok(Self {
            dpi,
            line: Font::new(scaled(22, dpi), FW_SEMIBOLD as i32)?,
            translation: Font::new(scaled(15, dpi), FW_NORMAL as i32)?,
        })
    }
}

struct Font(HFONT);

impl Font {
    fn new(height: i32, weight: i32) -> Result<Self> {
        let font = unsafe {
            CreateFontW(
                -height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                0,
                DEFAULT_PITCH as u32,
                w!("Segoe UI"),
            )
        };
        if font.is_null() {
            return Err(io::Error::last_os_error()).context("无法创建歌词字体");
        }
        Ok(Self(font))
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}
