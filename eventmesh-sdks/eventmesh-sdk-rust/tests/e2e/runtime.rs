// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! EventMesh runtime lifecycle for the e2e suite.
//!
//! [`ensure_runtime`] is process-global (guarded by a `OnceLock`): the first
//! caller starts the rocketmq stack via `docker compose` and blocks until its
//! healthcheck passes (`up --wait`). Subsequent callers (other parallel test
//! threads) reuse the already-running server.
//!
//! If **we** started the stack, a [`dtor::dtor`] brings it down once the test
//! binary exits. Set `EVENTMESH_E2E_EXTERNAL=1` to skip Docker entirely and use
//! a server you started yourself.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use tracing::{info, warn};

/// gRPC port of the EventMesh runtime.
pub(crate) const GRPC_PORT: u16 = 10_205;
/// HTTP port of the EventMesh runtime.
pub(crate) const HTTP_PORT: u16 = 10_105;
/// TCP port of the EventMesh runtime.
pub(crate) const TCP_PORT: u16 = 10_000;
/// Admin (HTTP) port, used for topic creation + readiness probes.
pub(crate) const ADMIN_PORT: u16 = 10_106;
/// Host the runtime is reachable on from the test host.
pub(crate) fn host() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| std::env::var("EVENTMESH_E2E_HOST").unwrap_or_else(|_| "127.0.0.1".into()))
}

enum Mode {
    /// The caller explicitly selected an existing server.
    External,
    /// We launched `docker compose` and must stop it on exit.
    Started(Project),
    /// No Docker and no server — tests fail unless skipping was explicitly allowed.
    Unavailable,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// Absolute path of this crate's manifest dir, captured at compile time. The
/// `docker-compose.yml` + `docker/conf/` live alongside the crate, keeping the
/// e2e suite fully self-contained.
const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn config_source() -> PathBuf {
    Path::new(MANIFEST_DIR).join("docker/conf")
}

struct Project {
    name: String,
    dir: PathBuf,
}

impl Project {
    fn prepare(source: &Path) -> io::Result<Self> {
        let name = format!("eventmesh-e2e-{}", uuid::Uuid::new_v4().simple());
        let dir = std::env::temp_dir().join(&name);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir)?;
        let project = Self { name, dir };
        if let Err(error) = project.copy_configs(source) {
            let _ = fs::remove_dir_all(&project.dir);
            return Err(error);
        }
        Ok(project)
    }

    fn copy_configs(&self, source: &Path) -> io::Result<()> {
        // Docker bind-mounts individual files. The broker (uid 3000) needs
        // read access inside its container, while the host directory stays private.
        for file in [
            "broker.conf",
            "eventmesh-rocketmq.properties",
            "rocketmq-client.properties",
        ] {
            let dest = self.dir.join(file);
            fs::write(&dest, fs::read(source.join(file))?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dest, fs::Permissions::from_mode(0o644))?;
            }
        }
        Ok(())
    }

    fn compose(&self, args: &[&str]) -> Command {
        let mut command = Command::new("docker");
        command
            .current_dir(MANIFEST_DIR)
            .env("EVENTMESH_E2E_CONF_DIR", &self.dir)
            .args([
                "compose",
                "-f",
                "docker-compose.yml",
                "--project-name",
                &self.name,
            ])
            .args(["--profile", "rocketmq"])
            .args(args);
        command
    }

    fn start(self, mut run: impl FnMut(Command) -> bool, ready: impl FnOnce() -> bool) -> Mode {
        if run(self.compose(&["up", "-d", "--wait"])) && ready() {
            return Mode::Started(self);
        }
        // Even a failed up can leave a running broker, network and volumes.
        self.stop(run);
        Mode::Unavailable
    }

    fn stop(&self, run: impl FnOnce(Command) -> bool) {
        run(self.compose(&["down", "--volumes"]));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run_compose(mut command: Command) -> bool {
    let result = command.status();
    match result {
        Ok(status) if status.success() => return true,
        Ok(status) => {
            let _ = writeln!(io::stderr(), "[e2e] {command:?} exited with {status}");
        }
        Err(error) => {
            let _ = writeln!(io::stderr(), "[e2e] {command:?} failed: {error}");
        }
    }
    false
}

/// Ensure an EventMesh runtime is reachable. Returns `false` (and emits an
/// unavailable notice) when neither Docker nor a live server is available. The
/// caller decides whether that is a failure or an explicitly allowed skip.
///
/// Idempotent and thread-safe: the (potentially slow) `docker compose up` runs
/// at most once per process; parallel test threads block on the `OnceLock`
/// until it resolves.
pub(crate) fn ensure_runtime() -> bool {
    match MODE.get_or_init(initialize) {
        Mode::External | Mode::Started(_) => true,
        Mode::Unavailable => {
            // Already warned during init; let the caller enforce strict/skip policy.
            false
        }
    }
}

/// Whether an unavailable runtime may be treated as an intentional skip.
///
/// This is an opt-in local escape hatch. Release verification is strict by
/// default and must not set this variable.
pub(crate) fn allow_skip() -> bool {
    std::env::var_os("EVENTMESH_E2E_ALLOW_SKIP")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false)
}

/// The hostname an EventMesh runtime should use to POST webhook callbacks to a
/// server running in this test process.
///
/// The runtime almost always lives in a container — either the harness started
/// it via `docker compose` (`Mode::Started`), or the user pre-started the very
/// same compose file and we reuse it (`Mode::External`). In both cases the
/// container cannot reach the test process via `127.0.0.1` (that resolves to
/// the container's own loopback), so we advertise `host.docker.internal`,
/// which both profiles in `docker-compose.yml` map to the host gateway.
///
/// Override with the `EVENTMESH_E2E_WEBHOOK_HOST` env var for non-containerized
/// setups (e.g. a runtime running directly on the host via `bin/start.sh`, in
/// which case `127.0.0.1` is correct) or a server on another host.
pub(crate) fn webhook_host() -> String {
    if let Ok(h) = std::env::var("EVENTMESH_E2E_WEBHOOK_HOST") {
        return h;
    }
    match MODE.get() {
        // Both compose profiles map host.docker.internal -> host-gateway, so
        // callbacks from the container reach the test process on the host.
        // This deliberately covers Mode::External too: the common "external"
        // case is a user who pre-started this crate's compose file, where the
        // runtime is still containerized and 127.0.0.1 would route callbacks
        // to the container's loopback and silently time out the webhook tests.
        // For a genuinely non-containerized local runtime, set
        // EVENTMESH_E2E_WEBHOOK_HOST=127.0.0.1.
        Some(Mode::Started(_) | Mode::External) => "host.docker.internal".to_string(),
        _ => "127.0.0.1".to_string(),
    }
}

fn initialize() -> Mode {
    let host = host();
    // These tests create topics and disconnect test clients through the admin
    // API. Never select an existing server merely because a port is open.
    if std::env::var("EVENTMESH_E2E_EXTERNAL").as_deref() == Ok("1") {
        if wait_for_admin(Duration::from_secs(10)) {
            info!(host, "using explicitly selected external EventMesh Runtime");
            return Mode::External;
        }
        eprintln!("[e2e] external Runtime unavailable at {host}:{ADMIN_PORT}");
        return Mode::Unavailable;
    }

    if !matches!(host, "127.0.0.1" | "localhost") {
        eprintln!("[e2e] using EVENTMESH_E2E_HOST={host} requires EVENTMESH_E2E_EXTERNAL=1");
        return Mode::Unavailable;
    }
    if probe_admin(Duration::from_secs(2)) {
        eprintln!(
            "[e2e] {host}:{ADMIN_PORT} is occupied. Set EVENTMESH_E2E_EXTERNAL=1 only to test that Runtime, or free the port."
        );
        return Mode::Unavailable;
    }

    if !docker_available() {
        eprintln!(
            "[e2e] unavailable: no EventMesh server on {host}:{ADMIN_PORT} and \
             `docker` is not on PATH. Start one with \
             `docker compose --profile rocketmq up -d`, or set \
             EVENTMESH_E2E_EXTERNAL=1."
        );
        return Mode::Unavailable;
    }

    let project = match Project::prepare(&config_source()) {
        Ok(project) => project,
        Err(error) => {
            eprintln!("[e2e] failed to prepare private Compose configuration: {error}");
            return Mode::Unavailable;
        }
    };
    info!(project = %project.name, "starting EventMesh via docker compose (rocketmq)");
    project.start(run_compose, || {
        if wait_for_admin(Duration::from_secs(30)) {
            info!(host, "Compose Runtime is up");
            true
        } else {
            eprintln!("[e2e] Compose Runtime unavailable at {host}:{ADMIN_PORT}");
            false
        }
    })
}

/// Successful projects live in the process-wide OnceLock until this hook runs.
// SAFETY: only the test binary owns this hook. At process exit avoid logging,
// Tokio, and any dependency on test thread-local state or other destructors.
#[dtor::dtor(unsafe)]
fn teardown() {
    if let Some(Mode::Started(project)) = MODE.get() {
        project.stop(run_compose);
    }
}

fn docker_available() -> bool {
    Command::new("docker")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Poll the admin HTTP port until it accepts a connection or `timeout` elapses.
fn wait_for_admin(timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if probe_admin(Duration::from_millis(500)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// Try the admin addresses for this host within one capped connection budget.
fn probe_admin(per_attempt: Duration) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};

    let addr = format!("{}:{ADMIN_PORT}", host());
    let mut addresses = match addr.to_socket_addrs() {
        Ok(addresses) => addresses,
        Err(error) => {
            warn!("cannot resolve admin address {addr}: {error}");
            return false;
        }
    };
    let deadline = std::time::Instant::now() + per_attempt.min(Duration::from_secs(2));
    addresses.any(|address| {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        !remaining.is_zero() && TcpStream::connect_timeout(&address, remaining).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn container_permissions_apply_to_private_copies_only() {
        use std::os::unix::fs::PermissionsExt;

        // Use a second temporary directory as the checkout fixture.
        let source = Project::prepare(&config_source()).unwrap();
        let original = source.dir.join("broker.conf");
        fs::set_permissions(&original, fs::Permissions::from_mode(0o600)).unwrap();
        let project = Project::prepare(&source.dir).unwrap();
        let copied = project.dir.join("broker.conf");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&project.dir), 0o700);
        assert_eq!(mode(&copied), 0o644);
        assert_eq!(mode(&original), 0o600);
        assert_eq!(fs::read(&original).unwrap(), fs::read(&copied).unwrap());
        assert_ne!(project.name, source.name);

        let dir = project.dir.clone();
        let mode = project.start(|_| true, || true);
        let Mode::Started(project) = mode else {
            panic!("expected a running test project");
        };
        assert!(copied.exists());
        project.stop(|_| true);
        assert!(!dir.exists());
        assert!(original.exists());
        source.stop(|_| true);
    }

    #[test]
    fn failed_start_and_failed_readiness_clean_up_only_their_own_project() {
        for up_succeeds in [false, true] {
            let project = Project::prepare(&config_source()).unwrap();
            let dir = project.dir.clone();
            let name = project.name.clone();
            let mut calls = Vec::new();
            let mode = project.start(
                |command| {
                    let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
                    assert!(args
                        .windows(2)
                        .any(|pair| pair == ["--project-name", &name]));
                    assert!(command.get_envs().any(|(key, value)| {
                        key == "EVENTMESH_E2E_CONF_DIR" && value == Some(dir.as_os_str())
                    }));
                    assert!(dir.join("broker.conf").is_file());
                    if args.ends_with(&["up", "-d", "--wait"]) {
                        calls.push("up");
                        up_succeeds
                    } else {
                        assert!(args.ends_with(&["down", "--volumes"]));
                        calls.push("down");
                        false // Even a failed down must not leak the temporary files.
                    }
                },
                || {
                    assert!(up_succeeds);
                    false
                },
            );
            assert!(matches!(mode, Mode::Unavailable));
            assert_eq!(calls, ["up", "down"]);
            assert!(!dir.exists());
        }
    }
}
