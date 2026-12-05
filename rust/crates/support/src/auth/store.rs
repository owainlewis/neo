//! The credential file (default `~/.neo/auth.json`), keyed by provider id.
//!
//! The file holds bearer and refresh tokens, so it is written with mode 0600
//! inside a 0700 directory. Each mutation is a read-modify-write with an
//! atomic rename; there is no cross-process lock, which is sufficient for a
//! single interactive CLI.

use super::{Credentials, Error};
use crate::gojson;
use crate::paths::{self, read_file};
use neo_base::atomicfile;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// A store backed by `path`.
    pub fn new(path: impl Into<PathBuf>) -> Store {
        Store { path: path.into() }
    }

    /// The store at `$HOME/.neo/auth.json`.
    pub fn default_store() -> Result<Store, Error> {
        match paths::home_dir() {
            Some(home) => Ok(Store::new(home.join(".neo").join("auth.json"))),
            None => Err(Error::new(format!(
                "locate home directory: {}",
                paths::HOME_NOT_DEFINED
            ))),
        }
    }

    /// The file backing this store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The credentials stored for `key`, if any.
    pub fn get(&self, key: &str) -> Result<Option<Credentials>, Error> {
        Ok(self.load()?.remove(key))
    }

    /// Store `credentials` under `key`, replacing any existing entry.
    pub fn set(&self, key: &str, credentials: Credentials) -> Result<(), Error> {
        let mut all = self.load()?;
        all.insert(key.to_string(), credentials);
        self.save(&all)
    }

    /// Remove the entry for `key`. Removing a missing key is not an error and
    /// does not touch the file.
    pub fn delete(&self, key: &str) -> Result<(), Error> {
        let mut all = self.load()?;
        if all.remove(key).is_none() {
            return Ok(());
        }
        self.save(&all)
    }

    fn load(&self) -> Result<BTreeMap<String, Credentials>, Error> {
        let bytes = match read_file(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if paths::is_not_exist(&err) => return Ok(BTreeMap::new()),
            Err(err) => return Err(Error::new(format!("read {}: {err}", self.path.display()))),
        };
        if bytes.is_empty() {
            return Ok(BTreeMap::new());
        }
        // `null` at the top level or as an entry reads as empty, as in Go.
        let all: Option<BTreeMap<String, Option<Credentials>>> = serde_json::from_slice(&bytes)
            .map_err(|e| Error::new(format!("parse {}: {e}", self.path.display())))?;
        Ok(all
            .unwrap_or_default()
            .into_iter()
            .map(|(key, credentials)| (key, credentials.unwrap_or_default()))
            .collect())
    }

    fn save(&self, all: &BTreeMap<String, Credentials>) -> Result<(), Error> {
        let bytes = gojson::to_vec_indent(all).map_err(|e| Error::new(e.to_string()))?;
        atomicfile::write(&self.path, &bytes, 0o600, 0o700).map_err(|e| Error::new(e.to_string()))
    }
}
