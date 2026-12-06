//! The gateway's two application directories and the symlink between them:
//!
//! ```text
//! ROOT/a/        one release
//! ROOT/b/        the other
//! ROOT/current   -> a or b, what the gateway's unit runs
//! ```
//!
//! The symlink is switched by making a new one beside it and renaming it over
//! the old, so it always names one slot or the other, never neither, even
//! across a power cut.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::bundle::{MANIFEST, Manifest};
use crate::machine::Slot;
use crate::pack::sync_dir;

pub struct Slots {
    root: PathBuf,
}

impl Slots {
    pub fn new(root: &Path) -> io::Result<Slots> {
        fs::create_dir_all(root)?;
        Ok(Slots { root: root.into() })
    }

    pub fn dir(&self, slot: Slot) -> PathBuf {
        self.root.join(slot.name())
    }

    /// The slot `current` names, if it names one.
    pub fn current(&self) -> Option<Slot> {
        match fs::read_link(self.root.join("current")).ok()?.to_str()? {
            "a" => Some(Slot::A),
            "b" => Some(Slot::B),
            _ => None,
        }
    }

    /// An empty `slot`, made fresh. Refuses the slot `current` names: the
    /// running release is never touched.
    pub fn clear(&self, slot: Slot) -> io::Result<PathBuf> {
        if self.current() == Some(slot) {
            return Err(io::Error::other(format!("slot {} is in use", slot.name())));
        }
        let dir = self.dir(slot);
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::create_dir(&dir)?;
        sync_dir(&self.root)?;
        Ok(dir)
    }

    /// Points `current` at `slot`.
    pub fn point(&self, slot: Slot) -> io::Result<()> {
        let next = self.root.join("current.next");
        match fs::remove_file(&next) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        symlink(slot.name(), &next)?;
        fs::rename(&next, self.root.join("current"))?;
        sync_dir(&self.root)
    }

    /// Removes `current`, for a first install that didn't pass its trial.
    pub fn unpoint(&self) -> io::Result<()> {
        match fs::remove_file(self.root.join("current")) {
            Ok(()) => sync_dir(&self.root),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The manifest installed in `slot`, if a release is.
    pub fn manifest(&self, slot: Slot) -> Option<Manifest> {
        let json = fs::read(self.dir(slot).join(MANIFEST)).ok()?;
        serde_json::from_slice(&json).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_symlink_moves_and_the_slot_in_use_is_kept() {
        let root = std::env::temp_dir().join(format!("governor-slots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let slots = Slots::new(&root).unwrap();
        assert_eq!(slots.current(), None);
        fs::write(slots.clear(Slot::A).unwrap().join("x"), b"a").unwrap();
        slots.point(Slot::A).unwrap();
        assert_eq!(slots.current(), Some(Slot::A));
        assert!(
            slots.clear(Slot::A).is_err(),
            "the slot in use is never cleared"
        );
        assert_eq!(fs::read(root.join("current/x")).unwrap(), b"a");
        slots.clear(Slot::B).unwrap();
        slots.point(Slot::B).unwrap();
        assert_eq!(slots.current(), Some(Slot::B));
        assert!(!root.join("current.next").exists());
        slots.unpoint().unwrap();
        assert_eq!(slots.current(), None);
        fs::remove_dir_all(root).unwrap();
    }
}
