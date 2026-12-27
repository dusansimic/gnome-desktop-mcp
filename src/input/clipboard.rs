//! Pasting text through Mutter's clipboard: we offer the text as the selection, answer
//! the application's transfer request, and put the old clipboard text back afterwards.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use zbus::Variant;

use crate::error::{CALL_TIMEOUT, Error, Result, within};
use crate::mutter::MutterSession;
use crate::mutter::remote_desktop::{SelectionOwnerChangedStream, SelectionTransferStream};

/// Text formats we offer and understand, best first.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
const OFFER_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
const READ_LIMIT: u64 = 4 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The text format to read from a clipboard that offers `offered`, if it holds text.
pub fn pick_text_mime(offered: &[String]) -> Option<&'static str> {
    TEXT_MIMES
        .into_iter()
        .find(|m| offered.iter().any(|o| o == m))
}

fn is_offered(mime: &str) -> bool {
    OFFER_MIMES.contains(&mime)
}

/// What the clipboard held when we last heard of it.
#[derive(Debug, Default)]
struct Owner {
    mimes: Vec<String>,
    is_us: bool,
}

pub struct Clipboard {
    /// The text our selection serves; `None` when we do not own the clipboard.
    offer: Arc<Mutex<Option<String>>>,
    served: watch::Receiver<u64>,
    owner_changes: SelectionOwnerChangedStream,
    owner: Owner,
    server: JoinHandle<()>,
}

impl Clipboard {
    /// Enables the clipboard of the session without taking ownership of it.
    pub async fn enable(session: &MutterSession) -> Result<Self> {
        let rd = session.remote_desktop()?;
        let transfers = rd.receive_selection_transfer().await?;
        let owner_changes = rd.receive_selection_owner_changed().await?;
        within(
            "EnableClipboard",
            CALL_TIMEOUT,
            rd.enable_clipboard(HashMap::new()),
        )
        .await?;

        let offer = Arc::new(Mutex::new(None));
        let (served_tx, served) = watch::channel(0u64);
        let server = tokio::spawn(serve(rd.clone(), transfers, offer.clone(), served_tx));
        Ok(Self {
            offer,
            served,
            owner_changes,
            owner: Owner::default(),
            server,
        })
    }

    /// The current clipboard text, if the clipboard holds text.
    pub async fn read_text(&mut self, session: &MutterSession) -> Result<Option<String>> {
        // Mutter sends the owner before it answers EnableClipboard, so it is queued already.
        while let Some(signal) = self.owner_changes.next().now_or_never().flatten() {
            let options = signal.args()?.options;
            self.owner = Owner {
                mimes: options
                    .get("mime-types")
                    // Mutter wraps the list in a one-element tuple, "(as)", not a bare "as".
                    .and_then(|v| <(Vec<String>,)>::try_from(v.try_clone().ok()?).ok())
                    .map(|(mimes,)| mimes)
                    .unwrap_or_default(),
                is_us: options
                    .get("session-is-owner")
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(false),
            };
        }
        if self.owner.is_us {
            return Ok(self.offer.lock().expect("offer lock").clone());
        }
        let Some(mime) = pick_text_mime(&self.owner.mimes) else {
            return Ok(None);
        };
        let fd = session.read_fd(mime).await?;
        let mut receiver = pipe::Receiver::from_owned_fd(std::os::fd::OwnedFd::from(fd))
            .map_err(|e| Error::Clipboard(format!("cannot read the clipboard: {e}")))?;
        let mut bytes = Vec::new();
        tokio::time::timeout(
            READ_TIMEOUT,
            (&mut receiver).take(READ_LIMIT).read_to_end(&mut bytes),
        )
        .await
        .map_err(|_| Error::Clipboard("reading the current clipboard timed out".into()))?
        .map_err(|e| Error::Clipboard(format!("cannot read the clipboard: {e}")))?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| Error::Clipboard("the clipboard text is not UTF-8".into()))
    }

    /// Makes `text` the clipboard. Returns the transfer count to pass to [`Self::wait_served`].
    pub async fn offer(&mut self, session: &MutterSession, text: &str) -> Result<u64> {
        *self.offer.lock().expect("offer lock") = Some(text.to_owned());
        self.owner.is_us = true;
        let mut options = HashMap::new();
        options.insert("mime-types", Variant::from(OFFER_MIMES.to_vec()));
        within(
            "SetSelection",
            CALL_TIMEOUT,
            session.remote_desktop()?.set_selection(options),
        )
        .await?;
        Ok(*self.served.borrow())
    }

    /// Puts the clipboard back: the old text, or empty if there was none.
    pub async fn restore(&mut self, session: &MutterSession, old: Option<String>) -> Result<()> {
        match old {
            Some(text) => self.offer(session, &text).await.map(drop),
            None => {
                *self.offer.lock().expect("offer lock") = None;
                self.owner = Owner::default();
                within(
                    "SetSelection",
                    CALL_TIMEOUT,
                    session.remote_desktop()?.set_selection(HashMap::new()),
                )
                .await
            }
        }
    }

    /// Waits until an application has taken the text since `since` transfers had happened.
    pub async fn wait_served(&mut self, since: u64, timeout: Duration) -> Result<()> {
        let wait = self.served.wait_for(|n| *n > since);
        match tokio::time::timeout(timeout, wait).await {
            Ok(Ok(_)) => Ok(()),
            _ => Err(Error::Clipboard(
                "no application asked for the pasted text; is a text field focused?".into(),
            )),
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Answers `SelectionTransfer` requests with the offered text.
async fn serve(
    rd: crate::mutter::remote_desktop::RemoteDesktopSessionProxy<'static>,
    mut transfers: SelectionTransferStream,
    offer: Arc<Mutex<Option<String>>>,
    served: watch::Sender<u64>,
) {
    while let Some(signal) = transfers.next().await {
        let Ok(args) = signal.args() else { continue };
        let (mime, serial) = (args.mime_type, args.serial);
        let text = offer.lock().expect("offer lock").clone();
        let ok = match text {
            Some(text) if is_offered(&mime) => write_text(&rd, serial, text).await.is_ok(),
            _ => false,
        };
        let _ = within(
            "SelectionWriteDone",
            CALL_TIMEOUT,
            rd.selection_write_done(serial, ok),
        )
        .await;
        if ok {
            served.send_modify(|n| *n += 1);
        }
    }
}

async fn write_text(
    rd: &crate::mutter::remote_desktop::RemoteDesktopSessionProxy<'static>,
    serial: u32,
    text: String,
) -> Result<()> {
    let fd = within("SelectionWrite", CALL_TIMEOUT, rd.selection_write(serial)).await?;
    let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
    // The pipe is blocking and the reader may be slow, so keep it off the async threads.
    tokio::task::spawn_blocking(move || {
        file.write_all(text.as_bytes())?;
        // Closing the pipe early is harmless, but replacing the selection before the
        // application has read the text makes GTK drop the paste. Unread bytes in the
        // pipe tell us whether it has read them yet.
        let deadline = std::time::Instant::now() + READ_TIMEOUT;
        while std::time::Instant::now() < deadline
            && rustix::io::ioctl_fionread(&file).is_ok_and(|n| n > 0)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::io::Result::Ok(())
    })
    .await
    .map_err(|e| Error::Clipboard(e.to_string()))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(mimes: &[&str]) -> Vec<String> {
        mimes.iter().map(|m| (*m).to_owned()).collect()
    }

    #[test]
    fn picks_the_best_text_format() {
        let all = offered(&["image/png", "text/plain", "text/plain;charset=utf-8"]);
        assert_eq!(pick_text_mime(&all), Some("text/plain;charset=utf-8"));
        assert_eq!(
            pick_text_mime(&offered(&["UTF8_STRING", "text/plain"])),
            Some("text/plain")
        );
        assert_eq!(
            pick_text_mime(&offered(&["UTF8_STRING"])),
            Some("UTF8_STRING")
        );
    }

    #[test]
    fn images_only_clipboards_have_no_text() {
        assert_eq!(pick_text_mime(&offered(&["image/png"])), None);
        assert_eq!(pick_text_mime(&[]), None);
    }

    #[test]
    fn only_plain_text_formats_are_served() {
        assert!(is_offered("text/plain;charset=utf-8"));
        assert!(is_offered("text/plain"));
        assert!(!is_offered("image/png"));
    }
}
