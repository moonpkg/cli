use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::util::Res;

pub fn is_appimage(src: &Path, lname: &str) -> bool {
    lname.ends_with(".appimage") || crate::probe::is_appimage(src)
}

pub fn unpack(src: &Path, dest: &Path, work: &Path) -> Res<()> {
    fs::create_dir_all(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let mut why: Vec<String> = Vec::new();

    match runtime_extract(src, dest, work) {
        Ok(()) => return Ok(()),
        Err(e) => why.push(e),
    }

    let offsets = squash_offsets(src);
    if offsets.is_empty() {
        why.push("no squashfs image inside the file".to_string());
    }
    for off in offsets.into_iter().take(8) {
        match unsquashfs(src, dest, work, off) {
            Ok(()) => return Ok(()),
            Err(e) => why.push(e),
        }
    }

    Err(why.join("; "))
}

fn runtime_extract(src: &Path, dest: &Path, work: &Path) -> Res<()> {
    let dir = work.join("appimage-run");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let bin = dir.join(src.file_name().unwrap_or_else(|| std::ffi::OsStr::new("app.AppImage")));
    fs::copy(src, &bin).map_err(|e| format!("cannot copy the AppImage: {e}"))?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;

    let out = Command::new(&bin)
        .arg("--appimage-extract")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run the AppImage runtime: {e}"))?;

    let root = dir.join("squashfs-root");
    if !out.status.success() || !root.is_dir() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.trim().lines().last().unwrap_or("the runtime gave no reason");
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("the AppImage runtime did not extract it ({last})"));
    }
    move_into(&root, dest)?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

fn unsquashfs(src: &Path, dest: &Path, work: &Path, off: u64) -> Res<()> {
    let tmp = work.join(format!("squash-{off}"));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;

    let out = Command::new("unsquashfs")
        .args([
            "-no-progress",
            "-o",
            &off.to_string(),
            "-d",
            &tmp.to_string_lossy(),
            &src.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .output();

    let out = match out {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(if e.kind() == std::io::ErrorKind::NotFound {
                "unsquashfs is not installed".to_string()
            } else {
                format!("cannot run unsquashfs: {e}")
            });
        }
    };

    let filled = fs::read_dir(&tmp).map(|mut r| r.next().is_some()).unwrap_or(false);
    if out.status.success() && filled {
        move_into(&tmp, dest)?;
        let _ = fs::remove_dir_all(&tmp);
        return Ok(());
    }

    let _ = fs::remove_dir_all(&tmp);
    let err = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "unsquashfs at offset {off}: {}",
        err.trim().lines().last().unwrap_or("nothing was extracted")
    ))
}

fn move_into(from: &Path, to: &Path) -> Res<()> {
    fs::create_dir_all(to).map_err(|e| format!("cannot create {}: {e}", to.display()))?;
    for e in fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        let target = to.join(e.file_name());
        let p = e.path();
        if fs::rename(&p, &target).is_ok() {
            continue;
        }
        if p.is_dir() {
            crate::fsutil::copy_tree(&p, &target)?;
        } else {
            crate::fsutil::copy_any(&p, &target)?;
        }
    }
    Ok(())
}

fn squash_offsets(src: &Path) -> Vec<u64> {
    const MAGIC: &[u8] = b"hsqs";
    let mut out: Vec<u64> = Vec::new();
    let Ok(file) = fs::File::open(src) else { return out };
    let mut r = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buf = vec![0u8; 1 << 20];
    let mut tail: Vec<u8> = Vec::new();
    let mut base: u64 = 0;

    loop {
        let Ok(n) = r.read(&mut buf) else { break };
        if n == 0 {
            break;
        }
        let mut chunk = Vec::with_capacity(tail.len() + n);
        chunk.extend_from_slice(&tail);
        chunk.extend_from_slice(&buf[..n]);
        let start = base.saturating_sub(tail.len() as u64);
        for (i, w) in chunk.windows(MAGIC.len()).enumerate() {
            if w == MAGIC {
                let off = start + i as u64;
                if !out.contains(&off) && valid_superblock(src, off) {
                    out.push(off);
                }
            }
        }
        if out.len() >= 8 {
            break;
        }
        base += n as u64;
        let keep = chunk.len().saturating_sub(MAGIC.len() - 1);
        tail = chunk[keep..].to_vec();
    }
    out
}

fn valid_superblock(src: &Path, off: u64) -> bool {
    let Ok(mut f) = fs::File::open(src) else { return false };
    if f.seek(SeekFrom::Start(off)).is_err() {
        return false;
    }
    let mut b = [0u8; 96];
    if f.read_exact(&mut b).is_err() || &b[0..4] != b"hsqs" {
        return false;
    }
    let inodes = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let block_size = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
    let major = u16::from_le_bytes([b[28], b[29]]);
    let minor = u16::from_le_bytes([b[30], b[31]]);
    inodes > 0
        && major == 4
        && minor == 0
        && block_size.is_power_of_two()
        && (4096..=1_048_576).contains(&block_size)
}
