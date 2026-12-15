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

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Set to true iff the harness itself launched `docker compose`, so the dtor
/// only tears down what it started.
static TEARDOWN_NEEDED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The caller explicitly selected an existing server.
    External,
    /// We launched `docker compose` and must stop it on exit.
    Started,
    /// No Docker and no server — tests fail unless skipping was explicitly allowed.
    Unavailable,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// Absolute path of this crate's manifest dir, captured at compile time. The
/// `docker-compose.yml` + `docker/conf/` live alongside the crate, keeping the
/// e2e suite fully self-contained.
const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn compose_file() -> PathBuf {
    PathBuf::from(MANIFEST_DIR).join("docker-compose.yml")
}

/// Best-effort make the bind-mounted `docker/conf/` dir traversable and its
/// files world-readable.
///
/// The compose file bind-mounts `./docker/conf/*` into containers that run as
/// a different uid than the host user (e.g. the rocketmq image runs as uid
/// 3000). On hosts where the repo lives behind a restrictive ACL
/// (`other::---`), those containers can't read their own config and the broker
/// crashes on boot with `FileNotFoundException: ... (Permission denied)`. We
/// open the perms once, up front, so the e2e suite is self-contained.
///
/// No-op where the perms are already open; failures (e.g. read-only fs) are
/// ignored — the real failure will surface as an unreadable-config crash from
/// `docker compose up` below.
fn ensure_conf_readable() {
    let dir = PathBuf::from(MANIFEST_DIR).join("docker").join("conf");
    // Directory must be traversable (o+x) for the container to resolve files
    // inside it; files must be readable (o+r).
    let _ = Command::new("chmod")
        .args(["o+rx", dir.to_str().unwrap_or(".")])
        .status();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let _ = Command::new("chmod")
                .args(["o+r", path.to_str().unwrap_or(".")])
                .status();
        }
    }
}

/// Ensure an EventMesh runtime is reachable. Returns `false` (and emits an
/// unavailable notice) when neither Docker nor a live server is available. The
/// caller decides whether that is a failure or an explicitly allowed skip.
///
/// Idempotent and thread-safe: the (potentially slow) `docker compose up` runs
/// at most once per process; parallel test threads block on the `OnceLock`
/// until it resolves.
pub(crate) fn ensure_runtime() -> bool {
    let &mode = MODE.get_or_init(initialize);
    match mode {
        Mode::External | Mode::Started => true,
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
        Some(&Mode::Started | &Mode::External) => "host.docker.internal".to_string(),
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

    let compose = compose_file();
    let project_dir = PathBuf::from(MANIFEST_DIR);

    // The compose file bind-mounts ./docker/conf/* into containers that run
    // as a different uid (rocketmq runs as uid 3000). On hosts where the
    // conf dir/files inherit a restrictive ACL (`other::---`), those
    // containers can't even read their own config and the broker crashes on
    // boot. Make the conf dir traversable and its files world-readable before
    // bringing the stack up so the suite is self-contained regardless of the
    // host's umask/ACL. Best-effort: a no-op where the perms are already open.
    ensure_conf_readable();

    info!(?compose, "starting EventMesh via docker compose (rocketmq)");
    let up = Command::new("docker")
        .args([
            "compose",
            "-f",
            compose.to_str().expect("utf-8 compose path"),
            "--project-directory",
            project_dir.to_str().expect("utf-8 project dir"),
            "--profile",
            "rocketmq",
            "up",
            "-d",
            "--wait",
        ])
        // Run from the crate dir so the relative bind-mounts in the compose file
        // (./docker/conf/...) resolve against this crate, not the repo root.
        .current_dir(&project_dir)
        .status();
    match up {
        Ok(s) if s.success() => {
            TEARDOWN_NEEDED.store(true, Ordering::SeqCst);
            // `--wait` returns once the healthcheck is RUNNING; give the gRPC
            // listener a final moment to settle.
            if !wait_for_admin(Duration::from_secs(30)) {
                eprintln!("[e2e] Compose Runtime unavailable at {host}:{ADMIN_PORT}");
                return Mode::Unavailable;
            }
            info!(host, "Compose Runtime is up");
            Mode::Started
        }
        Ok(s) => {
            eprintln!("[e2e] `docker compose up` exited with {s}; runtime unavailable");
            Mode::Unavailable
        }
        Err(e) => {
            eprintln!("[e2e] failed to invoke `docker compose`: {e}; runtime unavailable");
            Mode::Unavailable
        }
    }
}

/// Best-effort teardown of the stack we started. Runs exactly once, at process
/// exit (including panic unwind under the default test profile).
// SAFETY: only the test binary owns this hook. At process exit avoid logging,
// Tokio, and any dependency on test thread-local state or other destructors.
#[dtor::dtor(unsafe)]
fn teardown() {
    if !TEARDOWN_NEEDED.load(Ordering::SeqCst) {
        return;
    }
    let _ = Command::new("docker")
        .args([
            "compose",
            "-f",
            "docker-compose.yml",
            "--profile",
            "rocketmq",
            "down",
        ])
        .current_dir(MANIFEST_DIR)
        .status();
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
