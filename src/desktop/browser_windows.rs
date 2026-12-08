use ::windows::{
    Win32::{
        Foundation::{HWND, LPARAM},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationSelectionItemPattern,
                TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_SelectionItemPatternId,
                UIA_TabItemControlTypeId,
            },
            WindowsAndMessaging::{
                EnumWindows, GetClassNameW, IsIconic, IsWindowVisible, SW_RESTORE,
                SetForegroundWindow, ShowWindow,
            },
        },
    },
    core::BOOL,
};

pub fn focus(agent: &str) {
    let firefox = agent.contains("Firefox/");
    let mut browsers = Vec::new();
    let _ = unsafe {
        EnumWindows(
            Some(collect),
            LPARAM(&mut browsers as *mut Vec<HWND> as isize),
        )
    };
    if browsers.is_empty() {
        return;
    }
    if let Some(window) = select_tab(&browsers, firefox) {
        unsafe {
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = SetForegroundWindow(window);
        }
    }
}

unsafe extern "system" fn collect(window: HWND, context: LPARAM) -> BOOL {
    let mut name = [0_u16; 64];
    if unsafe { IsWindowVisible(window) }.as_bool() {
        let size = unsafe { GetClassNameW(window, &mut name) }.max(0) as usize;
        let class = String::from_utf16_lossy(&name[..size]);
        if matches!(class.as_str(), "Chrome_WidgetWin_1" | "MozillaWindowClass") {
            unsafe { &mut *(context.0 as *mut Vec<HWND>) }.push(window);
        }
    }
    true.into()
}

fn select_tab(windows: &[HWND], firefox: bool) -> Option<HWND> {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return None;
    }
    struct Uninitialize;
    impl Drop for Uninitialize {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = Uninitialize;
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
    let tabs = unsafe {
        automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_TabItemControlTypeId.0),
        )
    }
    .ok()?;
    for &window in windows {
        let Ok(root) = (unsafe { automation.ElementFromHandle(window) }) else {
            continue;
        };
        let Ok(class) = (unsafe { root.CurrentClassName() }) else {
            continue;
        };
        if (class == "MozillaWindowClass") != firefox {
            continue;
        }
        let Ok(items) = (unsafe { root.FindAll(TreeScope_Descendants, &tabs) }) else {
            continue;
        };
        for item in 0..unsafe { items.Length() }.unwrap_or_default() {
            let Ok(tab) = (unsafe { items.GetElement(item) }) else {
                continue;
            };
            let Ok(title) = (unsafe { tab.CurrentName() }) else {
                continue;
            };
            let title = String::from_utf16_lossy(&title);
            if (title == "Longa" || title.ends_with(" · Longa"))
                && let Ok(select) = unsafe {
                    tab.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                }
                && unsafe { select.Select() }.is_ok()
            {
                return Some(window);
            }
        }
    }
    None
}
