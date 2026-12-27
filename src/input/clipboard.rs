//! Pasting text through Mutter's clipboard: we offer the text as the selection, answer
//! the application's transfer request, and put the old clipboard back afterwards.
//!
//! On a clipboard that belongs to a person (a live desktop) the old clipboard must come
//! back whatever it holds, so [`Clipboard::save`] with [`Policy::Keep`] reads every format
//! of it first, and refuses before anything changes if that is not possible. The clipboard
//! of a Wayland session belongs to the program that offered it. What we put back is offered
//! by this process, through the session. It is served for as long as nobody else takes
//! the clipboard and the session lives. The data is kept in memory only, and is dropped
//! when someone else takes the clipboard.
//!
//! Mutter has a clipboard manager of its own (`meta-clipboard-manager.c`). When a new owner
//! appears, it asks that owner at once for ONE format and keeps a copy of it: the best of
//! `text/plain;charset=utf-8`, `text/plain`, then the image formats (png, svg, webp, jpeg,
//! gif, bmp, tiff). Text may be up to 4 MiB, an image up to 200 MiB. Other formats (HTML,
//! file lists) are not kept. When the owner goes away and nobody takes over, Mutter makes
//! the kept copy the clipboard. That has two effects here:
//!
//! - Right after we offer something, the first request for it comes from Mutter, not from
//!   an application. [`Clipboard::settle`] waits for it, so that a paste is counted only
//!   when an application asks after the Ctrl+V key.
//! - Once the manager has our restored content, it survives the end of the session, but
//!   only as that one format. [`Clipboard::restore`] waits until the manager has it.
//!   To leave the clipboard empty, we first offer a private format that the manager does
//!   not keep. That makes it drop its copy (of the pasted text), and then we unset the
//!   selection.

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
use crate::mutter::remote_desktop::{
    SelectionOwnerChanged, SelectionOwnerChangedStream, SelectionTransferStream,
};

/// Text formats we offer and understand, best first.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
const OFFER_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
const READ_LIMIT: u64 = 4 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The most that [`Policy::Keep`] saves in all formats together. An image of a large screen
/// is a few megabytes.
const SAVE_LIMIT: u64 = 64 << 20;
/// How long to wait for Mutter's own request after we offer something, and for more
/// requests after that. Other programs that watch the clipboard ask as well.
const MANAGER_WAIT: Duration = Duration::from_secs(1);
const QUIET: Duration = Duration::from_millis(50);
/// A format that Mutter's clipboard manager does not know, so that it drops the copy that
/// it holds when a selection with only this format appears.
const EMPTY_MIME: &str = "application/x-gnome-desktop-mcp-empty";
/// Targets that X11 programs list but that hold no data to read or give back.
const PSEUDO_TARGETS: [&str; 5] = ["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS", "DELETE"];

/// What a paste may do to the clipboard it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    /// The clipboard is ours: only its text comes back. This is for isolated desktops.
    #[default]
    Replace,
    /// The clipboard is the user's: all of it must come back, or the paste does not happen.
    Keep,
}

/// One format of the clipboard, with its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    pub mime: String,
    pub data: Vec<u8>,
}

/// What the clipboard held before a paste, to put back afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    /// No clipboard, or (with [`Policy::Replace`]) something that is not text. Putting it
    /// back leaves the clipboard empty, and Mutter's manager forgets the pasted text.
    Nothing,
    Text(String),
    /// Every format that the owner offered, for a clipboard that holds more than text.
    Formats(Vec<Format>),
}

/// Whether the formats that a clipboard offers are text, and nothing else.
pub fn is_text_only(offered: &[String]) -> bool {
    offered
        .iter()
        .all(|m| TEXT_MIMES.contains(&m.as_str()) || PSEUDO_TARGETS.contains(&m.as_str()))
}

/// The formats of a clipboard that have data to save.
pub fn real_formats(offered: &[String]) -> Vec<&str> {
    offered
        .iter()
        .map(String::as_str)
        .filter(|m| !PSEUDO_TARGETS.contains(m))
        .collect()
}

/// Whether the clipboard still belongs to us, given who had it each time Mutter told us of
/// a change since we took it, oldest first. No change means that it does.
pub fn still_ours(changes_since: &[bool]) -> bool {
    changes_since.last().copied().unwrap_or(true)
}

/// The text format to read from a clipboard that offers `offered`, if it holds text.
pub fn pick_text_mime(offered: &[String]) -> Option<&'static str> {
    TEXT_MIMES
        .into_iter()
        .find(|m| offered.iter().any(|o| o == m))
}

/// What the clipboard held when we last heard of it.
#[derive(Debug, Default)]
struct Owner {
    mimes: Vec<String>,
    is_us: bool,
}

impl Owner {
    fn from_signal(signal: &SelectionOwnerChanged) -> Result<Self> {
        let options = signal.args()?.options;
        Ok(Self {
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
        })
    }
}

pub struct Clipboard {
    /// What our selection serves; `None` when we do not own the clipboard.
    offer: Arc<Mutex<Option<Vec<Format>>>>,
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

    /// Takes in what Mutter has told us about the owner since we looked. Returns who had
    /// the clipboard after each change, oldest first. When somebody else took the
    /// clipboard from us, what we offered is dropped: nobody will ask for it again.
    fn drain_owner(&mut self) -> Result<Vec<bool>> {
        let mut changes = Vec::new();
        // Mutter sends the owner before it answers EnableClipboard, so it is queued already.
        while let Some(signal) = self.owner_changes.next().now_or_never().flatten() {
            self.owner = Owner::from_signal(&signal)?;
            changes.push(self.owner.is_us);
        }
        if !self.owner.is_us {
            *self.offer.lock().expect("offer lock") = None;
        }
        Ok(changes)
    }

    /// Reads one format of the clipboard, at most `limit` bytes. More than that is an error.
    async fn read_format(
        &self,
        session: &MutterSession,
        mime: &str,
        limit: u64,
    ) -> Result<Vec<u8>> {
        let fd = session.read_fd(mime).await?;
        let mut receiver = pipe::Receiver::from_owned_fd(std::os::fd::OwnedFd::from(fd))
            .map_err(|e| Error::Clipboard(format!("cannot read the clipboard: {e}")))?;
        let mut bytes = Vec::new();
        tokio::time::timeout(
            READ_TIMEOUT,
            // One byte more than the limit tells that there is more.
            (&mut receiver).take(limit + 1).read_to_end(&mut bytes),
        )
        .await
        .map_err(|_| Error::Clipboard("reading the current clipboard timed out".into()))?
        .map_err(|e| Error::Clipboard(format!("cannot read the clipboard: {e}")))?;
        if bytes.len() as u64 > limit {
            return Err(Error::Clipboard(format!(
                "the clipboard holds more than {limit} bytes of {mime}"
            )));
        }
        Ok(bytes)
    }

    /// The clipboard as it is now, to put back after the paste. With [`Policy::Replace`]
    /// that is its text. With [`Policy::Keep`] it is everything, and a clipboard that
    /// cannot be saved whole is an error, before anything has changed.
    pub async fn save(&mut self, session: &MutterSession, policy: Policy) -> Result<Saved> {
        self.drain_owner()?;
        if self.owner.is_us {
            return Ok(match self.offer.lock().expect("offer lock").clone() {
                Some(formats) => Saved::Formats(formats),
                None => Saved::Nothing,
            });
        }
        let mimes = std::mem::take(&mut self.owner.mimes);
        let saved = self.save_offered(session, policy, &mimes).await;
        self.owner.mimes = mimes;
        saved
    }

    async fn save_offered(
        &self,
        session: &MutterSession,
        policy: Policy,
        mimes: &[String],
    ) -> Result<Saved> {
        let text_only = is_text_only(mimes);
        if text_only || policy == Policy::Replace {
            let Some(mime) = pick_text_mime(mimes) else {
                // Nothing, or (for `Replace`) something that is not text and is not kept.
                return Ok(Saved::Nothing);
            };
            let bytes = self.read_format(session, mime, READ_LIMIT).await?;
            return String::from_utf8(bytes)
                .map(Saved::Text)
                .map_err(|_| Error::Clipboard("the clipboard text is not UTF-8".into()));
        }
        // Something that is not text, which would be lost: take all of it, or refuse.
        let mut formats = Vec::new();
        let mut left = SAVE_LIMIT;
        for mime in real_formats(mimes) {
            let data = self
                .read_format(session, mime, left)
                .await
                .map_err(|e| Error::ClipboardWouldBeLost(format!("{mime} cannot be saved: {e}")))?;
            left -= data.len() as u64;
            formats.push(Format {
                mime: mime.to_owned(),
                data,
            });
        }
        Ok(Saved::Formats(formats))
    }

    /// Makes `text` the clipboard. Returns the transfer count from before the offer. Pass it
    /// to [`Self::settle`] to wait for the first request, which comes from Mutter.
    pub async fn offer(&mut self, session: &MutterSession, text: &str) -> Result<u64> {
        let formats = OFFER_MIMES
            .iter()
            .map(|mime| Format {
                mime: (*mime).to_owned(),
                data: text.as_bytes().to_vec(),
            })
            .collect();
        self.offer_formats(session, formats).await
    }

    /// Makes `formats` the clipboard. Returns the transfer count from before the offer.
    async fn offer_formats(
        &mut self,
        session: &MutterSession,
        formats: Vec<Format>,
    ) -> Result<u64> {
        let before = *self.served.borrow();
        let mimes: Vec<String> = formats.iter().map(|f| f.mime.clone()).collect();
        *self.offer.lock().expect("offer lock") = Some(formats);
        self.owner.is_us = true;
        let mut options = HashMap::new();
        options.insert(
            "mime-types",
            Variant::from(mimes.iter().map(String::as_str).collect::<Vec<_>>()),
        );
        within(
            "SetSelection",
            CALL_TIMEOUT,
            session.remote_desktop()?.set_selection(options),
        )
        .await?;
        Ok(before)
    }

    /// Waits until Mutter's clipboard manager has asked for what we offered since `since`
    /// transfers had happened, and until no more requests come for a short time. Returns
    /// the transfer count to pass to [`Self::wait_served`]: a request after that is from an
    /// application. The wait is bounded. A Mutter without the manager, or text that is
    /// too big for it, makes the wait run out, and that is not an error.
    pub async fn settle(&mut self, since: u64) -> u64 {
        let deadline = tokio::time::Instant::now() + MANAGER_WAIT;
        loop {
            let asked = *self.served.borrow_and_update() > since;
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let wait = if asked { left.min(QUIET) } else { left };
            if !matches!(
                tokio::time::timeout(wait, self.served.changed()).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        *self.served.borrow()
    }

    /// Puts the clipboard back as it was, and waits (bounded) until Mutter's manager holds
    /// a copy, so that the content survives the end of the session (as one format, see the
    /// module documentation). Does nothing if somebody else has taken the clipboard since
    /// we did: what they copied is newer than what we saved.
    pub async fn restore(&mut self, session: &MutterSession, old: Saved) -> Result<()> {
        if !still_ours(&self.drain_owner()?) {
            return Ok(());
        }
        match old {
            Saved::Text(text) => {
                let before = self.offer(session, &text).await?;
                self.settle(before).await;
                Ok(())
            }
            Saved::Formats(formats) => {
                let before = self.offer_formats(session, formats).await?;
                self.settle(before).await;
                Ok(())
            }
            Saved::Nothing => {
                // Unsetting the selection makes the manager give back the last thing that
                // it kept, which is the text we pasted. A selection with a format that
                // the manager does not know makes it forget that, and the reply to this
                // call comes after it has.
                self.offer_formats(
                    session,
                    vec![Format {
                        mime: EMPTY_MIME.to_owned(),
                        data: Vec::new(),
                    }],
                )
                .await?;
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

    /// Whether what we offered is still the clipboard.
    pub fn is_ours(&mut self) -> Result<bool> {
        self.drain_owner()?;
        Ok(self.owner.is_us)
    }

    /// Waits until an application has taken the text since `since` transfers had happened.
    /// Fails at once if somebody else takes the clipboard first: nobody asks us then.
    pub async fn wait_served(&mut self, since: u64, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            tokio::select! {
                biased;
                served = self.served.wait_for(|n| *n > since) => {
                    return served.map(drop).map_err(|_| Error::DesktopClosed);
                }
                Some(signal) = self.owner_changes.next() => {
                    self.owner = Owner::from_signal(&signal)?;
                    if !self.owner.is_us {
                        *self.offer.lock().expect("offer lock") = None;
                        return Err(Error::Clipboard(
                            "another program took the clipboard during the paste, so the application may have pasted something else; look at the text field before you try again".into(),
                        ));
                    }
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Err(Error::Clipboard(
                        "no application asked for the pasted text; is a text field focused?".into(),
                    ));
                }
            }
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
    offer: Arc<Mutex<Option<Vec<Format>>>>,
    served: watch::Sender<u64>,
) {
    while let Some(signal) = transfers.next().await {
        let Ok(args) = signal.args() else { continue };
        let (mime, serial) = (args.mime_type, args.serial);
        let data = offer
            .lock()
            .expect("offer lock")
            .as_ref()
            .and_then(|formats| formats.iter().find(|f| f.mime == mime))
            .map(|f| f.data.clone());
        let ok = match data {
            Some(data) => write_bytes(&rd, serial, data).await.is_ok(),
            None => false,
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

async fn write_bytes(
    rd: &crate::mutter::remote_desktop::RemoteDesktopSessionProxy<'static>,
    serial: u32,
    data: Vec<u8>,
) -> Result<()> {
    let fd = within("SelectionWrite", CALL_TIMEOUT, rd.selection_write(serial)).await?;
    let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
    // The pipe is blocking and the reader may be slow, so keep it off the async threads.
    tokio::task::spawn_blocking(move || {
        file.write_all(&data)?;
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
    fn text_only_clipboards_need_no_format_by_format_copy() {
        assert!(is_text_only(&offered(&[
            "text/plain",
            "UTF8_STRING",
            "TARGETS"
        ])));
        assert!(is_text_only(&[]));
        assert!(!is_text_only(&offered(&["text/plain", "text/html"])));
        assert!(!is_text_only(&offered(&["image/png"])));
    }

    #[test]
    fn x11_pseudo_targets_hold_no_data() {
        let all = offered(&["image/png", "TARGETS", "TIMESTAMP", "text/uri-list"]);
        assert_eq!(real_formats(&all), ["image/png", "text/uri-list"]);
    }

    #[test]
    fn a_clipboard_somebody_else_took_is_not_taken_back() {
        assert!(still_ours(&[]));
        assert!(still_ours(&[true]));
        assert!(!still_ours(&[true, false]));
        // Somebody took it, and we have it again.
        assert!(still_ours(&[false, true]));
    }
}
