use std::fs::File;
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows_sys::Win32::{
    Foundation::{ERROR_ELEVATION_REQUIRED, ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, MIB_TCP_STATE_ESTAB,
        MIB_TCP_STATE_LISTEN, TCP_TABLE_OWNER_PID_ALL,
    },
    Networking::WinSock::AF_INET,
};

use crate::error::LauncherError;

const HTTP_PORT: u16 = 30031;
const WS_PORT: u16 = 30030;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(90);
const HELPER_EXIT_GRACE: Duration = Duration::from_secs(3);
const LOOPBACK: u32 = u32::from_ne_bytes([127, 0, 0, 1]);

#[derive(Default)]
struct ServerSockets {
    http: bool,
    websocket: bool,
    connected: bool,
}

fn server_sockets(
    buffer: &mut Vec<u32>,
    server_pid: Option<u32>,
) -> Result<ServerSockets, LauncherError> {
    loop {
        let mut bytes = (buffer.len() * size_of::<u32>()) as u32;
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut bytes,
                0,
                AF_INET.into(),
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            buffer.resize((bytes as usize).div_ceil(size_of::<u32>()), 0);
            continue;
        }
        if result != NO_ERROR {
            return Err(LauncherError::Launch(format!(
                "Could not check the local server ports: {}",
                io::Error::from_raw_os_error(result as i32)
            )));
        }
        break;
    }

    let offset = offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    let count = buffer[0] as usize;
    if count > (buffer.len() * size_of::<u32>() - offset) / size_of::<MIB_TCPROW_OWNER_PID>() {
        return Err(LauncherError::Launch(
            "Windows returned an incomplete TCP table.".into(),
        ));
    }
    let rows = unsafe {
        std::slice::from_raw_parts(
            buffer
                .as_ptr()
                .byte_add(offset)
                .cast::<MIB_TCPROW_OWNER_PID>(),
            count,
        )
    };
    let mut sockets = ServerSockets::default();
    for row in rows {
        let port = u16::from_be(row.dwLocalPort as u16);
        if (port != HTTP_PORT && port != WS_PORT)
            || (row.dwLocalAddr != LOOPBACK && row.dwLocalAddr != 0)
        {
            continue;
        }
        if row.dwState == MIB_TCP_STATE_LISTEN as u32 {
            if Some(row.dwOwningPid) != server_pid {
                return Err(LauncherError::Launch(format!(
                    "Local port {port} is already in use by process {}. Close the previous session or the app using that port, then retry.",
                    row.dwOwningPid
                )));
            }
            sockets.http |= port == HTTP_PORT;
            sockets.websocket |= port == WS_PORT;
        } else if port == WS_PORT
            && Some(row.dwOwningPid) == server_pid
            && row.dwRemoteAddr == LOOPBACK
            && row.dwState == MIB_TCP_STATE_ESTAB as u32
        {
            sockets.connected = true;
        }
    }
    Ok(sockets)
}

pub fn check_server_ports() -> Result<(), LauncherError> {
    server_sockets(&mut vec![0; 256], None).map(|_| ())
}

struct StartupLog {
    path: PathBuf,
    file: Option<File>,
    started: Instant,
}

impl StartupLog {
    fn open(directory: &Path) -> Self {
        let path = directory.join("launcher-startup.log");
        let file = File::create(&path).ok();
        Self {
            path,
            file,
            started: Instant::now(),
        }
    }

    fn capture(&self, command: &mut Command, include_stdout: bool) {
        if let Some(file) = &self.file {
            if let Ok(stderr) = file.try_clone() {
                command.stderr(stderr);
            }
            if include_stdout {
                if let Ok(stdout) = file.try_clone() {
                    command.stdout(stdout);
                }
            }
        }
    }

    fn record(&self, message: &str) {
        if let Some(mut file) = self.file.as_ref() {
            let _ = writeln!(
                file,
                "[{:.1}s] {message}",
                self.started.elapsed().as_secs_f32()
            );
        }
    }

    fn error(&self, message: String) -> LauncherError {
        self.record(&message);
        if self.file.is_some() {
            LauncherError::Launch(format!("{message}\nDetails are in {}", self.path.display()))
        } else {
            LauncherError::Launch(message)
        }
    }
}

fn stop_owned_server(server: &mut Child) {
    if matches!(server.try_wait(), Ok(None)) && server.kill().is_ok() {
        let _ = server.wait();
    }
}

async fn wait_for_server(
    server: &mut Child,
    table: &mut Vec<u32>,
    log: &StartupLog,
) -> Result<(), LauncherError> {
    let started = Instant::now();
    loop {
        if let Some(status) = server.try_wait()? {
            return Err(log.error(format!(
                "The local server exited during startup ({status})."
            )));
        }
        let sockets = server_sockets(table, Some(server.id()))?;
        if sockets.http && sockets.websocket {
            return Ok(());
        }
        if started.elapsed() >= STARTUP_TIMEOUT {
            return Err(log.error(format!(
                "The local server did not open ports {HTTP_PORT} and {WS_PORT} within {} seconds.",
                STARTUP_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

pub async fn start(
    mut server_command: Command,
    mut helper_command: Command,
    directory: &Path,
) -> Result<(), LauncherError> {
    let mut table = vec![0; 256];
    server_sockets(&mut table, None)?;
    let log = StartupLog::open(directory);
    log.capture(&mut server_command, false);
    log.record("Starting the local server.");
    let mut server = server_command
        .spawn()
        .map_err(|error| log.error(format!("Could not start the local server ({error}).")))?;
    if let Err(error) = wait_for_server(&mut server, &mut table, &log).await {
        stop_owned_server(&mut server);
        return Err(error);
    }

    log.record("The local server is listening. Starting the game helper.");
    log.capture(&mut helper_command, true);
    let mut helper = helper_command.spawn().map_err(|error| {
        stop_owned_server(&mut server);
        if error.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) {
            log.error("This injector build requires administrator rights. Select a release that runs without them.".into())
        } else {
            log.error(format!("Could not start the game helper ({error})."))
        }
    })?;

    let started = Instant::now();
    let mut first_connection = None;
    let mut helper_status = None;
    loop {
        if helper_status.is_none() {
            helper_status = helper.try_wait()?;
            if let Some(status) = helper_status {
                log.record(&format!("The game helper finished with {status}."));
            }
        }
        if let Some(status) = helper_status.filter(|status| !status.success()) {
            if first_connection.is_none() {
                stop_owned_server(&mut server);
            }
            return Err(log.error(format!("The game helper exited with {status}.")));
        }
        if let Some(status) = server.try_wait()? {
            if first_connection.is_some() && status.success() && helper_status.is_some() {
                return Ok(());
            }
            let stage = if first_connection.is_some() {
                "after a client connection ended"
            } else {
                "before a client connection was confirmed"
            };
            let helper_state = helper_status.map_or_else(
                || "is still running".into(),
                |status| format!("finished with {status}"),
            );
            return Err(log.error(format!(
                "The local server exited ({status}) {stage}. The game helper {helper_state}."
            )));
        }
        let connected = server_sockets(&mut table, Some(server.id()))?.connected;
        if connected && first_connection.is_none() {
            first_connection = Some(Instant::now());
            log.record("A client connected to the local server.");
        }
        if let Some(since) = first_connection {
            if helper_status.is_some() || (connected && since.elapsed() >= HELPER_EXIT_GRACE) {
                return Ok(());
            }
        }
        if started.elapsed() >= CLIENT_TIMEOUT {
            if connected {
                return Ok(());
            }
            let helper_state = helper_status.map_or_else(
                || "is still running".into(),
                |status| format!("finished with {status}"),
            );
            return Err(log.error(format!("The local server is running and the game helper {helper_state}. A client connection is still unconfirmed after {} seconds. Startup may still complete.", CLIENT_TIMEOUT.as_secs())));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
