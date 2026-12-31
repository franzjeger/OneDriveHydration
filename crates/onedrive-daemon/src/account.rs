//! Display metadata from the daemon's existing authenticated Graph session.
use hydration_graph::{GraphHttp, Method, Request, SharedTokenCache, Transport};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

pub fn sample(cache: SharedTokenCache, mount: &Path) -> io::Result<serde_json::Value> {
    let reply = GraphHttp::new(cache).send(&Request::new(
        Method::Get,
        "https://graph.microsoft.com/v1.0/me/drive?$select=id,driveType,name,owner,quota,webUrl",
    ))?;
    if !(200..300).contains(&reply.status) {
        return Err(io::Error::other(format!(
            "Account details returned HTTP {}",
            reply.status
        )));
    }
    let mut value: serde_json::Value = serde_json::from_slice(&reply.body)?;
    let map = value
        .as_object_mut()
        .ok_or_else(|| io::Error::other("Invalid account details"))?;
    map.retain(|key, _| {
        ["id", "driveType", "name", "owner", "quota", "webUrl"].contains(&key.as_str())
    });
    map.insert(
        "updated_at".into(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .into(),
    );
    if let Ok(path) = std::ffi::CString::new(mount.as_os_str().as_bytes()) {
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is NUL-terminated and `stats` is valid writable `statvfs` storage.
        // `statvfs` inspects filesystem capacity; it never opens placeholder data.
        if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } == 0 {
            // SAFETY: `statvfs` returned 0, guaranteeing `stats` is initialized.
            let stats = unsafe { stats.assume_init() };
            map.insert(
                "disk_available".into(),
                stats.f_bavail.saturating_mul(stats.f_frsize).into(),
            );
        }
    }
    Ok(value)
}

pub fn serve(cache: SharedTokenCache, mount: std::path::PathBuf, path: std::path::PathBuf) {
    let mut seq: u64 = 0;
    loop {
        seq = seq.wrapping_add(1);
        let update = || -> io::Result<()> {
            let profile = sample(Arc::clone(&cache), &mount)?;
            let mut tmp_name = path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
            let tmp = path.with_file_name(tmp_name);
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?;
            let write_res = (|| -> io::Result<()> {
                file.write_all(&serde_json::to_vec(&profile)?)?;
                file.sync_all()
            })();
            if let Err(e) = write_res {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            drop(file);
            std::fs::rename(&tmp, &path).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
        };
        if let Err(error) = update() {
            eprintln!("onedrive-hydration: could not refresh account details: {error}");
        }
        std::thread::sleep(std::time::Duration::from_secs(300));
    }
}
