//! A crash between POST and acknowledgement must not turn a stale GET into
//! permission to repeat the write. Only the pre-write offset is persisted.
use super::UNCONFIRMED;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::PathBuf,
};

pub(crate) struct WriteGuard(PathBuf);

impl WriteGuard {
    pub fn for_playlist(owner: &str, id: &str) -> Result<Self, &'static str> {
        let root = crate::desktop::profile_dir().map_err(|_| UNCONFIRMED)?;
        Ok(Self::at(root, owner, id))
    }

    fn at(root: PathBuf, owner: &str, id: &str) -> Self {
        let mut hash = Sha256::new();
        hash.update((owner.len() as u64).to_be_bytes());
        hash.update(owner);
        hash.update(id);
        Self(
            root.join("import-writes")
                .join(format!("{:x}", hash.finalize())),
        )
    }

    // Called only after validating the exact private playlist and its ordered prefix.
    pub fn reconcile(&self, confirmed: usize) -> Result<(), &'static str> {
        let bytes = match fs::read(&self.0) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            result => result.map_err(|_| UNCONFIRMED)?,
        };
        let before = u64::from_le_bytes(bytes.try_into().map_err(|_| UNCONFIRMED)?);
        if confirmed as u64 <= before {
            return Err(UNCONFIRMED);
        }
        fs::remove_file(&self.0).map_err(|_| UNCONFIRMED)
    }

    pub fn send<T>(
        &self,
        offset: usize,
        post: impl FnOnce() -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        fs::create_dir_all(self.0.parent().unwrap()).map_err(|_| UNCONFIRMED)?;
        let mut file = fs::File::create_new(&self.0).map_err(|_| UNCONFIRMED)?;
        file.write_all(&(offset as u64).to_le_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| UNCONFIRMED)?;
        drop(file);
        let result = post();
        if !matches!(result, Err(UNCONFIRMED)) {
            fs::remove_file(&self.0).map_err(|_| UNCONFIRMED)?;
        }
        result
    }
}

#[test]
fn restart_requires_progress_on_the_same_account_and_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let guard = |owner, id| WriteGuard::at(dir.path().into(), owner, id);
    assert_eq!(
        guard("a", "p").send(100, || Err::<(), _>(UNCONFIRMED)),
        Err(UNCONFIRMED)
    );
    guard("b", "p").send(0, || Ok(())).unwrap();
    guard("a", "q").send(0, || Ok(())).unwrap();
    let reopened = guard("a", "p");
    assert_eq!(reopened.reconcile(100), Err(UNCONFIRMED));
    assert_eq!(
        reopened.send(100, || panic!("duplicate POST")),
        Err::<(), _>(UNCONFIRMED)
    );
    reopened.reconcile(137).unwrap();
    reopened.send(137, || Ok(())).unwrap();
}
