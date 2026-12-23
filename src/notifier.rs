//! Desktop popups from the daemon (docs/architecture/daemon/notifications.md).
//! [`Popup`] is what the broker raises. On Linux the daemon shows it through a
//! [`Notifier`]: the notification spec over the session bus, so a popup can
//! carry actions, report the one invoked to the callback set at construction,
//! and be closed by key once its request is gone, which `notify-send` can't.
//! Elsewhere, and on Linux with no session bus or no notification server, a
//! popup goes to [`desktop`], today's `notify-send` or `osascript`. On
//! Linux, a click on a request's popup opens the dashboard on it in a
//! terminal, through [`Launcher`].

#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod terminal;

#[cfg(target_os = "linux")]
pub use session::{Notifier, OnAction};
#[cfg(target_os = "linux")]
pub use terminal::Launcher;

use crate::devsbd::notify::Level;
use crate::inbox::ShownPopup;

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Popup {
    pub title: String,
    pub body: String,
    pub level: Level,
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code, reason = "only the Linux notifier shows actions"))]
    pub actions: Vec<(String, String)>,
}

impl Popup {
    pub fn new(title: impl Into<String>, body: impl Into<String>) -> Popup {
        Popup { title: title.into(), body: body.into(), level: Level::Warn, actions: Vec::new() }
    }
}

pub fn desktop(popup: &Popup) {
    let shown = ShownPopup { key: None, level: popup.level, body: popup.body.clone() };
    crate::devsbd::desktop::notify_desktop(&popup.title, &shown);
}
