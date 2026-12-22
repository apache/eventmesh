# Rust SDK 示例说明

运行涉及网络通信的示例前，请先在 EventMesh 默认端口上启动一个兼容版本的 Runtime。

| 传输协议 | 示例名称 | 演示内容 | 运行命令 |
| --- | --- | --- | --- |
| 本地离线 | `migrate_v1` | 转换本地持久化的 1.9 原生消息，并把需要人工介入的记录隔离出来 | `cargo run --example migrate_v1` |
| gRPC | `grpc_producer` | 发送原生 EventMesh 消息 | `cargo run --example grpc_producer --features grpc` |
| gRPC | `grpc_consumer` | 使用 `NotificationHandler` 进行流式消费 | `cargo run --example grpc_consumer --features grpc` |
| gRPC | `grpc_webhook_consumer` | 注册应用自建的 Webhook，并在退出时显式退订 | `cargo run --example grpc_webhook_consumer --features grpc` |
| gRPC | `grpc_producer_cloud_events` | 发送 CloudEvent | `cargo run --example grpc_producer_cloud_events --features grpc,cloud_events` |
| gRPC | `grpc_batch` | 批量发送消息并检查 Runtime 受理回执 | `cargo run --example grpc_batch --features grpc` |
| gRPC | `grpc_request_reply` | 使用 `open_requests` 搭配 `RequestHandler` 处理同步请求 | `cargo run --example grpc_request_reply --features grpc` |
| HTTP | `http_producer` | 通过 HTTP 发送原生消息 | `cargo run --example http_producer --features http-client` |
| HTTP | `http_producer_cloud_events` | 通过 HTTP 发送 CloudEvent | `cargo run --example http_producer_cloud_events --features http-client,cloud_events` |
| HTTP | `http_consumer_server` | 使用 SDK 托管的 axum 回调服务，演示自定义表单大小上限和 `Result<()>` 通知回调 | `cargo run --example http_consumer_server --features http-server` |
| HTTP | `http_consumer_custom` | 在应用自己的 axum 服务中承接 Webhook 回调 | `cargo run --example http_consumer_custom --features http-server` |
| TCP | `tcp_producer` | 基于长连接发送 TCP 消息 | `cargo run --example tcp_producer --features tcp` |
| TCP | `tcp_consumer` | 基于长连接订阅并消费 TCP 消息 | `cargo run --example tcp_consumer --features tcp` |
| TCP | `tcp_producer_cloud_events` | 通过 TCP 发送 CloudEvent | `cargo run --example tcp_producer_cloud_events --features tcp,cloud_events` |
| TCP | `tcp_broadcast` | 发送无需等待业务回执的 TCP 广播消息 | `cargo run --example tcp_broadcast --features tcp` |
| TCP | `tcp_request_reply` | 使用带类型的请求回调，同时演示 15 秒消息 TTL 与 20 秒本地等待超时 | `cargo run --example tcp_request_reply --features tcp` |

跑通知类示例时，如果你用的 Broker 需要手动建 Topic，请先为对应协议创建好 Topic；随后先启动 Consumer，再运行同协议的 Producer。每个 Consumer 示例都用了独立的消费者组，互不干扰。

| 传输协议 | 通知 Topic | Producer 组 | Consumer 组 |
| --- | --- | --- | --- |
| gRPC | `rust-sdk-grpc-events` | `rust-sdk-grpc-producer` | `rust-sdk-grpc-stream`、`rust-sdk-grpc-webhook` |
| HTTP | `rust-sdk-http-events` | `rust-sdk-http-producer` | `rust-sdk-http-managed`、`rust-sdk-http-custom` |
| TCP | `rust-sdk-tcp-events` | `rust-sdk-tcp-producer` | `rust-sdk-tcp-consumer` |

如果要跑 CloudEvent 发送示例，对应的 Consumer 启动时也要把 `cloud_events` feature 加上，才能正常解码：

- gRPC：`cargo run --example grpc_consumer --features grpc,cloud_events`
- TCP：`cargo run --example tcp_consumer --features tcp,cloud_events`
- 托管 HTTP：`cargo run --example http_consumer_server --features http-server,cloud_events`

在 `tcp_consumer` 中按下 Ctrl-C 时，程序会先退订并调用 `drain()`，然后再执行 `shutdown()` 和 `join()`。这样可以等当前连接队列里已经收到的消息全部处理完（包括把本地 ACK 写出去）。关于延迟推送、断线重连和排队期间过期等细节，可以参考 [TCP 投递与连接](../README.md#tcp-投递与连接)。

`grpc_request_reply` 和 `tcp_request_reply` 需要搭配 RocketMQ 单独运行。它们内部各自会起一个应答端，运行成功会打印 `reply: pong`。如果 Broker 不会自动建 Topic，请提前创建 `rust-sdk-grpc-requests` 或 `rust-sdk-tcp-requests`。这两个示例特意使用了独立的请求 Topic 和消费者组，防止普通的通知消费者抢走请求。TCP 示例会额外等待 45 秒以完成路由刷新。

两个 HTTP 消费示例分别监听 8080（内置服务）和 8081（自定义端点）端口，对外上报的地址默认是 `host.docker.internal`，方便仓库自带的 Docker Runtime 回调。如果你连接的是其他环境里的 Runtime，请把上报 URL 改成 Runtime 实际能访问到的地址。`grpc_webhook_consumer` 只注册回调 URL，默认地址与内置 HTTP 服务相同。同时运行时，请通过 `EVENTMESH_WEBHOOK_URL` 指向另一个已启动的回调端点。

离线示例 `migrate_v1` 运行后会打印 `2 migrated, 12 quarantined`。它会放行标准的原生消息，以及应用明确知道属于原生格式的无标记记录；同时隔离掉被 1.9 消费者落盘的 CloudEvent，以及所有旧版 `application/protobuf` 记录（不管看起来像不像合法 Protobuf）。重放历史落盘数据前，请先阅读 [迁移指南](../MIGRATION.md)。

内置回调服务默认监听上报 URL 中的路径，除非通过 `with_local_path` 显式指定了反代转发后的本地路径。

需要注意，Runtime 可能会把 gRPC 和 HTTP 的 Basic 鉴权凭据一起存下来并随消息转发。使用仓库自带的 Docker 环境时，填非敏感的占位账号密码即可。HTTP 示例里直接写死了自带 Runtime 的凭据（`eventmesh` / `eventmesh`），上生产前务必替换成自己环境的配置。另外，就算关闭了鉴权，RocketMQ 也会拒绝空的用户名/密码消息属性。这些示例刻意保持了最简配置；如需调整超时、身份标识、鉴权、HTTP TLS、节点权重或 TCP 重连策略，请运行 `cargo doc --features full --no-deps --open` 查看公开的 rustdoc。

两个 HTTP 消费示例都监听了 Ctrl-C，并在退出时调用 `close().await`。这会等正在发送的心跳收尾、停止后续心跳调度、向远端注销订阅，并回收本地后台任务。生产环境的常驻服务也建议照这个套路做优雅退出。

在自定义 HTTP 示例 `http_consumer_custom` 里，axum 服务会在调用 `registration.subscribe_all(items)` 的同时运行——因为 Runtime 可能在订阅接口还没返回时就把回调推过来了。遇到 Ctrl-C、注册失败或心跳致命错误时，服务会继续保持监听，直到 `registration.close()` 完成远端退订尝试，然后再停止接收新连接并排空正在处理的回调。如果清理阶段也报错，示例会用 `combine_cleanup_results` 把主错误和清理错误合并进 `Error::Cleanup`，避免丢失现场。

自定义 HTTP Webhook 通过 `PushMessageRequestBody::to_message` 结合请求头来识别消息方言（原生消息或 CloudEvent）。想要同时接收 CloudEvent，请用 `cargo run --example http_consumer_custom --features http-server,cloud_events` 运行。

如果你想复用内置服务、又想自己握着注册句柄方便在失败时重试清理，可以参考 [独立 `WebhookServer` 示例](../src/transport/http/server.rs)。它先绑定回调服务，哪怕订阅失败或被取消，注册句柄依然还在手里。每个注册句柄请独占一个回调 URL。

如需自动校验 CloudEvent 的投递路由，请使用托管 Consumer。独立 `WebhookServer` 的回调拿不到外层表单中的 Topic 和投递组。[自定义端点示例](http/consumer_custom.rs) 调用 `to_message` 解码消息，没有实现路由校验。自行校验时，请在调用 `to_message` 前核对 `push.topic`。若 `push.extfields` 中的 JSON 包含 `rsp0group`，还需检查它与订阅组是否一致。解码后还要核对 CloudEvent 的 `subject` 与外层 Topic。

运行 `grpc_webhook_consumer` 前，请先自己起好 HTTP 回调服务。这个示例只负责把 URL 注册上去并维持心跳，默认使用 `http://host.docker.internal:8080/eventmesh/callback`（适配仓库自带的 Docker Runtime）。其他环境请通过 `EVENTMESH_WEBHOOK_URL` 指定 Runtime 能连上的地址——注意在容器里 `127.0.0.1` 指向的是容器自身。另外，接收 CloudEvent 请改用 gRPC 流消费，因为 Runtime 在 gRPC Webhook 回调里会丢掉 CloudEvent 属性。

该示例退出时会调用 `close().await`，按 URL 注销已确认的订阅并等待心跳任务退出；如果注销失败，可以再次调用 `close()` 重试。如果之前有结果不明确的注册操作，`Error::UnconfirmedSubscriptions` 会列出需要你显式清理的 Topic。调用 `unsubscribe`（传入原始参数）前，先确认这个消费者组确实归当前应用所有。发生结果不明确的变更后，即使后续心跳正常，也应该逐一测试该组下所有活跃 Topic 的实际投递情况。直接 drop 句柄只会停掉本地任务，不会通知远端退订。

发送消息时，把原生消息或 CloudEvent 直接传给 Producer 即可。如果要在一条 gRPC 流里同时处理通知和请求，可以参考 [单 Topic 集成测试](../tests/e2e/request_reply.rs)——里面的 `open_mixed` 回调对通知返回 `Ok(None)`，对请求返回 `Ok(Some(reply))`。

原生消息回调可以通过 `message.as_event_mesh().and_then(|message| message.delivery_context())` 查看来源协议和路由信息，而业务属性和存储插件扩展都在 `properties()` 里。发回复时，SDK 会自动还原当前请求的路由；如果是新建一条回复消息，需要携带的业务属性要自己显式拷过去。转发原生消息时，可以用 `message.retain_properties(|key, _| key == "tenant")` 按需筛选要保留的属性；调用 `message.retarget(topic)?` 会清掉旧的投递上下文，并保留其余所有属性。TTL 和内容类型用 `with_ttl_millis`、`with_data_content_type` 设置；修改业务属性时记得处理 `set_prop` 或 `with_property` 返回的 `Result`。

`http` 只是同时开启 `http-client` 和 `http-server` 的快捷聚合项。只发消息或自建 Webhook 服务的应用，开 `http-client` 就够了，不会引入 axum。自定义示例开启 `http-server` 仅仅是因为示例程序本身用了 axum。关于默认凭据、回复内容类型和生命周期的跨语言差异，请参阅 [从 Java SDK 迁移](../MIGRATING_FROM_JAVA.md)。
