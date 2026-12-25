//! The service binary as a child process on ports that the test keeps reserved.
//!
//! Only the service's own `listening` record says that it listens. A bare TCP connect does not: a
//! port that a test picks and releases can still be held for a moment by something else, for example
//! by a copy of the test's listener in a child process that another test is starting.

use std::io::{BufRead as _, BufReader};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use tokio::net::TcpSocket;

const START_LIMIT: Duration = Duration::from_secs(20);

/// A listening service. The process is killed on drop.
pub(crate) struct ServiceProcess {
    child: Child,
    lines: Receiver<String>,
    _reserved: Vec<TcpSocket>,
    /// Every standard output line that was read so far.
    seen: Vec<String>,
    pub(crate) admin_port: u16,
    /// Present only when the service bound the receipt listener.
    pub(crate) receipt_port: Option<u16>,
}

/// Reserves a free loopback port: the socket is bound and never listens, so nobody else gets the port
/// and nothing answers on it. `SO_REUSEADDR` on both sides lets the service bind it on Linux.
fn reserve_port() -> std::io::Result<(TcpSocket, SocketAddr)> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    let address = socket.local_addr()?;
    Ok((socket, address))
}

impl Drop for ServiceProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            for line in self.output() {
                eprintln!("service: {line}");
            }
        }
    }
}

impl ServiceProcess {
    /// Starts the service on two reserved ports, with `environment` on top, and waits until it
    /// listens. A process that exits first is an error at once, with its status.
    pub(crate) fn start(blob_root: &Path, environment: &[(&str, String)]) -> Result<Self, String> {
        let reserve = || reserve_port().map_err(|error| format!("reserve a port: {error}"));
        let (admin, admin_address) = reserve()?;
        let (receipt, receipt_address) = reserve()?;
        let mut reserved = vec![admin, receipt];
        if !cfg!(target_os = "linux") {
            // BSD refuses a second bind of the same address even with `SO_REUSEADDR`.
            reserved.clear();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_ratatoskr-chatgpt-archive"))
            .env(
                "RATATOSKR__ADMIN__LISTEN_ADDRESS",
                admin_address.to_string(),
            )
            .env(
                "RATATOSKR__RECEIPT__LISTEN_ADDRESS",
                receipt_address.to_string(),
            )
            .env("RATATOSKR__STORAGE__BLOB_ROOT", blob_root)
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| format!("spawn: {error}"))?;
        let stdout = child.stdout.take().ok_or("stdout was not piped")?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // Keep reading without a receiver, so that a full pipe never blocks the service.
                let _ = sender.send(line);
            }
        });
        let mut service = Self {
            child,
            lines,
            _reserved: reserved,
            seen: Vec::new(),
            admin_port: 0,
            receipt_port: None,
        };
        service.wait_until_listening()?;
        Ok(service)
    }

    fn wait_until_listening(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + START_LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("no `listening` record within {START_LIMIT:?}"));
                }
                // The output closes when the process ends.
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self
                        .child
                        .wait()
                        .map_err(|error| format!("wait: {error}"))?;
                    return Err(format!("the service exited before it listened: {status}"));
                }
            };
            let fields = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|record| record.get("fields").cloned())
                .unwrap_or_default();
            self.seen.push(line);
            if fields.get("message").and_then(|value| value.as_str()) == Some("listening") {
                self.admin_port = port_of(&fields, "address")?.ok_or("no operator address")?;
                self.receipt_port = port_of(&fields, "receipt_address")?;
                return Ok(());
            }
        }
    }

    /// Stops the process as systemd does and returns its exit code, or `None` when it does not end.
    pub(crate) fn stop(&mut self) -> Option<i32> {
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        if !sent.is_ok_and(|status| status.success()) {
            return None;
        }
        let deadline = Instant::now() + START_LIMIT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Every standard output line that the service wrote until now.
    pub(crate) fn output(&mut self) -> &[String] {
        self.seen.extend(self.lines.try_iter());
        &self.seen
    }
}

fn port_of(fields: &serde_json::Value, name: &str) -> Result<Option<u16>, String> {
    let Some(value) = fields.get(name).and_then(|value| value.as_str()) else {
        return Ok(None);
    };
    let address = value
        .parse::<SocketAddr>()
        .map_err(|error| format!("`{name}` is no address: {error}"))?;
    Ok(Some(address.port()))
}
