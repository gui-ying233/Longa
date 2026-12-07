use anyhow::{Result, anyhow};
use url::Url;

#[cfg(windows)]
fn parse_proxy(address: &str, scheme: &str) -> Result<Url> {
    let url = if address.contains("://") {
        Url::parse(address)
    } else {
        Url::parse(&format!("{scheme}://{address}"))
    };
    let mut url = url.map_err(|_| anyhow!("系统代理地址无效"))?;
    if matches!(url.scheme(), "socks" | "socks5") {
        url = Url::parse(&format!(
            "socks5h:{}",
            &url.as_str()[url.scheme().len() + 1..]
        ))?;
    }
    if url.host().is_none() || !matches!(url.scheme(), "http" | "https" | "socks5h") {
        return Err(anyhow!("系统代理协议不受支持"));
    }
    Ok(url)
}

#[cfg(target_os = "macos")]
pub fn resolve(target: &Url) -> Result<Vec<Url>> {
    mac::resolve(target)
}

#[cfg(target_os = "macos")]
mod mac {
    use std::{
        ffi::c_void,
        ptr,
        time::{Duration, Instant},
    };

    use anyhow::{Context, bail};
    use core_foundation::{
        array::CFArray,
        base::{CFType, TCFType},
        dictionary::CFDictionary,
        string::CFString,
        url::CFURL,
    };
    use core_foundation_sys::{
        array::CFArrayRef,
        base::{CFGetTypeID, CFTypeRef},
        dictionary::{CFDictionaryGetValue, CFDictionaryRef},
        error::CFErrorRef,
        number::{CFNumberGetTypeID, CFNumberGetValue, kCFNumberSInt64Type},
        runloop::{
            CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRunInMode, CFRunLoopSourceInvalidate,
            CFRunLoopSourceRef, kCFRunLoopDefaultMode,
        },
        string::{CFStringGetTypeID, CFStringRef},
        url::{CFURLCreateWithString, CFURLRef},
    };

    use super::*;

    #[link(name = "CFNetwork", kind = "framework")]
    unsafe extern "C" {
        fn CFNetworkCopySystemProxySettings() -> CFDictionaryRef;
        fn CFNetworkCopyProxiesForURL(url: CFURLRef, settings: CFDictionaryRef) -> CFArrayRef;
        fn CFNetworkExecuteProxyAutoConfigurationURL(
            proxy: CFURLRef,
            target: CFURLRef,
            callback: unsafe extern "C" fn(*mut c_void, CFArrayRef, CFErrorRef),
            context: *mut CFStreamClientContext,
        ) -> CFRunLoopSourceRef;
    }

    #[repr(C)]
    struct CFStreamClientContext {
        version: isize,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    }

    pub fn resolve(target: &Url) -> Result<Vec<Url>> {
        let settings = unsafe { CFNetworkCopySystemProxySettings() };
        if settings.is_null() {
            bail!("无法读取系统代理设置");
        }
        let settings: CFDictionary = unsafe { TCFType::wrap_under_create_rule(settings) };
        let dict = settings.as_concrete_TypeRef();
        let configured = [
            "HTTPEnable",
            "HTTPSEnable",
            "SOCKSEnable",
            "ProxyAutoConfigEnable",
            "ProxyAutoDiscoveryEnable",
        ]
        .into_iter()
        .any(|key| number(dict, key).unwrap_or(0) != 0);
        let text = CFString::new(target.as_str());
        let url =
            unsafe { CFURLCreateWithString(ptr::null(), text.as_concrete_TypeRef(), ptr::null()) };
        if url.is_null() {
            bail!("无法为目标地址解析系统代理");
        }
        let url = unsafe { CFURL::wrap_under_create_rule(url) };
        let proxies = unsafe { CFNetworkCopyProxiesForURL(url.as_concrete_TypeRef(), dict) };
        if proxies.is_null() {
            bail!("无法解析系统代理");
        }
        let proxies: CFArray<CFType> = unsafe { TCFType::wrap_under_create_rule(proxies) };
        let routes = proxy_list(&proxies, &url, true)?;
        if !routes.is_empty() {
            return Ok(routes);
        }
        // macOS can return DIRECT for a scheme with no entry, even when a forward
        // proxy for every destination is available under another scheme.
        let scheme = if target.scheme() == "https" {
            "HTTP"
        } else {
            "HTTPS"
        };
        if number(dict, "ProxyAutoConfigEnable").unwrap_or(0) == 0
            && number(dict, "ProxyAutoDiscoveryEnable").unwrap_or(0) == 0
            && number(
                dict,
                if target.scheme() == "https" {
                    "HTTPSEnable"
                } else {
                    "HTTPEnable"
                },
            )
            .unwrap_or(0)
                == 0
            && number(dict, &format!("{scheme}Enable")).unwrap_or(0) != 0
            && let (Some(host), Some(port)) = (
                string(dict, &format!("{scheme}Proxy")),
                number(dict, &format!("{scheme}Port")),
            )
        {
            return proxy_url("http", &host, port).map(|proxy| vec![proxy]);
        }
        if configured {
            bail!("系统代理未为此地址提供可用路由，请检查系统设置或指定代理");
        }
        Ok(Vec::new())
    }

    fn value(dict: CFDictionaryRef, key: &str) -> CFTypeRef {
        let key = CFString::new(key);
        unsafe { CFDictionaryGetValue(dict, key.as_CFTypeRef().cast()) }
    }

    fn string(dict: CFDictionaryRef, key: &str) -> Option<String> {
        let value = value(dict, key);
        if value.is_null() || unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
            return None;
        }
        let value: CFString = unsafe { TCFType::wrap_under_get_rule(value.cast()) };
        Some(value.to_string())
    }

    fn number(dict: CFDictionaryRef, key: &str) -> Option<i64> {
        let value = value(dict, key);
        if value.is_null() || unsafe { CFGetTypeID(value) != CFNumberGetTypeID() } {
            return None;
        }
        let mut result = 0i64;
        let read = unsafe {
            CFNumberGetValue(
                value.cast(),
                kCFNumberSInt64Type,
                (&mut result as *mut i64).cast(),
            )
        };
        read.then_some(result)
    }

    fn proxy_url(scheme: &str, host: &str, port: i64) -> Result<Url> {
        let mut url = Url::parse(&format!("{scheme}://localhost"))?;
        url.set_host(Some(host))
            .map_err(|_| anyhow!("系统代理主机无效"))?;
        url.set_port(Some(port.try_into()?))
            .map_err(|_| anyhow!("系统代理端口无效"))?;
        Ok(url)
    }

    fn proxy_list(proxies: &CFArray<CFType>, target: &CFURL, allow_pac: bool) -> Result<Vec<Url>> {
        let mut candidates = Vec::new();
        for proxy in proxies.iter() {
            let Some(proxy) = proxy.downcast::<CFDictionary>() else {
                continue;
            };
            let dict = proxy.as_concrete_TypeRef();
            let kind = string(dict, "kCFProxyTypeKey").unwrap_or_default();
            if kind == "kCFProxyTypeAutoConfigurationURL" && allow_pac {
                let value = value(dict, "kCFProxyAutoConfigurationURLKey");
                if value.is_null() {
                    bail!("系统代理自动配置缺少地址");
                }
                let script = unsafe { CFURL::wrap_under_get_rule(value.cast()) };
                let routes = evaluate(&script, target)?;
                candidates.extend(proxy_list(&routes, target, false)?);
                continue;
            }
            let scheme = match kind.as_str() {
                // CFNetwork's HTTPS type is the proxy used for HTTPS targets.
                "kCFProxyTypeHTTP" | "kCFProxyTypeHTTPS" => "http",
                "kCFProxyTypeSOCKS" => "socks5h",
                _ => continue,
            };
            let host = string(dict, "kCFProxyHostNameKey").context("系统代理缺少主机名")?;
            let port = number(dict, "kCFProxyPortNumberKey").context("系统代理缺少端口")?;
            let route = proxy_url(scheme, &host, port)?;
            if !candidates.contains(&route) {
                candidates.push(route);
            }
        }
        Ok(candidates)
    }

    fn evaluate(script: &CFURL, target: &CFURL) -> Result<CFArray<CFType>> {
        unsafe extern "C" fn complete(info: *mut c_void, list: CFArrayRef, error: CFErrorRef) {
            let result = unsafe { &mut *info.cast::<Option<Result<CFArray<CFType>>>>() };
            *result = Some(if !error.is_null() || list.is_null() {
                Err(anyhow!("系统代理自动配置解析失败"))
            } else {
                Ok(unsafe { TCFType::wrap_under_get_rule(list) })
            });
        }

        let mut result: Option<Result<CFArray<CFType>>> = None;
        let mut context = CFStreamClientContext {
            version: 0,
            info: (&mut result as *mut _ as *mut c_void),
            retain: None,
            release: None,
            copy_description: None,
        };
        let source = unsafe {
            CFNetworkExecuteProxyAutoConfigurationURL(
                script.as_concrete_TypeRef(),
                target.as_concrete_TypeRef(),
                complete,
                &mut context,
            )
        };
        if source.is_null() {
            bail!("无法读取系统代理的自动配置");
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        unsafe { CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode) };
        while result.is_none() && Instant::now() < deadline {
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, 1) };
        }
        unsafe {
            CFRunLoopSourceInvalidate(source);
            core_foundation_sys::base::CFRelease(source.cast());
        }
        result.context("系统代理自动配置超时")?
    }
}

#[cfg(windows)]
pub fn resolve(target: &Url) -> Result<Vec<Url>> {
    Ok(win::resolve(target)?.into_iter().collect())
}

#[cfg(windows)]
mod win {
    use std::{
        ffi::c_void,
        io, ptr, slice,
        sync::{Mutex, OnceLock},
    };

    use anyhow::{Context, bail};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, GlobalFree},
        Networking::WinHttp::*,
    };

    use super::*;

    static SESSION: OnceLock<Mutex<Option<Session>>> = OnceLock::new();

    struct Session(*mut c_void);
    unsafe impl Send for Session {}
    impl Drop for Session {
        fn drop(&mut self) {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn take_wide(pointer: *mut u16) -> Option<String> {
        if pointer.is_null() {
            return None;
        }
        unsafe {
            let mut len = 0;
            while *pointer.add(len) != 0 {
                len += 1;
            }
            let value = String::from_utf16_lossy(slice::from_raw_parts(pointer, len));
            GlobalFree(pointer.cast());
            (!value.trim().is_empty()).then_some(value)
        }
    }

    pub fn resolve(target: &Url) -> Result<Option<Url>> {
        let mut config: WINHTTP_CURRENT_USER_IE_PROXY_CONFIG = unsafe { std::mem::zeroed() };
        if unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut config) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(None);
            }
            return Err(error).context("无法读取系统代理配置");
        }
        let script = take_wide(config.lpszAutoConfigUrl);
        let manual = take_wide(config.lpszProxy);
        let bypass = take_wide(config.lpszProxyBypass);
        if script.is_some() || (manual.is_none() && config.fAutoDetect != 0) {
            let mut options: WINHTTP_AUTOPROXY_OPTIONS = unsafe { std::mem::zeroed() };
            let script = script.as_deref().map(wide);
            if let Some(script) = &script {
                options.dwFlags = WINHTTP_AUTOPROXY_CONFIG_URL;
                options.lpszAutoConfigUrl = script.as_ptr();
            } else {
                options.dwFlags = WINHTTP_AUTOPROXY_AUTO_DETECT;
                options.dwAutoDetectFlags =
                    WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
            }
            let mut session = SESSION.get_or_init(|| Mutex::new(None)).lock().unwrap();
            if session.is_none() {
                let handle = unsafe {
                    WinHttpOpen(
                        wide("Longa").as_ptr(),
                        WINHTTP_ACCESS_TYPE_NO_PROXY,
                        ptr::null(),
                        ptr::null(),
                        0,
                    )
                };
                if handle.is_null() {
                    return Err(io::Error::last_os_error()).context("无法初始化系统代理");
                }
                unsafe { WinHttpSetTimeouts(handle, 3_000, 5_000, 5_000, 7_000) };
                *session = Some(Session(handle));
            }
            let mut result: WINHTTP_PROXY_INFO = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                WinHttpGetProxyForUrl(
                    session.as_ref().unwrap().0,
                    wide(target.as_str()).as_ptr(),
                    &mut options,
                    &mut result,
                )
            };
            let error = io::Error::last_os_error();
            let proxy = take_wide(result.lpszProxy);
            take_wide(result.lpszProxyBypass);
            if ok != 0 {
                return proxy
                    .as_deref()
                    .and_then(|address| select(address, target.scheme()))
                    .map(Some)
                    .context("系统自动代理未为此地址提供代理路由");
            }
            if script.is_none()
                && error.raw_os_error() == Some(ERROR_WINHTTP_AUTODETECTION_FAILED as i32)
            {
                return Ok(None);
            }
            return Err(error).context("系统代理自动配置解析失败");
        }
        match manual {
            Some(manual) => {
                let host = target.host_str().unwrap_or("");
                if bypass.as_deref().is_some_and(|bypass| {
                    bypass.split(';').any(|pattern| {
                        let pattern = pattern.trim().to_ascii_lowercase();
                        pattern == host
                            || pattern
                                .strip_prefix('*')
                                .is_some_and(|end| host.ends_with(end))
                    })
                }) {
                    bail!("此地址位于系统代理的直连列表，请修改规则或在 Longa 指定代理");
                }
                select(&manual, target.scheme())
                    .map(Some)
                    .context("系统代理地址无效")
            }
            None => Ok(None),
        }
    }

    fn select(address: &str, scheme: &str) -> Option<Url> {
        let address = address.trim();
        if !address.contains('=') {
            let address = address.strip_prefix("PROXY ").unwrap_or(address);
            return address.split([';', ' ']).find_map(|part| {
                (!part.eq_ignore_ascii_case("direct") && !part.is_empty())
                    .then(|| parse_proxy(part, "http").ok())
                    .flatten()
            });
        }
        let entries = address
            .split(';')
            .filter_map(|part| part.trim().split_once('='));
        for key in [scheme, "http", "https", "socks"] {
            if let Some((_, value)) = entries
                .clone()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
            {
                return parse_proxy(
                    value.trim(),
                    if key == "socks" { "socks5h" } else { "http" },
                )
                .ok();
            }
        }
        None
    }
}
