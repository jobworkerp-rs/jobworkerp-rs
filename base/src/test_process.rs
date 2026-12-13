//! Runs a built server binary (all-in-one, grpc-front) as a child process in
//! a temporary directory with Standalone storage, for the integration tests
//! of the binary crates.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub struct ServerProcess {
    child: Child,
    workspace: tempfile::TempDir,
    addr: SocketAddr,
    log_path: PathBuf,
}

impl ServerProcess {
    /// [`Self::start`]s `binary` and waits until its gRPC port accepts
    /// connections.
    pub fn spawn(binary: &Path, envs: &[(&str, &str)]) -> Self {
        let mut process = Self::start(binary, envs);
        process.wait_until_listening();
        process
    }

    /// Starts `binary` with nothing inherited but PATH, so settings of the
    /// developer's shell cannot leak in. Unlike [`Self::spawn`], does not wait
    /// for the port: call [`Self::wait_until_listening`], or wait for a
    /// server expected to fail at startup to exit. `envs` come on top of the
    /// Standalone defaults. A SQLite file in the workspace is the database unless `envs`
    /// sets `MYSQL_URL`: the binary reads SQLite settings first, and a MySQL
    /// build cannot use them.
    pub fn start(binary: &Path, envs: &[(&str, &str)]) -> Self {
        let workspace = tempfile::tempdir().expect("create workspace");
        // The binaries search parent directories for a .env when there is none.
        std::fs::write(workspace.path().join(".env"), "").expect("write empty .env");
        let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let log_path = workspace.path().join("output.log");
        let log = std::fs::File::create(&log_path).expect("create output file");
        let mut command = Command::new(binary);
        command
            .current_dir(workspace.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("STORAGE_TYPE", "Standalone")
            .env("GRPC_ADDR", addr.to_string());
        if !envs.iter().any(|(name, _)| *name == "MYSQL_URL") {
            command.env(
                "SQLITE_URL",
                format!(
                    "sqlite://{}?mode=rwc",
                    workspace.path().join("jobworkerp.sqlite3").display()
                ),
            );
        }
        let child = command
            .env("PLUGINS_RUNNER_DIR", workspace.path().join("plugins"))
            .env("LOG_USE_STDOUT", "true")
            .env("LOG_USE_JSON", "false")
            .env("LOG_FILE_DIR", workspace.path().join("log"))
            .env("RUST_LOG", "info")
            .envs(envs.iter().copied())
            .stdout(Stdio::from(log.try_clone().expect("share output file")))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", binary.display()));
        Self {
            child,
            workspace,
            addr,
            log_path,
        }
    }

    /// Panics if the server exits or does not listen in time.
    pub fn wait_until_listening(&mut self) {
        let started = Instant::now();
        while TcpStream::connect_timeout(&self.addr, POLL_INTERVAL).is_err() {
            if let Some(status) = self.try_wait() {
                panic!("the server exited with {status:?}:\n{}", self.log());
            }
            assert!(
                started.elapsed() < STARTUP_TIMEOUT,
                "the server did not listen on {} within {STARTUP_TIMEOUT:?}:\n{}",
                self.addr,
                self.log()
            );
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    /// Sends a signal by name (e.g. "TERM") with the system `kill`.
    pub fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -{name} failed");
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("poll the server")
    }

    /// The exit status, or None if the process still runs after `timeout`.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.try_wait() {
                return Some(status);
            }
            if started.elapsed() >= timeout {
                return None;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Everything the process wrote to stdout and stderr so far.
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A port that was free when asked; the OS does not hand it out again at once.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("reserve a local port")
        .port()
}
