use anyhow::Result;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Off,
    On,
    #[cfg(target_os = "macos")]
    RequiresApproval,
    Unavailable,
}

#[cfg(target_os = "macos")]
mod platform {
    use anyhow::{anyhow, bail};
    use objc2::rc::Retained;
    use objc2_foundation::NSBundle;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    use super::{Result, State};

    fn service() -> Option<Retained<SMAppService>> {
        let id = NSBundle::mainBundle().bundleIdentifier()?;
        if id.to_string() != "io.github.gui-ying233.Longa" {
            return None;
        }
        Some(unsafe { SMAppService::mainAppService() })
    }

    pub fn status() -> State {
        let Some(service) = service() else {
            return State::Unavailable;
        };
        map_status(unsafe { service.status() })
    }

    fn map_status(status: SMAppServiceStatus) -> State {
        match status {
            SMAppServiceStatus::NotRegistered | SMAppServiceStatus::NotFound => State::Off,
            SMAppServiceStatus::Enabled => State::On,
            SMAppServiceStatus::RequiresApproval => State::RequiresApproval,
            _ => State::Unavailable,
        }
    }

    pub fn set(enabled: bool) -> Result<()> {
        let Some(service) = service() else {
            if enabled {
                bail!("从 Longa.app 启动后可以设置开机自启");
            }
            return Ok(());
        };
        let before = map_status(unsafe { service.status() });
        if enabled && matches!(before, State::On | State::RequiresApproval)
            || !enabled && matches!(before, State::Off | State::Unavailable)
        {
            return Ok(());
        }
        let result = unsafe {
            if enabled {
                service.registerAndReturnError()
            } else {
                service.unregisterAndReturnError()
            }
        };
        if enabled && map_status(unsafe { service.status() }) == State::RequiresApproval {
            return Ok(());
        }
        result.map_err(|error| anyhow!("无法更改登录项：{}", error.localizedDescription()))
    }
}

#[cfg(windows)]
mod platform {
    use std::{io, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
            RegSetValueExW,
        },
    };

    use super::{Result, State};

    const KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const VALUE: &str = "Longa";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }
    fn missing(code: u32) -> bool {
        matches!(code, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
    }
    fn checked(code: u32) -> io::Result<()> {
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    pub fn status() -> State {
        let mut size = 0;
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(KEY).as_ptr(),
                wide(VALUE).as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        match code {
            ERROR_SUCCESS => State::On,
            code if missing(code) => State::Off,
            _ => State::Unavailable,
        }
    }

    pub fn set(enabled: bool) -> Result<()> {
        let path = wide(KEY);
        let value = wide(VALUE);
        let mut key = ptr::null_mut();
        let result = unsafe {
            if enabled {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut key,
                    ptr::null_mut(),
                )
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_SET_VALUE, &mut key)
            }
        };
        if !enabled && missing(result) {
            return Ok(());
        }
        checked(result)?;
        let key = Key(key);
        if enabled {
            let command: Vec<u16> = [b'"' as u16]
                .into_iter()
                .chain(std::env::current_exe()?.as_os_str().encode_wide())
                .chain([b'"' as u16, 0])
                .collect();
            checked(unsafe {
                RegSetValueExW(
                    key.0,
                    value.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    (command.len() * size_of::<u16>()) as u32,
                )
            })?;
        } else {
            let code = unsafe { RegDeleteValueW(key.0, value.as_ptr()) };
            if !missing(code) {
                checked(code)?;
            }
        }
        Ok(())
    }
}

pub use platform::{set, status};
