//! SQLite-backed clipboard history.

use std::fmt::Write as _;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Unpinned entries kept; pinned entries never expire.
pub const MAX_ITEMS: usize = 100;
pub const MAX_TEXT_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 40 * 1024 * 1024;
/// Thumbnails are generated large enough for HiDPI popups.
const THUMB_SIZE: (u32, u32) = (720, 240);
/// Only this much of a text is loaded for preview and search.
const PREVIEW_CHARS: usize = 20_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text(String),
    /// PNG-encoded.
    Image(Vec<u8>),
}

#[derive(Debug, Clone)]
pub enum Preview {
    Text { text: String, folded: String },
    Image { thumb: Vec<u8>, width: u32, height: u32 },
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub pinned: bool,
    pub preview: Preview,
}

pub struct Store {
    db: Connection,
}

pub fn default_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("neither XDG_DATA_HOME nor HOME is set")?;
    Ok(base.join("clippy-history/history.db"))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        // History can hold sensitive data: keep it readable by the owner only.
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Self::init(db)
    }

    fn init(db: Connection) -> Result<Self> {
        // secure_delete overwrites removed rows, so deleted entries really go away.
        db.execute_batch(
            "PRAGMA secure_delete = ON;
             CREATE TABLE IF NOT EXISTS items (
                 id      INTEGER PRIMARY KEY,
                 hash    TEXT NOT NULL UNIQUE,
                 text    TEXT,
                 image   BLOB,
                 thumb   BLOB,
                 width   INTEGER,
                 height  INTEGER,
                 pinned  INTEGER NOT NULL DEFAULT 0,
                 used_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS items_used ON items (used_at);",
        )?;
        Ok(Self { db })
    }

    /// Adds content, or moves it to the top if it is already known.
    pub fn add(&mut self, content: &Content) -> Result<()> {
        let hash = hash(content);
        let tx = self.db.transaction()?;
        let next: i64 = tx.query_row("SELECT COALESCE(MAX(used_at), 0) + 1 FROM items", [], |r| r.get(0))?;
        if tx.execute("UPDATE items SET used_at = ?1 WHERE hash = ?2", params![next, hash])? == 0 {
            match content {
                Content::Text(text) => {
                    tx.execute(
                        "INSERT INTO items (hash, text, used_at) VALUES (?1, ?2, ?3)",
                        params![hash, text, next],
                    )?;
                }
                Content::Image(png) => {
                    let img = image::load_from_memory(png)?;
                    let small = if img.width() > THUMB_SIZE.0 || img.height() > THUMB_SIZE.1 {
                        img.thumbnail(THUMB_SIZE.0, THUMB_SIZE.1)
                    } else {
                        img.clone()
                    };
                    let thumb = encode_png(&small)?;
                    tx.execute(
                        "INSERT INTO items (hash, image, thumb, width, height, used_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![hash, png, thumb, img.width(), img.height(), next],
                    )?;
                }
            }
            tx.execute(
                "DELETE FROM items WHERE pinned = 0 AND id NOT IN
                 (SELECT id FROM items WHERE pinned = 0 ORDER BY used_at DESC LIMIT ?1)",
                [MAX_ITEMS as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Pinned entries first, then most recently used.
    pub fn list(&self) -> Result<Vec<Item>> {
        let mut stmt = self.db.prepare(
            "SELECT id, pinned, substr(text, 1, ?1), thumb, width, height
             FROM items ORDER BY pinned DESC, used_at DESC",
        )?;
        let rows = stmt.query_map([PREVIEW_CHARS as i64], |r| {
            let preview = match r.get::<_, Option<String>>(2)? {
                Some(text) => Preview::Text { folded: fold(&text), text },
                None => Preview::Image { thumb: r.get(3)?, width: r.get(4)?, height: r.get(5)? },
            };
            Ok(Item { id: r.get(0)?, pinned: r.get(1)?, preview })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Content>> {
        Ok(self
            .db
            .query_row("SELECT text, image FROM items WHERE id = ?1", [id], |r| {
                Ok(match r.get::<_, Option<String>>(0)? {
                    Some(text) => Content::Text(text),
                    None => Content::Image(r.get(1)?),
                })
            })
            .optional()?)
    }

    pub fn toggle_pin(&self, id: i64) -> Result<()> {
        self.db.execute("UPDATE items SET pinned = 1 - pinned WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM items WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Removes everything that is not pinned.
    pub fn clear(&self) -> Result<()> {
        self.db.execute("DELETE FROM items WHERE pinned = 0", [])?;
        self.db.execute_batch("VACUUM")?;
        Ok(())
    }
}

pub fn encode_png(img: &image::DynamicImage) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    // PNG has no float/other exotic formats, so normalise first.
    image::DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

fn hash(content: &Content) -> String {
    let mut h = Sha256::new();
    match content {
        Content::Text(t) => {
            h.update(b"text\0");
            h.update(t.as_bytes());
        }
        Content::Image(b) => {
            h.update(b"image\0");
            h.update(b);
        }
    }
    h.finalize().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Lowercases and strips diacritics, so "xin chao" finds "Xin chào".
pub fn fold(s: &str) -> String {
    s.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'đ' { 'd' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn text(s: &str) -> Content {
        Content::Text(s.into())
    }

    fn texts(s: &Store) -> Vec<String> {
        s.list()
            .unwrap()
            .into_iter()
            .map(|i| match i.preview {
                Preview::Text { text, .. } => text,
                Preview::Image { .. } => "<image>".into(),
            })
            .collect()
    }

    #[test]
    fn duplicates_move_to_top() {
        let mut s = store();
        for t in ["a", "b", "a"] {
            s.add(&text(t)).unwrap();
        }
        assert_eq!(texts(&s), ["a", "b"]);
    }

    #[test]
    fn pinned_survive_limit_and_clear() {
        let mut s = store();
        s.add(&text("keep")).unwrap();
        s.toggle_pin(s.list().unwrap()[0].id).unwrap();
        for i in 0..MAX_ITEMS + 10 {
            s.add(&text(&i.to_string())).unwrap();
        }
        let all = texts(&s);
        assert_eq!(all.len(), MAX_ITEMS + 1);
        assert_eq!(all[0], "keep");
        assert_eq!(all[1], (MAX_ITEMS + 9).to_string());
        s.clear().unwrap();
        assert_eq!(texts(&s), ["keep"]);
    }

    #[test]
    fn image_round_trip() {
        let mut s = store();
        let png = encode_png(&image::DynamicImage::new_rgb8(1000, 500)).unwrap();
        s.add(&Content::Image(png.clone())).unwrap();
        let item = &s.list().unwrap()[0];
        let Preview::Image { thumb, width, height } = &item.preview else { panic!("not an image") };
        assert_eq!((*width, *height), (1000, 500));
        assert_eq!(image::load_from_memory(thumb).unwrap().height(), 240);
        assert_eq!(s.get(item.id).unwrap(), Some(Content::Image(png)));
        s.delete(item.id).unwrap();
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn folding_ignores_vietnamese_diacritics() {
        assert_eq!(fold("Xin Chào, Đường phố"), "xin chao, duong pho");
    }
}
