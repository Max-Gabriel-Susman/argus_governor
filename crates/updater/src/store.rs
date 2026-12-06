//! The updater's state on disk, in its state directory: `state.json` (the
//! update's state and the metadata it trusts) and `partial` (the download in
//! progress). `state.json` is written the way the gateway's store promises
//! are: to a temporary file, synced, renamed over the old one, and the
//! directory synced.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::machine::State;
use crate::metadata::Trust;
use crate::pack::sync_dir;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub state: State,
    pub trust: Trust,
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: &Path) -> io::Result<Store> {
        fs::create_dir_all(dir)?;
        Ok(Store { dir: dir.into() })
    }

    pub fn partial(&self) -> PathBuf {
        self.dir.join("partial")
    }

    /// A scratch directory for a host OS bundle, emptied first.
    pub fn staging(&self) -> io::Result<PathBuf> {
        let dir = self.dir.join("staging");
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::create_dir(&dir)?;
        Ok(dir)
    }

    pub fn load(&self) -> io::Result<Option<Saved>> {
        match fs::read(self.dir.join("state.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| io::Error::other(format!("state.json: {e}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, saved: &Saved) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(saved).map_err(io::Error::other)?;
        let temporary = self.dir.join("state.json.next");
        let mut file = File::create(&temporary)?;
        file.write_all(&json)?;
        file.sync_all()?;
        fs::rename(&temporary, self.dir.join("state.json"))?;
        sync_dir(&self.dir)
    }

    pub fn discard_partial(&self) -> io::Result<()> {
        match fs::remove_file(self.partial()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}
