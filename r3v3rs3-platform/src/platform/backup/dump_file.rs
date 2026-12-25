//! A dump on the disk of the server.

use super::*;

/// The gzipped content.
pub async fn gzip(content: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut encoder = GzipEncoder::new(content);
    let mut compressed = Vec::new();
    encoder.read_to_end(&mut compressed).await?;
    Ok(compressed)
}

/// A dump on the local disk, in a directory of its own under `parent`. The directory goes away
/// with the value. The platform puts its dumps under the backup directory: a decompressed dump
/// in a temporary directory on tmpfs would sit in memory again.
pub struct DumpFile {
    _scratch: super::super::transfer::Scratch,
    parent: std::path::PathBuf,
    pub path: std::path::PathBuf,
}

impl DumpFile {
    /// An empty place for a dump under `parent`.
    pub(super) async fn new(parent: &std::path::Path) -> anyhow::Result<Self> {
        let scratch = super::super::transfer::Scratch::new(parent).await?;
        let path = scratch.path("dump");
        Ok(Self {
            _scratch: scratch,
            parent: parent.to_path_buf(),
            path,
        })
    }

    /// An empty place for another dump beside this one.
    pub(super) async fn sibling(&self) -> anyhow::Result<Self> {
        Self::new(&self.parent).await
    }

    /// The content behind the gzip file `src` of a backup, of any size that the disk holds.
    /// A backup from S3 is outside input: a decompression bomb stops at the free space of the
    /// disk less its reserve, and the dump goes away with the value. A disk that cannot hold
    /// even the compressed size refuses before the start.
    pub(super) async fn gunzip(
        src: &std::path::Path,
        parent: &std::path::Path,
    ) -> anyhow::Result<Self> {
        let size = tokio::fs::metadata(src).await?.len();
        super::super::transfer::ensure_free_space(parent, size)?;
        let dump = Self::new(parent).await?;
        let mut room = super::super::transfer::DiskRoom::new(parent)?;
        ungzip_file_within(src, &dump.path, &mut room).await?;
        Ok(dump)
    }

    /// A dump with the given content.
    #[cfg(any(test, feature = "test-util"))]
    pub(super) async fn from_bytes(bytes: &[u8], parent: &std::path::Path) -> anyhow::Result<Self> {
        let dump = Self::new(parent).await?;
        tokio::fs::write(&dump.path, bytes).await?;
        Ok(dump)
    }

    /// The first bytes of the dump, which tell its format.
    pub(super) async fn head(&self) -> anyhow::Result<Vec<u8>> {
        let mut head = Vec::new();
        tokio::fs::File::open(&self.path)
            .await?
            .take(DUMP_HEAD)
            .read_to_end(&mut head)
            .await?;
        Ok(head)
    }
}

/// How much of a dump the format checks read.
const DUMP_HEAD: u64 = 1024;

/// Decompresses the gzip file `src` into `dest` in pieces within `room`.
pub(super) async fn ungzip_file_within(
    src: &std::path::Path,
    dest: &std::path::Path,
    room: &mut super::super::transfer::DiskRoom,
) -> anyhow::Result<()> {
    let input = tokio::io::BufReader::new(tokio::fs::File::open(src).await?);
    let mut reader = async_compression::tokio::bufread::GzipDecoder::new(input);
    super::super::transfer::copy_within(&mut reader, dest, room).await?;
    Ok(())
}
