use std::process::Command;

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventSendOptions, NSBundle, NSString, NSURL,
};
use serde_json::Value;
use url::Url;

const PHI: &str = "com.phibrowser.Mac";

pub fn focus(origin: &str, agent: &str) {
    autoreleasepool(|_| {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(origin)) else {
            return;
        };
        let default = NSWorkspace::sharedWorkspace()
            .URLForApplicationToOpenURL(&url)
            .and_then(|location| NSBundle::bundleWithURL(&location))
            .and_then(|bundle| bundle.bundleIdentifier())
            .map(|id| id.to_string());
        let browser = if agent.contains("Edg/") {
            Some("com.microsoft.edgemac")
        } else if agent.contains("Firefox/") {
            Some("org.mozilla.firefox")
        } else if agent.contains("Version/")
            && agent.contains("Safari/")
            && !agent.contains("Chrome/")
        {
            Some("com.apple.Safari")
        } else if agent.contains("Phi/") {
            Some(PHI)
        } else {
            default.as_deref()
        };
        let Some(browser) = browser else { return };
        let applications = NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str(browser),
        );
        let Some(application) = applications.firstObject() else {
            return;
        };
        application.activateWithOptions(NSApplicationActivationOptions::empty());
        match browser {
            PHI => {
                let _ = focus_phi(origin);
            }
            "com.apple.Safari"
            | "com.google.Chrome"
            | "com.microsoft.edgemac"
            | "com.brave.Browser"
            | "org.chromium.Chromium"
            | "com.vivaldi.Vivaldi" => {
                focus_scriptable_browser(browser, origin);
            }
            _ => {}
        }
    });
}

fn focus_phi(origin: &str) -> Option<()> {
    let list = phi_event(*b"LTbs", &[(*b"Scop", "all")])?;
    let tabs: Value = serde_json::from_str(&list).ok()?;
    let (id, window) = find_phi_tab(&tabs, origin, None)?;
    phi_event(*b"ATab", &[(*b"TbID", id), (*b"WiID", window)])?;
    Some(())
}

fn phi_event(command: [u8; 4], parameters: &[([u8; 4], &str)]) -> Option<String> {
    let target = NSAppleEventDescriptor::descriptorWithBundleIdentifier(&NSString::from_str(PHI));
    let event = NSAppleEventDescriptor::appleEventWithEventClass_eventID_targetDescriptor_returnID_transactionID(
        u32::from_be_bytes(*b"Phis"), u32::from_be_bytes(command), Some(&target), -1, 0,
    );
    for (keyword, value) in parameters {
        event.setParamDescriptor_forKeyword(
            &NSAppleEventDescriptor::descriptorWithString(&NSString::from_str(value)),
            u32::from_be_bytes(*keyword),
        );
    }
    let reply = event
        .sendEventWithOptions_timeout_error(NSAppleEventSendOptions::DefaultOptions, 2.0)
        .ok()?;
    reply
        .paramDescriptorForKeyword(u32::from_be_bytes(*b"----"))?
        .stringValue()
        .map(|value| value.to_string())
}

fn find_phi_tab<'a>(
    node: &'a Value,
    origin: &str,
    inherited_window: Option<&'a str>,
) -> Option<(&'a str, &'a str)> {
    if let Some(items) = node.as_array() {
        return items
            .iter()
            .find_map(|item| find_phi_tab(item, origin, inherited_window));
    }
    let record = node.as_object()?;
    let window = node["windowId"].as_str().or(inherited_window);
    if let Some(url) = node["url"]
        .as_str()
        .and_then(|value| Url::parse(value).ok())
        && url.origin().ascii_serialization() == origin
        && let Some(id) = node["tabId"].as_str().or_else(|| node["id"].as_str())
        && let Some(window) = window
    {
        return Some((id, window));
    }
    record
        .values()
        .find_map(|child| find_phi_tab(child, origin, window))
}

fn focus_scriptable_browser(browser: &str, origin: &str) {
    let selection = if browser == "com.apple.Safari" {
        "set current tab of candidate to tab position of candidate"
    } else {
        "set active tab index of candidate to position"
    };
    let script = format!(
        r#"
with timeout of 2 seconds
   tell application id "{browser}"
      repeat with candidate in windows
         repeat with position from 1 to count of tabs of candidate
            set tabURL to URL of tab position of candidate
            if tabURL is "{origin}" or tabURL starts with "{origin}/" then
               {selection}
               set index of candidate to 1
               return true
            end if
         end repeat
      end repeat
   end tell
end timeout
"#
    );
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output();
}
