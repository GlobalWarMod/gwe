//! Two independent raw GWESNAP generations. The public file name is the
//! current-generation pointer: its directory entry is switched by rename,
//! so existing --load-snapshot clients still read an ordinary snapshot.

use std::fs;
use std::io::ErrorKind;

use gwe_world::snapshot::{crc32, parse_container};

// Profile section of WorldSim (plan 58 R3).
const PROFILE: u32 = 10;

pub(super) fn publish(
    path: &str,
    bytes: &[u8],
    tick: u64,
    write: impl Fn(&str, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let snapshot = parse_container(bytes).map_err(|e| format!("invalid checkpoint: {e}"))?;
    if snapshot.header.tick != tick {
        return Err(format!(
            "checkpoint tick {} differs from {tick}",
            snapshot.header.tick
        ));
    }
    let profile = snapshot
        .section(PROFILE)
        .ok_or("missing checkpoint profile")?;
    let previous = format!("{path}.previous");
    // Never let two publishers rotate each other's previous generation.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(format!("{path}.lock"))
        .map_err(|e| format!("cannot open checkpoint lock for '{path}': {e}"))?;
    lock.try_lock()
        .map_err(|e| format!("checkpoint '{path}' is busy: {e}"))?;
    match fs::read(path) {
        Ok(current) => {
            parse_container(&current).map_err(|e| {
                format!("invalid existing checkpoint '{path}', keeping '{previous}': {e}")
            })?;
            // Refuse to clobber an unrelated sibling. Both generations can
            // be read explicitly, with the original header and profile.
            match fs::read(&previous) {
                Ok(old) => {
                    parse_container(&old)
                        .map_err(|e| format!("cannot replace '{previous}': {e}"))?;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot verify '{previous}': {e}")),
            }
            write(&previous, &current)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read checkpoint '{path}': {e}")),
    }
    // write_file_atomic verifies the synced staging file byte for byte
    // before renaming it. An interruption leaves A or B under the public name.
    write(path, bytes)?;
    let header = &snapshot.header;
    println!(
        "checkpoint: tick={} version={} level={} agents={} hz={} flags={} profile={:08x}",
        header.tick,
        snapshot.version,
        header.level,
        header.agents,
        header.hz,
        header.flags,
        crc32(profile)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write_snapshot_bytes;
    use gwe_world::snapshot::{encode_container, SnapshotHeader};

    fn sample(tick: u64) -> Vec<u8> {
        let header = SnapshotHeader {
            tick,
            level: "test".into(),
            ..Default::default()
        };
        encode_container(&header, &[(PROFILE, b"profile")]).unwrap()
    }

    #[test]
    fn checkpoint_rotation_preserves_the_previous_generation_at_each_failure() {
        let root = std::env::temp_dir().join(format!(
            "gwe-checkpoint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let file = root.join("run.gwesnap");
        let path = file.to_str().unwrap();
        let previous = format!("{path}.previous");
        let a = sample(10);
        let b = sample(20);
        publish(path, &a, 10, write_snapshot_bytes).unwrap();
        assert!(publish(path, &b, 21, write_snapshot_bytes).is_err());
        assert!(publish(path, &b[..20], 20, write_snapshot_bytes).is_err());
        // Fail before rotating the backup, then after rotation but before
        // installing the new directory entry.
        for fail_at in [previous.as_str(), path] {
            let error = publish(path, &b, 20, |target, bytes| {
                if target == fail_at {
                    return Err("out of space".to_owned());
                }
                write_snapshot_bytes(target, bytes)
            })
            .unwrap_err();
            assert!(error.contains("out of space"));
            assert_eq!(fs::read(path).unwrap(), a);
        }
        assert_eq!(fs::read(&previous).unwrap(), a);
        publish(path, &b, 20, write_snapshot_bytes).unwrap();
        assert_eq!(fs::read(path).unwrap(), b);
        assert_eq!(fs::read(&previous).unwrap(), a);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("{path}.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(publish(path, &sample(30), 30, write_snapshot_bytes).is_err());
        drop(lock);
        assert_eq!(fs::read(path).unwrap(), b);
        fs::write(path, b"damaged").unwrap();
        assert!(publish(path, &sample(30), 30, write_snapshot_bytes).is_err());
        assert_eq!(fs::read(&previous).unwrap(), a);
        fs::remove_dir_all(&root).unwrap();
    }
}
