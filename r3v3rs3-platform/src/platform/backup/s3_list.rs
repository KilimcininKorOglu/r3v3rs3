//! The database backups on S3.

use super::*;

impl Platform {
    /// Lists database backup snapshots stored in the configured S3 storage. A name of a present
    /// database lists only the backups with its id, so a new database never sees those of an
    /// earlier one with its name. Another name lists the backups that carry it, because a new
    /// server knows the lost databases only by the names in the bucket.
    pub async fn list_s3_backups(
        &self,
        db_filter: Option<&str>,
    ) -> anyhow::Result<Vec<S3BackupSnapshot>> {
        let config = self.backup_config().await?;
        let Some(s3) = config.s3 else {
            return Err(Error::S3NotConfigured.into());
        };
        let Some(secret) = self.s3_secret().await? else {
            return Err(Error::S3NotConfigured.into());
        };
        let s3 = r3v3rs3_api::platform::S3Config {
            secret_key: secret,
            ..s3
        };
        let http_client = self.http().await?;
        let filter = S3ListFilter::new(self.apps().await?, db_filter);
        let items = super::super::s3::list_objects(
            http_client,
            &s3,
            filter.id.as_deref().unwrap_or_default(),
        )
        .await
        .map_err(|err| Error::S3OperationFailed {
            reason: err.to_string(),
        })?;
        let mut snapshots: Vec<_> = items
            .iter()
            .filter_map(|item| {
                parse_backup_snapshot(&s3.prefix, &item.key, item.size, &item.last_modified)
            })
            .filter_map(|dump| filter.select(dump))
            .collect();
        snapshots.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
        Ok(snapshots)
    }

    /// One S3 backup snapshot, downloaded into a file under the backup directory and opened
    /// for reading, and its size. The file is removed at once; the open handle keeps its
    /// content until the download to the caller ends.
    pub async fn open_s3_backup(&self, key: &str) -> anyhow::Result<(tokio::fs::File, u64)> {
        let dump = self.download_s3_dump(key).await?;
        let file = tokio::fs::File::open(&dump.path).await?;
        let size = file.metadata().await?.len();
        Ok((file, size))
    }

    /// Downloads one S3 backup snapshot into a dump file under the backup directory. The
    /// snapshot is outside input, so it is bounded like a decompressed dump. Only a key that
    /// the backup list can show is read, so a caller reaches no other object of the bucket.
    pub(super) async fn download_s3_dump(&self, key: &str) -> anyhow::Result<DumpFile> {
        let config = self.backup_config().await?;
        let (Some(s3), Some(secret)) = (config.s3, self.s3_secret().await?) else {
            return Err(Error::S3NotConfigured.into());
        };
        if parse_backup_snapshot(&s3.prefix, key, 0, "").is_none() {
            return Err(Error::BackupNotFound { id: key.into() }.into());
        }
        let s3 = r3v3rs3_api::platform::S3Config {
            secret_key: secret,
            ..s3
        };
        let dump = DumpFile::new(&self.backup_dir).await?;
        let mut room = super::super::transfer::DiskRoom::new(&self.backup_dir)?;
        super::super::s3::download_to_file(self.http().await?, &s3, key, (&dump.path, &mut room))
            .await
            .map_err(|err| Error::S3OperationFailed {
                reason: format!("{err:#}"),
            })?;
        Ok(dump)
    }
}

/// A dump in the S3 bucket and the database id of its key. An older release uploaded a dump
/// under the name of the database alone, so such a key tells no id.
pub(super) struct S3Dump {
    pub(super) app: Option<String>,
    pub(super) snapshot: S3BackupSnapshot,
}

/// Decides which dumps of the bucket an S3 list shows, and under which name.
struct S3ListFilter<'a> {
    /// The names of the present databases by their id.
    databases: BTreeMap<String, String>,
    name: Option<&'a str>,
    /// The id of the present database with the name `name`.
    id: Option<String>,
}

impl<'a> S3ListFilter<'a> {
    fn new(apps: Vec<AppEntry>, name: Option<&'a str>) -> Self {
        let databases: BTreeMap<_, _> = apps
            .into_iter()
            .filter(|app| app.spec.database.is_some())
            .map(|app| (app.id.to_string(), app.name.to_string()))
            .collect();
        let id = databases
            .iter()
            .find(|(_, known)| name.is_some_and(|name| name.eq_ignore_ascii_case(known)))
            .map(|(id, _)| id.clone());
        Self {
            databases,
            name,
            id,
        }
    }

    /// The snapshot of `dump` with the present name of its database, if the list shows it.
    fn select(&self, dump: S3Dump) -> Option<S3BackupSnapshot> {
        let S3Dump { app, mut snapshot } = dump;
        if let Some(name) = app.as_ref().and_then(|id| self.databases.get(id)) {
            snapshot.database_name.clone_from(name);
        }
        let shown = match (&self.id, self.name) {
            (Some(_), _) => app == self.id,
            (None, Some(name)) => snapshot.database_name.eq_ignore_ascii_case(name),
            (None, None) => true,
        };
        shown.then_some(snapshot)
    }
}

/// Extracts the database and the backup ID from an S3 object key. A key that names no dump
/// under the configured prefix gives nothing, also one with a `.` or `..` segment, because a
/// server that resolves it would leave the prefix.
pub(super) fn parse_backup_snapshot(
    prefix: &str,
    key: &str,
    size: u64,
    last_modified: &str,
) -> Option<S3Dump> {
    let path = match prefix.trim_matches('/') {
        "" => key,
        prefix => key.strip_prefix(prefix)?.strip_prefix('/')?,
    };
    if path.split('/').any(|part| matches!(part, "." | "..")) {
        return None;
    }

    let (stem, _ext) = strip_dump_extension(path)?;
    let parts: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
    let mut app = None;
    let (db_name, backup_id) = match parts.as_slice() {
        [db, id] => (db.to_string(), id.to_string()),
        [owner, db, id] => {
            app = Some(owner.to_string());
            (db.to_string(), id.to_string())
        }
        [single] => {
            if let Some((db, id)) = single.split_once('-') {
                (db.to_string(), id.to_string())
            } else {
                (single.to_string(), single.to_string())
            }
        }
        [first, .., last] => (first.to_string(), last.to_string()),
        _ => return None,
    };

    let snapshot = S3BackupSnapshot {
        key: key.to_string(),
        database_name: db_name,
        backup_id,
        size,
        last_modified: last_modified.to_string(),
    };
    Some(S3Dump { app, snapshot })
}

fn strip_dump_extension(path: &str) -> Option<(&str, &str)> {
    if let Some(stem) = path.strip_suffix(".dump.gz") {
        Some((stem, ".dump.gz"))
    } else if let Some(stem) = path.strip_suffix(".dump") {
        Some((stem, ".dump"))
    } else if let Some(stem) = path.strip_suffix(".sql.gz") {
        Some((stem, ".sql.gz"))
    } else if let Some(stem) = path.strip_suffix(".sql") {
        Some((stem, ".sql"))
    } else {
        None
    }
}
