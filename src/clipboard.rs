//! X11 CLIPBOARD selection: receiving what other apps copy, and serving our own content.

use std::rc::Rc;

use anyhow::Result;
use x11rb::connection::RequestConnection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::NONE;

use crate::store::{Content, MAX_IMAGE_BYTES, MAX_TEXT_BYTES, encode_png};

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        TIMESTAMP,
        INCR,
        UTF8_STRING,
        STRING,
        TEXT,
        TEXT_PLAIN: b"text/plain",
        TEXT_PLAIN_UTF8: b"text/plain;charset=utf-8",
        PNG: b"image/png",
        JPEG: b"image/jpeg",
        BMP: b"image/bmp",
        PASSWORD_HINT: b"x-kde-passwordManagerHint",
        PROP0: b"CLIPPY_DATA_0",
        PROP1: b"CLIPPY_DATA_1",
        PROP2: b"CLIPPY_DATA_2",
        PROP3: b"CLIPPY_DATA_3",
        DAEMON: b"_CLIPPY_HISTORY_DAEMON",
        COMMAND: b"_CLIPPY_HISTORY_COMMAND",
        _NET_ACTIVE_WINDOW,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Want {
    Targets,
    /// `image` is the format to try next if the text turns out to be just a link to the image.
    Text { image: Option<Atom> },
    Image,
}

struct Incoming {
    want: Want,
    target: Atom,
    property: Atom,
    time: Timestamp,
    /// Set while an INCR transfer is running.
    chunks: Option<Vec<u8>>,
}

struct Outgoing {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Rc<Vec<u8>>,
    offset: usize,
}

struct Owned {
    data: Rc<Vec<u8>>,
    is_text: bool,
    time: Timestamp,
}

pub struct Clipboard {
    window: Window,
    atoms: Atoms,
    incoming: Option<Incoming>,
    next_property: usize,
    owned: Option<Owned>,
    outgoing: Vec<Outgoing>,
}

impl Clipboard {
    /// `window` must select PropertyChange events.
    pub fn new(window: Window, atoms: Atoms) -> Self {
        Self { window, atoms, incoming: None, next_property: 0, owned: None, outgoing: Vec::new() }
    }

    // --- receiving ---------------------------------------------------------

    /// Another client took the clipboard: ask what it offers.
    pub fn owner_changed(&mut self, conn: &RustConnection, owner: Window, time: Timestamp) -> Result<()> {
        self.incoming = None;
        if owner != NONE && owner != self.window {
            self.request(conn, Want::Targets, self.atoms.TARGETS, time)?;
        }
        Ok(())
    }

    fn request(&mut self, conn: &RustConnection, want: Want, target: Atom, time: Timestamp) -> Result<()> {
        // Rotate properties so a late reply to an abandoned request cannot corrupt this one.
        let props = [self.atoms.PROP0, self.atoms.PROP1, self.atoms.PROP2, self.atoms.PROP3];
        let property = props[self.next_property % props.len()];
        self.next_property += 1;
        conn.delete_property(self.window, property)?;
        conn.convert_selection(self.window, self.atoms.CLIPBOARD, target, property, time)?;
        self.incoming = Some(Incoming { want, target, property, time, chunks: None });
        Ok(())
    }

    pub fn selection_notify(&mut self, conn: &RustConnection, ev: &SelectionNotifyEvent) -> Result<Option<Content>> {
        let Some(inc) = &mut self.incoming else { return Ok(None) };
        if ev.requestor != self.window || ev.target != inc.target || ev.time != inc.time {
            return Ok(None);
        }
        if ev.property == NONE {
            let (want, time) = (inc.want, inc.time);
            self.incoming = None;
            if let Want::Text { image: Some(image) } = want {
                self.request(conn, Want::Image, image, time)?;
            }
            return Ok(None);
        }
        if ev.property != inc.property {
            return Ok(None);
        }
        let reply = conn.get_property(true, self.window, inc.property, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
        if reply.type_ == self.atoms.INCR {
            // Deleting the property (done above) tells the owner to start sending chunks.
            inc.chunks = Some(Vec::new());
            return Ok(None);
        }
        self.received(conn, reply.value)
    }

    /// A property changed on our window: possibly the next INCR chunk.
    pub fn incoming_chunk(&mut self, conn: &RustConnection, ev: &PropertyNotifyEvent) -> Result<Option<Content>> {
        let Some(inc) = &mut self.incoming else { return Ok(None) };
        let Some(chunks) = &mut inc.chunks else { return Ok(None) };
        if ev.window != self.window || ev.state != Property::NEW_VALUE || ev.atom != inc.property {
            return Ok(None);
        }
        let reply = conn.get_property(true, self.window, inc.property, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
        if !reply.value.is_empty() {
            // Keep draining oversized transfers so the owner is not left hanging, but drop the data.
            if chunks.len() <= MAX_IMAGE_BYTES {
                chunks.extend_from_slice(&reply.value);
            }
            return Ok(None);
        }
        let data = std::mem::take(chunks);
        self.received(conn, data)
    }

    fn received(&mut self, conn: &RustConnection, data: Vec<u8>) -> Result<Option<Content>> {
        let Some(inc) = self.incoming.take() else { return Ok(None) };
        let a = self.atoms;
        match inc.want {
            Want::Targets => {
                let targets: Vec<Atom> =
                    data.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect();
                let first = |wanted: &[Atom]| wanted.iter().copied().find(|t| targets.contains(t));
                if targets.contains(&a.PASSWORD_HINT) {
                    return Ok(None);
                }
                let image = first(&[a.PNG, a.JPEG, a.BMP]);
                if let Some(text) = first(&[a.UTF8_STRING, a.TEXT_PLAIN_UTF8, a.TEXT_PLAIN, a.STRING]) {
                    self.request(conn, Want::Text { image }, text, inc.time)?;
                } else if let Some(image) = image {
                    self.request(conn, Want::Image, image, inc.time)?;
                }
                Ok(None)
            }
            Want::Text { image } => {
                let text = if inc.target == a.STRING {
                    data.iter().map(|&b| b as char).collect() // Latin-1
                } else {
                    String::from_utf8_lossy(&data).into_owned()
                };
                let text = text.trim_end_matches('\0');
                if let Some(image) = image
                    && (text.trim().is_empty() || is_link(text))
                {
                    self.request(conn, Want::Image, image, inc.time)?;
                    return Ok(None);
                }
                let usable = !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES;
                Ok(usable.then(|| Content::Text(text.to_owned())))
            }
            Want::Image => {
                if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
                    return Ok(None);
                }
                if inc.target == a.PNG {
                    return Ok(Some(Content::Image(data)));
                }
                Ok(Some(Content::Image(encode_png(&image::load_from_memory(&data)?)?)))
            }
        }
    }

    // --- serving -----------------------------------------------------------

    pub fn set(&mut self, conn: &RustConnection, content: Content, time: Timestamp) -> Result<()> {
        let (data, is_text) = match content {
            Content::Text(t) => (t.into_bytes(), true),
            Content::Image(b) => (b, false),
        };
        self.incoming = None;
        conn.set_selection_owner(self.window, self.atoms.CLIPBOARD, time)?;
        self.owned = Some(Owned { data: Rc::new(data), is_text, time });
        Ok(())
    }

    pub fn selection_clear(&mut self, ev: &SelectionClearEvent) {
        if ev.selection == self.atoms.CLIPBOARD {
            self.owned = None;
        }
    }

    pub fn selection_request(&mut self, conn: &RustConnection, ev: &SelectionRequestEvent) -> Result<()> {
        // Obsolete clients pass no property and expect the target to be used.
        let property = if ev.property == NONE { ev.target } else { ev.property };
        let sent = ev.selection == self.atoms.CLIPBOARD && self.answer(conn, ev, property)?;
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: ev.time,
            requestor: ev.requestor,
            selection: ev.selection,
            target: ev.target,
            property: if sent { property } else { NONE },
        };
        conn.send_event(false, ev.requestor, EventMask::NO_EVENT, notify)?;
        Ok(())
    }

    fn answer(&mut self, conn: &RustConnection, ev: &SelectionRequestEvent, property: Atom) -> Result<bool> {
        let Some(owned) = &self.owned else { return Ok(false) };
        let a = self.atoms;
        let formats: &[Atom] = if owned.is_text {
            &[a.UTF8_STRING, a.TEXT_PLAIN_UTF8, a.TEXT_PLAIN, a.TEXT, a.STRING]
        } else {
            &[a.PNG]
        };
        if ev.target == a.TARGETS {
            let mut list = vec![a.TARGETS, a.TIMESTAMP];
            list.extend_from_slice(formats);
            conn.change_property32(PropMode::REPLACE, ev.requestor, property, AtomEnum::ATOM, &list)?;
            return Ok(true);
        }
        if ev.target == a.TIMESTAMP {
            conn.change_property32(PropMode::REPLACE, ev.requestor, property, AtomEnum::INTEGER, &[owned.time])?;
            return Ok(true);
        }
        if !formats.contains(&ev.target) {
            return Ok(false);
        }
        let kind = if ev.target == a.TEXT { a.UTF8_STRING } else { ev.target };
        let data = if ev.target == a.STRING {
            // STRING is Latin-1 by definition.
            let text = String::from_utf8_lossy(&owned.data);
            Rc::new(text.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect())
        } else {
            owned.data.clone()
        };
        if data.len() <= chunk_size(conn) {
            conn.change_property8(PropMode::REPLACE, ev.requestor, property, kind, &data)?;
            return Ok(true);
        }
        // Too big for one request: INCR. Each deletion of the property asks for the next chunk.
        conn.change_window_attributes(
            ev.requestor,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        )?;
        conn.change_property32(PropMode::REPLACE, ev.requestor, property, a.INCR, &[data.len() as u32])?;
        self.outgoing.retain(|o| (o.requestor, o.property) != (ev.requestor, property));
        self.outgoing.push(Outgoing { requestor: ev.requestor, property, target: kind, data, offset: 0 });
        Ok(true)
    }

    /// A property was deleted on a requestor window: send it the next chunk.
    pub fn outgoing_chunk(&mut self, conn: &RustConnection, ev: &PropertyNotifyEvent) -> Result<()> {
        if ev.state != Property::DELETE {
            return Ok(());
        }
        let Some(i) = self.outgoing.iter().position(|o| (o.requestor, o.property) == (ev.window, ev.atom)) else {
            return Ok(());
        };
        let o = &mut self.outgoing[i];
        let end = (o.offset + chunk_size(conn)).min(o.data.len());
        // The final, empty chunk marks the end of the transfer.
        conn.change_property8(PropMode::REPLACE, o.requestor, o.property, o.target, &o.data[o.offset..end])?;
        if o.offset == end {
            self.outgoing.swap_remove(i);
            conn.change_window_attributes(
                ev.window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            )?;
        } else {
            o.offset = end;
        }
        Ok(())
    }

    pub fn requestor_gone(&mut self, window: Window) {
        self.outgoing.retain(|o| o.requestor != window);
    }
}

fn chunk_size(conn: &RustConnection) -> usize {
    (conn.maximum_request_bytes() - 1024).min(256 * 1024)
}

fn is_link(text: &str) -> bool {
    let t = text.trim();
    !t.contains(char::is_whitespace)
        && ["http://", "https://", "file://", "data:", "blob:"].iter().any(|p| t.starts_with(p))
}


#[cfg(test)]
mod tests {
    use super::is_link;

    #[test]
    fn link_detection() {
        assert!(is_link("https://example.com/a.png\n"));
        assert!(!is_link("see https://example.com"));
        assert!(!is_link("a\tb"));
    }
}
