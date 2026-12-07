use anyhow::Result;

const SERVICE: &str = "io.github.gui-ying233.Longa";
pub const ACCOUNT: &str = "netease";
pub const PROXY: &str = "proxy";

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    const ITEM_NOT_FOUND: i32 = -25300;

    pub fn read(key: &str) -> Result<Option<String>> {
        match get_generic_password(SERVICE, key) {
            Ok(value) => Ok(Some(String::from_utf8(value)?)),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn write(key: &str, value: &str) -> Result<()> {
        set_generic_password(SERVICE, key, value.as_bytes())?;
        Ok(())
    }

    pub fn delete(key: &str) -> Result<()> {
        match delete_generic_password(SERVICE, key) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{io, ptr, slice};
    use windows_sys::Win32::{
        Foundation::ERROR_NOT_FOUND,
        Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
            CredReadW, CredWriteW,
        },
    };

    fn target(key: &str) -> Vec<u16> {
        format!("{SERVICE}/{key}")
            .encode_utf16()
            .chain([0])
            .collect()
    }

    fn not_found(error: &io::Error) -> bool {
        error.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
    }

    pub fn read(key: &str) -> Result<Option<String>> {
        let target = target(key);
        let mut result: *mut CREDENTIALW = ptr::null_mut();
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut result) } == 0 {
            let error = io::Error::last_os_error();
            return if not_found(&error) {
                Ok(None)
            } else {
                Err(error.into())
            };
        }
        let value = unsafe {
            let credential = &*result;
            let value = if credential.CredentialBlobSize == 0 {
                String::new().into_bytes()
            } else {
                slice::from_raw_parts(
                    credential.CredentialBlob,
                    credential.CredentialBlobSize as usize,
                )
                .to_vec()
            };
            CredFree(result.cast());
            value
        };
        Ok(Some(String::from_utf8(value)?))
    }

    pub fn write(key: &str, value: &str) -> Result<()> {
        let mut target = target(key);
        let mut value = value.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlob: value.as_mut_ptr(),
            CredentialBlobSize: value.len().try_into()?,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..unsafe { std::mem::zeroed() }
        };
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub fn delete(key: &str) -> Result<()> {
        let target = target(key);
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = io::Error::last_os_error();
            if !not_found(&error) {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

pub use native::{delete, read, write};
