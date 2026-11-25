#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{Result, bail};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use goxlr_ipc::client::Client;
use goxlr_ipc::clients::ipc::ipc_client::IPCClient;
use goxlr_ipc::clients::ipc::ipc_socket::Socket;
use goxlr_ipc::{DaemonCommand, DaemonRequest, DaemonResponse};
use interprocess::local_socket::tokio::prelude::LocalSocketStream;
use interprocess::local_socket::traits::tokio::Stream;
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ToFsName, ToNsName};
use which::which;

static SOCKET_PATH: &str = "/tmp/goxlr.socket";
static NAMED_PIPE: &str = "@goxlr.socket";
static DAEMON_NAME: &str = "goxlr-daemon";

// The autostart LaunchAgent, and the daemon's own app inside the macOS bundle.
#[cfg(target_os = "macos")]
static LAUNCH_AGENT_LABEL: &str = "com.github.goxlr-on-linux.goxlr-utility";
#[cfg(target_os = "macos")]
static AUDIO_BRIDGE_APP: &str = "GoXLR Audio Bridge.app";

// How long a daemon started as its own process gets to open its socket.
const DAEMON_START_POLL: Duration = Duration::from_millis(100);
const DAEMON_START_POLLS: u32 = 150;

#[tokio::main]
async fn main() -> Result<()> {
    // First thing to do, is check to see if the Daemon is running..
    if !is_daemon_running() {
        launch_daemon()?;

        // Only macOS gets here, elsewhere the launcher has become the daemon or exited for it.
        wait_for_daemon().await?;
    }

    open_ui().await?;
    Ok(())
}

async fn wait_for_daemon() -> Result<()> {
    for _ in 0..DAEMON_START_POLLS {
        if get_connection().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(DAEMON_START_POLL).await;
    }
    bail!("The GoXLR Daemon did not start");
}

async fn get_connection() -> Result<LocalSocketStream> {
    let path = if cfg!(windows) {
        NAMED_PIPE.to_ns_name::<GenericNamespaced>()
    } else {
        SOCKET_PATH.to_fs_name::<GenericFilePath>()
    };

    let path = match path {
        Ok(path) => path,
        Err(e) => {
            bail!("Unable to Process Path {}", e);
        }
    };

    LocalSocketStream::connect(path)
        .await
        .map_err(anyhow::Error::msg)
}

// macOS only draws a menubar item for a process it can match to the one launchd started, and
// exec changes the pid version it matches on. So unlike the other Unix platforms the launcher
// can't become the daemon here, the daemon has to start as its own process.
#[cfg(target_os = "macos")]
fn launch_daemon() -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    // With autostart set up the daemon is launchd's job, which also keeps it supervised.
    let service = format!("gui/{}/{LAUNCH_AGENT_LABEL}", nix::unistd::Uid::current());
    let kickstart = Command::new("/bin/launchctl")
        .args(["kickstart", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if kickstart.is_ok_and(|status| status.success()) {
        return Ok(());
    }

    // Without it, open the daemon's app, so it runs under the identity that has the
    // microphone permission.
    if let Some(bridge) = locate_audio_bridge() {
        let opened = Command::new("/usr/bin/open").arg("-g").arg(bridge).status();
        if opened.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }

    // A bundle without that app only has the plain binary. Its own process group keeps it
    // running after the launcher exits.
    let Some(path) = locate_daemon_binary() else {
        bail!("Unable to Locate GoXLR Daemon Binary");
    };
    Command::new(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn locate_audio_bridge() -> Option<PathBuf> {
    // The launcher sits in Contents/MacOS, the daemon's app in Contents/Helpers.
    let executable = std::env::current_exe().ok()?;
    let bridge = executable
        .parent()?
        .parent()?
        .join("Helpers")
        .join(AUDIO_BRIDGE_APP);
    bridge.exists().then_some(bridge)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_daemon() -> Result<()> {
    use nix::unistd::execve;
    use std::env;
    use std::ffi::CString;

    if let Some(path) = locate_daemon_binary() {
        // Use execve to replace this process with the daemon..
        let c_path = CString::new(path.to_string_lossy().as_bytes())?;
        let c_daemon = CString::new(get_daemon_binary_name())?;
        let c_start_ui = CString::new("--start-ui")?;

        // TO-CONSIDER: Pass all env::args() through to the daemon?
        let c_params = vec![c_daemon, c_start_ui];

        // Copy all environment variables for this into the new process..
        let mut c_env = vec![];
        for (key, value) in env::vars() {
            c_env.push(CString::new(format!("{key}={value}"))?);
        }

        execve::<CString, CString>(&c_path, c_params.as_slice(), c_env.as_slice())?;
    }
    bail!("Unable to Locate GoXLR Daemon Binary");
}

fn is_daemon_running() -> bool {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};

    let process_refresh_kind = ProcessRefreshKind::everything().without_tasks();
    let refresh_kind = RefreshKind::nothing().with_processes(process_refresh_kind);
    let system = System::new_with_specifics(refresh_kind);

    let binding = get_daemon_binary_name();
    let processes = system.processes_by_exact_name(OsStr::new(&binding));

    processes.count() > 0
}

#[cfg(windows)]
fn launch_daemon() -> Result<()> {
    use std::process::{Command, Stdio, exit};

    // Ok, try a simple spawn and exit..
    if let Some(path) = locate_daemon_binary() {
        let mut command = Command::new(&path);
        command.arg("--start-ui");
        command.stdin(Stdio::null());
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());

        if let Some(parent) = path.parent() {
            command.current_dir(parent);
        }

        command.spawn().expect("Unable to Launch Child Process");
        exit(0);
    }

    bail!("Unable to Locate GoXLR Daemon Binary");
}

async fn open_ui() -> Result<()> {
    // We kinda have to hope for the best here..
    let mut usable_connection = None;

    if let Ok(connection) = get_connection().await {
        usable_connection.replace(connection);
    }

    if let Some(connection) = usable_connection {
        let socket: Socket<DaemonResponse, DaemonRequest> = Socket::new(connection);
        let mut client = IPCClient::new(socket);
        client
            .send(DaemonRequest::Daemon(DaemonCommand::Activate))
            .await?;
        return Ok(());
    }
    bail!("Unable to make a connection with the Daemon");
}

fn locate_daemon_binary() -> Option<PathBuf> {
    let mut binary_path = None;
    let bin_name = get_daemon_binary_name();

    // There are three possible places to check for this, the CWD, the binary WD, and $PATH
    let cwd = std::env::current_dir().unwrap().join(bin_name.clone());
    if cwd.exists() {
        binary_path.replace(cwd);
    }

    if binary_path.is_none()
        && let Some(parent) = std::env::current_exe().unwrap().parent()
    {
        let bin = parent.join(bin_name.clone());
        if bin.exists() {
            binary_path.replace(bin);
        }
    }

    if binary_path.is_none() {
        // Try and locate the binary on $PATH
        if let Ok(path) = which(bin_name) {
            binary_path.replace(path);
        }
    }

    binary_path
}

fn get_daemon_binary_name() -> String {
    if cfg!(windows) {
        format!("{DAEMON_NAME}.exe")
    } else {
        String::from(DAEMON_NAME)
    }
}
