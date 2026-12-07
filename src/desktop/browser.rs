use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::watch;

#[cfg(target_os = "macos")]
#[path = "browser_macos.rs"]
mod mac;
#[cfg(windows)]
#[path = "browser_windows.rs"]
mod windows;

#[derive(Clone, Default)]
pub struct Tabs {
    state: Arc<Mutex<OpenTabs>>,
    opening: Arc<Mutex<()>>,
}

#[derive(Default)]
struct OpenTabs {
    pages: BTreeMap<u64, Page>,
    next_id: u64,
    last_open: Option<Instant>,
}

#[derive(Clone)]
struct Page {
    agent: String,
    focus: watch::Sender<()>,
}

pub struct Presence {
    state: Tabs,
    id: u64,
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.state.state.lock().unwrap().pages.remove(&self.id);
    }
}

impl Tabs {
    pub fn connected(&self, agent: String) -> (Presence, watch::Receiver<()>) {
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let (focus, receive) = watch::channel(());
        state.pages.insert(id, Page { agent, focus });
        (
            Presence {
                state: self.clone(),
                id,
            },
            receive,
        )
    }

    pub fn open(&self, origin: &str) -> Result<()> {
        let Ok(_opening) = self.opening.try_lock() else {
            return Ok(());
        };
        let page = {
            let mut state = self.state.lock().unwrap();
            if let Some((_, page)) = state.pages.last_key_value() {
                Some(page.clone())
            } else if state
                .last_open
                .is_some_and(|opened| opened.elapsed() < Duration::from_secs(2))
            {
                return Ok(());
            } else {
                state.last_open = Some(Instant::now());
                None
            }
        };
        if let Some(page) = page {
            page.focus.send_replace(());
            #[cfg(target_os = "macos")]
            mac::focus(origin, &page.agent);
            #[cfg(windows)]
            windows::focus(&page.agent);
            return Ok(());
        }
        open::that_detached(origin)?;
        Ok(())
    }
}
