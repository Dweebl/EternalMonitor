//! Rollback-safe in-place extractor for `EternalMonitor-Windows-Portable.zip`.
//!
//! Uses a minimal pure-Rust ZIP reader backed by `miniz_oxide` (zero C deps,
//! zero extra Windows DLL imports so `updater/tests/imports.rs` stays strictly
//! System32-only). Runs after the host has exited and the archive handle has
//! been locked and verified by SHA-256. Never touches `.\data\` or `portable.txt`.
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use crate::{HelperArgs, UpdateResult};

const HOST_EXE: &str = "EternalMonitor-host.exe";
const PORTABLE_MARKER: &str = "portable.txt";
const DATA_DIR: &str = "data";
const DEFAULT_PORTABLE_TEXT: &str =
    "EternalMonitor Portable Mode\r\nAll settings, logs, crash dumps, renderer cache, diagnostics, and updates stay inside .\\data\\.\r\nDelete this folder to uninstall completely.\r\n";

/// Validates a zip entry name and returns a clean relative path, or `None` if
/// it is unsafe (absolute, drive-prefixed, contains `..`, or null bytes).
fn safe_relative_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    let normalized = name.replace('\\', "/");
    if normalized.starts_with('/') {
        return None;
    }
    let mut out = PathBuf::new();
    for component in Path::new(&normalized).components() {
        match component {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.contains(':') {
                    return None;
                }
                out.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Returns `true` for user-owned entries that an in-place portable update must
/// never overwrite or delete (`data/**` and `portable.txt`).
fn is_protected(rel: &Path) -> bool {
    let Some(first) = rel.components().next() else {
        return false;
    };
    let name = first.as_os_str().to_string_lossy();
    name.eq_ignore_ascii_case(DATA_DIR) || name.eq_ignore_ascii_case(PORTABLE_MARKER)
}

/// Applies the locked, SHA-256-verified portable zip over `args.app`'s folder.
pub fn apply_portable_zip(
    args: &HelperArgs,
    archive_file: &File,
    log: &mut impl FnMut(&str),
) -> UpdateResult {
    let Some(target_dir) = args.app.parent() else {
        log("portable update failed: app path has no parent directory");
        return UpdateResult::Setup {
            exit: 1,
            files_in_use: false,
        };
    };
    let update_dir = args
        .log
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staged_dir = update_dir.join("staged");
    let backup_dir = update_dir.join("backup");

    let _ = fs::remove_dir_all(&staged_dir);
    let _ = fs::remove_dir_all(&backup_dir);
    if let Err(err) = fs::create_dir_all(&staged_dir) {
        log(&format!("portable update failed: cannot create staged dir: {err}"));
        return UpdateResult::Setup {
            exit: 1,
            files_in_use: false,
        };
    }

    let staged_files = match extract_archive(archive_file, &staged_dir) {
        Ok(files) => files,
        Err(err) => {
            log(&format!("portable update failed: {err}"));
            let _ = fs::remove_dir_all(&staged_dir);
            return UpdateResult::Setup {
                exit: 1,
                files_in_use: false,
            };
        }
    };

    let host_staged = staged_dir.join(HOST_EXE);
    if !host_staged
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        log(&format!(
            "portable update failed: archive does not contain non-empty {HOST_EXE}"
        ));
        let _ = fs::remove_dir_all(&staged_dir);
        return UpdateResult::Setup {
            exit: 1,
            files_in_use: false,
        };
    }

    let result = swap_staged_files(target_dir, &staged_dir, &backup_dir, &staged_files, log);
    let _ = fs::remove_dir_all(&staged_dir);
    let _ = fs::remove_dir_all(&backup_dir);
    result
}

fn le_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn le_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// Minimal pure-Rust ZIP central-directory reader supporting Store (0) and
/// Deflate (8) entries.
fn extract_archive(archive_file: &File, staged_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut file = archive_file
        .try_clone()
        .map_err(|e| format!("cannot clone archive handle: {e}"))?;
    let file_len = file
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("cannot seek archive end: {e}"))?;
    if file_len < 22 {
        return Err("archive too small to be a zip".into());
    }
    let tail_len = file_len.min(22 + 65_535) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("cannot seek EOCD: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("cannot read EOCD: {e}"))?;

    let eocd_sig = [0x50u8, 0x4B, 0x05, 0x06];
    let eocd_off = (0..=tail_len - 22)
        .rev()
        .find(|&i| tail[i..i + 4] == eocd_sig)
        .ok_or_else(|| "missing zip end-of-central-directory record".to_string())?;
    let entry_count = le_u16(&tail, eocd_off + 10).ok_or("truncated EOCD")? as usize;
    let cd_size = le_u32(&tail, eocd_off + 12).ok_or("truncated EOCD")? as usize;
    let cd_offset = le_u32(&tail, eocd_off + 16).ok_or("truncated EOCD")? as u64;

    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("cannot seek central directory: {e}"))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)
        .map_err(|e| format!("cannot read central directory: {e}"))?;

    let mut pos = 0usize;
    let mut files = Vec::new();
    for _ in 0..entry_count {
        if le_u32(&cd, pos) != Some(0x0201_4B50) {
            return Err("invalid central directory entry signature".into());
        }
        let method = le_u16(&cd, pos + 10).ok_or("truncated CD entry")?;
        let comp_size = le_u32(&cd, pos + 20).ok_or("truncated CD entry")? as usize;
        let uncomp_size = le_u32(&cd, pos + 24).ok_or("truncated CD entry")? as usize;
        let name_len = le_u16(&cd, pos + 28).ok_or("truncated CD entry")? as usize;
        let extra_len = le_u16(&cd, pos + 30).ok_or("truncated CD entry")? as usize;
        let comment_len = le_u16(&cd, pos + 32).ok_or("truncated CD entry")? as usize;
        let local_off = le_u32(&cd, pos + 42).ok_or("truncated CD entry")? as u64;
        let name_bytes = cd
            .get(pos + 46..pos + 46 + name_len)
            .ok_or("truncated CD entry name")?;
        let raw_name = std::str::from_utf8(name_bytes)
            .map_err(|_| "non-UTF-8 zip entry name".to_string())?;
        pos += 46 + name_len + extra_len + comment_len;

        let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
        let Some(rel) = safe_relative_path(raw_name) else {
            return Err(format!("unsafe zip entry path: {raw_name:?}"));
        };
        if is_protected(&rel) {
            continue;
        }
        let dest = staged_dir.join(&rel);
        if is_dir {
            fs::create_dir_all(&dest)
                .map_err(|e| format!("cannot create dir {}: {e}", dest.display()))?;
            continue;
        }

        // Read local file header to find exact start of compressed payload.
        file.seek(SeekFrom::Start(local_off))
            .map_err(|e| format!("cannot seek local header for {raw_name}: {e}"))?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)
            .map_err(|e| format!("cannot read local header for {raw_name}: {e}"))?;
        if le_u32(&lfh, 0) != Some(0x0403_4B50) {
            return Err(format!("invalid local header signature for {raw_name}"));
        }
        let lfh_name_len = le_u16(&lfh, 26).ok_or("truncated LFH")? as u64;
        let lfh_extra_len = le_u16(&lfh, 28).ok_or("truncated LFH")? as u64;
        let data_off = local_off + 30 + lfh_name_len + lfh_extra_len;
        file.seek(SeekFrom::Start(data_off))
            .map_err(|e| format!("cannot seek entry data for {raw_name}: {e}"))?;
        let mut compressed = vec![0u8; comp_size];
        file.read_exact(&mut compressed)
            .map_err(|e| format!("cannot read entry data for {raw_name}: {e}"))?;

        let decoded = match method {
            0 => compressed,
            8 => miniz_oxide::inflate::decompress_to_vec(&compressed)
                .map_err(|e| format!("cannot inflate {raw_name}: {e:?}"))?,
            other => return Err(format!("unsupported zip compression method {other} for {raw_name}")),
        };
        if decoded.len() != uncomp_size {
            return Err(format!(
                "size mismatch for {raw_name}: expected {uncomp_size}, got {}",
                decoded.len()
            ));
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create parent dir {}: {e}", parent.display()))?;
        }
        fs::write(&dest, &decoded)
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        files.push(rel);
    }
    Ok(files)
}

fn move_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

fn swap_staged_files(
    target_dir: &Path,
    staged_dir: &Path,
    backup_dir: &Path,
    staged_files: &[PathBuf],
    log: &mut impl FnMut(&str),
) -> UpdateResult {
    let mut backed_up: Vec<PathBuf> = Vec::new();
    let mut installed: Vec<PathBuf> = Vec::new();

    for rel in staged_files {
        let target = target_dir.join(rel);
        if target.is_file() {
            let backup = backup_dir.join(rel);
            if let Err(err) = move_or_copy(&target, &backup) {
                log(&format!(
                    "portable update failed backing up {}: {err}",
                    rel.display()
                ));
                rollback(target_dir, backup_dir, &installed, &backed_up, log);
                return UpdateResult::Setup {
                    exit: 5,
                    files_in_use: true,
                };
            }
            backed_up.push(rel.clone());
        }
    }

    for rel in staged_files {
        let staged = staged_dir.join(rel);
        let target = target_dir.join(rel);
        if let Err(err) = move_or_copy(&staged, &target) {
            log(&format!(
                "portable update failed installing {}: {err}",
                rel.display()
            ));
            rollback(target_dir, backup_dir, &installed, &backed_up, log);
            return UpdateResult::Setup {
                exit: 5,
                files_in_use: true,
            };
        }
        installed.push(rel.clone());
    }

    let marker = target_dir.join(PORTABLE_MARKER);
    if !marker.exists() {
        let _ = fs::write(&marker, DEFAULT_PORTABLE_TEXT);
    }

    log(&format!(
        "portable update installed {} files into {}",
        installed.len(),
        target_dir.display()
    ));
    UpdateResult::Setup {
        exit: 0,
        files_in_use: false,
    }
}

fn rollback(
    target_dir: &Path,
    backup_dir: &Path,
    installed: &[PathBuf],
    backed_up: &[PathBuf],
    log: &mut impl FnMut(&str),
) {
    for rel in installed.iter().rev() {
        let _ = fs::remove_file(target_dir.join(rel));
    }
    for rel in backed_up.iter().rev() {
        let backup = backup_dir.join(rel);
        let target = target_dir.join(rel);
        if let Err(err) = move_or_copy(&backup, &target) {
            log(&format!(
                "portable rollback failed restoring {}: {err}",
                rel.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eternal-portable-update-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes a valid Store-method (0) ZIP archive for unit tests.
    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let local_off = out.len() as u32;
            let len = data.len() as u32;
            // Local file header
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method: store
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unchecked by reader)
            out.extend_from_slice(&len.to_le_bytes()); // comp size
            out.extend_from_slice(&len.to_le_bytes()); // uncomp size
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            // Central directory entry
            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
            cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&0u16.to_le_bytes()); // method: store
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
            cd.extend_from_slice(&0u32.to_le_bytes()); // crc32
            cd.extend_from_slice(&len.to_le_bytes()); // comp size
            cd.extend_from_slice(&len.to_le_bytes()); // uncomp size
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // End of central directory
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk num
        out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        fs::write(path, out).unwrap();
    }

    #[test]
    fn safe_path_rejects_traversal_and_absolute_entries() {
        assert_eq!(safe_relative_path("../evil.exe"), None);
        assert_eq!(safe_relative_path("a/../../evil.exe"), None);
        assert_eq!(safe_relative_path(&format!("{}abs/file", '/')), None);
        assert_eq!(safe_relative_path(&format!("D:{}\\evil.exe", "")), None);
        assert_eq!(
            safe_relative_path("sub\\ok.dll"),
            Some(PathBuf::from("sub/ok.dll"))
        );
        assert!(is_protected(Path::new("data/settings.json")));
        assert!(is_protected(Path::new("DATA/logs/a.log")));
        assert!(is_protected(Path::new("portable.txt")));
        assert!(!is_protected(Path::new("EternalMonitor-host.exe")));
    }

    #[test]
    fn apply_portable_zip_updates_app_and_preserves_data_and_marker() {
        let root = temp_dir("apply");
        let app_dir = root.join("app");
        let upd_dir = root.join("upd");
        fs::create_dir_all(app_dir.join("data")).unwrap();
        fs::create_dir_all(app_dir.join("scripts")).unwrap();
        fs::create_dir_all(&upd_dir).unwrap();

        fs::write(app_dir.join(HOST_EXE), b"old-host").unwrap();
        fs::write(app_dir.join("avutil-59.dll"), b"old-dll").unwrap();
        fs::write(app_dir.join("scripts/vdd-toggle.ps1"), b"old-script").unwrap();
        fs::write(app_dir.join("data/settings.json"), b"{\"keep\":true}").unwrap();
        fs::write(app_dir.join(PORTABLE_MARKER), b"my-marker").unwrap();

        let zip_path = upd_dir.join("update.zip");
        write_zip(
            &zip_path,
            &[
                (HOST_EXE, b"new-host"),
                ("avutil-59.dll", b"new-dll"),
                ("scripts/vdd-toggle.ps1", b"new-script"),
                ("data/settings.json", b"{\"wiped\":true}"),
                (PORTABLE_MARKER, b"overwritten"),
            ],
        );
        let archive = File::open(&zip_path).unwrap();
        let args = HelperArgs {
            installer: zip_path,
            sha256: "0".repeat(64),
            app: app_dir.join(HOST_EXE),
            app_args: Vec::new(),
            host_pid: 0,
            log: upd_dir.join("update.log"),
            portable: true,
        };
        let mut logs = Vec::new();
        let res = apply_portable_zip(&args, &archive, &mut |line| logs.push(line.to_string()));
        assert_eq!(
            res,
            UpdateResult::Setup {
                exit: 0,
                files_in_use: false
            },
            "{logs:?}"
        );
        assert_eq!(fs::read(app_dir.join(HOST_EXE)).unwrap(), b"new-host");
        assert_eq!(fs::read(app_dir.join("avutil-59.dll")).unwrap(), b"new-dll");
        assert_eq!(
            fs::read(app_dir.join("scripts/vdd-toggle.ps1")).unwrap(),
            b"new-script"
        );
        assert_eq!(
            fs::read(app_dir.join("data/settings.json")).unwrap(),
            b"{\"keep\":true}"
        );
        assert_eq!(
            fs::read(app_dir.join(PORTABLE_MARKER)).unwrap(),
            b"my-marker"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn apply_portable_zip_extracts_deflate_compressed_entries() {
        let root = temp_dir("deflate");
        let app_dir = root.join("app");
        let upd_dir = root.join("upd");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&upd_dir).unwrap();
        fs::write(app_dir.join(HOST_EXE), b"old").unwrap();

        let payload = b"deflated-portable-host-binary-payload-repeated-repeated-repeated";
        let compressed = miniz_oxide::deflate::compress_to_vec(payload, 6);
        let name_bytes = HOST_EXE.as_bytes();
        let mut out = Vec::new();
        let mut cd = Vec::new();
        let local_off = 0u32;
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes()); // deflate
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes()); // deflate
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(name_bytes);

        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());

        let zip_path = upd_dir.join("deflate.zip");
        fs::write(&zip_path, out).unwrap();
        let archive = File::open(&zip_path).unwrap();
        let args = HelperArgs {
            installer: zip_path,
            sha256: "0".repeat(64),
            app: app_dir.join(HOST_EXE),
            app_args: Vec::new(),
            host_pid: 0,
            log: upd_dir.join("update.log"),
            portable: true,
        };
        let mut logs = Vec::new();
        let res = apply_portable_zip(&args, &archive, &mut |line| logs.push(line.to_string()));
        assert_eq!(
            res,
            UpdateResult::Setup {
                exit: 0,
                files_in_use: false
            },
            "{logs:?}"
        );
        assert_eq!(fs::read(app_dir.join(HOST_EXE)).unwrap(), payload);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn apply_portable_zip_rejects_zip_slip_without_modifying_target() {
        let root = temp_dir("zipslip");
        let app_dir = root.join("app");
        let upd_dir = root.join("upd");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&upd_dir).unwrap();
        fs::write(app_dir.join(HOST_EXE), b"orig-host").unwrap();

        let zip_path = upd_dir.join("bad.zip");
        write_zip(
            &zip_path,
            &[(HOST_EXE, b"new-host"), ("../evil.exe", b"pwned")],
        );
        let archive = File::open(&zip_path).unwrap();
        let args = HelperArgs {
            installer: zip_path,
            sha256: "0".repeat(64),
            app: app_dir.join(HOST_EXE),
            app_args: Vec::new(),
            host_pid: 0,
            log: upd_dir.join("update.log"),
            portable: true,
        };
        let mut logs = Vec::new();
        let res = apply_portable_zip(&args, &archive, &mut |line| logs.push(line.to_string()));
        assert_eq!(
            res,
            UpdateResult::Setup {
                exit: 1,
                files_in_use: false
            }
        );
        assert_eq!(fs::read(app_dir.join(HOST_EXE)).unwrap(), b"orig-host");
        assert!(!root.join("evil.exe").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
