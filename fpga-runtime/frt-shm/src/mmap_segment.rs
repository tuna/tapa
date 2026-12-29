use memmap2::MmapRaw;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct MmapSegment {
    path: PathBuf,
    mmap: MmapRaw,
    owner: AtomicBool,
}

impl MmapSegment {
    pub fn create(name: &str, size_bytes: usize) -> std::io::Result<Self> {
        // A reused PID can encounter segments left by a previous process.
        // Only exclusive creation gives us ownership of a name.
        loop {
            match Self::create_at(shm_path(name), size_bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                result => return result,
            }
        }
    }

    fn create_at(path: PathBuf, size_bytes: usize) -> std::io::Result<Self> {
        let file = std::fs::File::create_new(&path)?;
        // The name is ours as soon as creation succeeds, before Drop can run.
        let mmap = file
            .set_len(size_bytes as u64)
            .and_then(|()| MmapRaw::map_raw(&file))
            .inspect_err(|_| {
                drop(file);
                let _ = std::fs::remove_file(&path);
            })?;
        Ok(Self {
            mmap,
            path,
            owner: AtomicBool::new(true),
        })
    }

    pub fn open(path: &str) -> std::io::Result<Self> {
        Ok(Self::open_file(path)?.0)
    }

    pub(crate) fn open_file(path: &str) -> std::io::Result<(Self, std::fs::File)> {
        let path = PathBuf::from(path);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?;
        let segment = Self {
            mmap: MmapRaw::map_raw(&file)?,
            path,
            owner: AtomicBool::new(false),
        };
        Ok((segment, file))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Releases an owned name while keeping the mapping usable. Call this
    /// before exiting if drop may never run. A missing name counts as
    /// success. Other errors allow a later retry, including on drop.
    pub fn unlink(&self) {
        // Claim the name before removing it. Another segment can reuse
        // the path as soon as removal succeeds.
        if self.owner.swap(false, Ordering::Relaxed)
            && std::fs::remove_file(&self.path)
                .is_err_and(|err| err.kind() != std::io::ErrorKind::NotFound)
        {
            self.owner.store(true, Ordering::Relaxed);
        }
    }

    pub fn byte_len(&self) -> usize {
        self.mmap.len()
    }

    /// Host access while the simulator is quiescent.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: The host owns the bytes during setup and readback. The
        // mapping lives as long as self and peers never resize it.
        unsafe { std::slice::from_raw_parts(self.mmap.as_ptr(), self.byte_len()) }
    }

    /// Host setup before the simulator can access the segment.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: The host has exclusive access to this fixed-size mapping
        // during initialization.
        unsafe { std::slice::from_raw_parts_mut(self.shared_ptr(), self.byte_len()) }
    }

    /// A live queue or device uses raw pointers to its own bytes. Forming a
    /// slice over the whole mapping would alias other concurrent accesses.
    pub fn shared_ptr(&self) -> *mut u8 {
        self.mmap.as_mut_ptr()
    }
}

impl Drop for MmapSegment {
    fn drop(&mut self) {
        self.unlink();
    }
}

static SHM_COUNTER: AtomicU64 = AtomicU64::new(0);

fn shm_path(name: &str) -> PathBuf {
    let pid = std::process::id();
    let nonce = SHM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let invalid = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-');
    let escaped = name.contains(invalid).then(|| name.replace(invalid, "_"));
    let safe_name = escaped.as_deref().unwrap_or(name);
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/dev/shm/tapa_{safe_name}_{pid}_{nonce}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::temp_dir().join(format!("tapa_{safe_name}_{pid}_{nonce}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_write_read() {
        let mut seg = MmapSegment::create("test_rw", 64).expect("create");
        seg.as_mut_slice()[..4].copy_from_slice(b"tapa");
        assert_eq!(&seg.as_slice()[..4], b"tapa");
    }

    #[test]
    fn creation_failure_and_drop_release_the_name() {
        let path = shm_path("test_drop");
        // On 64-bit hosts this length cannot fit a signed file offset.
        #[cfg(target_pointer_width = "64")]
        assert!(MmapSegment::create_at(path.clone(), usize::MAX).is_err());
        let seg = MmapSegment::create_at(path.clone(), 16).expect("name available");
        assert_eq!(seg.path(), path);
        drop(seg);
        assert!(!path.exists(), "shm file should be unlinked on drop");
    }

    #[test]
    fn explicit_unlink_relinquishes_the_name() {
        let first = MmapSegment::create("test_release", 16).expect("create");
        let path = first.path().to_owned();
        first.unlink();
        let replacement = MmapSegment::create_at(path.clone(), 32).expect("reuse");
        first.unlink();
        drop(first);
        assert_eq!(std::fs::metadata(&path).expect("replacement").len(), 32);
        drop(replacement);
        assert!(!path.exists(), "the new owner removes its own file");
    }

    #[test]
    fn test_open_existing() {
        let seg = MmapSegment::create("test_open", 32).expect("create");
        let path = seg.path().to_str().expect("utf8").to_owned();
        let mapped = MmapSegment::open(&path).expect("open");
        assert_eq!(mapped.byte_len(), 32);
    }

    #[cfg(unix)]
    #[test]
    fn create_refuses_an_existing_symlink_without_touching_its_target() {
        let target = shm_path("test_collision_target");
        let link = shm_path("test_collision_link");
        std::fs::write(&target, b"keep me").expect("write target");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        let result = MmapSegment::create_at(link.clone(), 4096);
        let error_kind = result.as_ref().err().map(std::io::Error::kind);
        let target_contents = std::fs::read(&target).expect("read target");
        let link_is_symlink = std::fs::symlink_metadata(&link)
            .expect("inspect symlink")
            .file_type()
            .is_symlink();

        drop(result);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);

        assert_eq!(error_kind, Some(std::io::ErrorKind::AlreadyExists));
        assert_eq!(target_contents, b"keep me");
        assert!(link_is_symlink);
    }
}
