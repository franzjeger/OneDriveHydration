use onedrive_hydration_daemon::auth_state;
use onedrive_hydration_daemon::{control_request, control_request_with_timeout, runtime_socket};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage:\n  \
         onedrive-hydrationctl [--socket <path>] status\n  \
         onedrive-hydrationctl [--socket <path>] evict <relative-path>\n  \
         onedrive-hydrationctl [--socket <path>] pin <relative-path>\n  \
         onedrive-hydrationctl [--socket <path>] unpin <relative-path>\n  \
         onedrive-hydrationctl [--socket <path>] pending <relative-dir>\n  \
         onedrive-hydrationctl [--socket <path>] sharepoint list [--json]\n  \
         onedrive-hydrationctl [--socket <path>] sharepoint sites [query] [--json]\n  \
         onedrive-hydrationctl [--socket <path>] sharepoint drives <site-id> [--json]\n  \
         onedrive-hydrationctl [--socket <path>] sharepoint add <site-id> <drive-id> [folder-name]\n  \
         onedrive-hydrationctl [--socket <path>] sharepoint remove <drive-id>\n  \
         onedrive-hydrationctl hydrate <path>\n  \
         onedrive-hydrationctl setup"
    );
    std::process::exit(2)
}

const PLASMOID_WIZARD_REL: &str =
    "plasmoid/io.github.franzjeger.OneDriveHydration/contents/ui/SetupWizard.qml";

fn setup_wizard_candidates(
    exe: &std::path::Path,
    xdg_data_home: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(data_home) = xdg_data_home.filter(|p| p.is_absolute()) {
        out.push(data_home.join(
            "plasma/plasmoids/io.github.franzjeger.OneDriveHydration/contents/ui/SetupWizard.qml",
        ));
    } else if let Some(h) = home.filter(|p| p.is_absolute()) {
        out.push(
            h.join(".local/share/plasma/plasmoids/io.github.franzjeger.OneDriveHydration/contents/ui/SetupWizard.qml"),
        );
    }
    if let Some(bin_dir) = exe.parent() {
        // Release tarball layout (`<prefix>/bin/onedrive-hydrationctl` ->
        // `<prefix>/share/onedrive-hydration/packaging/...`).
        out.push(
            bin_dir
                .join("../share/onedrive-hydration/packaging")
                .join(PLASMOID_WIZARD_REL),
        );
        // Workspace build layout (`<repo>/target/{debug,release}/onedrive-hydrationctl` ->
        // `<repo>/packaging/...`).
        out.push(bin_dir.join("../../packaging").join(PLASMOID_WIZARD_REL));
    }
    out.push(
        PathBuf::from("/usr/local/share/onedrive-hydration/packaging").join(PLASMOID_WIZARD_REL),
    );
    out.push(PathBuf::from("/usr/share/onedrive-hydration/packaging").join(PLASMOID_WIZARD_REL));
    out
}

fn resolve_setup_wizard_qml(
    exe: &std::path::Path,
    xdg_data_home: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> Option<PathBuf> {
    setup_wizard_candidates(exe, xdg_data_home, home)
        .into_iter()
        .find(|p| p.is_file())
}

/// What the arguments asked for.
///
/// `status`/`evict`/`pin`/`unpin`/`pending` are lines the daemon answers — the
/// paths are relative to the sync root, which is where the daemon resolves and
/// confines them (`pending <dir>` lists the dehydrated files under a directory,
/// which a caller then hydrates one at a time). `hydrate` is the exception:
/// hydration happens by *reading* the file,
/// and that read must run in a process that is neither the daemon (which serves
/// the bytes) nor the helper (which answers the pre-content event) — §6a-ter. So
/// it never becomes a daemon line; this process does the read itself, and takes
/// a real filesystem path because it opens it directly.
#[derive(Debug, PartialEq, Eq)]
enum SharePointAction {
    List {
        json: bool,
    },
    Sites {
        query: Option<String>,
        json: bool,
    },
    Drives {
        site_id: String,
        json: bool,
    },
    Add {
        site_id: String,
        drive_id: String,
        folder_name: Option<String>,
    },
    Remove {
        drive_id: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Forward(String),
    SharePoint(SharePointAction),
    Hydrate(String),
    Setup,
    Usage,
}

fn parse(positional: &[String]) -> Action {
    if positional.first().map(String::as_str) == Some("sharepoint") {
        let mut json = false;
        let rest: Vec<&str> = positional[1..]
            .iter()
            .filter_map(|arg| {
                if arg == "--json" {
                    json = true;
                    None
                } else {
                    Some(arg.as_str())
                }
            })
            .collect();
        return match rest.as_slice() {
            ["list"] => Action::SharePoint(SharePointAction::List { json }),
            ["sites"] => Action::SharePoint(SharePointAction::Sites { query: None, json }),
            ["sites", query] if !query.is_empty() => Action::SharePoint(SharePointAction::Sites {
                query: Some((*query).to_owned()),
                json,
            }),
            ["drives", site_id] if !site_id.is_empty() => {
                Action::SharePoint(SharePointAction::Drives {
                    site_id: (*site_id).to_owned(),
                    json,
                })
            }
            ["add", site_id, drive_id] if !site_id.is_empty() && !drive_id.is_empty() && !json => {
                Action::SharePoint(SharePointAction::Add {
                    site_id: (*site_id).to_owned(),
                    drive_id: (*drive_id).to_owned(),
                    folder_name: None,
                })
            }
            ["add", site_id, drive_id, folder_name]
                if !site_id.is_empty()
                    && !drive_id.is_empty()
                    && !folder_name.is_empty()
                    && !json =>
            {
                Action::SharePoint(SharePointAction::Add {
                    site_id: (*site_id).to_owned(),
                    drive_id: (*drive_id).to_owned(),
                    folder_name: Some((*folder_name).to_owned()),
                })
            }
            ["remove", drive_id] if !drive_id.is_empty() && !json => {
                Action::SharePoint(SharePointAction::Remove {
                    drive_id: (*drive_id).to_owned(),
                })
            }
            _ => Action::Usage,
        };
    }
    match positional {
        [verb] if verb == "status" => Action::Forward("status".to_owned()),
        [verb, path] if verb == "evict" && !path.is_empty() => {
            Action::Forward(format!("evict {path}"))
        }
        [verb, path]
            if (verb == "pin" || verb == "unpin" || verb == "pending") && !path.is_empty() =>
        {
            Action::Forward(format!("{verb} {path}"))
        }
        [verb, path] if verb == "hydrate" && !path.is_empty() => Action::Hydrate(path.clone()),
        [verb] if verb == "setup" => Action::Setup,
        _ => Action::Usage,
    }
}

fn run_sharepoint(socket: &std::path::Path, action: SharePointAction) -> io::Result<()> {
    match action {
        SharePointAction::List { json } => {
            let reply =
                control_request_with_timeout(socket, "sharepoint_list", Duration::from_secs(30))?;
            if reply.starts_with("error:") {
                eprintln!("{reply}");
                std::process::exit(1);
            }
            if json {
                println!("{reply}");
                return Ok(());
            }
            let libs: Vec<serde_json::Value> = serde_json::from_str(&reply)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if libs.is_empty() {
                println!("No SharePoint libraries are currently synced.");
                println!("Browse sites with: onedrive-hydrationctl sharepoint sites");
                return Ok(());
            }
            for lib in libs {
                let folder = lib["folder_name"].as_str().unwrap_or("");
                let site = lib["site_name"].as_str().unwrap_or("");
                let drive = lib["drive_name"].as_str().unwrap_or("");
                let drive_id = lib["drive_id"].as_str().unwrap_or("");
                println!("SharePoint/{folder}\t({site} / {drive})\tdrive_id={drive_id}");
            }
            Ok(())
        }
        SharePointAction::Sites { query, json } => {
            let cmd = match query {
                Some(q) => format!("sharepoint_sites {q}"),
                None => "sharepoint_sites".to_owned(),
            };
            let reply = control_request_with_timeout(socket, &cmd, Duration::from_secs(30))?;
            if reply.starts_with("error:") {
                eprintln!("{reply}");
                std::process::exit(1);
            }
            if json {
                println!("{reply}");
                return Ok(());
            }
            let sites: Vec<serde_json::Value> = serde_json::from_str(&reply)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if sites.is_empty() {
                println!("No SharePoint sites found.");
                return Ok(());
            }
            for site in sites {
                let name = site["display_name"].as_str().unwrap_or("");
                let id = site["id"].as_str().unwrap_or("");
                let url = site["web_url"].as_str().unwrap_or("");
                println!("{name}\t{id}\t{url}");
            }
            Ok(())
        }
        SharePointAction::Drives { site_id, json } => {
            let reply = control_request_with_timeout(
                socket,
                &format!("sharepoint_drives {site_id}"),
                Duration::from_secs(30),
            )?;
            if reply.starts_with("error:") {
                eprintln!("{reply}");
                std::process::exit(1);
            }
            if json {
                println!("{reply}");
                return Ok(());
            }
            let drives: Vec<serde_json::Value> = serde_json::from_str(&reply)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if drives.is_empty() {
                println!("No document libraries found on this SharePoint site.");
                return Ok(());
            }
            for drive in drives {
                let name = drive["name"].as_str().unwrap_or("");
                let id = drive["id"].as_str().unwrap_or("");
                let url = drive["web_url"].as_str().unwrap_or("");
                println!("{name}\t{id}\t{url}");
            }
            Ok(())
        }
        SharePointAction::Add {
            site_id,
            drive_id,
            folder_name,
        } => {
            let payload = serde_json::json!({
                "site_id": site_id,
                "drive_id": drive_id,
                "folder_name": folder_name,
            })
            .to_string();
            let reply = control_request_with_timeout(
                socket,
                &format!("sharepoint_add {payload}"),
                Duration::from_secs(30),
            )?;
            if reply.starts_with("error:") {
                eprintln!("{reply}");
                std::process::exit(1);
            }
            let added: serde_json::Value = serde_json::from_str(&reply)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let folder = added["folder_name"].as_str().unwrap_or("");
            let site = added["site_name"].as_str().unwrap_or("");
            let drive = added["drive_name"].as_str().unwrap_or("");
            println!("Added SharePoint library '{site} / {drive}' -> SharePoint/{folder}");
            Ok(())
        }
        SharePointAction::Remove { drive_id } => {
            let reply = control_request_with_timeout(
                socket,
                &format!("sharepoint_remove {drive_id}"),
                Duration::from_secs(60),
            )?;
            if reply.starts_with("error:") {
                eprintln!("{reply}");
                std::process::exit(1);
            }
            let summary: serde_json::Value = serde_json::from_str(&reply)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let folder = summary["folder_name"].as_str().unwrap_or("");
            let removed = summary["placeholders_removed"].as_u64().unwrap_or(0);
            let kept = summary["local_files_kept"].as_u64().unwrap_or(0);
            println!(
                "Disconnected SharePoint/{folder} ({removed} online-only placeholder(s) removed, \
                 {kept} local file(s) kept; nothing deleted in SharePoint)."
            );
            Ok(())
        }
    }
}

/// Pull a placeholder's content down by reading it from 0 to EOF, and report the
/// disk it brought resident.
///
/// A plain sequential read is what fills a placeholder on this mount: the helper
/// answers each pre-content event from the sync daemon and widens the fetch by
/// `READAHEAD`, so reading to EOF covers the whole object and clears the mark.
/// Doing it here — in a process that is neither the daemon nor the helper — is
/// the deadlock-safe third party §6a-ter requires. Never `mmap`: that would
/// demand the whole object inside one held event.
///
/// The number reported is a measured `st_blocks` delta, never the read `count`:
/// §8d says a short read still hydrates the whole object, so the bytes that
/// became resident are the disk that appeared, not what any one `read` returned.
/// An already-resident file therefore reports `0`.
fn hydrate(path: &str) -> io::Result<u64> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // Open once without following symlinks and verify regular file on the open
    // descriptor, preventing FIFO hangs, symlink escapes, and inode TOCTOU.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let before_meta = file.metadata()?;
    if !before_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to hydrate a non-regular file",
        ));
    }
    let before = before_meta.blocks().saturating_mul(512);

    // READAHEAD-sized blocks: large enough not to make a syscall per page, and it
    // does not change how much the helper fetches per event either way.
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => break,
            _ => continue,
        }
    }
    let after = file.metadata()?.blocks().saturating_mul(512);
    Ok(after.saturating_sub(before))
}

fn main() -> io::Result<()> {
    // SAFETY: Restoring default `SIGPIPE` disposition at single-threaded process startup.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };

    let mut args = std::env::args().skip(1);
    let mut socket = None;
    let mut positional = Vec::new();
    let mut literal_only = false;
    while let Some(arg) = args.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg == "--socket" {
            socket = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())));
        } else {
            positional.push(arg);
        }
    }

    let mut is_setup = false;
    let command = match parse(&positional) {
        Action::Forward(c) => c,
        Action::SharePoint(sp_action) => {
            let socket = socket
                .map(Ok)
                .unwrap_or_else(|| runtime_socket("onedrive-hydration.ctl"))?;
            return run_sharepoint(&socket, sp_action);
        }
        Action::Hydrate(path) => {
            // Never forwarded — the read is the whole point, and it happens here.
            return match hydrate(&path) {
                Ok(bytes) => {
                    println!("hydrated {bytes} bytes");
                    Ok(())
                }
                Err(e) => {
                    println!("error: {e}");
                    std::process::exit(1);
                }
            };
        }
        Action::Setup => {
            is_setup = true;
            "status".to_owned()
        }
        Action::Usage => usage(),
    };

    if is_setup {
        let exe = std::env::current_exe()?;
        let xdg = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let Some(script) = resolve_setup_wizard_qml(&exe, xdg.as_deref(), home.as_deref()) else {
            eprintln!(
                "error: SetupWizard.qml could not be found under installed plasmoid or packaging paths"
            );
            std::process::exit(1);
        };
        let qml_runner = ["/usr/lib/qt6/bin/qml", "/usr/bin/qml6", "qml6"]
            .into_iter()
            .find(|bin| {
                let p = std::path::Path::new(bin);
                if p.is_absolute() {
                    p.is_file()
                } else {
                    std::process::Command::new(bin)
                        .arg("--version")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                }
            })
            .unwrap_or("qml6");
        let status = std::process::Command::new(qml_runner)
            .arg(&script)
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }

    let socket = socket
        .map(Ok)
        .unwrap_or_else(|| runtime_socket("onedrive-hydration.ctl"))?;
    let reply = control_request(&socket, &command)?;
    println!("{reply}");
    if command == "status" {
        // The sign-in state lives on the daemon's second socket, next to
        // the control socket, because the credential is product knowledge
        // the framework's status verb cannot answer. A daemon built before
        // that socket existed still answers everything above, so its
        // absence is reported with what actually happened rather than
        // being papered over or spelled as failure.
        match control_request(&auth_state::auth_socket(&socket), "status") {
            Ok(line) => println!("{line}"),
            Err(e) => println!(
                "sign-in: unknown — the sign-in state socket did not answer ({e}); \
                 the daemon is stopped or predates it"
            ),
        }
    }
    if reply.starts_with("error:") || reply.starts_with("unknown command:") {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// `pin`/`unpin` forward verbatim, exactly like `evict`, spaces and all — the
    /// daemon splits on the first space, so a path with spaces must arrive whole.
    #[test]
    fn pin_and_unpin_forward_verbatim() {
        assert_eq!(
            parse(&v(&["pin", "Photos/report final.raw"])),
            Action::Forward("pin Photos/report final.raw".to_owned())
        );
        assert_eq!(
            parse(&v(&["unpin", "Photos"])),
            Action::Forward("unpin Photos".to_owned())
        );
        assert_eq!(
            parse(&v(&["evict", "a/b.bin"])),
            Action::Forward("evict a/b.bin".to_owned())
        );
        // `pending` forwards too — it is a daemon-answered query, not a local read.
        assert_eq!(
            parse(&v(&["pending", "Photos"])),
            Action::Forward("pending Photos".to_owned())
        );
    }

    /// The crux: `hydrate` is handled *in this process*, not turned into a daemon
    /// line. A regression that forwarded it would put the triggering read on the
    /// daemon — the ninth disguise of §6a-ter.
    #[test]
    fn hydrate_is_handled_locally_never_forwarded() {
        assert_eq!(
            parse(&v(&["hydrate", "Photos/big.raw"])),
            Action::Hydrate("Photos/big.raw".to_owned())
        );
    }

    /// An empty path, an unknown verb, or the wrong arity is a usage error, not a
    /// half-formed command sent to the daemon.
    #[test]
    fn malformed_invocations_are_usage() {
        assert_eq!(parse(&v(&["pin"])), Action::Usage);
        assert_eq!(parse(&v(&["pin", ""])), Action::Usage);
        assert_eq!(parse(&v(&["hydrate", ""])), Action::Usage);
        assert_eq!(parse(&v(&["frobnicate", "x"])), Action::Usage);
        assert_eq!(parse(&v(&["status", "extra"])), Action::Usage);
    }

    /// Reading an already-resident file hydrates nothing and reports `0` — the
    /// st_blocks delta, not the bytes read.
    #[test]
    fn hydrating_a_plain_file_reports_zero() {
        let dir = std::env::temp_dir().join(format!("kod-hydrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("resident.bin");
        std::fs::write(&p, vec![7u8; 200 * 1024]).unwrap();
        let out = hydrate(p.to_str().unwrap()).unwrap();
        assert_eq!(out, 0, "a fully-resident file should report no new disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sharepoint_subcommands_parse_cleanly() {
        assert_eq!(
            parse(&v(&["sharepoint", "list"])),
            Action::SharePoint(SharePointAction::List { json: false })
        );
        assert_eq!(
            parse(&v(&["sharepoint", "list", "--json"])),
            Action::SharePoint(SharePointAction::List { json: true })
        );
        assert_eq!(
            parse(&v(&["sharepoint", "sites"])),
            Action::SharePoint(SharePointAction::Sites {
                query: None,
                json: false,
            })
        );
        assert_eq!(
            parse(&v(&["sharepoint", "sites", "Engineering"])),
            Action::SharePoint(SharePointAction::Sites {
                query: Some("Engineering".into()),
                json: false,
            })
        );
        assert_eq!(
            parse(&v(&["sharepoint", "drives", "contoso.sharepoint.com,1,2"])),
            Action::SharePoint(SharePointAction::Drives {
                site_id: "contoso.sharepoint.com,1,2".into(),
                json: false,
            })
        );
        assert_eq!(
            parse(&v(&[
                "sharepoint",
                "add",
                "contoso.sharepoint.com,1,2",
                "b!sp-1",
                "Team Docs"
            ])),
            Action::SharePoint(SharePointAction::Add {
                site_id: "contoso.sharepoint.com,1,2".into(),
                drive_id: "b!sp-1".into(),
                folder_name: Some("Team Docs".into()),
            })
        );
        assert_eq!(
            parse(&v(&["sharepoint", "remove", "b!sp-1"])),
            Action::SharePoint(SharePointAction::Remove {
                drive_id: "b!sp-1".into(),
            })
        );
        assert_eq!(parse(&v(&["sharepoint"])), Action::Usage);
        assert_eq!(
            parse(&v(&["sharepoint", "add", "only-site"])),
            Action::Usage
        );
    }

    #[test]
    fn setup_wizard_resolves_workspace_and_release_layouts() {
        let tmp = std::env::temp_dir().join(format!("kod-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        // 1. Release prefix layout: <prefix>/bin/onedrive-hydrationctl
        let prefix = tmp.join("rel");
        let rel_exe = prefix.join("bin/onedrive-hydrationctl");
        let rel_qml = prefix
            .join("share/onedrive-hydration/packaging")
            .join(PLASMOID_WIZARD_REL);
        std::fs::create_dir_all(rel_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(rel_qml.parent().unwrap()).unwrap();
        std::fs::write(&rel_exe, "").unwrap();
        std::fs::write(&rel_qml, "Item {}\n").unwrap();
        assert!(resolve_setup_wizard_qml(&rel_exe, None, None).is_some());

        // 2. Cargo workspace layout: <repo>/target/debug/onedrive-hydrationctl
        let repo = tmp.join("repo");
        let dev_exe = repo.join("target/debug/onedrive-hydrationctl");
        let dev_qml = repo.join("packaging").join(PLASMOID_WIZARD_REL);
        std::fs::create_dir_all(dev_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dev_qml.parent().unwrap()).unwrap();
        std::fs::write(&dev_exe, "").unwrap();
        std::fs::write(&dev_qml, "Item {}\n").unwrap();
        assert!(resolve_setup_wizard_qml(&dev_exe, None, None).is_some());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
