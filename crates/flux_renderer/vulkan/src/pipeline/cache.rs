//! The pipeline cache: what the driver compiled, kept on disk so the next run
//! skips compiling it again.
//!
//! The driver's data is wrapped in a [`FileHeader`] of our own. A file goes
//! back to the driver only when it was written for this exact device and
//! driver and arrived whole. Drivers are meant to ignore foreign data
//! themselves, but truncated or corrupted data has crashed real drivers;
//! checking first turns a bad file into a cold start, never a crash.
//!
//! One file per device ([`file_name`]) in the platform cache directory
//! ([`default_dir`]). Deleting it is always safe.

use std::path::{Path, PathBuf};
use std::{fs, io};

use ash::vk;
use bytemuck::{Pod, Zeroable};
use log::{debug, info, warn};
use thiserror::Error;

use crate::device::capabilities::DeviceIdentity;
use crate::device::logical::RenderDevice;
use crate::error::RendererError;

/// The first bytes of every cache file.
pub const MAGIC: [u8; 8] = *b"FLUXPLC\0";

/// The [`FileHeader`] layout's version. Bumped whenever the layout changes;
/// a file of any other version is rejected.
pub const FORMAT_VERSION: u32 = 1;

/// Precedes the driver's data in a cache file. Native byte order: the file
/// never leaves the machine that wrote it.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct FileHeader {
    magic: [u8; 8],
    format_version: u32,
    vendor_id: u32,
    device_id: u32,
    driver_version: u32,
    pipeline_cache_uuid: [u8; vk::UUID_SIZE],
    /// Bytes of driver data after the header.
    data_len: u64,
    /// [`fnv1a`] of the driver data.
    data_hash: u64,
}

/// Bytes before the driver's data in a cache file.
pub const HEADER_SIZE: usize = size_of::<FileHeader>();

/// Why a cache file was not handed to the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CacheRejection {
    #[error("{len} bytes is shorter than the header")]
    TooShort { len: usize },
    #[error("not a flux pipeline cache")]
    NotACacheFile,
    #[error("written in cache format {version}, expected {FORMAT_VERSION}")]
    OtherFormat { version: u32 },
    #[error("written for another device")]
    OtherDevice,
    #[error("written by another driver")]
    OtherDriver,
    #[error("holds {found} bytes of data where the header says {expected}")]
    WrongLength { expected: u64, found: u64 },
    #[error("the data does not match its checksum")]
    Corrupt,
}

/// How a [`PipelineCache`] started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStart {
    /// No file to load from or save to: the cache lives for this run only.
    InMemory,
    /// No usable file yet: every pipeline compiles from scratch this run.
    Cold,
    /// `bytes` of driver data loaded from the file.
    Warm { bytes: usize },
    /// The file was ignored; the next save replaces it.
    Rejected(CacheRejection),
}

/// The platform's directory for disposable per-user data, plus
/// `flux-engine`: `~/Library/Caches/flux-engine` on macOS,
/// `%LOCALAPPDATA%\flux-engine` on Windows, `$XDG_CACHE_HOME/flux-engine` on
/// Linux. `None` when the platform reports no such directory.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("flux-engine"))
}

/// The cache file's name for the device `identity`. Named per device, so
/// machines with two GPUs keep one warm cache for each.
#[must_use]
pub fn file_name(identity: &DeviceIdentity) -> String {
    format!(
        "pipelines-{:04x}-{:04x}.bin",
        identity.vendor_id, identity.device_id
    )
}

/// A `vk::PipelineCache` loaded from, and saved back to, one file.
///
/// Dropping saves the cache (logging a failure) and destroys it, so drop it
/// only once no pipeline creation that uses it is in progress.
pub struct PipelineCache {
    device: ash::Device,
    raw: vk::PipelineCache,
    identity: DeviceIdentity,
    path: Option<PathBuf>,
    start: CacheStart,
}

impl PipelineCache {
    /// A cache backed by the file at `path`, or by nothing with `None`.
    ///
    /// Never fails over the file: a missing, unreadable or rejected file
    /// starts the cache empty, and [`Self::start`] says which happened.
    ///
    /// # Errors
    ///
    /// Fails when the driver cannot create even an empty cache.
    pub fn new(device: &RenderDevice, path: Option<PathBuf>) -> Result<Self, RendererError> {
        let identity = device.capabilities.identity;
        let file = path.as_deref().and_then(read_file);
        let (data, mut start) = match (&path, &file) {
            (None, _) => (None, CacheStart::InMemory),
            (Some(_), None) => (None, CacheStart::Cold),
            (Some(path), Some(file)) => match Self::decode_file(file, &identity) {
                Ok(data) => (Some(data), CacheStart::Warm { bytes: data.len() }),
                Err(rejection) => {
                    info!("Ignoring pipeline cache {}: {rejection}", path.display());
                    (None, CacheStart::Rejected(rejection))
                }
            },
        };

        let raw = match data {
            Some(data) => {
                let info = vk::PipelineCacheCreateInfo::default().initial_data(data);
                match unsafe { device.create_pipeline_cache(&info, None) } {
                    Ok(raw) => raw,
                    Err(e) => {
                        warn!("The driver refused the saved pipeline cache ({e}); starting cold");
                        start = CacheStart::Cold;
                        create_empty(device)?
                    }
                }
            }
            None => create_empty(device)?,
        };
        device.debug_utils.set_name(raw, "pipeline cache");

        match &path {
            Some(path) => info!("Pipeline cache {start:?} from {}", path.display()),
            None => info!("Pipeline cache in memory only"),
        }
        Ok(Self {
            device: device.raw_clone(),
            raw,
            identity,
            path,
            start,
        })
    }

    /// The handle to pass to pipeline creation.
    #[must_use]
    pub const fn raw(&self) -> vk::PipelineCache {
        self.raw
    }

    /// How this cache started.
    #[must_use]
    pub const fn start(&self) -> CacheStart {
        self.start
    }

    /// The file this cache loads from and saves to.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Writes everything the driver has cached so far to the file. Does
    /// nothing for an in-memory cache.
    ///
    /// # Errors
    ///
    /// Fails when the driver cannot return its data or the file cannot be
    /// written.
    pub fn save(&self) -> Result<(), RendererError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let data = unsafe { self.device.get_pipeline_cache_data(self.raw)? };
        write_atomically(path, &Self::encode_file(&self.identity, &data)).map_err(|source| {
            RendererError::PipelineCacheWrite {
                path: path.clone(),
                source,
            }
        })?;
        debug!(
            "Saved {} bytes of pipeline cache to {}",
            data.len(),
            path.display()
        );
        Ok(())
    }

    /// A cache file holding the driver's `data`, as written for the device
    /// `identity`: a [`FileHeader`], then `data`.
    #[must_use]
    pub fn encode_file(identity: &DeviceIdentity, data: &[u8]) -> Vec<u8> {
        let header = FileHeader {
            magic: MAGIC,
            format_version: FORMAT_VERSION,
            vendor_id: identity.vendor_id,
            device_id: identity.device_id,
            driver_version: identity.driver_version,
            pipeline_cache_uuid: identity.pipeline_cache_uuid,
            data_len: data.len() as u64,
            data_hash: fnv1a(data),
        };

        let mut file = Vec::with_capacity(HEADER_SIZE + data.len());
        file.extend_from_slice(bytemuck::bytes_of(&header));
        file.extend_from_slice(data);
        file
    }

    /// The driver data in `file`, if `file` is a whole cache file written for
    /// the device `identity`. Checks run from the cheapest and most telling
    /// to the checksum, and the first failure is the rejection.
    ///
    /// # Errors
    ///
    /// Returns the first check `file` fails.
    pub fn decode_file<'a>(
        file: &'a [u8],
        identity: &DeviceIdentity,
    ) -> Result<&'a [u8], CacheRejection> {
        if file.len() < HEADER_SIZE {
            return Err(CacheRejection::TooShort { len: file.len() });
        }

        // Read unaligned: a file's bytes carry no alignment guarantee.
        let (header, data) = file.split_at(HEADER_SIZE);
        let header: FileHeader = bytemuck::pod_read_unaligned(header);
        if header.magic != MAGIC {
            return Err(CacheRejection::NotACacheFile);
        }

        if header.format_version != FORMAT_VERSION {
            return Err(CacheRejection::OtherFormat {
                version: header.format_version,
            });
        }

        if header.vendor_id != identity.vendor_id || header.device_id != identity.device_id {
            return Err(CacheRejection::OtherDevice);
        }

        if header.driver_version != identity.driver_version
            || header.pipeline_cache_uuid != identity.pipeline_cache_uuid
        {
            return Err(CacheRejection::OtherDriver);
        }

        let found = data.len() as u64;
        if found != header.data_len {
            return Err(CacheRejection::WrongLength {
                expected: header.data_len,
                found,
            });
        }

        if fnv1a(data) != header.data_hash {
            return Err(CacheRejection::Corrupt);
        }
        Ok(data)
    }
}

impl Drop for PipelineCache {
    fn drop(&mut self) {
        if let Err(e) = self.save() {
            warn!("Pipeline cache not saved: {e}");
        }
        unsafe { self.device.destroy_pipeline_cache(self.raw, None) };
    }
}

/// The 64-bit FNV-1a hash of `bytes`: a checksum for torn or corrupted
/// files, not a defence against tampering.
fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    })
}

/// The file at `path`, or `None` when there is none or it cannot be read.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!("Cannot read pipeline cache {}: {e}", path.display());
            None
        }
    }
}

/// An empty pipeline cache.
fn create_empty(device: &RenderDevice) -> Result<vk::PipelineCache, vk::Result> {
    unsafe { device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None) }
}

/// Writes `bytes` to `path` so that `path` holds either its old contents or
/// all of `bytes`, never a torn mix, even if the process dies midway.
///
/// Through a sibling temporary file, synced before it is renamed over
/// `path`: the rename is atomic on one file system and replaces an existing
/// file on every platform.
///
/// # Errors
///
/// Fails when a directory or file cannot be created or written.
fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary)?;
    io::Write::write_all(&mut file, bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn identity() -> DeviceIdentity {
        DeviceIdentity {
            vendor_id: 0x10de,
            device_id: 0x2684,
            driver_version: 0x1234_5678,
            pipeline_cache_uuid: [7; vk::UUID_SIZE],
        }
    }

    /// Driver data stand-in: every byte distinct from its neighbours.
    fn data() -> Vec<u8> {
        (0..=255).collect()
    }

    /// `file` with its header changed by `edit`.
    fn with_header(mut file: Vec<u8>, edit: impl FnOnce(&mut FileHeader)) -> Vec<u8> {
        let mut header: FileHeader = bytemuck::pod_read_unaligned(&file[..HEADER_SIZE]);
        edit(&mut header);
        file[..HEADER_SIZE].copy_from_slice(bytemuck::bytes_of(&header));
        file
    }

    fn rejection(file: &[u8]) -> CacheRejection {
        PipelineCache::decode_file(file, &identity()).expect_err("the file must be rejected")
    }

    /// A fresh directory of its own under the system temp directory,
    /// removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("flux-cache-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // ── fnv1a ──────────────────────────────────────────────────────────────

    #[test]
    fn fnv1a_matches_the_reference_vectors() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
    }

    // ── encode / decode ────────────────────────────────────────────────────

    #[test]
    fn the_header_has_no_padding() {
        assert_eq!(HEADER_SIZE, 56);
    }

    #[test]
    fn a_file_is_the_header_then_the_data() {
        let file = PipelineCache::encode_file(&identity(), &data());
        assert_eq!(file.len(), HEADER_SIZE + data().len());
        assert_eq!(file[..MAGIC.len()], MAGIC);
        assert_eq!(file[HEADER_SIZE..], data());
    }

    #[test]
    fn a_file_round_trips_on_its_own_device() {
        let file = PipelineCache::encode_file(&identity(), &data());
        assert_eq!(
            PipelineCache::decode_file(&file, &identity()),
            Ok(data().as_slice())
        );
    }

    #[test]
    fn empty_data_round_trips() {
        let file = PipelineCache::encode_file(&identity(), &[]);
        assert_eq!(file.len(), HEADER_SIZE);
        assert_eq!(
            PipelineCache::decode_file(&file, &identity()),
            Ok([].as_slice())
        );
    }

    #[test]
    fn a_file_shorter_than_the_header_is_rejected() {
        assert_eq!(rejection(&[]), CacheRejection::TooShort { len: 0 });
        let file = PipelineCache::encode_file(&identity(), &data());
        assert_eq!(
            rejection(&file[..HEADER_SIZE - 1]),
            CacheRejection::TooShort {
                len: HEADER_SIZE - 1
            }
        );
    }

    #[test]
    fn a_foreign_file_is_rejected() {
        assert_eq!(rejection(&[0xab; 100]), CacheRejection::NotACacheFile);
        let file = with_header(PipelineCache::encode_file(&identity(), &data()), |h| {
            h.magic[0] ^= 1;
        });
        assert_eq!(rejection(&file), CacheRejection::NotACacheFile);
    }

    #[test]
    fn another_format_version_is_rejected() {
        let file = with_header(PipelineCache::encode_file(&identity(), &data()), |h| {
            h.format_version = FORMAT_VERSION + 1;
        });
        assert_eq!(
            rejection(&file),
            CacheRejection::OtherFormat {
                version: FORMAT_VERSION + 1
            }
        );
    }

    #[test]
    fn a_file_from_another_device_is_rejected() {
        let file = PipelineCache::encode_file(&identity(), &data());
        for other in [
            DeviceIdentity {
                vendor_id: 0x1002,
                ..identity()
            },
            DeviceIdentity {
                device_id: 0x2685,
                ..identity()
            },
        ] {
            assert_eq!(
                PipelineCache::decode_file(&file, &other),
                Err(CacheRejection::OtherDevice)
            );
        }
    }

    #[test]
    fn a_file_from_another_driver_is_rejected() {
        let file = PipelineCache::encode_file(&identity(), &data());
        for other in [
            DeviceIdentity {
                driver_version: 0x1234_5679,
                ..identity()
            },
            DeviceIdentity {
                pipeline_cache_uuid: [8; vk::UUID_SIZE],
                ..identity()
            },
        ] {
            assert_eq!(
                PipelineCache::decode_file(&file, &other),
                Err(CacheRejection::OtherDriver)
            );
        }
    }

    #[test]
    fn a_truncated_or_extended_file_is_rejected() {
        let file = PipelineCache::encode_file(&identity(), &data());
        let expected = data().len() as u64;
        assert_eq!(
            rejection(&file[..file.len() - 1]),
            CacheRejection::WrongLength {
                expected,
                found: expected - 1
            }
        );
        let mut extended = file;
        extended.push(0);
        assert_eq!(
            rejection(&extended),
            CacheRejection::WrongLength {
                expected,
                found: expected + 1
            }
        );
    }

    #[test]
    fn corrupted_data_is_rejected() {
        let mut file = PipelineCache::encode_file(&identity(), &data());
        file[HEADER_SIZE + 10] ^= 0x40;
        assert_eq!(rejection(&file), CacheRejection::Corrupt);
    }

    // ── files ──────────────────────────────────────────────────────────────

    #[test]
    fn the_file_is_named_per_device() {
        assert_eq!(file_name(&identity()), "pipelines-10de-2684.bin");
    }

    #[test]
    fn writing_creates_missing_directories() {
        let dir = TempDir::new("nested");
        let path = dir.0.join("a").join("b").join("pipelines.bin");
        write_atomically(&path, b"cache").expect("write");
        assert_eq!(fs::read(&path).expect("read"), b"cache");
    }

    #[test]
    fn writing_replaces_the_previous_file() {
        let dir = TempDir::new("replace");
        let path = dir.0.join("pipelines.bin");
        write_atomically(&path, b"old contents").expect("first write");
        write_atomically(&path, b"new").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"new");
    }

    #[test]
    fn writing_leaves_no_temporary_file_behind() {
        let dir = TempDir::new("tidy");
        let path = dir.0.join("pipelines.bin");
        write_atomically(&path, b"cache").expect("write");
        let entries: Vec<_> = fs::read_dir(&dir.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries, ["pipelines.bin"]);
    }
}
