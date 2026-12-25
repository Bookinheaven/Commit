//! Graceful cross-platform clipboard integration via `arboard`.
//!
//! On Linux, `wayland-data-control` is enabled via Cargo features for native
//! Wayland clipboard support where the compositor supports it. Failures on
//! headless/SSH systems return descriptive errors without discarding candidates.

/// Testable clipboard backend interface.
pub trait ClipboardBackend: Send {
    fn copy_text(&mut self, text: &str) -> Result<(), String>;
}

/// Default OS clipboard implementation backed by `arboard`.
#[derive(Default)]
pub struct ArboardClipboard {
    inner: Option<arboard::Clipboard>,
}

impl ArboardClipboard {
    pub fn new() -> Self {
        Self { inner: None }
    }
}

impl ClipboardBackend for ArboardClipboard {
    fn copy_text(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Err("cannot copy empty commit message".to_string());
        }
        if self.inner.is_none() {
            let cb = arboard::Clipboard::new().map_err(|err| {
                format!(
                    "clipboard unavailable ({err}); copy the message manually from the review pane or use `commit generate`"
                )
            })?;
            self.inner = Some(cb);
        }
        self.inner
            .as_mut()
            .expect("initialized clipboard")
            .set_text(text.to_string())
            .map_err(|err| {
                format!(
                    "failed to write to clipboard ({err}); copy the message manually from the review pane"
                )
            })
    }
}
