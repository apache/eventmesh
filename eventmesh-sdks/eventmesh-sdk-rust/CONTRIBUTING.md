# EventMesh Rust SDK 贡献指南

本指南仅针对 `eventmesh-sdks/eventmesh-sdk-rust`。Apache EventMesh 仓库级的通用贡献规范同样适用。

## 前置环境

- Rust 1.89.0 或更高版本（本 crate 的 MSRV）
- 启用 `grpc`、`full` 或 `e2e` feature 编译时，需要 `PATH` 中有可用的 `protoc`
- 仅在运行端到端测试（E2E）时，需要 Docker 以及兼容版本的 EventMesh Runtime
- 仅在运行可选的跨 SDK 互操作测试时，需要 Java 8，以及 Maven（测已发布的 Java SDK）或 Gradle wrapper（测当前检出分支的 Java SDK）

`build.rs` 会在构建时调用 `tonic-prost-build`，生成的 Protobuf 代码位于 `OUT_DIR` 下，切勿手动修改或提交到仓库。

## 本地检查

提交 Rust SDK 改动前，请先跑完下面这套检查：

```bash
cargo fmt --check
cargo clippy --no-default-features --lib -- -D warnings
cargo clippy --features full --all-targets -- -D warnings
cargo test --features full
cargo run --example migrate_v1
cargo doc --features full --no-deps
```

除了全量 `full`，还必须验证各个 feature 组合能独立编译通过（特别是挪动公共代码之后）：

```bash
cargo check --no-default-features --lib
cargo check --no-default-features --features grpc --all-targets
cargo check --no-default-features --features http-client --all-targets
cargo check --no-default-features --features http-server --all-targets
cargo check --no-default-features --features tcp --all-targets
```

如果改动涉及消息方言（原生消息 / CloudEvents），请给上面各传输协议的检查命令再叠加 `cloud_events` 跑一遍，并用 Rust 1.89.0 验证 MSRV 兼容性。确认 `grpc` 和 `http-client` 的正常依赖树里都没有把 axum 带进来（只有 `http-server` 以及包含它的 `http` 聚合项才会引入托管回调服务）。测试和示例用到的 Tokio 信号处理与多线程运行时是通过 `dev-dependencies` 启用的；TCP 编解码只依赖 `futures-util` 提供的 stream/sink 抽象，不引入额外执行器。

单独跑编解码测试二进制可以用 `cargo test --features full --test codec_test`。`Cargo.toml` 里给每个示例都配了 feature 门控：改了哪个示例，就按文档里的 `cargo run --example ... --features ...` 命令编译运行它，或者用 `cargo check --examples --features full` 一次性检查全部示例。

### 在 MSRV 下验证全新安装

只要动过依赖项，请在 SDK 目录下用已安装的 Rust 1.89.0 跑一遍下面的脚本。SDK 本地目录的 `Cargo.lock` 被 Git 忽略了；一个新建的 edition 2021 应用在解析依赖时不会触发 Cargo edition 2024 的 MSRV 自动回退机制。请使用 Cargo 默认解析器配置执行此项检查：

```bash
(
    set -eu
    sdk="$PWD"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    cd "$tmp"
    cargo +1.89.0 new --edition 2021 --vcs none consumer
    cd consumer
    cargo +1.89.0 add --path "$sdk" --features full
    cargo +1.89.0 check
)
```

针对 SDK 的 PR，[Rust SDK 工作流](../../.github/workflows/rust-sdk.yml) 会自动执行格式检查、Clippy、MSRV 库检查、全量本地测试、迁移示例和 rustdoc 构建。如需覆盖 Docker、Java 互操作以及多版本 Rust 混合测试，可手动触发该工作流。

## 端到端测试（E2E）

端到端测试默认关闭，确保普通 `cargo test` 永远不依赖 Docker：

```bash
cargo test --features e2e
```

默认情况下，测试框架会以唯一的项目名启动本地的 `rocketmq` Docker Compose profile，并为三份配置文件生成独立副本（容器对其有只读权限）。无论启动失败还是正常退出，框架都会自动清理自己建的 Compose 项目（`down --volumes`）。虽然容器名是按项目隔离的，但映射到宿主机的端口仍需独占——如果管理端口已被占用，初始化会直接失败。若要复用一个专用的外部测试 Runtime，请显式设置 `EVENTMESH_E2E_EXTERNAL=1`（注意测试套件会自动创建 Topic，也会调管理接口断开自己建的测试客户端）。外部模式下，如果 Runtime 不在 `127.0.0.1`（标准协议端口），可通过 `EVENTMESH_E2E_HOST` 指定地址，并通过 `EVENTMESH_E2E_WEBHOOK_HOST` 指定 Runtime 能回调到的宿主机地址。默认找不到 Runtime 就会报错失败；`EVENTMESH_E2E_ALLOW_SKIP=1` 仅用于本地有意跳过，严禁用于发版验收。

仓库自带的 Compose 文件固定使用 `apache/eventmesh:v1.12.0`。运行双向 Rust / Java（gRPC、HTTP、TCP）互操作测试：

```bash
cargo test --features interop_e2e --test e2e interop
```

默认情况下，互操作测试会用 Maven 基于已发布的 `org.apache.eventmesh:eventmesh-sdk-java:1.12.0-release` 构建 `interop/java-peer`。如果想用当前检出分支里的 Java SDK 来测，请先准备好带 RocketMQ 的目标 Runtime，然后在仓库根目录切到 JDK 8 执行：

```bash
./gradlew -I eventmesh-sdks/eventmesh-sdk-rust/interop/java-peer/checkout.gradle rustInteropPeer
cd eventmesh-sdks/eventmesh-sdk-rust
EVENTMESH_E2E_EXTERNAL=1 \
EVENTMESH_E2E_JAVA_CLASSPATH="$(cat interop/java-peer/target/checkout/classpath.txt)" \
cargo test --features interop_e2e --test e2e
```

这个 init 脚本只负责编译对端程序及其 SDK 依赖，不会启动或替换 Runtime。设置 `EVENTMESH_E2E_JAVA_CLASSPATH` 后会完全绕过 Maven，如果缺了某个类会直接报错。`interop` 用例覆盖了三种传输协议下的双向原生消息收发，以及与 Java 对端之间的 gRPC、TCP Request/Reply 交互；其余用例验证 Rust 客户端直连 Runtime 的各种行为，包括在单条异步 gRPC 混合流上同时处理通知和请求。

### Rust 1.9 升级与回滚验证

在当前目录（需具备 Bash、Git、tar、Cargo 和 `protoc`）执行 `bash interop/rust-1.9/verify.sh`。当前检出仓库必须包含重写前的提交 `da665d1d386f30e03e9138f0128e815b339f5f32`。该脚本只会把旧版 Rust SDK 单独解压到临时目录并作为测试依赖引入，不会污染正常 Cargo 构建的依赖树。

这组测试会让 1.9 客户端和当前工作区的 SDK 双向互发原生 gRPC 文本消息，校验 Unicode 正文、Topic、业务流水号和唯一 ID；还会用长短字符串测试 1.9 原生 Protobuf 的兼容边界，并在独立的 gRPC CloudEvent Topic 上重放，逐字节比对解码后的 `Any.value` 与 ID。测试同样复用专用 Docker 环境或 `EVENTMESH_E2E_EXTERNAL=1`。由于各套件映射相同的宿主机端口，请逐个串行运行 Docker 测试套件。历史落盘记录（包括旧版 Protobuf 隔离逻辑）则由 `migrate_v1` 示例单独验证。

### 测试覆盖范围说明

- **编解码与本地对端**：HTTP CloudEvent 测试覆盖 0.3 和 1.0 版本的二进制 `application/json-seq` 载荷。本地模拟对端覆盖了独立 Webhook 在 keep-alive 连接上的取消行为、严格的 HTTP 状态码检查，以及一元与流式 gRPC 的接收大小上限。TCP drain 测试通过故意阻塞回调，在不依赖 Broker 时序的情况下精确验证快照边界、跨延后 Topic 的顺序、取消以及连接替换。
- **元数据与协议回归**：原生 gRPC 和 HTTP 投递用例确认解码后的凭据不会泄漏到业务属性或 `DeliveryContext` 中。HTTP CloudEvent 回归测试验证 0.3 / 1.0 回调携带匹配的 `protocolversion` 扩展。gRPC CloudEvent 回归测试覆盖 0.3 版本与 schema 保留、Runtime 内容类型/oneof 映射矩阵、Protobuf `Any`、跨协议 `subject` 转发、Request/Reply 路由和默认凭据。Rust 发往 Java 的原生 gRPC 测试覆盖默认文本和纯 `application/json`。转发回归测试从 gRPC 收消息再经 HTTP 重发，检查 HTTP Webhook 上收到的真实 JSON 值、subject、序号、唯一 ID 和 TTL；二进制投递用例还会校验未声明媒体类型时的保留行为。另外已确认 Runtime 1.12.0 和上游 `da665d1d3` 都无法把 HTTP CloudEvent 直接投递给 gRPC 流（Runtime 会尝试把 `HttpCommand` 强转成 `EventMeshCloudEventWrapper`），1.12.0 上原生 HTTP 消息也无法直达 gRPC 流，因此绝不能只凭 HTTP 发布回执就认为这条链路通了。
- **Webhook 与流控**：gRPC Webhook 回归测试会捕获真实回调，确认数据已送达且解码器返回 `Error::Unsupported`（超时算失败）。gRPC 流测试验证冲突流被拒绝后，原有两条 Topic 仍能正常收消息，随后一并退订。托管 HTTP 测试验证部分 Topic 拒绝后原有两个 Topic 仍保持活跃，全部退订后能在同一个回调服务上继续订阅新批次。外部 Webhook 测试用同一个客户端在同 Topic 下挂两个消费者组，验证关闭一个句柄不影响另一个继续收消息。
- **本地边界与故障注入**：本地回调测试覆盖原生消息和 CloudEvent 投递中 `extFields.rsp0group` 不匹配或缺失的场景。本地 gRPC 对端验证回复排空阶段在 EOF、拒绝和超时下的跳过投递计数。TCP 对端验证仅含头部的投递 ACK，并在向同一 Producer 回传 4 MiB 响应的同时让另一条发布处于挂起状态；通过本地写关闭验证 ACK 写入失败会淘汰旧 socket 但仍保留已匹配的响应。
- **扩展属性与长 TTL**：CloudEvent 发布测试还覆盖 HTTP / gRPC 上空白序号别名清理、带参数的 `+json` HTTP 回调，以及转发前显式移除旧 `uniq99key`。原生发布测试验证超过 `i32::MAX` 的 TTL 在三种协议下都能完整透传，TCP 还会保留纯空白正文。原生 HTTP 订阅测试校验四个 Runtime 实例响应头。本地 gRPC 控制对端模拟状态码 17、18 以及跨 URL 的不确定 Webhook 变更——在真实环境中遇到此类情况，务必向每个预期 Topic（包括变更前已注册的）发探测消息确认恢复。
- **RocketMQ 转发与节点粘性**：RocketMQ 转发回归测试验证原样转发会复用 `uniq99key`，而用 `retain_properties` 只保留 `tenant` 后，下一次发布会拿到新的 RocketMQ 客户端消息 ID，同时业务 ID 保持不变（此测试需使用自带 RocketMQ profile）。`tcp_subscribe_and_receive` 用例会把 TCP 收到的消息改走 gRPC 重发到新 Topic，并在新消费端校验正文、业务流水号和唯一 ID。原生 gRPC 和 TCP 往返测试验证新建回复可以修改 `url` 且不带 `tenant`。CloudEvent 用例覆盖与 Runtime 拒绝相互独立的业务状态扩展、仅限请求的属性，以及不设 subject 的新建 TCP 回复。本地 HTTP 测试用双节点验证注册句柄在心跳、重试和重注册期间始终固定在首次选中的节点上（负载均衡发布与注册节点粘性分开校验）。
- **并发与会话切换**：同组 gRPC 回归测试要求对端在退订后要么还能继续收到下一条投递，要么观察到非预期 EOF。串行 TCP 发布测试校验 8 个调用方各自的回执以及消费端收到的 8 条不同正文——请在空闲 Runtime 上运行，1.12.0 下其他连接上的并发发布可能会干扰 ACK。TCP Request/Reply 测试验证把一个消费者组从两条异步会话切到同步投递，每次退订后检查会话数，并要求替换会话正常返回业务回复。
- **TCP 恢复与重连**：本地 TCP 对端覆盖成功和拒绝场景下发布 ACK 身份不匹配、待确认 Topic 上的提前推送、已确认 Topic 的持续投递、重放前先发 LISTEN、部分恢复时的重试上限，以及超长回复不发 ACK。TCP 重连测试包含在常规 E2E 套件中，它使用独立的客户端 subsystem，通过 Runtime 管理接口只断开自己的 TCP 会话，不会重启或影响共享的 Runtime 容器。

TCP 回调失败测试验证快速失败后会重投到另一条会话，随后完成重连与订阅重放。另外有一个可选的能力探测用例，用来检查较长的 TTL 能否让未 ACK 的消息超过默认超时后依然可以重试——它在 1.12.0 和上游 `da665d1d3` 上预期会失败（因为这两版 Runtime 查的是大写的 `TTL` 而不是小写的 `ttl`）。评估其他版本 Runtime 时可以单独跑它：

```bash
EVENTMESH_E2E_EXTERNAL=1 cargo test --features e2e --test e2e tcp_explicit_ttl -- --ignored
```

每个用例都使用唯一的 Topic 和消费者组。手动 CI 任务使用 `--test-threads 4` 限制同时创建的 RocketMQ 消费者数量。如果某条流在收到消息前就关闭了，请先看它的 `join()` 错误和 Runtime 的 Broker 连接日志。TCP 用例串行执行，因为它们共享 Runtime 的路由刷新和 RocketMQ rebalance 状态。测试框架在发消息前会通过管理接口自动建好并预热 Topic。

注意，standalone 内存存储要求在首次发布前先建好 Topic 并建立订阅，且不支持 Request/Reply。做完整发版验收时，请使用支持 Request/Reply 的 Runtime profile（如 RocketMQ）。创建 Topic 的接口是 `POST /topic`（表单 URL 编码）。

## 文档职责划分

请把不同层面的内容放到对应的文档里，避免多处重复维护：

| 改动类型 | 需要更新的位置 |
| --- | --- |
| 安装方式、feature 选择或通用行为 | `README.md` |
| 公开类型、方法、受 feature 门控的 API 或具体行为 | `src/` 中的 rustdoc |
| 可运行的完整流程或某种传输协议的用法 | `examples/` 中对应的示例及 `examples/README.md` |
| 校验命令、E2E 测试或贡献流程 | 本文档（`CONTRIBUTING.md`） |
| 协议边界或内部架构约束 | `ARCHITECTURE.md` |
| 与 Java SDK 的兼容差异或迁移细节 | `MIGRATING_FROM_JAVA.md` |

公开 rustdoc 应明确写清所需的 feature、所有权与生命周期规则，以及错误处理和 ACK 行为。只要不依赖真实 Runtime，尽量写可执行的 doctest；需要联网的代码片段请标成 `rust,ignore`，并指向 `examples/` 中可直接运行的示例。

## 代码约定

- 所有新建 `.rs` 文件都必须带上 Apache License Header。
- 新增配置项沿用现有的消耗式 builder 风格（`with_*` 接收 `self` 并返回 `Self` 或 `Result<Self>`）。
- 把各传输协议的线格式细节留在公开的 v2 API 背后。各传输层直接消费公开的配置类型（`GrpcConfig`、`HttpConfig`、`TcpConfig`、`GrpcConsumerOptions`），不要再引入传输层私有的配置适配器。

更多协议边界和内部约束请参阅 [ARCHITECTURE.md](ARCHITECTURE.md)。
