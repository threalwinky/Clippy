//! The daemon: one X11 connection, one thread, one event loop.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};
use xkeysym::{KeyCode, Keysym, key};

use crate::clipboard::{Atoms, Clipboard};
use crate::store::{Content, Store, default_path};
use crate::ui::{Hit, Ui};

pub const CMD_TOGGLE: u32 = 1;
pub const CMD_CLEAR: u32 = 2;
pub const CMD_QUIT: u32 = 3;

/// How long to wait for the user to let go of keys (Super, Enter) before giving up.
const KEY_WAIT: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(15);

struct Keymap {
    min: u8,
    per_code: u8,
    syms: Vec<u32>,
}

impl Keymap {
    fn load(conn: &RustConnection) -> Result<Self> {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let r = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        Ok(Self { min, per_code: r.keysyms_per_keycode, syms: r.keysyms })
    }

    fn sym(&self, code: u8, state: KeyButMask) -> Option<Keysym> {
        let state = u16::from(state);
        let shift = state & 1 != 0;
        let caps = state & 2 != 0;
        let level = |col| {
            xkeysym::keysym(KeyCode::new(code.into()), col, KeyCode::new(self.min.into()), self.per_code, &self.syms)
        };
        let plain = level(0)?;
        let num_lock = state & u16::from(KeyButMask::MOD2) != 0;
        // NumLock swaps the meaning of the keypad levels.
        if let Some(upper) = level(1).filter(|k| k.is_keypad_key()) {
            return Some(if num_lock != shift { upper } else { plain });
        }
        let is_letter = plain.key_char().is_some_and(char::is_alphabetic);
        if shift != (caps && is_letter) { level(1).or(Some(plain)) } else { Some(plain) }
    }

    fn code(&self, sym: u32) -> Option<u8> {
        self.syms
            .chunks(self.per_code.into())
            .position(|c| c.contains(&sym))
            .and_then(|i| self.min.checked_add(u8::try_from(i).ok()?))
    }
}

enum Pending {
    /// The popup is mapped but another client (usually the WM, while Super is held) has the keyboard.
    Grab(Instant),
    /// Waiting for modifiers to be released before typing the paste shortcut.
    Paste { deadline: Instant, image: bool },
}

struct App<'a> {
    conn: &'a RustConnection,
    root: Window,
    popup: Window,
    depth: u8,
    gc: Gcontext,
    atoms: Atoms,
    daemon: Window,
    keymap: Keymap,
    clipboard: Clipboard,
    store: Store,
    ui: Ui,
    open: bool,
    pointer_grabbed: bool,
    pending: Option<Pending>,
}

pub fn run() -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None).context("cannot connect to X11 (is DISPLAY set?)")?;
    let conn = &conn;
    let screen = &conn.setup().roots[screen_num];
    let atoms = Atoms::new(conn)?.reply()?;

    // Owning this selection makes us the single instance, and lets `send` find us.
    if conn.get_selection_owner(atoms.DAEMON)?.reply()?.owner != NONE {
        bail!("clippy-history is already running");
    }
    let daemon = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT, daemon, screen.root, -1, -1, 1, 1, 0,
        WindowClass::INPUT_ONLY, 0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE).override_redirect(1),
    )?;
    conn.set_selection_owner(daemon, atoms.DAEMON, CURRENT_TIME)?;

    conn.xfixes_query_version(5, 0)?.reply()?;
    conn.xfixes_select_selection_input(daemon, atoms.CLIPBOARD, SelectionEventMask::SET_SELECTION_OWNER)?;

    // Prefer a 32-bit visual so that the rounded corners can be transparent.
    let argb = screen.allowed_depths.iter().filter(|d| d.depth == 32).find_map(|d| {
        d.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0xff0000)
    });
    let (depth, visual) = argb.map_or((screen.root_depth, screen.root_visual), |v| (32, v.visual_id));
    let colormap = conn.generate_id()?;
    conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)?;

    let dpi = x11rb::resource_manager::new_from_default(conn)
        .ok()
        .and_then(|db| db.get_value::<f32>("Xft.dpi", "").ok().flatten())
        .unwrap_or(96.0);
    let ui = Ui::new((dpi / 96.0).clamp(1.0, 4.0));

    let popup = conn.generate_id()?;
    let (w, h) = ui.size();
    conn.create_window(
        depth, popup, screen.root, 0, 0, w, h, 0,
        WindowClass::INPUT_OUTPUT, visual,
        &CreateWindowAux::new()
            .override_redirect(1)
            .colormap(colormap)
            .border_pixel(0)
            .background_pixel(0)
            .event_mask(
                EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS
                    | EventMask::POINTER_MOTION | EventMask::LEAVE_WINDOW,
            ),
    )?;
    conn.change_property8(
        PropMode::REPLACE, popup, AtomEnum::WM_CLASS, AtomEnum::STRING,
        b"clippy-history\0Clippy-history\0",
    )?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, popup, &CreateGCAux::new())?;

    let mut app = App {
        conn,
        root: screen.root,
        popup,
        depth,
        gc,
        atoms,
        daemon,
        keymap: Keymap::load(conn)?,
        clipboard: Clipboard::new(daemon, atoms),
        store: Store::open(&default_path()?)?,
        ui,
        open: false,
        pointer_grabbed: false,
        pending: None,
    };

    // Pick up whatever is already on the clipboard.
    let owner = conn.get_selection_owner(atoms.CLIPBOARD)?.reply()?.owner;
    app.clipboard.owner_changed(conn, owner, CURRENT_TIME)?;
    app.event_loop()
}

/// Sends a command to the running daemon.
pub fn send(command: u32) -> Result<()> {
    let (conn, _) = x11rb::connect(None).context("cannot connect to X11 (is DISPLAY set?)")?;
    let atoms = Atoms::new(&conn)?.reply()?;
    let owner = conn.get_selection_owner(atoms.DAEMON)?.reply()?.owner;
    if owner == NONE {
        bail!("daemon is not running; start it with: clippy-history daemon");
    }
    let msg = ClientMessageEvent::new(32, owner, atoms.COMMAND, [command, 0, 0, 0, 0]);
    conn.send_event(false, owner, EventMask::NO_EVENT, msg)?.check()?;
    Ok(())
}

/// Stops the running daemon, if any, and waits until it is gone.
pub fn stop() -> Result<()> {
    let (conn, _) = x11rb::connect(None).context("cannot connect to X11 (is DISPLAY set?)")?;
    let atoms = Atoms::new(&conn)?.reply()?;
    let running = || -> Result<bool> { Ok(conn.get_selection_owner(atoms.DAEMON)?.reply()?.owner != NONE) };
    if !running()? {
        return Ok(());
    }
    send(CMD_QUIT)?;
    for _ in 0..100 {
        if !running()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    bail!("the running daemon did not stop")
}

impl App<'_> {
    fn event_loop(&mut self) -> Result<()> {
        loop {
            while let Some(event) = self.conn.poll_for_event()? {
                // One misbehaving client must not take the daemon down.
                if let Err(e) = self.handle(event) {
                    eprintln!("clippy-history: {e:#}");
                }
            }
            if let Err(e) = self.run_pending() {
                eprintln!("clippy-history: {e:#}");
            }
            self.conn.flush()?;
            // run_pending may have read events off the socket while waiting for replies.
            if let Some(event) = self.conn.poll_for_event()? {
                if let Err(e) = self.handle(event) {
                    eprintln!("clippy-history: {e:#}");
                }
                continue;
            }
            let timeout = if self.pending.is_some() { TICK.as_millis() as i32 } else { -1 };
            let mut fd = libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: `fd` is a valid pollfd for the duration of the call.
            unsafe { libc::poll(&mut fd, 1, timeout) };
        }
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::XfixesSelectionNotify(e) if e.selection == self.atoms.CLIPBOARD => {
                self.clipboard.owner_changed(self.conn, e.owner, e.selection_timestamp)?;
            }
            Event::SelectionNotify(e) => {
                let content = self.clipboard.selection_notify(self.conn, &e)?;
                self.save(content)?;
            }
            Event::PropertyNotify(e) if e.window == self.daemon => {
                let content = self.clipboard.incoming_chunk(self.conn, &e)?;
                self.save(content)?;
            }
            Event::PropertyNotify(e) => self.clipboard.outgoing_chunk(self.conn, &e)?,
            Event::DestroyNotify(e) => self.clipboard.requestor_gone(e.window),
            Event::SelectionRequest(e) => self.clipboard.selection_request(self.conn, &e)?,
            Event::SelectionClear(e) => self.clipboard.selection_clear(&e),
            Event::ClientMessage(e) if e.type_ == self.atoms.COMMAND => match e.data.as_data32()[0] {
                CMD_TOGGLE if self.open => self.hide()?,
                CMD_TOGGLE => self.show()?,
                CMD_CLEAR => {
                    self.store.clear()?;
                    self.refresh()?;
                }
                CMD_QUIT => std::process::exit(0),
                _ => {}
            },
            Event::MappingNotify(_) => self.keymap = Keymap::load(self.conn)?,
            Event::Expose(e) if e.count == 0 && self.open => self.draw()?,
            Event::KeyPress(e) if self.open => self.key(&e)?,
            Event::ButtonPress(e) if self.open => self.button(&e)?,
            Event::MotionNotify(e) if self.open => {
                let hit = self.ui.hit(e.event_x.into(), e.event_y.into()).filter(|_| self.inside(e.event_x, e.event_y));
                if self.ui.set_hover(hit) {
                    self.draw()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn save(&mut self, content: Option<Content>) -> Result<()> {
        if let Some(content) = content {
            self.store.add(&content)?;
            self.refresh()?;
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        if self.open {
            self.ui.set_items(self.store.list()?);
            self.draw()?;
        }
        Ok(())
    }

    // --- popup -------------------------------------------------------------

    fn show(&mut self) -> Result<()> {
        self.ui.reset(self.store.list()?);
        let p = self.conn.query_pointer(self.root)?.reply()?;
        let (px, py) = (i32::from(p.root_x), i32::from(p.root_y));
        let monitors = self.conn.randr_get_monitors(self.root, true)?.reply()?.monitors;
        let (mx, my, mw, mh) = monitors
            .iter()
            .map(|m| (i32::from(m.x), i32::from(m.y), i32::from(m.width), i32::from(m.height)))
            .find(|&(x, y, w, h)| (x..x + w).contains(&px) && (y..y + h).contains(&py))
            .unwrap_or((0, 0, px + 1, py + 1));
        let (w, h) = self.ui.size();
        let x = (px + 8).min(mx + mw - i32::from(w) - 8).max(mx);
        let y = (py + 8).min(my + mh - i32::from(h) - 8).max(my);
        self.conn.configure_window(
            self.popup,
            &ConfigureWindowAux::new().x(x).y(y).stack_mode(StackMode::ABOVE),
        )?;
        self.conn.map_window(self.popup)?;
        self.open = true;
        self.pointer_grabbed = false;
        self.pending = Some(Pending::Grab(Instant::now() + KEY_WAIT));
        self.draw()
    }

    fn hide(&mut self) -> Result<()> {
        self.conn.ungrab_keyboard(CURRENT_TIME)?;
        self.conn.ungrab_pointer(CURRENT_TIME)?;
        self.conn.unmap_window(self.popup)?;
        self.open = false;
        self.pending = None;
        self.ui.release();
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        let mut pix = self.ui.render();
        for px in pix.data_mut().as_chunks_mut::<4>().0 {
            px.swap(0, 2); // RGBA -> BGRA; both are premultiplied
        }
        let (w, h) = self.ui.size();
        self.conn.put_image(ImageFormat::Z_PIXMAP, self.popup, self.gc, w, h, 0, 0, 0, self.depth, pix.data())?;
        Ok(())
    }

    fn inside(&self, x: i16, y: i16) -> bool {
        let (w, h) = self.ui.size();
        x >= 0 && y >= 0 && (x as u16) < w && (y as u16) < h
    }

    fn button(&mut self, e: &ButtonPressEvent) -> Result<()> {
        if !self.inside(e.event_x, e.event_y) {
            return if (4..=7).contains(&e.detail) { Ok(()) } else { self.hide() };
        }
        let hit = self.ui.hit(e.event_x.into(), e.event_y.into());
        match (e.detail, hit) {
            (4, _) | (5, _) => {
                self.ui.scroll_by(if e.detail == 4 { -48.0 } else { 48.0 });
                let hit = self.ui.hit(e.event_x.into(), e.event_y.into());
                self.ui.set_hover(hit);
                self.draw()
            }
            (1, Some(Hit::Clear)) => {
                self.store.clear()?;
                self.refresh()
            }
            (1, Some(Hit::Row(r))) => self.choose(self.ui.id_at(r), e.time),
            (1, Some(Hit::Pin(r))) => self.toggle_pin(self.ui.id_at(r)),
            (1, Some(Hit::Delete(r))) => self.delete(self.ui.id_at(r)),
            _ => Ok(()),
        }
    }

    fn key(&mut self, e: &KeyPressEvent) -> Result<()> {
        let Some(sym) = self.keymap.sym(e.detail, e.state) else { return Ok(()) };
        let state = u16::from(e.state);
        let ctrl = state & u16::from(KeyButMask::CONTROL) != 0;
        let other = state & u16::from(KeyButMask::MOD1 | KeyButMask::MOD4) != 0;
        match sym.raw() {
            key::Escape => return self.hide(),
            // The shortcut itself, pressed again while we hold the keyboard.
            key::v | key::V if other => return self.hide(),
            key::Return | key::KP_Enter => return self.choose(self.ui.selected_id(), e.time),
            key::Up | key::KP_Up => self.ui.move_selection(-1),
            key::Down | key::KP_Down | key::Tab => self.ui.move_selection(1),
            key::Page_Up => self.ui.move_selection(-5),
            key::Page_Down => self.ui.move_selection(5),
            key::Delete | key::KP_Delete => return self.delete(self.ui.selected_id()),
            key::p | key::P if ctrl => return self.toggle_pin(self.ui.selected_id()),
            key::BackSpace => {
                if ctrl {
                    self.ui.query.clear();
                } else {
                    self.ui.query.pop();
                }
                self.ui.query_changed();
            }
            _ => {
                let Some(c) = sym.key_char().filter(|c| !c.is_control() && !ctrl && !other) else { return Ok(()) };
                self.ui.query.push(c);
                self.ui.query_changed();
            }
        }
        self.draw()
    }

    fn toggle_pin(&mut self, id: Option<i64>) -> Result<()> {
        if let Some(id) = id {
            self.store.toggle_pin(id)?;
        }
        self.refresh()
    }

    fn delete(&mut self, id: Option<i64>) -> Result<()> {
        if let Some(id) = id {
            self.store.delete(id)?;
        }
        self.refresh()
    }

    // --- pasting -----------------------------------------------------------

    fn choose(&mut self, id: Option<i64>, time: Timestamp) -> Result<()> {
        let Some(content) = id.map(|id| self.store.get(id)).transpose()?.flatten() else { return Ok(()) };
        self.store.add(&content)?; // move to top
        let image = matches!(content, Content::Image(_));
        self.clipboard.set(self.conn, content, time)?;
        self.hide()?;
        self.pending = Some(Pending::Paste { deadline: Instant::now() + KEY_WAIT, image });
        Ok(())
    }

    fn run_pending(&mut self) -> Result<()> {
        match self.pending {
            Some(Pending::Grab(deadline)) => {
                if !self.pointer_grabbed {
                    let mask = EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION;
                    let r = self.conn.grab_pointer(
                        false, self.popup, mask, GrabMode::ASYNC, GrabMode::ASYNC, NONE, NONE, CURRENT_TIME,
                    )?;
                    self.pointer_grabbed = r.reply()?.status == GrabStatus::SUCCESS;
                }
                let r = self.conn.grab_keyboard(false, self.popup, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?;
                if r.reply()?.status == GrabStatus::SUCCESS && self.pointer_grabbed {
                    self.pending = None;
                } else if Instant::now() > deadline {
                    self.hide()?;
                    bail!("another application is holding the keyboard or mouse");
                }
            }
            Some(Pending::Paste { deadline, image }) => {
                // Any key still down (Super, Enter) would turn Ctrl+V into something else.
                let keys = self.conn.query_keymap()?.reply()?.keys;
                if keys.iter().all(|&b| b == 0) {
                    self.pending = None;
                    self.type_paste(image)?;
                } else if Instant::now() > deadline {
                    self.pending = None; // the content is on the clipboard; the user can paste by hand
                }
            }
            None => {}
        }
        Ok(())
    }

    fn type_paste(&self, image: bool) -> Result<()> {
        // Terminals paste text with Ctrl+Shift+V; terminal apps that accept images listen for Ctrl+V.
        let shift = !image && self.active_is_terminal().unwrap_or(false);
        let mut syms = vec![key::Control_L];
        if shift {
            syms.push(key::Shift_L);
        }
        syms.push(key::v);
        let codes: Option<Vec<u8>> = syms.into_iter().map(|s| self.keymap.code(s)).collect();
        let codes = codes.context("keyboard layout has no Ctrl+V")?;
        for &c in &codes {
            self.conn.xtest_fake_input(KEY_PRESS_EVENT, c, CURRENT_TIME, self.root, 0, 0, 0)?;
        }
        for &c in codes.iter().rev() {
            self.conn.xtest_fake_input(KEY_RELEASE_EVENT, c, CURRENT_TIME, self.root, 0, 0, 0)?;
        }
        Ok(())
    }

    fn active_is_terminal(&self) -> Result<bool> {
        let r = self
            .conn
            .get_property(false, self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        let Some(window) = r.value32().and_then(|mut v| v.next()).filter(|&w| w != NONE) else { return Ok(false) };
        let class = self.conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?.reply()?;
        Ok(is_terminal(&String::from_utf8_lossy(&class.value)))
    }
}

fn is_terminal(class: &str) -> bool {
    const NAMES: [&str; 13] = [
        "terminal", "terminator", "alacritty", "kitty", "konsole", "tilix", "ghostty", "wezterm", "ptyxis",
        "guake", "tilda", "yakuake", "foot",
    ];
    let class = class.to_lowercase();
    class.split('\0').any(|part| NAMES.iter().any(|n| part == *n || (n.len() > 4 && part.contains(n))))
}

#[cfg(test)]
mod tests {
    use super::is_terminal;

    #[test]
    fn terminal_detection() {
        assert!(is_terminal("gnome-terminal-server\0Gnome-terminal\0"));
        assert!(is_terminal("kitty\0kitty\0"));
        assert!(!is_terminal("Navigator\0firefox\0"));
        assert!(!is_terminal("footnotes\0Footnotes\0"));
    }
}
