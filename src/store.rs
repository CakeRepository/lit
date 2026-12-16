use crate::files;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) fn generation(counter: &Path) -> Result<u64, String> {
    match fs::symlink_metadata(counter) {
        Ok(info) if info.is_file() && info.len() > 0 => Ok(info.len()),
        Ok(_) => Err("Invalid job cache counter".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(files::error(counter, e)),
    }
}

/// One atomic append per contradiction, independent of wall time, concurrent
/// writers and pruning of older passing records.
pub(crate) fn invalidate(counter: &Path) -> Result<(), String> {
    let dir = counter.parent().unwrap();
    fs::create_dir_all(dir).map_err(|e| files::error(dir, e))?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(counter)
        .and_then(|mut f| f.write_all(b"!"))
        .map_err(|e| files::error(counter, e))
}

fn unit_id(name: &str) -> Result<String, String> {
    let mut id = crate::sha256::hex(crate::json_paths::utf8(name)?.as_bytes());
    id.truncate(32);
    Ok(id)
}

pub fn unit_counter(directory: &Path, name: &str) -> Result<PathBuf, String> {
    Ok(directory
        .join("invalidations")
        .join("units")
        .join(unit_id(name)?))
}

pub fn unit_generation(directory: &Path, name: &str) -> Result<u64, String> {
    generation(&unit_counter(directory, name)?)
}

/// Only a local trace can publish in a later generation. Imports always
/// write the original path, regardless of any fields in a signed record.
pub fn unit_record(directory: &Path, name: &str, generation: u64) -> Result<PathBuf, String> {
    let mut id = unit_id(name)?;
    if generation != 0 {
        id.push_str(&format!(".recheck-{generation}"));
    }
    Ok(directory.join("units").join(format!("{id}.json")))
}

pub fn unit_path(directory: &Path, name: &str) -> Result<PathBuf, String> {
    unit_record(directory, name, 0)
}

pub fn job_dir(store: &Path, job: &str) -> Result<PathBuf, String> {
    if job.is_empty()
        || matches!(job, "." | "..")
        || !job
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("Job names use letters, digits, '.', '_' and '-'".into());
    }
    Ok(store.join(job))
}
