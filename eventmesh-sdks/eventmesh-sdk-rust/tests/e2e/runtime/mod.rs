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

//! 端到端测试套件的 EventMesh Runtime 生命周期管理。
//!
//! [`ensure_runtime`] 在进程全局唯一生效（由 `OnceLock` 保护）：首个调用方会通过
//! `docker compose` 拉起 rocketmq 整套依赖并阻塞到健康检查通过（`up --wait`）；
//! 后续调用方（其他并行测试线程）直接复用已启动的服务端。
//!
//! 如果容器是由**本进程**拉起的，进程退出时会通过 [`dtor::dtor`] 钩子自动清理。
//! 若想彻底跳过 Docker、直接复用自己提前起好的服务端，设置 `EVENTMESH_E2E_EXTERNAL=1` 即可。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use tracing::{info, warn};

/// EventMesh Runtime 的 gRPC 端口。
pub(crate) const GRPC_PORT: u16 = 10_205;
/// EventMesh Runtime 的 HTTP 端口。
pub(crate) const HTTP_PORT: u16 = 10_105;
/// EventMesh Runtime 的 TCP 端口。
pub(crate) const TCP_PORT: u16 = 10_000;
/// Admin（HTTP）管理端口，用于创建 Topic 和就绪探测。
pub(crate) const ADMIN_PORT: u16 = 10_106;
/// 测试宿主机访问 Runtime 所用的主机名或 IP。
pub(crate) fn host() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| std::env::var("EVENTMESH_E2E_HOST").unwrap_or_else(|_| "127.0.0.1".into()))
}

enum Mode {
    /// 调用方显式指定复用已有的外部服务端。
    External,
    /// 本进程拉起了 `docker compose`，退出时必须负责停止和清理。
    Started(Project),
    /// 既没有 Docker 也没有可用服务端——除非显式允许跳过，否则测试直接失败。
    Unavailable,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// 编译期捕获的当前 crate 清单目录绝对路径。`docker-compose.yml` 与 `docker/conf/`
/// 紧邻 crate 存放，保证 E2E 测试套件可以完全自包含运行。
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
        // Docker 按单个文件做 bind-mount。容器里的 Broker（uid 3000）需要读权限，
        // 同时宿主机上的临时目录本身继续保持私有权限（0700）。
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
        // 就算 `up` 失败了，也可能残留正在运行的 Broker、网络和数据卷，必须清理掉。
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

/// 确保 EventMesh Runtime 可达。当既没有 Docker 也没有在线服务端时返回 `false`
/// （并打印不可用提示），由调用方决定直接失败还是按配置跳过。
///
/// 该函数幂等且线程安全：耗时较长的 `docker compose up` 在整个进程里最多只执行一次，
/// 并行测试线程会在 `OnceLock` 上等待初始化完成。
pub(crate) fn ensure_runtime() -> bool {
    match MODE.get_or_init(initialize) {
        Mode::External | Mode::Started(_) => true,
        Mode::Unavailable => {
            // 初始化阶段已经打印过提示，这里交由调用方执行严格失败或跳过策略。
            false
        }
    }
}

/// 当 Runtime 不可用时，是否允许将其视为有意跳过。
///
/// 这只是本地按需开启的后门开关；发布校验默认保持严格模式，严禁设置该环境变量。
pub(crate) fn allow_skip() -> bool {
    std::env::var_os("EVENTMESH_E2E_ALLOW_SKIP")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false)
}

/// EventMesh Runtime 向本测试进程内的回调服务发送 Webhook POST 请求时应使用的主机名。
///
/// Runtime 绝大多数时候都跑在容器里——要么是由测试框架通过 `docker compose` 拉起
/// （`Mode::Started`），要么是用户提前用同一份 compose 文件启好后交由我们复用
/// （`Mode::External`）。这两种情况下，容器里访问 `127.0.0.1` 只会回环到容器自身，
/// 根本连不到宿主机上的测试进程，因此默认对外通告 `host.docker.internal`
/// （`docker-compose.yml` 中的两个 profile 都把它映射到了宿主机网关）。
///
/// 如果是直接跑在宿主机上的非容器化环境（比如通过 `bin/start.sh` 启动，此时应填
/// `127.0.0.1`）或者 Runtime 部署在另一台机器上，请用环境变量
/// `EVENTMESH_E2E_WEBHOOK_HOST` 覆盖。
pub(crate) fn webhook_host() -> String {
    if let Ok(h) = std::env::var("EVENTMESH_E2E_WEBHOOK_HOST") {
        return h;
    }
    match MODE.get() {
        // 两个 compose profile 都配置了 host.docker.internal -> host-gateway，
        // 保证容器发出的回调能打到宿主机上的测试进程。
        // 这里刻意同时覆盖 Mode::External：最常见的“外部模式”其实是开发者提前手动
        // 启了本 crate 的 compose 环境，Runtime 依然在容器里，填 127.0.0.1 会打到
        // 容器回环网卡导致 Webhook 测试默默超时。
        // 如果本地跑的是真正非容器化的 Runtime，请显式设置 EVENTMESH_E2E_WEBHOOK_HOST=127.0.0.1。
        Some(Mode::Started(_) | Mode::External) => "host.docker.internal".to_string(),
        _ => "127.0.0.1".to_string(),
    }
}

fn initialize() -> Mode {
    let host = host();
    // 这些测试会通过管理接口建 Topic、踢客户端下线，绝不能仅因为端口开着就误连已有服务。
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

/// 启动成功的 Compose 项目会一直存放在进程全局的 `OnceLock` 里，直到退出时由该钩子清理。
// SAFETY: 只有当前测试二进制拥有该析构钩子。进程退出阶段避免打日志、调用 Tokio，
// 也不要依赖测试线程的局部变量或其他析构器状态。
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

/// 轮询管理 HTTP 端口，直到能成功建立 TCP 连接或超过 `timeout`。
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

/// 在单次有上限的时间预算内，依次尝试连接当前主机解析出的管理端口地址。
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
mod tests;
