//! A resume credential belongs to one named character on one server and map.
//! Never put it in a command line, an ordinary game config or diagnostics.

use super::super::LevelIdentity;

pub(super) fn key(addr: &str, name: &str, map: &LevelIdentity) -> String {
    format!("gwe-resume-v1/{addr:?}/{name:?}/{:?}/{:016x}", map.name, map.combined_hash())
}

pub(super) fn read(key: &str) -> Option<u64> {
    let bytes = platform::load(key)?;
    let issued = u64::from_le_bytes(bytes[..8].try_into().ok()?);
    let elapsed = now().checked_sub(issued)?;
    let token = u64::from_le_bytes(bytes[8..].try_into().ok()?);
    (elapsed <= u64::from(super::MAX_RECONNECT_GRACE_S) && token != 0).then_some(token)
}

pub(super) fn write(key: &str, token: u64) -> bool {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&now().to_le_bytes());
    bytes[8..].copy_from_slice(&token.to_le_bytes());
    platform::save(key, bytes)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(all(windows, not(test)))]
mod platform {
    use windows_sys::Win32::Security::Credentials::{
        CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    pub(super) fn load(key: &str) -> Option<[u8; 16]> {
        let target: Vec<u16> = key.encode_utf16().chain([0]).collect();
        let mut entry = std::ptr::null_mut();
        // SAFETY: target is NUL terminated. Copy only an exact-sized credential
        // while the allocation returned by CredReadW is live, then release it once.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut entry) == 0 {
                return None;
            }
            let bytes = ((*entry).CredentialBlobSize == 16 && !(*entry).CredentialBlob.is_null())
                .then(|| *(*entry).CredentialBlob.cast::<[u8; 16]>());
            CredFree(entry.cast());
            bytes
        }
    }

    pub(super) fn save(key: &str, mut bytes: [u8; 16]) -> bool {
        let mut target: Vec<u16> = key.encode_utf16().chain([0]).collect();
        // SAFETY: unused CREDENTIALW fields accept NULL/zero. Both buffers
        // remain alive during the synchronous copy into the user's vault.
        unsafe {
            let mut entry: CREDENTIALW = std::mem::zeroed();
            entry.Type = CRED_TYPE_GENERIC;
            entry.TargetName = target.as_mut_ptr();
            entry.CredentialBlob = bytes.as_mut_ptr();
            entry.CredentialBlobSize = bytes.len() as u32;
            entry.Persist = CRED_PERSIST_LOCAL_MACHINE;
            CredWriteW(&entry, 0) != 0
        }
    }
}

#[cfg(all(unix, not(test)))]
mod platform {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::PathBuf;

    fn path(key: &str) -> Option<PathBuf> {
        let root = PathBuf::from(std::env::var_os("HOME")?).join(".gwe-resume");
        if !root.is_absolute() {
            return None;
        }
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&root);
        let meta = root.symlink_metadata().ok()?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
        Some(root.join(format!("{:016x}", super::super::super::fnv1a64(key.as_bytes()))))
    }

    pub(super) fn load(key: &str) -> Option<[u8; 16]> {
        let path = path(key)?;
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() != 16 + key.len() as u64 {
            return None;
        }
        let record = std::fs::read(path).ok()?;
        record.strip_prefix(key.as_bytes())?.try_into().ok()
    }

    pub(super) fn save(key: &str, bytes: [u8; 16]) -> bool {
        let Some(path) = path(key) else { return false };
        let temp = path.with_extension(std::process::id().to_string());
        let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true)
            .mode(0o600).open(&temp) else { return false };
        let result = file.write_all(key.as_bytes())
            .and_then(|_| file.write_all(&bytes))
            .and_then(|_| std::fs::rename(&temp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result.is_ok()
    }
}

#[cfg(not(any(unix, windows, test)))]
mod platform {
    pub(super) fn load(_: &str) -> Option<[u8; 16]> { None }
    pub(super) fn save(_: &str, _: [u8; 16]) -> bool { false }
}

// Unit tests must never inspect or modify the user's credential store.
#[cfg(test)]
mod platform {
    use std::{cell::RefCell, collections::HashMap};
    thread_local! {
        static CACHE: RefCell<HashMap<String, [u8; 16]>> = RefCell::new(HashMap::new());
    }
    pub(super) fn load(key: &str) -> Option<[u8; 16]> {
        CACHE.with(|cache| cache.borrow().get(key).copied())
    }
    pub(super) fn save(key: &str, bytes: [u8; 16]) -> bool {
        CACHE.with(|cache| cache.borrow_mut().insert(key.to_owned(), bytes));
        true
    }
}
