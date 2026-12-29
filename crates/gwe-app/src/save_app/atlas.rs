//! Ordered pages of offline levels. Existing containers retain their checksums,
//! file limit and atomic slot replacement. A legacy reader must reject a slot
//! containing offline state instead of restoring just the visible level.
use super::SaveStore;
use gwe_save::{Reader, SaveFile, Section, Writer, MAX_FILE_BYTES, MAX_SECTION_BYTES};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) type Archive = BTreeMap<String, Arc<Vec<u8>>>;
const PREFIX: &str = "Atlas/";
const NAME: usize = 128;
const COUNT: usize = 256; // graph ids are u8, plus the transit journal in place of the active level

fn valid(level: &str) -> bool {
    !level.is_empty()
        && level.len() <= NAME
        && level
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub(crate) fn startup_level(root: &str, slot: &str) -> Result<(String, Option<(usize, bool)>), String> {
    let file = SaveStore::new(root, None)
        .slot_manager()
        .load(slot)
        .map_err(|e| e.to_string())?;
    let level = &file.metadata.level;
    if !valid(level) || level == "__transit" {
        return Err("invalid startup level in save".into());
    }
    let agents = match file.section(super::SECTION_WORLD) {
        Some(s) if s.version == super::VERSION_WORLD => {
            let world = super::sections::decode_world(&s.bytes)?;
            if world.level != *level || world.agents as usize > s.bytes.len() {
                return Err("invalid world metadata or agent count".into());
            }
            Some((world.agents as usize, world.snapshot.header.flags & gwe_world::snapshot::FLAG_ALIFE != 0))
        }
        Some(_) => return Err("unsupported World/Sim version".into()),
        None => None,
    };
    Ok((level.clone(), agents))
}

fn check(name: &str, active: &str, bytes: &[u8]) -> Result<(), String> {
    if !valid(name)
        || name.eq_ignore_ascii_case(active)
        || bytes.is_empty()
        || bytes.len() > MAX_SECTION_BYTES - 8 - name.len()
    {
        return Err("invalid or oversized atlas record".into());
    }
    Ok(())
}

pub(super) fn write(file: &mut SaveFile, archive: &Archive) -> Result<(), String> {
    if archive.len() > COUNT {
        return Err("too many atlas entries".into());
    }
    let mut total = file.sections().iter().map(|s| s.bytes.len()).sum::<usize>();
    let mut pages = 0;
    let mut page = Writer::new();
    for (name, data) in archive {
        check(name, &file.metadata.level, data)?;
        let size = 8 + name.len() + data.len();
        total = total.saturating_add(size);
        if total > MAX_FILE_BYTES {
            return Err("atlas exceeds slot capacity".into());
        }
        if page.len() + size > MAX_SECTION_BYTES {
            super::put_section(
                file,
                Section::new(format!("{PREFIX}{pages:04}"), 1, page.into_vec()).required(),
            )?;
            pages += 1;
            page = Writer::new();
        }
        page.str(name);
        page.bytes(data);
    }
    if page.len() != 0 {
        super::put_section(
            file,
            Section::new(format!("{PREFIX}{pages:04}"), 1, page.into_vec()).required(),
        )?;
    }
    Ok(())
}

pub(super) fn take(
    file: &mut SaveFile,
    mut validate: impl FnMut(&str, &[u8]) -> Result<(), String>,
) -> Result<Archive, String> {
    let mut archive = Archive::new();
    let count = file
        .sections()
        .iter()
        .filter(|s| s.name.starts_with(PREFIX))
        .count();
    for i in 0..count {
        let page = file
            .remove_section(&format!("{PREFIX}{i:04}"))
            .ok_or("missing atlas page")?;
        if page.version != 1 || !page.is_required() || page.bytes.is_empty() {
            return Err("invalid atlas page".into());
        }
        let mut r = Reader::new(&page.bytes);
        while r.remaining() != 0 {
            let name = r
                .str_limited(NAME, "atlas level")
                .map_err(|e| e.to_string())?;
            let data = r
                .bytes_limited(MAX_SECTION_BYTES, "atlas record")
                .map_err(|e| e.to_string())?;
            check(name, &file.metadata.level, data)?;
            if archive.len() >= COUNT
                || archive
                    .last_key_value()
                    .is_some_and(|(key, _)| key.as_str() >= name)
            {
                return Err("duplicate or unordered atlas key".into());
            }
            validate(name, data)?;
            archive.insert(name.to_owned(), Arc::new(data.to_vec()));
        }
    }
    Ok(archive)
}

#[test]
fn atlas_pages_are_strict_and_legacy_slots_clear_history() {
    let mut file = SaveFile::new(Default::default());
    file.metadata.level = "a".into();
    assert!(take(&mut file, |_, _| Ok(())).unwrap().is_empty());
    let archive = Archive::from([
        ("b".into(), Arc::new(vec![1, 2])),
        ("__transit".into(), Arc::new(vec![3])),
    ]);
    write(&mut file, &archive).unwrap();
    let mut broken = file.clone();
    broken.section_mut("Atlas/0000").unwrap().bytes.pop();
    assert!(take(&mut broken, |_, _| Ok(())).is_err());
    assert!(take(&mut file.clone(), |_, _| Err("invalid payload".into())).is_err());
    assert_eq!(take(&mut file, |_, _| Ok(())).unwrap(), archive);
    for bad in ["", "../map", "a", "A", "foo/bar"] {
        assert!(check(bad, "a", &[1]).is_err());
    }
}
