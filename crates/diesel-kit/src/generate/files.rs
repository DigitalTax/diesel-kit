//! The thin file layer: finds the last snapshot, names the next migration folder and writes it.

use std::path::{Path, PathBuf};

use super::{GenerateError, Migration, RenameResolver, plan};
use crate::lint;
use crate::model::Model;
use crate::snapshot::{SNAPSHOT_FILE_NAME, Snapshot};

/// The file name of a migration's SQL inside its folder.
pub const MIGRATION_FILE_NAME: &str = "migration.sql";

/// The newest snapshot found in a migrations folder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LatestSnapshot {
    /// The folder name it came from (`0003_add_invoices`).
    pub folder: String,
    /// The snapshot.
    pub snapshot: Snapshot,
}

fn io(path: &Path, e: &std::io::Error) -> GenerateError {
    GenerateError::Io(format!("{}: {e}", path.display()))
}

/// The migration folders of `dir` as `(sequence number, folder name)`, oldest first. A missing `dir` is empty.
fn folders(dir: &Path) -> Result<Vec<(u64, String)>, GenerateError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(dir, &e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io(dir, &e))?;
        if !entry.file_type().map_err(|e| io(dir, &e))?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((digits, _)) = name.split_once('_') else {
            continue;
        };
        if let Ok(number) = digits.parse::<u64>()
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            out.push((number, name));
        }
    }
    out.sort();
    Ok(out)
}

/// The snapshot of the highest-numbered migration folder that has one (folders without `snapshot.json`, such as
/// hand-written migrations, are skipped).
///
/// # Errors
/// I/O errors, or a snapshot that cannot be read.
pub fn latest_snapshot(dir: impl AsRef<Path>) -> Result<Option<LatestSnapshot>, GenerateError> {
    let dir = dir.as_ref();
    for (_, folder) in folders(dir)?.into_iter().rev() {
        let file = dir.join(&folder).join(SNAPSHOT_FILE_NAME);
        if file.is_file() {
            return Ok(Some(LatestSnapshot {
                snapshot: Snapshot::read(&file)?,
                folder,
            }));
        }
    }
    Ok(None)
}

/// `Add Invoices!` -> `add_invoices`: lowercase ASCII letters and digits, runs of anything else become one `_`.
fn slug(name: &str) -> Result<String, GenerateError> {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out: String = out.trim_matches('_').chars().take(60).collect();
    let out = out.trim_end_matches('_').to_owned();
    if out.is_empty() {
        return Err(GenerateError::BadName(name.to_owned()));
    }
    Ok(out)
}

/// Writes `migrations/<NNNN>_<slug>/{migration.sql, snapshot.json}`: `NNNN` is one more than the highest number in
/// `dir` (at least four digits, so names sort), and returns the folder. It never overwrites a folder.
///
/// # Errors
/// A name without usable characters, or I/O errors.
pub fn write_migration(
    dir: impl AsRef<Path>,
    name: &str,
    migration: &Migration,
) -> Result<PathBuf, GenerateError> {
    let dir = dir.as_ref();
    let slug = slug(name)?;
    let next = folders(dir)?.last().map_or(1, |(n, _)| n.saturating_add(1));
    let folder = dir.join(format!("{next:04}_{slug}"));
    std::fs::create_dir_all(dir).map_err(|e| io(dir, &e))?;
    std::fs::create_dir(&folder).map_err(|e| io(&folder, &e))?;
    let sql = folder.join(MIGRATION_FILE_NAME);
    std::fs::write(&sql, &migration.sql).map_err(|e| io(&sql, &e))?;
    migration.snapshot.write(folder.join(SNAPSHOT_FILE_NAME))?;
    Ok(folder)
}

/// A migration written by [`generate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    /// The new `<NNNN>_<name>` folder.
    pub path: PathBuf,
    /// Dangerous statements in it: show `lint.unacknowledged` as warnings.
    pub lint: lint::Report,
}

/// Reads the last snapshot of `dir`, plans the migration to `new` and writes it. `None` when nothing changed.
///
/// # Errors
/// See [`GenerateError`].
pub fn generate(
    dir: impl AsRef<Path>,
    name: &str,
    new: &Model,
    resolver: Option<&mut dyn RenameResolver>,
) -> Result<Option<Generated>, GenerateError> {
    let dir = dir.as_ref();
    slug(name)?;
    let latest = latest_snapshot(dir)?;
    match plan(latest.as_ref().map(|l| &l.snapshot), new, resolver)? {
        Some(migration) => {
            let path = write_migration(dir, name, &migration)?;
            Ok(Some(Generated {
                path,
                lint: migration.lint,
            }))
        }
        None => Ok(None),
    }
}
