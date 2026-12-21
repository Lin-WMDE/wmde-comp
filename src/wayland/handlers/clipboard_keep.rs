// SPDX-License-Identifier: GPL-3.0-only

//! WMDE: the clipboard outlives the program that copied to it.
//!
//! As a copy is made, the compositor reads the types worth keeping from its source in the
//! background (`plan`). When the source goes away - the program quit, or the X11 owner of
//! CLIPBOARD vanished - the compositor sets a selection of its own with what it read, so a
//! paste still works. A clear by the owner drops the copy. The primary selection is not kept.
//!
//! smithay drops a client selection whose source is destroyed without telling the handler, so a
//! Wayland source is checked after every dispatch of client requests (`State::clipboard_check`),
//! where alone a source can be destroyed: `request_data_device_client_selection` for a type no
//! source offers answers `NoSelection` once the selection is gone, and sends the client nothing
//! while it is there. The kept copy is set in the same turn of the event loop, so a paste never
//! finds the clipboard empty in between.

use std::{
    collections::HashMap,
    fs::File,
    io::Write,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Weak},
    time::Duration,
};

use calloop::{
    Interest, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    input::Seat,
    wayland::selection::{
        SelectionTarget,
        data_device::{
            SelectionRequestError, current_data_device_selection_userdata,
            request_data_device_client_selection, set_data_device_selection,
        },
    },
    xwayland::xwm::XwmId,
};
use tracing::{debug, warn};

use crate::state::State;

/// Text, read once as UTF-8 and given out under each of these the source offered.
const TEXT_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const TEXT_LIMIT: usize = 4 << 20;
const HTML_TYPE: &str = "text/html";
const HTML_LIMIT: usize = 4 << 20;
/// Copied files.
const FILE_TYPES: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];
const FILE_LIMIT: usize = 1 << 20;
/// One picture is kept: the first of these the source offers.
const IMAGE_TYPES: [&str; 7] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/bmp",
    "image/tiff",
    "image/gif",
    "image/svg+xml",
];
const IMAGE_LIMIT: usize = 200 << 20;
/// All the types of one copy together.
const TOTAL_LIMIT: usize = 256 << 20;
/// Password managers mark their copies with this type; such a copy is not kept at all.
const SECRET_HINT: &str = "x-kde-passwordManagerHint";
/// How long reading one copy may take: 200 MB from a slow source fits.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// A type no source offers, for the check above.
const PROBE_TYPE: &str = "application/x-wmde-clipboard-probe";
/// Bytes read from a source per wake-up, so a fast large source does not stall the frame.
const READ_PER_WAKE: usize = 1 << 20;

/// Who owns a selection the compositor set: the X11 bridge, or a kept copy.
///
/// A kept copy is held weakly: smithay clones this into every offer it makes, and a client that
/// never destroys its offers would otherwise hold every copy for good. `Keeper::kept` holds it
/// until a newer copy or a clear.
#[derive(Debug, Clone)]
pub enum SelectionOwner {
    Xwm(XwmId),
    Kept(Weak<KeptCopy>),
}

impl SelectionOwner {
    /// Sends `mime_type` of a kept copy to `fd`; `false` when this is no kept copy.
    pub fn send_kept(&self, mime_type: &str, fd: OwnedFd) -> bool {
        let Self::Kept(kept) = self else {
            return false;
        };
        if let Some(kept) = kept.upgrade() {
            kept.send(mime_type, fd);
        }
        true
    }
}

impl PartialEq for SelectionOwner {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Xwm(a), Self::Xwm(b)) => a == b,
            (Self::Kept(a), Self::Kept(b)) => Weak::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// What is left of a copy once its source is gone.
#[derive(Debug)]
pub struct KeptCopy {
    mime_types: Vec<String>,
    data: HashMap<String, Arc<[u8]>>,
}

impl KeptCopy {
    pub fn mime_types(&self) -> Vec<String> {
        self.mime_types.clone()
    }

    /// Writes the bytes of `mime_type` to `fd`, on a thread of its own: a slow reader must not
    /// hold up the compositor.
    pub fn send(&self, mime_type: &str, fd: OwnedFd) {
        let Some(bytes) = self.data.get(mime_type).cloned() else {
            return;
        };
        let raw = fd.as_raw_fd();
        // SAFETY: `raw` is the open descriptor `fd` owns.
        unsafe {
            let flags = libc::fcntl(raw, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(raw, libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
        }
        let spawned = std::thread::Builder::new()
            .name("clipboard-send".into())
            .spawn(move || {
                // A reader that closes early makes this fail; nothing to do about it.
                let _ = File::from(fd).write_all(&bytes);
            });
        if let Err(err) = spawned {
            warn!(?err, "Cannot start sending the kept clipboard");
        }
    }
}

/// One type to read from a source, and the offered types its bytes answer for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub read: String,
    pub serves: Vec<String>,
    pub limit: usize,
}

/// What to read from a copy offering `offered`; nothing when it is not to be kept.
pub fn plan(offered: &[String]) -> Vec<Wanted> {
    let offers = |t: &str| offered.iter().any(|o| o == t);
    if offers(SECRET_HINT) {
        return Vec::new();
    }
    let mut wanted = Vec::new();
    if let Some(read) = TEXT_TYPES.iter().find(|t| offers(t)) {
        // Some sources (Firefox) offer a type twice; the kept copy offers it once.
        let mut serves: Vec<String> = Vec::new();
        for o in offered {
            if TEXT_TYPES.contains(&o.as_str()) && !serves.contains(o) {
                serves.push(o.clone());
            }
        }
        wanted.push(Wanted {
            read: read.to_string(),
            serves,
            limit: TEXT_LIMIT,
        });
    }
    let single = |t: &str, limit| Wanted {
        read: t.to_string(),
        serves: vec![t.to_string()],
        limit,
    };
    if offers(HTML_TYPE) {
        wanted.push(single(HTML_TYPE, HTML_LIMIT));
    }
    for t in FILE_TYPES {
        if offers(t) {
            wanted.push(single(t, FILE_LIMIT));
        }
    }
    if let Some(t) = IMAGE_TYPES.iter().find(|t| offers(t)) {
        wanted.push(single(t, IMAGE_LIMIT));
    }
    wanted
}

/// Where a copy came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Wayland,
    X11(XwmId),
}

/// The reading of one copy.
#[derive(Debug)]
struct Capture {
    generation: u64,
    origin: Origin,
    seat: Seat<State>,
    wanted: Vec<Wanted>,
    /// Bytes read so far, by index into `wanted`; `None` once a type is dropped.
    buffers: Vec<Option<Vec<u8>>>,
    finished: Vec<bool>,
    readers: Vec<Option<RegistrationToken>>,
    total: usize,
}

impl Capture {
    fn drop_type(&mut self, idx: usize) {
        if let Some(buffer) = self.buffers[idx].take() {
            self.total -= buffer.len();
        }
    }

    /// The types read to the end, as a selection to set.
    fn kept(self) -> Option<KeptCopy> {
        let mut mime_types = Vec::new();
        let mut data = HashMap::new();
        for ((wanted, buffer), finished) in
            self.wanted.into_iter().zip(self.buffers).zip(self.finished)
        {
            let (Some(buffer), true) = (buffer, finished) else {
                continue;
            };
            let bytes: Arc<[u8]> = buffer.into();
            for t in wanted.serves {
                data.insert(t.clone(), bytes.clone());
                mime_types.push(t);
            }
        }
        (!mime_types.is_empty()).then_some(KeptCopy { mime_types, data })
    }
}

/// The copy being read, if there is one worth keeping.
#[derive(Debug, Default)]
pub struct Keeper {
    generation: u64,
    capture: Option<Capture>,
    /// `/dev/null`, duplicated for each check: the check consumes a descriptor.
    probe: Option<OwnedFd>,
    /// The kept copy while it is the selection.
    kept: Option<Arc<KeptCopy>>,
}

impl State {
    /// A new copy: read what is worth keeping from it. The reads start once smithay has made it
    /// the selection.
    pub fn clipboard_copied(&mut self, seat: &Seat<State>, offered: &[String], origin: Origin) {
        self.clipboard_forget();
        let wanted = plan(offered);
        if wanted.is_empty() {
            return;
        }
        let generation = self.common.clipboard_keep.generation;
        let count = wanted.len();
        self.common.clipboard_keep.capture = Some(Capture {
            generation,
            origin,
            seat: seat.clone(),
            wanted,
            buffers: vec![Some(Vec::new()); count],
            finished: vec![false; count],
            readers: vec![None; count],
            total: 0,
        });
        self.common
            .event_loop_handle
            .insert_idle(move |state| state.clipboard_start(generation));
    }

    /// The owner cleared the clipboard itself, or a newer copy came: drop what was read.
    pub fn clipboard_forget(&mut self) {
        self.common.clipboard_keep.generation += 1;
        self.common.clipboard_keep.kept = None;
        if let Some(capture) = self.common.clipboard_keep.capture.take() {
            for token in capture.readers.into_iter().flatten() {
                self.common.event_loop_handle.remove(token);
            }
        }
    }

    /// The X11 owner of CLIPBOARD is gone: set the kept copy, if any. Returns whether it did.
    pub fn clipboard_x11_owner_gone(&mut self, xwm: XwmId) -> bool {
        let matches = self
            .common
            .clipboard_keep
            .capture
            .as_ref()
            .is_some_and(|c| c.origin == Origin::X11(xwm));
        matches && self.clipboard_keep_set()
    }

    fn clipboard_start(&mut self, generation: u64) {
        let Some(capture) = self
            .common
            .clipboard_keep
            .capture
            .as_ref()
            .filter(|c| c.generation == generation)
        else {
            return;
        };
        let (origin, seat, reads) = (
            capture.origin,
            capture.seat.clone(),
            capture
                .wanted
                .iter()
                .map(|w| w.read.clone())
                .collect::<Vec<_>>(),
        );

        for (idx, mime_type) in reads.into_iter().enumerate() {
            let Some((read, write)) = pipe() else {
                self.clipboard_drop(generation, idx);
                continue;
            };
            let requested = match origin {
                Origin::Wayland => request_data_device_client_selection(&seat, mime_type, write)
                    .map_err(|err| err.to_string()),
                Origin::X11(_) => match self
                    .common
                    .xwayland_state
                    .as_mut()
                    .and_then(|x| x.xwm.as_mut())
                {
                    Some(xwm) => xwm
                        .send_selection(SelectionTarget::Clipboard, mime_type, write)
                        .map_err(|err| err.to_string()),
                    None => Err("no X11 window manager".into()),
                },
            };
            if let Err(err) = requested {
                debug!(%err, "Clipboard type not read for keeping");
                self.clipboard_drop(generation, idx);
                continue;
            }
            let token = self.common.event_loop_handle.insert_source(
                Generic::new(read, Interest::READ, Mode::Level),
                move |_, fd, state| {
                    Ok(state.clipboard_read(generation, idx, fd.as_fd().as_raw_fd()))
                },
            );
            match token {
                Ok(token) => {
                    if let Some(capture) = self.clipboard_capture(generation) {
                        capture.readers[idx] = Some(token);
                    }
                }
                Err(err) => {
                    warn!(err = ?err.error, "Cannot watch a clipboard read");
                    self.clipboard_drop(generation, idx);
                }
            }
        }

        let timeout = self.common.event_loop_handle.insert_source(
            Timer::from_duration(READ_TIMEOUT),
            move |_, _, state| {
                state.clipboard_read_timed_out(generation);
                TimeoutAction::Drop
            },
        );
        if let Err(err) = timeout {
            warn!(err = ?err.error, "Cannot time the clipboard reads");
        }
    }

    fn clipboard_capture(&mut self, generation: u64) -> Option<&mut Capture> {
        self.common
            .clipboard_keep
            .capture
            .as_mut()
            .filter(|c| c.generation == generation)
    }

    fn clipboard_drop(&mut self, generation: u64, idx: usize) {
        if let Some(capture) = self.clipboard_capture(generation) {
            capture.drop_type(idx);
        }
    }

    fn clipboard_read(&mut self, generation: u64, idx: usize, fd: i32) -> PostAction {
        let Some(capture) = self.clipboard_capture(generation) else {
            return PostAction::Remove;
        };
        let mut chunk = [0u8; 64 * 1024];
        let mut read_now = 0;
        while read_now < READ_PER_WAKE {
            // SAFETY: `fd` is the open read end the source owns; `chunk` has room for its length.
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if n == 0 {
                capture.finished[idx] = true;
                capture.readers[idx] = None;
                return PostAction::Remove;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                match err.kind() {
                    std::io::ErrorKind::WouldBlock => return PostAction::Continue,
                    std::io::ErrorKind::Interrupted => continue,
                    _ => {
                        capture.drop_type(idx);
                        capture.readers[idx] = None;
                        return PostAction::Remove;
                    }
                }
            }
            let n = n as usize;
            let Some(buffer) = capture.buffers[idx].as_mut() else {
                capture.readers[idx] = None;
                return PostAction::Remove;
            };
            if buffer.len() + n > capture.wanted[idx].limit || capture.total + n > TOTAL_LIMIT {
                debug!(mime_type = %capture.wanted[idx].read, "Clipboard type over its limit, not kept");
                capture.drop_type(idx);
                capture.readers[idx] = None;
                return PostAction::Remove;
            }
            buffer.extend_from_slice(&chunk[..n]);
            capture.total += n;
            read_now += n;
        }
        PostAction::Continue
    }

    fn clipboard_read_timed_out(&mut self, generation: u64) {
        let loop_handle = self.common.event_loop_handle.clone();
        let Some(capture) = self.clipboard_capture(generation) else {
            return;
        };
        for idx in 0..capture.wanted.len() {
            if !capture.finished[idx] {
                if let Some(token) = capture.readers[idx].take() {
                    loop_handle.remove(token);
                }
                capture.drop_type(idx);
            }
        }
    }

    /// After client requests are dispatched: sets the kept copy if a Wayland source went away.
    pub fn clipboard_check(&mut self) {
        let Some(seat) = self
            .common
            .clipboard_keep
            .capture
            .as_ref()
            .filter(|c| c.origin == Origin::Wayland)
            .map(|c| c.seat.clone())
        else {
            return;
        };
        if current_data_device_selection_userdata(&seat).is_some() {
            // The compositor owns the selection: a copy of its own or one over the X11 bridge.
            return;
        }
        let keeper = &mut self.common.clipboard_keep;
        if keeper.probe.is_none() {
            keeper.probe = File::open("/dev/null").ok().map(OwnedFd::from);
        }
        let Some(probe) = keeper.probe.as_ref().and_then(|fd| fd.try_clone().ok()) else {
            return;
        };
        if let Err(SelectionRequestError::NoSelection) =
            request_data_device_client_selection(&seat, PROBE_TYPE.into(), probe)
        {
            self.clipboard_keep_set();
        }
    }

    /// Sets the kept copy as the selection, and tells the X11 side about it.
    fn clipboard_keep_set(&mut self) -> bool {
        let Some(capture) = self.common.clipboard_keep.capture.take() else {
            return false;
        };
        self.common.clipboard_keep.generation += 1;
        for token in capture.readers.iter().flatten() {
            self.common.event_loop_handle.remove(*token);
        }
        let seat = capture.seat.clone();
        let Some(kept) = capture.kept() else {
            return false;
        };
        let mime_types = kept.mime_types();
        debug!(
            ?mime_types,
            "Clipboard source gone, the kept copy takes over"
        );
        let kept = Arc::new(kept);
        let owner = SelectionOwner::Kept(Arc::downgrade(&kept));
        self.common.clipboard_keep.kept = Some(kept);
        set_data_device_selection(
            &self.common.display_handle,
            &seat,
            mime_types.clone(),
            owner,
        );
        self.clipboard_announce_to_x11(mime_types);
        true
    }

    /// The X11 side learns of a selection the compositor set, as of a Wayland client's copy.
    fn clipboard_announce_to_x11(&mut self, mime_types: Vec<String>) {
        let Some(xwm_id) = self
            .common
            .xwayland_state
            .as_ref()
            .and_then(|x| x.xwm.as_ref())
            .map(|xwm| xwm.id())
        else {
            return;
        };
        let x_has_focus = self.common.has_x_keyboard_focus(xwm_id);
        let xstate = self.common.xwayland_state.as_mut().unwrap();
        if x_has_focus {
            if let Some(xwm) = xstate.xwm.as_mut()
                && let Err(err) = xwm.new_selection(SelectionTarget::Clipboard, Some(mime_types))
            {
                warn!(
                    ?err,
                    "Failed to set the Xwayland clipboard to the kept copy"
                );
            }
        } else {
            xstate.clipboard_selection_dirty = Some(mime_types);
        }
    }
}

/// A pipe: the read end non-blocking for the event loop, the write end left as is for the source.
fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        warn!(err = ?std::io::Error::last_os_error(), "Cannot make a pipe to read the clipboard");
        return None;
    }
    // SAFETY: both descriptors were just created and are owned by nobody else.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: `read` is open.
    unsafe {
        let flags = libc::fcntl(read.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Some((read, write))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn text_is_read_once_and_given_out_under_each_offered_text_type() {
        let wanted = plan(&types(&[
            "text/plain",
            "text/plain;charset=utf-8",
            "STRING",
            "text/plain;charset=utf-8",
            "text/plain",
        ]));
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].read, "text/plain;charset=utf-8");
        assert_eq!(
            wanted[0].serves,
            types(&["text/plain", "text/plain;charset=utf-8"])
        );
        assert_eq!(wanted[0].limit, TEXT_LIMIT);
    }

    #[test]
    fn html_files_and_one_picture_are_kept_other_types_are_not() {
        let wanted = plan(&types(&[
            "application/x-kde-cutselection",
            "text/html",
            "text/uri-list",
            "x-special/gnome-copied-files",
            "image/bmp",
            "image/png",
            "chromium/x-source-url",
        ]));
        let reads = wanted.iter().map(|w| w.read.as_str()).collect::<Vec<_>>();
        assert_eq!(
            reads,
            [
                "text/html",
                "text/uri-list",
                "x-special/gnome-copied-files",
                "image/png"
            ]
        );
        assert_eq!(wanted[3].limit, IMAGE_LIMIT);
    }

    #[test]
    fn a_password_manager_copy_is_not_kept() {
        assert!(plan(&types(&["text/plain;charset=utf-8", SECRET_HINT])).is_empty());
    }

    #[test]
    fn a_copy_with_nothing_worth_keeping_plans_nothing() {
        assert!(plan(&types(&["application/x-qt-image"])).is_empty());
        assert!(plan(&[]).is_empty());
    }

    #[test]
    fn owners_compare_by_bridge_and_by_copy() {
        let a = Arc::new(KeptCopy {
            mime_types: Vec::new(),
            data: HashMap::new(),
        });
        let b = Arc::new(KeptCopy {
            mime_types: Vec::new(),
            data: HashMap::new(),
        });
        assert_eq!(
            SelectionOwner::Kept(Arc::downgrade(&a)),
            SelectionOwner::Kept(Arc::downgrade(&a))
        );
        assert_ne!(
            SelectionOwner::Kept(Arc::downgrade(&a)),
            SelectionOwner::Kept(Arc::downgrade(&b))
        );
    }
}
