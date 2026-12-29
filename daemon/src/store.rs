//! Crash-safe persistence using two preallocated files and nothing but `pwrite`.
//!
//! Each save goes to the slot that does *not* hold the newest valid copy. If power fails
//! mid-write, the checksum rejects that slot and the previous save is used. No rename, resize or
//! delete is ever needed, so the sandbox can forbid all three.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

pub const SLOT_BYTES: u64 = 4 << 20;
const MAGIC: [u8; 8] = *b"ULENS01\0";
const HEADER: usize = 24; // magic 8, generation 8, length 4, crc 4
const MAX_PACKED: u64 = 32 << 20;
const MAX_UNPACKED: usize = 128 << 20;

pub struct Store {
    slots: [File; 2],
    /// Slot and generation of the newest valid copy.
    newest: Option<(usize, u64)>,
}

impl Store {
    /// Open or create `history-a.bin` and `history-b.bin`. Must run before the lock-down.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            slots: [
                open_own(&dir.join("history-a.bin"), SLOT_BYTES)?,
                open_own(&dir.join("history-b.bin"), SLOT_BYTES)?,
            ],
            newest: None,
        })
    }

    /// The newest intact payload, if any.
    pub fn load(&mut self) -> Option<Vec<u8>> {
        let mut found: Vec<(u64, usize, Vec<u8>)> = (0..2)
            .filter_map(|i| {
                read_slot(&self.slots[i]).map(|(generation, data)| (generation, i, data))
            })
            .collect();
        found.sort_by_key(|(generation, ..)| std::cmp::Reverse(*generation));
        let (generation, slot, packed) = found.into_iter().next()?;
        self.newest = Some((slot, generation));
        unpack(&packed)
    }

    /// `Ok(false)` if the payload does not fit; the caller should drop old data and retry.
    pub fn save(&mut self, payload: &[u8]) -> io::Result<bool> {
        let packed = miniz_oxide::deflate::compress_to_vec(payload, 6);
        if (packed.len() + HEADER) as u64 > SLOT_BYTES {
            return Ok(false);
        }
        let (slot, generation) = match self.newest {
            Some((slot, generation)) => (1 - slot, generation + 1),
            None => (0, 1),
        };
        self.slots[slot].write_all_at(&record(generation, &packed), 0)?;
        self.slots[slot].sync_data()?;
        self.newest = Some((slot, generation));
        Ok(true)
    }
}

/// The last scan results, kept in RAM (`/var/run`) so that restarting the service, for example
/// by changing a setting, does not read the disks again.
pub struct Cache(File);

impl Cache {
    pub fn open(path: &Path) -> io::Result<Self> {
        open_own(path, 0).map(Self)
    }

    pub fn load(&self) -> Option<Vec<u8>> {
        unpack(&read_slot(&self.0)?.1)
    }

    pub fn save(&self, payload: &[u8]) -> io::Result<()> {
        let packed = miniz_oxide::deflate::compress_to_vec(payload, 1);
        if packed.len() as u64 > MAX_PACKED {
            return Ok(());
        }
        self.0.write_all_at(&record(1, &packed), 0)
    }
}

fn unpack(packed: &[u8]) -> Option<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_with_limit(packed, MAX_UNPACKED).ok()
}

/// Open one of our own files, or create it `size` bytes long. This runs as root, so anything
/// that is not certainly ours is refused and left exactly as it is.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
fn open_own(path: &Path, size: u64) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let refuse = |why: &str| {
        io::Error::other(format!(
            "{} {why}; it was not touched. Move it away to continue",
            path.display()
        ))
    };
    let folder = path.parent().unwrap_or(Path::new("/"));
    if !std::fs::symlink_metadata(folder)?.is_dir() {
        return Err(refuse("is not in a real folder"));
    }
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => options.create_new(true).open(path)?,
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(refuse("is not a plain file"));
    }
    let mut head = [0; 8];
    let known = (meta.len().min(8)) as usize;
    file.read_exact_at(&mut head[..known], 0)?;
    // An empty file is one we were creating when the power failed.
    let ours = meta.len() == 0
        || (size == 0 || meta.len() == size) && (head == MAGIC || size > 0 && head == [0; 8]);
    if !ours {
        return Err(refuse("does not look like a Usage Lens file"));
    }
    if meta.len() == 0 && size > 0 {
        file.set_len(size)?;
        file.sync_all()?;
    }
    Ok(file)
}

fn record(generation: u64, packed: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(HEADER + packed.len());
    record.extend_from_slice(&MAGIC);
    record.extend_from_slice(&generation.to_le_bytes());
    record.extend_from_slice(&(packed.len() as u32).to_le_bytes());
    let crc = crc32(&[&record, packed]);
    record.extend_from_slice(&crc.to_le_bytes());
    record.extend_from_slice(packed);
    record
}

fn read_slot(file: &File) -> Option<(u64, Vec<u8>)> {
    let mut head = [0; HEADER];
    file.read_exact_at(&mut head, 0).ok()?;
    if head[..8] != MAGIC {
        return None;
    }
    let generation = u64::from_le_bytes(head[8..16].try_into().ok()?);
    let len = u32::from_le_bytes(head[16..20].try_into().ok()?);
    let crc = u32::from_le_bytes(head[20..24].try_into().ok()?);
    if u64::from(len) > MAX_PACKED {
        return None;
    }
    let mut data = vec![0; len as usize];
    file.read_exact_at(&mut data, HEADER as u64).ok()?;
    (crc32(&[&head[..20], &data]) == crc).then_some((generation, data))
}

fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for &byte in parts.iter().copied().flatten() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("usagelens-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn survives_restart_and_alternates_slots() {
        let dir = dir("restart");
        let mut store = Store::open(&dir).unwrap();
        assert_eq!(store.load(), None);
        for text in ["one", "two", "three"] {
            assert!(store.save(text.as_bytes()).unwrap());
        }
        let mut again = Store::open(&dir).unwrap();
        assert_eq!(again.load().unwrap(), b"three");
        assert!(again.save(b"four").unwrap());
        assert_eq!(Store::open(&dir).unwrap().load().unwrap(), b"four");
    }

    #[test]
    fn a_torn_write_falls_back_to_the_previous_save() {
        let dir = dir("torn");
        let mut store = Store::open(&dir).unwrap();
        store.save(b"good").unwrap();
        store.save(b"newer").unwrap(); // slot b
        for cut in [9, 17, 21, 25] {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join("history-b.bin"))
                .unwrap();
            let mut byte = [0];
            let slot = File::open(dir.join("history-b.bin")).unwrap();
            slot.read_exact_at(&mut byte, cut).unwrap();
            file.write_all_at(&[byte[0] ^ 0xFF], cut).unwrap();
            assert_eq!(
                Store::open(&dir).unwrap().load().unwrap(),
                b"good",
                "cut at {cut}"
            );
            file.write_all_at(&byte, cut).unwrap();
        }
        assert_eq!(Store::open(&dir).unwrap().load().unwrap(), b"newer");
    }

    #[test]
    fn files_that_are_not_ours_are_left_alone() {
        let dir = dir("foreign");
        let slot = dir.join("history-a.bin");
        let precious = dir.join("precious");
        std::fs::write(&precious, "hello").unwrap();
        for case in ["file", "link", "hard link", "folder"] {
            match case {
                "file" => std::fs::write(&slot, "hello").unwrap(),
                "link" => std::os::unix::fs::symlink(&precious, &slot).unwrap(),
                "hard link" => std::fs::hard_link(&precious, &slot).unwrap(),
                _ => std::fs::create_dir(&slot).unwrap(),
            }
            assert!(Store::open(&dir).is_err(), "{case}");
            assert!(Cache::open(&slot).is_err(), "{case}");
            if case != "folder" {
                assert_eq!(std::fs::read(&slot).unwrap(), b"hello", "{case}");
                std::fs::remove_file(&slot).unwrap();
            }
        }
        assert_eq!(std::fs::read(&precious).unwrap(), b"hello");
    }

    #[test]
    fn cache_keeps_the_last_payload_whatever_its_size() {
        let path = dir("cache").join("scans.bin");
        let cache = Cache::open(&path).unwrap();
        assert_eq!(cache.load(), None);
        for text in ["a much longer first payload 0123456789", "short"] {
            cache.save(text.as_bytes()).unwrap();
            let again = Cache::open(&path).unwrap();
            assert_eq!(again.load().unwrap(), text.as_bytes());
        }
    }

    #[test]
    fn oversized_payload_is_refused_and_keeps_the_old_one() {
        let dir = dir("big");
        let mut store = Store::open(&dir).unwrap();
        store.save(b"keep").unwrap();
        let mut seed = 1u64;
        let noise: Vec<u8> = (0..SLOT_BYTES + 1000)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 56) as u8
            })
            .collect();
        assert!(!store.save(&noise).unwrap());
        assert_eq!(Store::open(&dir).unwrap().load().unwrap(), b"keep");
    }
}
