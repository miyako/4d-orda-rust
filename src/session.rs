use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub(crate) type Cookies = BTreeMap<String, String>;

/// The stored session of one server and login: `path`.<id>.
///
/// The id is derived from the full credentials with a random key kept in `path`.key, so a wrong password
/// can never find someone else's session.
pub(crate) struct SessionFile {
    pub path: PathBuf,
    lock: PathBuf,
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

fn private() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

/// Held until the returned file is dropped.
fn lock(path: &Path) -> io::Result<File> {
    let f = private().create(true).truncate(false).open(path)?;
    f.lock()?;
    Ok(f)
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(b)
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = beside(path, &format!(".{:032x}", u128::from_ne_bytes(random()?)));
    let done = private().create_new(true).open(&tmp).and_then(|mut f| f.write_all(data)).and_then(|()| fs::rename(&tmp, path));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

impl SessionFile {
    pub fn open(path: &Path, identity: &str) -> Result<Self> {
        let key = || -> io::Result<Vec<u8>> {
            let _held = lock(&beside(path, ".lock"))?;
            let file = beside(path, ".key");
            match fs::read(&file) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let key = random::<32>()?;
                    write(&file, &key)?;
                    Ok(key.to_vec())
                }
                other => other,
            }
        };
        let key = key().map_err(|e| Error::usage(format!("cannot use session files at {}: {e}", path.display())))?;
        let id: [u8; 16] = pbkdf2::pbkdf2_hmac_array::<sha2::Sha256, 16>(identity.as_bytes(), &key, 20_000);
        let name = format!("{:032x}", u128::from_be_bytes(id));
        Ok(SessionFile { path: beside(path, &format!(".{name}")), lock: beside(path, &format!(".lock{}", &name[..1])) })
    }
    pub fn load(&self) -> Cookies {
        fs::read(&self.path).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }
    /// A failure here only costs a login next time.
    pub fn save(&self, cookies: &Cookies) {
        let _ = write(&self.path, &serde_json::to_vec(cookies).unwrap_or_default());
    }
    /// Held while logging in, so that one worker logs in and the others reuse its session.
    pub fn lock(&self) -> Result<File> {
        lock(&self.lock).map_err(|e| Error::usage(format!("cannot lock {}: {e}", self.lock.display())))
    }
}
