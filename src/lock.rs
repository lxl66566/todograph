//! Cross-process serialization for workspace mutations.

use std::{fs::File, io, path::Path};

const LOCK_FILE: &str = ".lock";

/// An exclusive workspace mutation lock. Dropping it closes the locked file and releases it.
pub(crate) struct WorkspaceLock {
    _file: File,
}

impl WorkspaceLock {
    /// Locks the workspace-owned lock file. Its identity stays stable when the config is created,
    /// removed or atomically replaced. The file persists because unlinking it would let a waiting
    /// process lock a different inode.
    pub(crate) fn acquire(dir: &Path) -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE))?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn replacing_config_does_not_change_the_lock_identity() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = root.path().join("config.toml");
        fs::write(&config, "old").expect("old config");
        let guard = WorkspaceLock::acquire(root.path()).expect("workspace lock");

        let replacement = root.path().join("replacement.toml");
        fs::write(&replacement, "new").expect("new config");
        fs::rename(replacement, config).expect("atomic config replacement");
        let contender = File::options()
            .read(true)
            .write(true)
            .open(root.path().join(LOCK_FILE))
            .expect("lock file");
        assert!(matches!(
            contender.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));

        drop(guard);
        contender.lock().expect("lock after release");
    }
}
