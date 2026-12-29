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
/// These name the format too: change the number whenever the layout of the content changes.
const HISTORY: [u8; 8] = *b"ULENS01\0";
const SCANS: [u8; 8] = *b"ULSCN01\0";
const HEADER: usize = 24; // magic 8, generation 8, length 4, crc 4
const MAX_PACKED: u64 = 80 << 20;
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
                open_own(&dir.join("history-a.bin"), HISTORY, SLOT_BYTES)?,
                open_own(&dir.join("history-b.bin"), HISTORY, SLOT_BYTES)?,
            ],
            newest: None,
        })
    }

    /// The newest intact payload, if any.
    pub fn load(&mut self) -> Option<Vec<u8>> {
        let mut found: Vec<(u64, usize, Vec<u8>)> = (0..2)
            .filter_map(|i| {
                read_slot(&self.slots[i], HISTORY, SLOT_BYTES)
                    .map(|(generation, data)| (generation, i, data))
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
        self.slots[slot].write_all_at(&record(HISTORY, generation, &packed), 0)?;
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
        open_own(path, SCANS, 0).map(Self)
    }

    pub fn load(&self) -> Option<Vec<u8>> {
        unpack(&read_slot(&self.0, SCANS, MAX_PACKED)?.1)
    }

    pub fn save(&self, payload: &[u8]) -> io::Result<()> {
        let packed = miniz_oxide::deflate::compress_to_vec(payload, 1);
        if packed.len() as u64 > MAX_PACKED || payload.len() > MAX_UNPACKED {
            return Err(io::Error::other("the results are too large to keep"));
        }
        self.0.write_all_at(&record(SCANS, 1, &packed), 0)
    }
}

/// Whether Usage Lens may start: "0", or a number that says why not; 4 is there only during heavy
/// work, so whoever finds it knows that the last run ended in the middle of that. Only that one character ever
/// changes, so an interrupted write cannot leave anything half-done. The service script removes
/// the file when somebody switches Usage Lens on again.
pub struct OffSwitch(File);

const SWITCH: &[u8; 25] = b"Usage Lens off switch: 0\n";
const SWITCH_AT: usize = SWITCH.len() - 2;

impl OffSwitch {
    /// Open or create `off-switch.txt`. Must run before the lock-down.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("off-switch.txt");
        let (file, len) = open_plain(&path)?;
        let mut text = vec![0; len.min(SWITCH.len() as u64 + 1) as usize];
        file.read_exact_at(&mut text, 0)?;
        if SWITCH.starts_with(&text) {
            // New, or cut off while it was new.
            if text.len() < SWITCH.len() {
                file.write_all_at(SWITCH, 0)?;
                file.sync_all()?;
            }
            return Ok(Self(file));
        }
        if let Some(reason @ b'1'..=b'4') = text.get(SWITCH_AT).copied() {
            text[SWITCH_AT] = b'0';
            if text == SWITCH {
                return Err(io::Error::other(format!(
                    "Usage Lens is switched off ({}). Choose Yes in its settings to start it again",
                    char::from(reason)
                )));
            }
        }
        Err(refuse(&path, "does not look like a Usage Lens file"))
    }

    pub fn set(&self, reason: u8) -> io::Result<()> {
        self.0.write_all_at(&[b'0' + reason], SWITCH_AT as u64)?;
        self.0.sync_all()
    }
}

fn unpack(packed: &[u8]) -> Option<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_with_limit(packed, MAX_UNPACKED).ok()
}

fn refuse(path: &Path, why: &str) -> io::Error {
    io::Error::other(format!(
        "{} {why}; it was not touched. Move it away to continue",
        path.display()
    ))
}

/// Open or create a plain file. Also returns its size. This runs as root, so anything that is
/// not certainly ours is refused and left exactly as it is.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
fn open_plain(path: &Path) -> io::Result<(File, u64)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let folder = path.parent().unwrap_or(Path::new("/"));
    if !std::fs::symlink_metadata(folder)?.is_dir() {
        return Err(refuse(path, "is not in a real folder"));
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
        return Err(refuse(path, "is not a plain file"));
    }
    Ok((file, meta.len()))
}

/// Open one of our own files, or create it `size` bytes long.
#[allow(clippy::disallowed_methods)]
fn open_own(path: &Path, magic: [u8; 8], size: u64) -> io::Result<File> {
    let (file, len) = open_plain(path)?;
    // The name of the format is the first thing written, so only a file that was cut off
    // before that is empty, and an empty file holds nothing that could be lost.
    if len == 0 {
        file.write_all_at(&magic, 0)?;
    } else {
        let mut head = [0; 8];
        let read = file.read_exact_at(&mut head, 0);
        if read.is_err() || head != magic || (size > 0 && len > size) {
            return Err(refuse(path, "does not look like a Usage Lens file"));
        }
    }
    if size > 0 && len < size {
        file.set_len(size)?;
        file.sync_all()?;
    }
    Ok(file)
}

fn record(magic: [u8; 8], generation: u64, packed: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(HEADER + packed.len());
    record.extend_from_slice(&magic);
    record.extend_from_slice(&generation.to_le_bytes());
    record.extend_from_slice(&(packed.len() as u32).to_le_bytes());
    let crc = crc32(&[&record, packed]);
    record.extend_from_slice(&crc.to_le_bytes());
    record.extend_from_slice(packed);
    record
}

fn read_slot(file: &File, magic: [u8; 8], max: u64) -> Option<(u64, Vec<u8>)> {
    let mut head = [0; HEADER];
    file.read_exact_at(&mut head, 0).ok()?;
    if head[..8] != magic {
        return None;
    }
    let generation = u64::from_le_bytes(head[8..16].try_into().ok()?);
    let len = u32::from_le_bytes(head[16..20].try_into().ok()?);
    let crc = u32::from_le_bytes(head[20..24].try_into().ok()?);
    if u64::from(len) > max || u64::from(len) + HEADER as u64 > file.metadata().ok()?.len() {
        return None;
    }
    let mut data = vec![0; len as usize];
    file.read_exact_at(&mut data, HEADER as u64).ok()?;
    (crc32(&[&head[..20], &data]) == crc).then_some((generation, data))
}

pub(crate) fn crc32(parts: &[&[u8]]) -> u32 {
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
        // The right size alone does not make a file ours.
        std::fs::remove_dir(&slot).unwrap();
        let mut zeros = vec![0; SLOT_BYTES as usize];
        zeros[100] = 1;
        std::fs::write(&slot, &zeros).unwrap();
        assert!(Store::open(&dir).is_err());
        assert_eq!(std::fs::read(&slot).unwrap(), zeros);
    }

    #[test]
    fn an_interrupted_first_start_can_be_repeated() {
        let dir = dir("interrupted");
        for begun in [&b""[..], &HISTORY[..]] {
            std::fs::write(dir.join("history-a.bin"), begun).unwrap();
            let mut store = Store::open(&dir).unwrap();
            assert_eq!(store.load(), None);
            assert!(store.save(b"x").unwrap());
        }
    }

    #[test]
    fn the_off_switch_stays_until_somebody_removes_it() {
        let dir = dir("off");
        let path = dir.join("off-switch.txt");
        let read = || std::fs::read_to_string(&path).unwrap();
        for begun in ["", "Usage Le", "Usage Lens off switch: 0"] {
            std::fs::write(&path, begun).unwrap();
            for _ in 0..2 {
                OffSwitch::open(&dir).unwrap();
                assert_eq!(read(), "Usage Lens off switch: 0\n");
            }
        }
        let switch = OffSwitch::open(&dir).unwrap();
        for reason in 1..=4 {
            switch.set(reason).unwrap();
            assert!(OffSwitch::open(&dir).is_err());
            assert_eq!(read(), format!("Usage Lens off switch: {reason}\n"));
        }
        for foreign in [
            "Usage Lens off switch: 0\nand more",
            "Usage Lens off switch: 1\0",
            "Usage Lens off switch: 5\n",
            "Usage Lens off switch: 1",
            "hello",
        ] {
            std::fs::write(&path, foreign).unwrap();
            assert!(OffSwitch::open(&dir).is_err());
            assert_eq!(read(), foreign);
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(OffSwitch::open(&dir).is_err());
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
