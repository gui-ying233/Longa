use std::process::Command;

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSBundle, NSString, NSURL};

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
