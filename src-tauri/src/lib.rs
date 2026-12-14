mod tray;
mod tunnel;

use std::{
    collections::HashMap,
    io::{self, Write},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use tunnel::{PeerEvent, Problem, Proto, Tunnel, TunnelInfo};

/// Sent to the web view when a share's joiner comes, goes or is refused (`JoinerNotice`).
const JOINER_EVENT: &str = "joiner";

#[derive(Default)]
struct AppState {
    next_id: AtomicU32,
    tunnels: Mutex<HashMap<u32, Tunnel>>,
    /// Set once quitting started: closes and exits then go through.
    quitting: AtomicBool,
    /// This installation's secret, from which joiner keys are derived: see `load_identity`.
    identity: OnceLock<[u8; 32]>,
}

impl AppState {
    fn tunnels(&self) -> MutexGuard<'_, HashMap<u32, Tunnel>> {
        self.tunnels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn identity(&self) -> &[u8; 32] {
        self.identity.get_or_init(rand::random)
    }

    fn new_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn insert(&self, id: u32, tunnel: Tunnel) -> TunnelInfo {
        let info = tunnel.info(id);
        self.tunnels().insert(id, tunnel);
        info
    }
}

/// More trusted relays than anyone would accept by hand: the rest are ignored.
const MAX_TRUSTED_RELAYS: usize = 256;

// Inputs (ports, share code, relay URL) are validated in `tunnel`.
// Errors reach the web view as `Problem`s ({ kind, detail }) that the UI translates.

/// `None` or empty: n0's public relays.
fn relay_of(relay: Option<&str>) -> Result<Option<iroh::RelayUrl>, Problem> {
    relay
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(tunnel::parse_relay)
        .transpose()
}

/// A `PeerEvent` and the share it happened on, for the web view to notify the user.
#[derive(Serialize, Clone)]
struct JoinerNotice {
    id: u32,
    proto: Proto,
    port: u16,
    #[serde(flatten)]
    event: PeerEvent,
}

#[tauri::command]
async fn share(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    proto: Proto,
    port: u16,
    max_peers: usize,
    relay: Option<String>,
) -> Result<TunnelInfo, Problem> {
    let id = state.new_id();
    let on_peer = Arc::new(move |event| {
        let _ = app.emit(JOINER_EVENT, JoinerNotice { id, proto, port, event });
    });
    let tunnel = tunnel::share(proto, port, max_peers, relay_of(relay.as_deref())?, on_peer).await?;
    Ok(state.insert(id, tunnel))
}

#[tauri::command]
async fn join(
    state: tauri::State<'_, AppState>,
    ticket: String,
    local_port: Option<u16>,
    relay: Option<String>,
    // Relays the user chose not to be asked about again (see `unknown_relay`).
    trusted_relays: Option<Vec<String>>,
    // Set once the user accepted the addresses of an `unknown_relay` error.
    confirmed: Option<bool>,
) -> Result<TunnelInfo, Problem> {
    let joined: Vec<_> = state.tunnels().values().filter_map(Tunnel::host).collect();
    let relay = relay_of(relay.as_deref())?;
    // Exact URLs from earlier codes; anything that doesn't parse is just not trusted.
    let trusted: Vec<iroh::RelayUrl> = trusted_relays
        .unwrap_or_default()
        .iter()
        .take(MAX_TRUSTED_RELAYS)
        .filter_map(|url| url.parse().ok())
        .collect();
    let tunnel = tunnel::join(
        &ticket,
        local_port,
        relay,
        &trusted,
        confirmed.unwrap_or(false),
        state.identity(),
        &joined,
    )
    .await?;
    Ok(state.insert(state.new_id(), tunnel))
}

#[tauri::command]
async fn stop(state: tauri::State<'_, AppState>, id: u32) -> Result<(), String> {
    let tunnel = state.tunnels().remove(&id);
    if let Some(tunnel) = tunnel {
        tunnel.stop().await;
    }
    Ok(())
}

#[tauri::command]
fn disconnect(state: tauri::State<'_, AppState>, id: u32, peer: String, ban: bool) {
    if let Some(tunnel) = state.tunnels().get(&id) {
        tunnel.disconnect(&peer, ban);
    }
}

/// The installation's secret, kept in the app's data folder so that joining a share
/// again uses the same key (and a ban holds). Without a usable folder, a random one for
/// this run.
fn load_identity(dir: &Path) -> [u8; 32] {
    let path = dir.join("identity.key");
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(secret) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return secret;
    }
    let secret: [u8; 32] = rand::random();
    let _ = std::fs::create_dir_all(dir).and_then(|()| write_private(&path, &secret));
    secret
}

/// Writes `bytes` to a file only this user can read: another account on the computer
/// could otherwise derive this installation's joiner keys and take its place in a share.
/// On Windows the app data folder is already private to the user.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // `mode` only applies to a new file: an existing one (e.g. unreadable as a key) keeps its own.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(bytes)
}

#[tauri::command]
fn list(state: tauri::State<'_, AppState>) -> Vec<TunnelInfo> {
    let mut infos: Vec<_> = state.tunnels().iter().map(|(id, t)| t.info(*id)).collect();
    infos.sort_by_key(|i| i.id);
    infos
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(AppState::default())
        .manage(tray::TrayMenu::default())
        .setup(|app| {
            if let Ok(dir) = app.path().app_data_dir() {
                let _ = app.state::<AppState>().identity.set(load_identity(&dir));
            }
            tray::setup(app.handle());
            Ok(())
        })
        .on_window_event(tray::on_window_event)
        .invoke_handler(tauri::generate_handler![
            share,
            join,
            stop,
            disconnect,
            list,
            tray::hide,
            tray::quit,
            tray::tray_labels
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(tray::on_run_event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_kept_and_private() {
        let dir = std::env::temp_dir().join(format!("pinhole-identity-{}", rand::random::<u64>()));
        let first = load_identity(&dir);
        assert_eq!(load_identity(&dir), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("identity.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A file that isn't a key is replaced.
        std::fs::write(dir.join("identity.key"), b"short").unwrap();
        assert_ne!(load_identity(&dir), first);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
