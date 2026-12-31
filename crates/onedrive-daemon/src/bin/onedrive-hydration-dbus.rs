//! Session-bus control service: owns `io.github.franzjeger.OneDriveHydration`
//! and translates between D-Bus and the daemon's owner-only control socket.
//! See the `dbus` module for the interface and the reasoning.

use onedrive_hydration_daemon::auth_state;
use onedrive_hydration_daemon::dbus::{
    publish_credential, publish_desktop, publish_state, watch_credential, watch_daemon,
    ControlSurface, BUS_NAME, OBJECT_PATH,
};
use onedrive_hydration_daemon::runtime_socket;
use std::io;
use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "usage:\n  onedrive-hydration-dbus [--socket <path>] [--client-id <public-client-id>]"
    );
    std::process::exit(2)
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut socket = None;
    let mut client_id = None;
    while let Some(arg) = args.next() {
        if arg == "--socket" {
            socket = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())));
        } else if arg == "--client-id" {
            client_id = Some(args.next().unwrap_or_else(|| usage()));
        } else {
            usage();
        }
    }
    let socket = socket
        .map(Ok)
        .unwrap_or_else(|| runtime_socket("onedrive-hydration.ctl"))?;

    // The gate `Evict` holds callers to: the same uid that owns the control
    // socket, which is the uid this service runs as.
    let owner = rustix::process::geteuid().as_raw();
    let mut surface = ControlSurface::new(socket.clone(), Some(owner));
    if let Some(client_id) = client_id {
        surface = surface.with_enrollment(client_id);
    }
    let desktop_wakeup = surface.wakeup();
    let connection = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.serve_at(OBJECT_PATH, surface))
        .and_then(|b| b.build())
        .map_err(|e| io::Error::other(format!("could not join the session bus: {e}")))?;
    // Requested after the object is served so no caller can resolve the name
    // to a connection with nothing behind it — and requested with DoNotQueue,
    // *not* through the builder: the builder requests with no flags on this
    // zbus, so a second copy of this service would queue for the name and
    // then run forever believing it serves, while owning nothing. Measured,
    // not guessed. Two watchers and a ghost service is strictly worse than
    // telling the user the service is already running.
    connection
        .request_name_with_flags(BUS_NAME, zbus::fdo::RequestNameFlags::DoNotQueue.into())
        .map_err(|e| match e {
            zbus::Error::NameTaken => io::Error::other(format!(
                "{BUS_NAME} is already owned on the session bus; \
                 is another onedrive-hydration-dbus running?"
            )),
            e => io::Error::other(format!("could not own {BUS_NAME}: {e}")),
        })?;
    let iface = connection
        .object_server()
        .interface::<_, ControlSurface>(OBJECT_PATH)
        .map_err(io::Error::other)?;
    let bus_alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let desktop_iface = connection
            .object_server()
            .interface::<_, ControlSurface>(OBJECT_PATH)
            .map_err(io::Error::other)?;
        let desktop_socket = socket.clone();
        let desktop_bus_alive = std::sync::Arc::clone(&bus_alive);
        std::thread::spawn(move || {
            while desktop_bus_alive.load(std::sync::atomic::Ordering::Acquire) {
                let mut state =
                    onedrive_hydration_daemon::control_request(&desktop_socket, "desktop")
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .filter(|v| v.get("version").and_then(|v| v.as_u64()) == Some(1))
                        .unwrap_or_else(|| serde_json::json!({"available": false}));
                if state.get("version").is_some() {
                    state["available"] = true.into();
                    if let Ok(bytes) = std::fs::read(desktop_socket.with_extension("profile.json"))
                    {
                        if let Ok(profile) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                            state["account"] = profile;
                        }
                    }
                }
                if let Err(e) = publish_desktop(&desktop_iface, state.to_string()) {
                    eprintln!("onedrive-hydration-dbus: could not publish desktop state: {e}");
                    if matches!(e, zbus::Error::InputOutput(_)) {
                        desktop_bus_alive.store(false, std::sync::atomic::Ordering::Release);
                        break;
                    }
                }
                desktop_wakeup.wait_timeout(std::time::Duration::from_secs(2));
            }
        });
    }
    let auth_socket = auth_state::auth_socket(&socket);
    eprintln!(
        "onedrive-hydration-dbus: serving {BUS_NAME} at {OBJECT_PATH}, watching {} and {}",
        socket.display(),
        auth_socket.display()
    );
    {
        let iface = connection
            .object_server()
            .interface::<_, ControlSurface>(OBJECT_PATH)
            .map_err(io::Error::other)?;
        let cred_bus_alive = std::sync::Arc::clone(&bus_alive);
        std::thread::spawn(move || {
            watch_credential(
                &auth_socket,
                &mut |credential| {
                    if let Err(e) = publish_credential(&iface, credential) {
                        eprintln!(
                            "onedrive-hydration-dbus: could not publish a credential change: {e}"
                        );
                        if matches!(e, zbus::Error::InputOutput(_)) {
                            cred_bus_alive.store(false, std::sync::atomic::Ordering::Release);
                        }
                    }
                },
                &mut std::thread::sleep,
                &mut || cred_bus_alive.load(std::sync::atomic::Ordering::Acquire),
            );
        });
    }

    let main_bus_alive = std::sync::Arc::clone(&bus_alive);
    watch_daemon(
        &socket,
        &mut |state| {
            if let Err(e) = publish_state(&iface, state) {
                eprintln!("onedrive-hydration-dbus: could not publish a state change: {e}");
                if matches!(e, zbus::Error::InputOutput(_)) {
                    main_bus_alive.store(false, std::sync::atomic::Ordering::Release);
                }
            }
        },
        &mut std::thread::sleep,
        &mut || main_bus_alive.load(std::sync::atomic::Ordering::Acquire),
    );
    Ok(())
}
