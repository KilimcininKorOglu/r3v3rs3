//! Persistent volume backups and snapshots: tar.gz archives of volume mounts, local and S3 storage,
//! snapshot listing, on-demand restoration, and direct archive export/import.
//!
//! A short-lived helper container of BusyBox mounts the volume and packs or unpacks it with
//! `tar`, and the archive moves between the panel and the helper in bounded pieces. The image
//! of the app needs no shell and no `tar`, and an archive of any size passes without being
//! held in memory.

use super::Platform;
use super::deploy::AppLock;
use super::transfer::{DiskRoom, Scratch, fetch_to_file, push_file};
use crate::clock::unix_ms;
use crate::config::file::sync_file;
use crate::runtime::{ArchiveStream, ContainerRuntime};
use anyhow::{Context as _, bail};
use r3v3rs3_api::container::{
    ContainerName, ContainerSpec, ResourceLimits, RestartPolicy, VolumeMount,
};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppEntry, VolumeBackupEntry};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The image of the helper container: BusyBox carries `tar`, `gzip` and `sleep`. The mirror
/// of Google keeps every pull of a backup below the pull limit of Docker Hub.
const HELPER_IMAGE: &str = "mirror.gcr.io/library/busybox:1.38.0";
/// Where the helper mounts the volume.
const HELPER_MOUNT: &str = "/volume";
/// The archive inside the helper.
const HELPER_ARCHIVE: &str = "/tmp/volume.tar.gz";
/// How long the helper waits for its commands before it ends by itself: the limit of one
/// container command, so a helper that the panel lost does not run forever.
const HELPER_LIFETIME: &str = "21600";

/// Packs the volume into the archive. The entries start with `./`, which a restore uses to
/// tell them from the archives of the Docker archive API that older releases stored.
const PACK: &str = "tar --numeric-owner -czf /tmp/volume.tar.gz -C /volume .";
/// Unpacks the archive into the volume. An archive of an older release holds the mount
/// directory itself as its first entry, which is dropped, so its files land in the volume
/// and not in a directory of the same name inside it.
const UNPACK_BACKUP: &str = "first=$(tar -tzf /tmp/volume.tar.gz | head -n 1) || exit 1; \
     case \"$first\" in ./*) strip=0;; *) strip=1;; esac; \
     tar --numeric-owner --strip-components=$strip -xzf /tmp/volume.tar.gz -C /volume";
/// Unpacks an archive that a user imports: its entries land relative to the volume.
const UNPACK_IMPORT: &str = "tar --numeric-owner -xzf /tmp/volume.tar.gz -C /volume";

/// The names of the helper containers in use. A helper carries no app label and its job takes no
/// app lock, so a prune knows it by its name only.
#[derive(Clone, Default)]
pub(super) struct HelperNames(Arc<Mutex<BTreeSet<ContainerName>>>);

impl HelperNames {
    fn lock(&self) -> MutexGuard<'_, BTreeSet<ContainerName>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every name in use.
    pub(super) fn in_use(&self) -> Vec<ContainerName> {
        self.lock().iter().cloned().collect()
    }

    /// Marks `name` as in use until the returned helper is dropped.
    fn register(&self, name: ContainerName) -> VolumeHelper {
        self.lock().insert(name.clone());
        VolumeHelper {
            name,
            names: self.clone(),
        }
    }
}

/// A helper container whose name a prune keeps while this value lives.
pub(super) struct VolumeHelper {
    pub(super) name: ContainerName,
    names: HelperNames,
}

impl Drop for VolumeHelper {
    fn drop(&mut self) {
        self.names.lock().remove(&self.name);
    }
}

impl Platform {
    /// Directory that holds the snapshots and manifests of a volume.
    fn volume_backup_dir(&self, app_id: &str, volume: &str) -> PathBuf {
        self.backup_dir.join("volumes").join(app_id).join(volume)
    }

    /// Finds the volume mount in the app spec and confirms it exists.
    fn find_volume_mount(app: &AppEntry, volume: &str) -> anyhow::Result<VolumeMount> {
        app.spec
            .volumes
            .iter()
            .find(|m| m.volume.as_str() == volume)
            .cloned()
            .ok_or_else(|| {
                Error::InvalidFilePath {
                    path: volume.to_string(),
                }
                .into()
            })
    }

    /// Lists stored backups for a volume, sorted newest first.
    pub async fn list_volume_backups(
        &self,
        id: ShortId,
        volume: &str,
    ) -> anyhow::Result<Vec<VolumeBackupEntry>> {
        let app = self.app(id).await?;
        Self::find_volume_mount(&app, volume)?;
        let dir = self.volume_backup_dir(&app.id.to_string(), volume);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        let mut read_dir = tokio::fs::read_dir(&dir).await?;
        while let Some(item) = read_dir.next_entry().await? {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json")
                && let Ok(bytes) = tokio::fs::read(&path).await
                && let Ok(entry) = serde_json::from_slice::<VolumeBackupEntry>(&bytes)
            {
                entries.push(entry);
            }
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(entries)
    }

    /// Takes the app for a job on one of its volumes, then reads its running container. The
    /// app stays taken while the helper container reads or writes the volume, so no deployment,
    /// stop or deletion replaces the container and its volumes under the job.
    async fn lock_volume_app(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(AppLock, AppEntry, Arc<dyn ContainerRuntime>)> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let (app, _, runtime) = self.file_runtime(id).await?;
        Ok((lock, app, runtime))
    }

    /// Creates a compressed snapshot of the volume and saves it locally and to S3 when configured.
    pub async fn create_volume_backup(
        self: &Arc<Self>,
        id: ShortId,
        volume: &str,
    ) -> anyhow::Result<VolumeBackupEntry> {
        let (platform, volume) = (self.clone(), volume.to_string());
        to_the_end(async move { platform.snapshot_volume(id, &volume).await }).await
    }

    async fn snapshot_volume(
        &self,
        id: ShortId,
        volume: &str,
    ) -> anyhow::Result<VolumeBackupEntry> {
        let _guard = self.track_job();
        let (lock, app, runtime) = self.lock_volume_app(id).await?;
        let mount = Self::find_volume_mount(&app, volume)?;
        let dir = self.volume_backup_dir(&app.id.to_string(), volume);
        tokio::fs::create_dir_all(&dir).await?;
        let scratch = Scratch::new(&dir).await?;
        let packed = scratch.path("volume.tar.gz");
        self.pack_volume(&runtime, &app, &mount, &packed).await?;
        let backup_id = generate_backup_id();
        let archive = dir.join(format!("{backup_id}.tar.gz"));
        // The archive appears only complete, and before its manifest.
        tokio::fs::rename(&packed, &archive).await?;
        let (size, sha256) = super::transfer::sha256_file(&archive).await?;
        let entry = VolumeBackupEntry {
            id: backup_id.clone(),
            app: id,
            volume: volume.to_string(),
            path: mount.target.as_str().to_string(),
            size,
            sha256,
            created_at: unix_ms() as i64,
        };
        let manifest = serde_json::to_vec(&entry)?;
        tokio::fs::write(dir.join(format!("{backup_id}.json")), manifest).await?;
        // The upload reads only the finished archive, so the app is free during it.
        drop(lock);
        self.report_volume_upload(&app, volume, &entry, &archive)
            .await;
        Ok(entry)
    }

    /// Uploads a new snapshot to S3 and reports a failure as a webhook event.
    async fn report_volume_upload(
        &self,
        app: &AppEntry,
        volume: &str,
        entry: &VolumeBackupEntry,
        archive: &Path,
    ) {
        let Err(err) = self.upload_volume_to_s3(app, entry, archive).await else {
            return;
        };
        tracing::error!(
            err = format!("{err:#}"),
            app = app.name.as_str(),
            volume = volume,
            "failed to upload volume backup to S3"
        );
        let summary = format!(
            "Remote S3 volume backup upload failed for app '{}' volume '{}'",
            app.name, volume
        );
        let data = serde_json::json!({
            "backup_id": entry.id,
            "app_id": app.id.to_string(),
            "app_name": app.name.as_str(),
            "volume": volume,
            "target": "s3",
            "error": err.to_string(),
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupUploadFailed,
            summary,
            data,
        )
        .await;
    }

    /// The path of a stored volume snapshot.
    async fn volume_backup_path(
        &self,
        id: ShortId,
        volume: &str,
        backup_id: &str,
    ) -> anyhow::Result<PathBuf> {
        validate_backup_id(backup_id)?;
        let app = self.app(id).await?;
        Self::find_volume_mount(&app, volume)?;
        let path = self
            .volume_backup_dir(&app.id.to_string(), volume)
            .join(format!("{backup_id}.tar.gz"));
        if !path.exists() {
            bail!(Error::BackupNotFound {
                id: backup_id.to_string()
            });
        }
        Ok(path)
    }

    /// A compressed volume snapshot, opened for reading, and its size.
    pub async fn open_volume_backup(
        &self,
        id: ShortId,
        volume: &str,
        backup_id: &str,
    ) -> anyhow::Result<(tokio::fs::File, u64)> {
        let path = self.volume_backup_path(id, volume, backup_id).await?;
        open_sized(&path).await
    }

    /// Restores a volume snapshot into the volume.
    pub async fn restore_volume_backup(
        self: &Arc<Self>,
        id: ShortId,
        volume: &str,
        backup_id: &str,
    ) -> anyhow::Result<()> {
        let platform = self.clone();
        let (volume, backup_id) = (volume.to_string(), backup_id.to_string());
        to_the_end(async move {
            let _guard = platform.track_job();
            let (_lock, app, runtime) = platform.lock_volume_app(id).await?;
            let path = platform.volume_backup_path(id, &volume, &backup_id).await?;
            let mount = writable_mount(&app, &volume)?;
            platform
                .unpack_volume(&runtime, &app, &mount, (&path, UNPACK_BACKUP))
                .await
        })
        .await
    }

    /// Deletes a stored volume snapshot.
    pub async fn delete_volume_backup(
        &self,
        id: ShortId,
        volume: &str,
        backup_id: &str,
    ) -> anyhow::Result<()> {
        validate_backup_id(backup_id)?;
        let app = self.app(id).await?;
        Self::find_volume_mount(&app, volume)?;
        // A restore that holds the app can read this snapshot.
        let _lock = self.lock_app(&app)?;
        let dir = self.volume_backup_dir(&app.id.to_string(), volume);
        let archive = dir.join(format!("{backup_id}.tar.gz"));
        let manifest = dir.join(format!("{backup_id}.json"));
        let _ = tokio::fs::remove_file(archive).await;
        let _ = tokio::fs::remove_file(manifest).await;
        Ok(())
    }

    /// Exports a volume as a `.tar.gz` archive, opened for reading, and its size. The file is
    /// removed at once; the open handle keeps its content until the download ends.
    pub async fn export_volume_archive(
        self: &Arc<Self>,
        id: ShortId,
        volume: &str,
    ) -> anyhow::Result<(tokio::fs::File, u64)> {
        let (platform, volume) = (self.clone(), volume.to_string());
        to_the_end(async move {
            let _guard = platform.track_job();
            let (_lock, app, runtime) = platform.lock_volume_app(id).await?;
            let mount = Self::find_volume_mount(&app, &volume)?;
            let scratch = platform.volume_scratch(&app, &volume).await?;
            let packed = scratch.path("volume.tar.gz");
            platform
                .pack_volume(&runtime, &app, &mount, &packed)
                .await?;
            open_sized(&packed).await
        })
        .await
    }

    /// Imports a `.tar.gz` or `.tar` archive into the volume. The archive is outside input:
    /// the body and its decompressed content are both bounded while they stream to disk. The
    /// app is taken only after the whole archive is here, so a slow upload holds up no
    /// deployment.
    pub async fn import_volume_archive<S, E>(
        self: &Arc<Self>,
        id: ShortId,
        volume: &str,
        body: S,
    ) -> anyhow::Result<u64>
    where
        S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let (scratch, packed, size) = self.receive_import(id, volume, body).await?;
        let (platform, volume) = (self.clone(), volume.to_string());
        to_the_end(async move {
            // The files of the archive stay until the helper container read them.
            let _scratch = scratch;
            let _guard = platform.track_job();
            let (_lock, app, runtime) = platform.lock_volume_app(id).await?;
            let mount = writable_mount(&app, &volume)?;
            platform
                .unpack_volume(&runtime, &app, &mount, (&packed, UNPACK_IMPORT))
                .await
        })
        .await?;
        Ok(size)
    }

    /// Stores the uploaded archive of an import as a `.tar.gz` file. Returns the directory that
    /// holds it, its path and the size of the upload.
    async fn receive_import<S, E>(
        &self,
        id: ShortId,
        volume: &str,
        body: S,
    ) -> anyhow::Result<(Scratch, PathBuf, u64)>
    where
        S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let (app, _, _) = self.file_runtime(id).await?;
        writable_mount(&app, volume)?;
        let scratch = self.volume_scratch(&app, volume).await?;
        let received = scratch.path("import");
        let mut room = DiskRoom::new(&self.volume_backup_dir(&app.id.to_string(), volume))?;
        let size = receive(body, &received, &mut room).await?;
        let packed = scratch.path("volume.tar.gz");
        gzip_within(&received, &packed, &mut room).await?;
        Ok((scratch, packed, size))
    }

    /// Opens the file at `path` inside the volume of the running container for a download.
    pub async fn open_file(
        &self,
        id: ShortId,
        volume: &str,
        path: &str,
    ) -> anyhow::Result<OpenedFile> {
        let (app, name, runtime) = self.file_runtime(id).await?;
        let (size, content) = runtime.read_file(&name, path).await?;
        Ok(OpenedFile {
            size,
            content,
            scratch: self.volume_scratch(&app, volume).await?,
            room: DiskRoom::new(&self.volume_backup_dir(&app.id.to_string(), volume))?,
        })
    }

    /// Writes `body` into the file at `path` inside the volume of the running container, and
    /// returns its size. The container gets nothing before the whole body is here.
    pub async fn upload_file<S, E>(
        &self,
        id: ShortId,
        volume: &str,
        path: &str,
        body: S,
    ) -> anyhow::Result<u64>
    where
        S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let (app, name, runtime) = self.file_runtime(id).await?;
        let scratch = self.volume_scratch(&app, volume).await?;
        let mut room = DiskRoom::new(&self.volume_backup_dir(&app.id.to_string(), volume))?;
        let received = scratch.path("file");
        let size = receive(body, &received, &mut room).await?;
        let content = Box::new(tokio::fs::File::open(&received).await?);
        runtime.write_file(&name, path, content, size).await?;
        Ok(size)
    }

    /// Packs the volume of `mount` into the local file `dest`.
    async fn pack_volume(
        &self,
        runtime: &Arc<dyn ContainerRuntime>,
        app: &AppEntry,
        mount: &VolumeMount,
        dest: &Path,
    ) -> anyhow::Result<()> {
        let helper = self.start_volume_helper(runtime, app, mount, true).await?;
        let packed = async {
            run_in(runtime, &helper.name, PACK).await?;
            fetch_to_file(runtime, &helper.name, (HELPER_ARCHIVE, 0), dest).await
        }
        .await;
        finish_helper(runtime, &helper.name, packed.map(|_| ())).await
    }

    /// Unpacks the local archive `src` into the volume of `mount` with `script`.
    async fn unpack_volume(
        &self,
        runtime: &Arc<dyn ContainerRuntime>,
        app: &AppEntry,
        mount: &VolumeMount,
        (src, script): (&Path, &str),
    ) -> anyhow::Result<()> {
        let helper = self.start_volume_helper(runtime, app, mount, false).await?;
        let unpacked = async {
            push_file(runtime, &helper.name, src, HELPER_ARCHIVE).await?;
            run_in(runtime, &helper.name, script).await
        }
        .await;
        finish_helper(runtime, &helper.name, unpacked).await
    }

    /// Starts a helper container that mounts the volume of `mount` at `HELPER_MOUNT` and waits
    /// for its commands. Its name is in use before the container exists, so a prune between the
    /// creation and the start keeps it.
    pub(super) async fn start_volume_helper(
        &self,
        runtime: &Arc<dyn ContainerRuntime>,
        app: &AppEntry,
        mount: &VolumeMount,
        read_only: bool,
    ) -> anyhow::Result<VolumeHelper> {
        let spec = helper_spec(app, mount, read_only)?;
        runtime.pull_image(&spec.image).await?;
        let helper = self.volume_helpers.register(spec.name.clone());
        runtime.create_container(&spec).await?;
        let started = runtime.start_container(&spec.name).await;
        if started.is_err() {
            finish_helper(runtime, &spec.name, started).await?;
        }
        Ok(helper)
    }

    /// A directory for the files of one export or import, beside the snapshots of the volume.
    async fn volume_scratch(&self, app: &AppEntry, volume: &str) -> anyhow::Result<Scratch> {
        let dir = self.volume_backup_dir(&app.id.to_string(), volume);
        tokio::fs::create_dir_all(&dir).await?;
        Scratch::new(&dir).await
    }

    /// Uploads one snapshot as `{prefix}/volumes/{app id}/{app name}/{volume}/{id}.tar.gz`.
    /// Does nothing without a target.
    async fn upload_volume_to_s3(
        &self,
        app: &AppEntry,
        entry: &VolumeBackupEntry,
        archive: &Path,
    ) -> anyhow::Result<()> {
        let config = self.backup_config().await?;
        let Some(s3) = config.s3 else {
            return Ok(());
        };
        let Some(secret) = self.s3_secret().await? else {
            bail!("the S3 target has no secret key stored");
        };
        let s3 = r3v3rs3_api::platform::S3Config {
            secret_key: secret,
            ..s3
        };
        let http_client = self.http().await?;
        let key = format!(
            "volumes/{}/{}/{}/{}.tar.gz",
            app.id, app.name, entry.volume, entry.id
        );
        super::s3::upload_file(http_client, &s3, &key, archive).await
    }
}

/// Runs a job on a volume to its end, also when its caller goes away. A request that ends
/// early must not free the app while the helper container still reads or writes the volume.
async fn to_the_end<T: Send + 'static>(
    job: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::spawn(job)
        .await
        .context("the job on the volume stopped")?
}

/// The mount of `volume` for a restore, which writes into it.
fn writable_mount(app: &AppEntry, volume: &str) -> anyhow::Result<VolumeMount> {
    let mount = Platform::find_volume_mount(app, volume)?;
    if mount.read_only {
        bail!(Error::VolumeReadOnly {
            path: mount.target.as_str().to_string()
        });
    }
    Ok(mount)
}

/// A local file opened for reading, and its size.
async fn open_sized(path: &Path) -> anyhow::Result<(tokio::fs::File, u64)> {
    let file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    Ok((file, size))
}

/// A file of a container whose content is on its way. The server holds nothing of it yet, so a
/// caller can still refuse it for its size.
pub struct OpenedFile {
    pub size: u64,
    content: ArchiveStream,
    scratch: Scratch,
    room: DiskRoom,
}

impl OpenedFile {
    /// The content and its size. It goes through the disk of the server, so a file of any size
    /// passes without being held in memory.
    pub async fn store(mut self) -> anyhow::Result<(tokio::io::Take<tokio::fs::File>, u64)> {
        let archive = self.scratch.path("file.tar");
        receive(self.content, &archive, &mut self.room).await?;
        open_archived_file(&archive).await
    }
}

/// The first file in the local tar archive at `path`, opened at its content, and its size.
async fn open_archived_file(
    path: &Path,
) -> anyhow::Result<(tokio::io::Take<tokio::fs::File>, u64)> {
    use tokio::io::AsyncReadExt as _;
    let path = path.to_path_buf();
    let (file, size) = tokio::task::spawn_blocking(move || find_archived_file(&path)).await??;
    Ok((tokio::fs::File::from_std(file).take(size), size))
}

fn find_archived_file(path: &Path) -> anyhow::Result<(std::fs::File, u64)> {
    use std::io::{Seek as _, SeekFrom};
    let mut archive = tar::Archive::new(std::fs::File::open(path)?);
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.header().entry_type().is_file() {
            let mut file = std::fs::File::open(path)?;
            file.seek(SeekFrom::Start(entry.raw_file_position()))?;
            return Ok((file, entry.size()));
        }
    }
    bail!("the archive holds no file")
}

/// The spec of a helper container: a name of its own, so two jobs of one app never meet.
fn helper_spec(
    app: &AppEntry,
    mount: &VolumeMount,
    read_only: bool,
) -> anyhow::Result<ContainerSpec> {
    let volume = VolumeMount {
        volume: mount.volume.clone(),
        target: HELPER_MOUNT.parse()?,
        read_only,
    };
    Ok(ContainerSpec {
        name: format!("r3v3rs3-volume-{}-{:08x}", app.id, rand::random::<u32>()).parse()?,
        image: HELPER_IMAGE.parse()?,
        env: Vec::new(),
        labels: BTreeMap::new(),
        network: None,
        volumes: vec![volume],
        restart: RestartPolicy::No,
        limits: ResourceLimits::default(),
        publish: None,
        host_port: None,
        aliases: Vec::new(),
        extra_networks: Vec::new(),
        log_max_size: None,
        log_max_file: None,
        command: Some(vec!["sleep".to_string(), HELPER_LIFETIME.to_string()]),
    })
}

/// Runs a shell script in the helper.
async fn run_in(
    runtime: &Arc<dyn ContainerRuntime>,
    helper: &ContainerName,
    script: &str,
) -> anyhow::Result<()> {
    let command = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
    runtime
        .exec_capture(helper, command, Vec::new())
        .await
        .map(|_| ())
}

/// Removes the helper and returns the outcome of its job; a helper that stays is an error
/// of its own once the job succeeded.
async fn finish_helper(
    runtime: &Arc<dyn ContainerRuntime>,
    helper: &ContainerName,
    outcome: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let removed = runtime
        .remove_container(helper)
        .await
        .with_context(|| format!("the helper container {helper} could not be removed"));
    outcome?;
    removed
}

/// Writes a request body into `dest` within the room of the disk.
pub(super) async fn receive<S, E>(
    mut body: S,
    dest: &Path,
    room: &mut DiskRoom,
) -> anyhow::Result<u64>
where
    S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    use futures::StreamExt as _;
    use tokio::io::AsyncWriteExt as _;
    let mut out = tokio::fs::File::create(dest).await?;
    let mut size = 0u64;
    while let Some(piece) = body.next().await {
        let piece = piece.map_err(|err| anyhow::anyhow!("the transfer failed: {err}"))?;
        room.take(piece.len() as u64)?;
        size += piece.len() as u64;
        out.write_all(&piece).await?;
    }
    sync_file(&mut out).await?;
    Ok(size)
}

/// Writes the archive `src`, a `.tar` or a `.tar.gz`, as a `.tar.gz` into `dest`. An import
/// is outside input: a gzip whose decompressed content does not fit the room of the disk is
/// refused before it reaches the volume, which stops a decompression bomb.
async fn gzip_within(src: &Path, dest: &Path, room: &mut DiskRoom) -> anyhow::Result<()> {
    let size = tokio::fs::metadata(src).await?.len();
    let head = super::transfer::head_bytes(src, 2).await?;
    if !head.starts_with(&[0x1f, 0x8b]) {
        room.take(size)?;
        return super::transfer::gzip_file(src, dest).await.map(|_| ());
    }
    count_gunzipped(src, room).await?;
    room.take(size)?;
    tokio::fs::copy(src, dest).await?;
    Ok(())
}

/// Counts the decompressed content of the gzip file `src` against `room`, writing nothing.
async fn count_gunzipped(src: &Path, room: &mut DiskRoom) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt as _;
    let input = tokio::io::BufReader::new(tokio::fs::File::open(src).await?);
    let mut reader = async_compression::tokio::bufread::GzipDecoder::new(input);
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        room.take(n as u64)?;
    }
}

pub fn validate_backup_id(backup_id: &str) -> anyhow::Result<()> {
    if !backup_id.is_empty()
        && backup_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        bail!(Error::InvalidFilePath {
            path: backup_id.to_string(),
        })
    }
}

fn generate_backup_id() -> String {
    format!("{:x}-{:08x}", unix_ms(), rand::random::<u32>())
}

#[cfg(test)]
mod tests {
    use super::super::fake::FakeRuntime;
    use super::super::store::NewDeployment;
    use super::super::tests::{TempDir, platform_with, request};
    use super::*;
    use r3v3rs3_api::platform::DeploymentTrigger;

    const VOLUME: &str = "shop-data";
    const SNAPSHOT: &str = "snapshot-1";

    /// A platform with the running app `shop`, which mounts the volume `VOLUME`.
    async fn app_with_volume()
    -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, TempDir, AppEntry)> {
        let (command, _) = tokio::sync::mpsc::channel(1);
        let (platform, runtime, dir) = platform_with(&Default::default(), command).await?;
        let mut request = request("shop");
        request.spec.volumes = vec![VolumeMount {
            volume: VOLUME.parse()?,
            target: "/data".parse()?,
            read_only: false,
        }];
        let app = platform.add_app(request, 1).await?;
        let deployment =
            NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        platform.store.insert_deployment(&deployment).await?;
        let finished = platform.store.finish_deployment(app.id, deployment.id, 3);
        finished.await?;
        Ok((Arc::new(platform), runtime, dir, app))
    }

    /// Stores a snapshot named `SNAPSHOT` for the volume, and returns the path of its archive.
    async fn stored_snapshot(platform: &Platform, id: ShortId) -> anyhow::Result<PathBuf> {
        let dir = platform.volume_backup_dir(&id.to_string(), VOLUME);
        tokio::fs::create_dir_all(&dir).await?;
        let archive = dir.join(format!("{SNAPSHOT}.tar.gz"));
        tokio::fs::write(&archive, b"snapshot").await?;
        Ok(archive)
    }

    fn refused<T>(result: anyhow::Result<T>) -> bool {
        let busy = |err: anyhow::Error| matches!(err.downcast_ref(), Some(Error::AppBusy { .. }));
        result.err().is_some_and(busy)
    }

    fn one_chunk() -> impl futures::Stream<Item = std::io::Result<bytes::Bytes>> + Unpin {
        futures::stream::iter([Ok(bytes::Bytes::from_static(b"not an archive"))])
    }

    /// Starts every job on the volume, and names the ones that `app_busy` did not refuse.
    async fn jobs_not_refused(platform: &Arc<Platform>, id: ShortId) -> Vec<&'static str> {
        let snapshot = platform.create_volume_backup(id, VOLUME).await;
        let restore = platform.restore_volume_backup(id, VOLUME, SNAPSHOT).await;
        let deletion = platform.delete_volume_backup(id, VOLUME, SNAPSHOT).await;
        let export = platform.export_volume_archive(id, VOLUME).await;
        let import = platform.import_volume_archive(id, VOLUME, one_chunk());
        let jobs = [
            ("snapshot", refused(snapshot)),
            ("restore", refused(restore)),
            ("deletion", refused(deletion)),
            ("export", refused(export)),
            ("import", refused(import.await)),
        ];
        let ran = jobs.into_iter().filter(|(_, refused)| !refused);
        ran.map(|(job, _)| job).collect()
    }

    /// A deployment, a stop or a deletion holds the app while it replaces or removes the
    /// container and its volumes. A job on a volume that runs beside it reads or writes a
    /// volume in a half state, so each of them is refused with `app_busy`, starts no helper
    /// container and leaves the stored snapshot alone. The same calls run once the app is free.
    #[tokio::test]
    async fn a_busy_app_refuses_every_job_on_its_volumes() -> anyhow::Result<()> {
        let (platform, runtime, _dir, app) = app_with_volume().await?;
        let id = app.id;
        let archive = stored_snapshot(&platform, id).await?;

        let held = platform.lock_app(&app)?;
        let ran = jobs_not_refused(&platform, id).await;
        assert_eq!(
            ran,
            Vec::<&str>::new(),
            "ran beside the job that holds the app"
        );
        let started = runtime.state().specs.len();
        assert_eq!(started, 0, "a helper container started");
        assert!(tokio::fs::try_exists(&archive).await?);

        drop(held);
        platform.delete_volume_backup(id, VOLUME, SNAPSHOT).await?;
        assert!(!tokio::fs::try_exists(&archive).await?);
        Ok(())
    }

    /// Whether another job can take the app now.
    fn app_is_free(platform: &Platform, app: &AppEntry) -> bool {
        platform.lock_app(app).is_ok()
    }

    /// Waits up to 5 seconds until `check` holds.
    async fn eventually(check: impl Fn() -> bool) -> bool {
        for _ in 0..500 {
            if check() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    /// The helper container reads the volume for as long as its `tar` runs. The app must stay
    /// taken for that whole time, so no deployment replaces the container under it, also when
    /// the request that started the snapshot goes away: the helper keeps running then.
    #[tokio::test]
    async fn a_running_snapshot_holds_the_app_also_without_its_caller() -> anyhow::Result<()> {
        let (platform, runtime, _dir, app) = app_with_volume().await?;
        runtime.state().exec_hang = Some("tar".to_string());
        let (caller, id) = (platform.clone(), app.id);
        let request = tokio::spawn(async move { caller.create_volume_backup(id, VOLUME).await });
        let packing = eventually(|| !runtime.state().execs.is_empty()).await;
        assert!(packing, "the helper container never packed the volume");
        assert!(
            !app_is_free(&platform, &app),
            "the app is free during the snapshot"
        );

        request.abort();
        assert!(request.await.is_err(), "the request ended by itself");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !app_is_free(&platform, &app),
            "the lost request freed the app"
        );

        runtime.state().exec_hang = None;
        let freed = eventually(|| app_is_free(&platform, &app)).await;
        assert!(freed, "the finished snapshot kept the app");
        Ok(())
    }

    /// An import is outside input: a gzip whose decompressed content does not fit the room of
    /// the disk must be refused before it reaches the volume. The reserve here leaves room for
    /// 8 MiB, and the bomb holds 64 MiB of zeros in a few KiB.
    #[tokio::test]
    async fn an_import_bomb_is_refused_at_the_room_of_the_disk() -> anyhow::Result<()> {
        use std::io::Write as _;
        let dir = Scratch::new(&std::env::temp_dir()).await?;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&vec![0u8; 64 * 1024 * 1024])?;
        let src = dir.path("bomb.tar.gz");
        tokio::fs::write(&src, encoder.finish()?).await?;
        let free = super::super::prune::get_disk_space(&std::env::temp_dir())
            .context("the free space of the temp dir")?
            .available_bytes;
        let mut room = DiskRoom::with_reserve(&std::env::temp_dir(), free - 8 * 1024 * 1024)?;
        let err = gzip_within(&src, &dir.path("out.tar.gz"), &mut room)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("would keep less than"), "{err}");
        assert!(!tokio::fs::try_exists(dir.path("out.tar.gz")).await?);
        Ok(())
    }

    /// A new app can take the name of a renamed or deleted one, so the snapshots of both must
    /// stay apart in the bucket: the id that never changes leads the key.
    #[tokio::test]
    async fn a_volume_snapshot_is_uploaded_under_the_id_of_its_app() -> anyhow::Result<()> {
        use crate::platform::tests::{platform, request, set_s3};
        let (platform, dir) = platform().await?;
        let app = platform.add_app(request("shop"), 1).await?;
        let mut server = mockito::Server::new_async().await;
        let path = format!("/bucket/db/volumes/{}/shop/data/1a2b.tar.gz", app.id);
        let put = server
            .mock("PUT", path.as_str())
            .expect(1)
            .create_async()
            .await;
        set_s3(&platform, &server.url(), "db").await?;
        let archive = dir.0.join("1a2b.tar.gz");
        tokio::fs::write(&archive, b"data").await?;
        let entry = VolumeBackupEntry {
            id: "1a2b".into(),
            app: app.id,
            volume: "data".into(),
            path: "/data".into(),
            size: 4,
            sha256: String::new(),
            created_at: 1,
        };
        platform.upload_volume_to_s3(&app, &entry, &archive).await?;
        put.assert_async().await;
        Ok(())
    }

    #[test]
    fn test_volume_backup_id_validation() {
        assert!(validate_backup_id("backup-123_abc").is_ok());
        assert!(validate_backup_id("12345678-abcdef01").is_ok());
        assert!(validate_backup_id("../traverse").is_err());
        assert!(validate_backup_id("foo/bar").is_err());
        assert!(validate_backup_id("foo\\bar").is_err());
        assert!(validate_backup_id("").is_err());
        assert!(validate_backup_id("backup.tar.gz").is_err());
    }
}
