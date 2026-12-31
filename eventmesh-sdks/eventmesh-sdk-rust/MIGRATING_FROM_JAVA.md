# 从 Java SDK 迁移到 Rust SDK

本文对照当前仓库中的 `eventmesh-sdk-java` 与 `eventmesh-sdk-rust` 源码，面向将 Java 应用迁移到 Rust 的开发者。
两者使用 EventMesh 的 gRPC、HTTP、TCP 协议，但公开 API、功能范围和部分处理语义不同，不能只替换类名。

Rust crate 当前声明版本为 `2.0.0`，最低 Rust 版本为 `1.89.0`。该声明不代表已发布到 crates.io，
也不要求 Runtime 的版本号为 2。安装与公共行为以 [README.md](README.md) 和 rustdoc 为准。
旧 Rust SDK 到当前 Rust SDK 的迁移见 [MIGRATION.md](MIGRATION.md)，与本文的 Java 迁移范围不同。

## 1. 先确认功能是否有对应实现

| Java SDK 用法 | Rust SDK 对应 API / 差异 |
| --- | --- |
| `EventMeshGrpcProducer.publish(message)` | `producer.publish(message).await`，可直接传入原生消息或 CloudEvent |
| gRPC `publish(List<T>)` | `producer.publish_batch(messages).await`，接收非空集合或迭代器。批次内只能有一种消息类型 |
| gRPC `requestReply(message, timeout)` | `request_reply().await` 或 `request_reply_with_timeout(...).await` |
| `EventMeshGrpcConsumer` 的流订阅 | 通知用 `GrpcStreamConsumer::open`，请求用 `open_requests`，混合流用 `open_mixed` |
| gRPC `subscribe(items, url)` | `GrpcWebhookConsumer::subscribe(items, url).await`；回调仍通过 HTTP 到达应用 |
| `EventMeshHttpProducer.publish(...)` | `HttpClient::producer(...)` 创建 `HttpProducer`，再调用 `publish().await` |
| HTTP `request(...)` / `RRCallback` | 没有对应的公开请求/响应 API；同步业务改用 gRPC 或 TCP |
| `EventMeshHttpConsumer.subscribe(items, url)` | 已有服务时保存 `client.webhook_registration(group, url)?` 返回的句柄，再调用 `subscribe_all(items).await?`。托管服务用 `consumer(...).await` |
| Java HTTP 的显式 `heartBeat(items, url)` | 每个 Rust HTTP 注册句柄自动维护自己的心跳 |
| `EventMeshTCPClientFactory`、`init()`、`listen()` | `TcpClient` 创建生产者/消费者时完成连接和握手；消费者还自动执行 LISTEN |
| TCP `publish`、`broadcast`、`rr` / `asyncRR` | `TcpProducer::{publish, broadcast, request_reply}`；通过 future 取得结果，不暴露 Java `Package` |
| TCP `registerBusiHandler(...)` | 通知用 `consumer`，请求用 `request_consumer`，两者并用时选 `consumer_with_requests`。生产者在 `request_reply().await?` 后处理正常回复，`producer_with_handler(...)` 只接收未匹配的成功回复 |
| TCP `unsubscribe()` | `TcpConsumer::unsubscribe_all().await`；注销整个会话的订阅 |
| HTTP/TCP 的 OpenMessaging `Message` | 不支持；先转换为原生 `EventMeshMessage` 或 CloudEvent |
| `EventMeshCatalogClient`、`EventMeshWorkflowClient` | 没有对应客户端，需要另行实现或保留现有服务调用 |
| `Selector` / `SelectorFactory` 的注册中心发现 | 没有对应扩展点；gRPC/TCP 配置单端点，HTTP 配置显式端点集合 |

Rust 的 HTTP/TCP 生产者没有 gRPC `publish_batch` 的对应方法。不要把多次 `publish` 当作一个批量 RPC。
两种 SDK 的 gRPC 批次成功都只表示 Runtime 接受了批次。需要逐条结果时请逐条调用 `publish`。
Java HTTP 虽然提供 `request` 方法，当前 Rust SDK 与 stock Runtime 并没有完整的 HTTP responder 路径；
Rust HTTP 和 gRPC webhook 注册都会在发出请求前拒绝含 `DeliveryType::Sync` 的整个批次。同步处理请用 gRPC 流或 TCP。

`DeliveryMode::Broadcast` 是订阅分发模式；`TcpProducer::broadcast` 是专用 TCP 发送命令，迁移时分别选择。
后者等待本地 socket 写入完成，不等待 Runtime ACK，也不保证消息已被消费者处理。

## 2. 调整依赖和运行环境

Rust SDK 独立于 Gradle 构建，默认 Cargo features 为空，传输协议必须显式启用：

| Feature | 用途 |
| --- | --- |
| `grpc` | gRPC 生产者、流消费者、外部 webhook 注册；构建需要 `protoc` 3.15 或更高版本 |
| `http-client` | HTTP 生产者、外部 webhook 注册/心跳、与框架无关的回调编解码；不引入 axum |
| `http-server` | 包含 `http-client`，增加 SDK 托管的 axum 回调服务 |
| `http` | 同时启用上述两个 HTTP features 的便利聚合项 |
| `tcp` | TCP 生产者、消费者、广播与重连 |
| `cloud_events` | 增加 `Message::CloudEvent(cloudevents::Event)` |
| `full` | 全部传输和 CloudEvents，适合本地验证 |

例如，先使用本地检出的 SDK；将路径替换为实际位置：

```toml
[dependencies]
eventmesh = { path = "/path/to/eventmesh/eventmesh-sdks/eventmesh-sdk-rust", features = ["grpc"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }
```

使用 CloudEvents 时增加 `cloud_events` feature。应用直接构造 CloudEvent 时还需声明
`cloudevents-sdk = "0.9"`，通过 `cloudevents::{EventBuilder, EventBuilderV10}` 导入 builder。
应用自行初始化日志，例如配置 `tracing-subscriber`。

网络调用使用 Tokio。连接、消费循环和心跳依赖运行中的 Tokio runtime：

- 在驱动连接的 runtime 内调用 `GrpcChannel::connect`；同一 runtime 内可克隆 channel 供多个角色共享。
  使用另一个 Tokio runtime 时，应在其中重新连接。
  同一 HTTP/2 连接上的慢消费流可能拖慢发布响应。对发布时限敏感的服务应分别调用 `connect` 建立生产和消费连接。
- 一个 `HttpClient` 的克隆、生产者和注册句柄共享端点选择状态。使用加权轮询时，每次发布和每个注册句柄的首次选址都会推进轮询。
  注册句柄固定使用选中的节点，订阅、退订和心跳每次都新建连接。需要独立选择状态时创建独立客户端。
- `TcpClient` 是配置与工厂句柄，每次创建生产者或消费者都会建立独立 TCP 会话。

`GrpcProducer` / `HttpProducer` 没有 Java `AutoCloseable.close()` 的对应方法。
它们持有共享连接句柄，释放一个角色不等于关闭其他角色使用的连接；消费者的后台任务需要另外关闭。

## 3. 拆分配置，显式保留部署身份

Java 通常把身份、认证、组名放在一个配置对象中；Rust 将其拆分为客户端配置与角色选项。

| Java 配置 | Rust 配置 |
| --- | --- |
| gRPC `serverAddr` / `serverPort`，TCP `host` / `port` | `Endpoint::new(host, port)?`，传入 `GrpcConfig::new` / `TcpConfig::new` |
| HTTP `liteEventMeshAddr` 的分号分隔地址 | `EndpointSet::new([...])?`，传入 `HttpConfig::new` |
| HTTP 地址中的权重、`loadBalanceType` | `Endpoint::with_weight(...)`、`HttpConfig::with_load_balance(...)` |
| `env` / `idc` / `sys`；TCP `UserAgent.subsystem` | `Identity::default().with_env(...).with_idc(...).with_system(...)` |
| HTTP `ip` / `pid`；TCP `UserAgent.host` / `pid` | `Identity::with_ip(...)` / `with_process_id(...)`。TCP 要求 PID 可解析为有符号 32 位整数，HTTP 和 gRPC 要求非空 ASCII 数字串，保留前导零 |
| `userName` / `password` | `Credentials::new().with_basic(...)` |
| TCP `UserAgent.token` | `Credentials::with_token(...)`，gRPC 不支持此项 |
| `producerGroup` / TCP pub `UserAgent.group` | 创建发布端时直接传 `group`。gRPC 应答端使用 `GrpcConsumerOptions::with_reply_producer_group(group)`，默认 `DefaultProducerGroup` |
| `consumerGroup` / TCP sub `UserAgent.group` | 直接传 `group`，gRPC 流用 `GrpcConsumerOptions::new(group)` |
| 请求超时毫秒数 | 在所选协议配置上调用 `with_request_timeout(Duration)` |
| Java TCP 的 `reconnect()` 调用 | `TcpConfig::with_reconnect(ReconnectPolicy)` 配置后续断线恢复，用 `with_max_retries(0)` 禁用重连 |

`Endpoint` 的 host 不带 URL scheme、路径或内嵌端口，端口类型为 `u16` 且不能为零。
HTTP 端点集合不能为空。角色创建时要求组名非空，不再隐式使用 Java 默认组名。
TCP 的完整 `UserAgent` 不作为公共配置暴露，不能逐项照搬其 `path`、`version`、`purpose` 等字段。

### 默认值对照

| 项目 | Java SDK | Rust SDK |
| --- | --- | --- |
| 端点 | gRPC `localhost:10205`；HTTP `localhost:10105`；TCP 由调用方提供 | 所有传输显式提供；Runtime 通常使用 gRPC 10205、HTTP 10105、TCP 10000 |
| gRPC `env` / `idc` / `sys` | `env` / `default` / `sys123` | `env` / `default` / `sys` |
| HTTP `env` / `idc` / `sys` | 均为空 | `env` / `default` / `sys` |
| HTTP `ip` / `pid` | `localhost` / 空字符串 | 本机 IPv4 / 当前进程 ID |
| 语言标识 | `JAVA` | `RUST` |
| gRPC 用户名 / 密码 | `username` / `passwd` | `GrpcConfig::new` 使用相同默认值 |
| HTTP/TCP 认证 | HTTP 默认空；TCP 由 `UserAgent` 提供 | 默认空 |
| 生产组 / 消费组 | gRPC/HTTP 默认 `DefaultProducerGroup` / `DefaultConsumerGroup` | 创建发布和订阅角色时分别传入，gRPC 流的回复生产组可单独覆盖 |
| HTTP 负载均衡 | 默认随机 | 默认 `LoadBalance::Random`；另有 `WeightedRandom`、`WeightedRoundRobin` |

为 `Endpoint::new` 分别传入主机和端口。Rust 支持 IPv4、IPv6 和 ASCII 主机名，国际化域名使用 Punycode。
HTTP 客户端拒绝 `127.1` 等有歧义的数字地址。

不要依赖默认身份保持不变，尤其是 gRPC 的 `sys123` 与 HTTP 的空身份字段。
按原部署填写 `Identity`，保持 topic、消费者组、订阅模式和鉴权身份一致。

`with_credentials` 替换整个认证对象，不会与 gRPC 默认值合并。
通用 `Credentials::default()` 本身仍为空；默认用户名/密码只由 `GrpcConfig::new` 提供。
Runtime 即使关闭鉴权也验证 gRPC 用户名和密码非空。Java gRPC 没有 token 认证配置。
Rust gRPC 连接前拒绝非空 token，返回 `Error::Config`。HTTP 使用 `token` 请求头，TCP 通过 HELLO 发送。

**凭据可见范围。** Runtime 1.12.0 可能把 Java 或 Rust 通过 gRPC 和 HTTP 发布时提供的密码随消息存储、投递。
关闭鉴权时使用非敏感占位值。开启鉴权时，存储和订阅方都可能接触发布凭据。
Rust 解码原生消息和 CloudEvent 时会丢弃 `passwd`、`token`，原始请求和其他客户端仍可能拿到这些字段。

HTTP 使用 RocketMQ 存储时同样应显式配置非空 basic 凭据：存储客户端拒绝空用户属性，即使 Runtime 关闭鉴权。HTTP 默认值仍与 Java 一样为空，示例显式提供随附 Runtime 的凭据。

### 超时和心跳

| 操作 | Java SDK 源码行为 | Rust SDK |
| --- | --- | --- |
| gRPC publish / batch | 配置声明 `timeOut = 5000`，这些路径未使用它设置 deadline | 默认实际执行 5 秒超时 |
| gRPC 原生消息 request/reply | 使用调用参数设置毫秒 deadline | 默认 5 秒，可按客户端或单次调用覆盖 |
| gRPC CloudEvent request/reply | 接收 `timeout` 参数，但没有应用它 | 同样执行默认或单次指定超时 |
| HTTP 请求 | 通用默认超时 15 秒，request 可传入单次超时 | 默认 15 秒，通过 `HttpConfig::with_request_timeout` 覆盖 |
| TCP publish / request/reply | 调用方传入业务超时 | 默认 20 秒；request/reply 可按单次覆盖 |
| TCP connect / 控制命令 | connect 1 秒；HELLO、LISTEN、订阅等通常 20 秒 | 默认分别为 1 秒 / 20 秒，使用 `with_connect_timeout` / `with_control_timeout` 覆盖 |

gRPC 流建立另有等待响应头的 15 秒限制，不限制已建立流的存活时间。
Rust 的 gRPC 接收上限默认为每条 protobuf 消息 8 MiB。通过 `GrpcConfig::with_max_decoding_message_size(bytes)` 修改时，
请为 Runtime 追加的元数据留出空间。流投递超限会在调用 handler 前终止消费流，`join()` 返回 gRPC 错误码 11。
业务消息 TTL 与请求超时是两个不同参数，不能互相替代。
对于 TCP，Java 和 Rust 的请求超时都限制本地等待。Runtime 1.12.0 另用消息的 `ttl` 设置上行 broker 请求期限，缺省为 3 秒。
参见[设置两个时限的 TCP 示例](examples/tcp/request_reply.rs)。

Rust 与 Java SDK 使用相同的默认心跳周期。首次调度从心跳任务启动时算起。

| 协议 | 首次调度 | 后续周期 | Rust 行为 |
| --- | --- | --- | --- |
| gRPC 流和 webhook | 10 秒 | 30 秒 | 没有活动订阅时跳过 RPC。用 `GrpcConfig::with_heartbeat_interval` 调整周期 |
| HTTP | 30 秒 | 30 秒 | 创建注册句柄时开始计时，仅为已确认的订阅发送心跳 |
| TCP | 30 秒 | 30 秒 | 每条连接最多等待一个心跳响应。用 `TcpConfig::with_heartbeat_interval` 调整周期 |

gRPC 和 TCP 的周期应短于 Runtime 的会话过期时间（`eventMesh.server.session.expiredInMills`，默认 60000 毫秒），并留出调度和网络余量。

Java gRPC 的 `useTls` 配置并未改变当前生产者/消费者的 `usePlaintext()` 路径；Rust gRPC 也只提供明文连接。
HTTP 的 HTTPS 使用 `HttpConfig::with_tls()`。Java 的 JKS 配置及连接池参数没有逐项对应的 Rust 公共 setter。
Rust HTTP 默认不读取环境代理，需通过 `with_proxy_from_env(true)` 显式启用。

Java SDK 1.12 按消息类型分别创建 HTTP 生产者客户端。Rust 中从同一个 `HttpClient` 及其克隆创建的生产者默认共享发布连接池。
Runtime 1.12.0 使用 standalone、RabbitMQ 等同步完成回调的存储插件时，一次发布可能收到两份响应，下一次发布就可能误用上一次的结果。
这类部署建议在 `HttpConfig` 上调用 `with_publish_connection_reuse(false)`。代理到 Runtime 的连接复用需另行配置。

## 4. 迁移消息构造和发布

Java 有两个同名的原生消息类：gRPC/HTTP 使用 `org.apache.eventmesh.common.EventMeshMessage`，
TCP 使用 `org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`。
Rust 所有传输统一使用公共 `EventMeshMessage`，由传输层负责 wire 编码。

| Java 字段 / 访问方式 | Rust API |
| --- | --- |
| `topic`；TCP `topic` | `topic()` / `EventMeshMessage::new(topic, content)?` 的第一个参数 |
| `content`；TCP `body` | `content()` / `new` 的第二个参数，原生内容为 `String` |
| `bizSeqNo`；TCP properties 的 `seqnum` | `biz_seq_no()` / `with_biz_seq_no(...)` |
| `uniqueId`；TCP properties 的 `uniqueid` | `unique_id()` / `with_unique_id(...)` |
| `getProp("ttl")`；TCP properties 的 `ttl` | `ttl_millis()` / `with_ttl_millis(i64)` |
| `getProp("datacontenttype")`；TCP headers 的同名键 | `data_content_type()` / `with_data_content_type(...)` |
| 业务 `prop` / properties | `properties()`、`get_prop(...)`、`with_property(...)?`、`set_prop(...)?` |
| EventMesh 的 `queueid`、`queueoffset`、`messageid`、`destination` | `delivery_context().and_then(\|ctx\| ctx.attribute("queueoffset"))` 等只读访问 |
| RocketMQ 的 `uniq99key` 等存储插件属性 | `get_prop("uniq99key")`，由应用决定是否转发 |
| 收到的协议描述、身份、内部路由属性 | `delivery_context()`，再读取 `protocol_description()` / `attribute(...)` |

EventMesh 的队列位置、`messageid` 和 `storetimestamp` 只描述原始投递。SDK 在重新发布和回复时过滤这些字段。
原生消息的业务 ID 请继续使用 `unique_id()` 和 `biz_seq_no()`。

Java TCP 示例中的 `keys` 用 `get_prop("keys")` 读取。Java Runtime 只从原生消息 headers 中提取
`datacontenttype`，其他业务字段应放入 properties。Rust 会合并实际收到的 headers，无法恢复上游已丢弃的字段。
`EventMeshMessage` 不是可直接替换 Java JSON DTO 的稳定序列化契约，不要自行拼装它来代替传输层编码。

例如，Java gRPC 发布代码片段：

```java
EventMeshGrpcClientConfig config = EventMeshGrpcClientConfig.builder()
    .producerGroup("orders-producer")
    .build();
EventMeshMessage message = EventMeshMessage.builder()
    .topic("orders.created")
    .content("{\"id\":42}")
    .bizSeqNo("order-42")
    .uniqueId("event-42")
    .build();
message.addProp("ttl", "4000");
message.addProp("datacontenttype", "application/json");
message.addProp("tenant", "store-a");
try (EventMeshGrpcProducer producer = new EventMeshGrpcProducer(config)) {
    Response response = producer.publish(message);
    // 按 Java 调用路径检查 null、响应码或异常。
}
```

Rust 对应完整程序，显式保留 Java gRPC 默认的 `sys123`；实际迁移时替换为部署现用身份与认证：

```rust,ignore
use std::time::Duration;

use eventmesh::{
    config::{Credentials, Endpoint, GrpcConfig, Identity},
    EventMeshMessage, GrpcChannel, GrpcProducer,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let config = GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)
        .with_identity(Identity::default().with_system("sys123"))
        .with_credentials(Credentials::new().with_basic("username", "passwd"))
        .with_request_timeout(Duration::from_secs(5));
    let channel = GrpcChannel::connect(config).await?;
    let producer = GrpcProducer::new(channel, "orders-producer")?;
    let message = EventMeshMessage::new("orders.created", r#"{"id":42}"#)?
        .with_biz_seq_no("order-42")
        .with_unique_id("event-42")
        .with_ttl_millis(4_000)
        .with_data_content_type("application/json")
        .with_property("tenant", "store-a")?;
    let receipt = producer.publish(message).await?;
    println!("published: {receipt:?}");
    Ok(())
}
```

Rust 的发布、广播和请求方法直接接收 `EventMeshMessage`、`Message` 或启用 `cloud_events` 后的 `cloudevents::Event`。
回调和请求方通过 `Message` 枚举区分收到的消息类型。对 CloudEvent 调用 `into_event_mesh()` 会返回错误。
转发原生消息时用 `message.retarget(topic)?` 修改目标主题并清除旧的投递上下文。正文、属性（含插件扩展）、ID、TTL 和媒体类型保持不变。
如业务使用消息 ID 去重，显式保留旧 ID；不要依赖两种 SDK 自动生成 ID 的格式相同。

还有三处需要调整：

- **保留字段不再放进业务 properties。** `ttl`、`seqnum`、`uniqueid`、`datacontenttype` 使用专用字段；
  `username`、`cluster` 等使用客户端配置或只读 delivery context。
  `timeout` 是 Runtime 推送时限，不能用作原生业务属性。发送 CloudEvent 时该扩展也会被过滤。
  `set_prop` 和 `with_property` 遇到保留键时立即返回 `Error::InvalidArgument`。
- **构造成功不代表可发布。** 原生消息接收时保留能放入 `i64` 的数值 TTL，畸形值会解码失败；
  新发布、广播和发起请求时，显式设置的 TTL 必须是正整数毫秒。只有 gRPC 请求应答要求它不超过 `i32::MAX`。
  gRPC/HTTP 未设置时发送 4000 ms，TCP 未设置时交给 Runtime。gRPC 和 TCP 拒绝零字节正文，允许纯空白正文。
  回复有独立的校验规则。TCP 原生回复拒绝零长度正文，允许非空的纯空白正文，TTL 未设置时继承请求值。
- **HTTP 原生属性发送范围不同。** Java HTTP 原生 producer 只组装固定字段，不发送完整业务 `prop` map；
  Rust 会将业务属性和显式内容类型编码进 `extFields`，并在缺少业务 ID 时补齐。
  原先在 Java HTTP 中未发出的业务属性，迁移后可能开始到达消费者。
  Runtime 1.12 经 RocketMQ 投递的原生 HTTP 回调可能缺少标准内容类型，此时 `data_content_type()` 返回 `None`。
  HTTP 表单可编码空字符串，RocketMQ 仍会拒绝零长度正文。

Java 可以把任意字符串放进 `prop`，Runtime 转换为 CloudEvents 扩展时只接受小写 ASCII 字母和数字组成的非空名称。
Rust 在出站编码时对非法名称返回 `Error::InvalidMessage`，包含原始键名。请显式映射 `order_id`、`orderId` 等名称，
避免把不同属性归并到同一个键。原始消息不因编码失败被改写。

## 5. 迁移流式处理和通知回调

迁移 Java gRPC 的 `ReceiveMsgHook<T>` 或 TCP 的 `ReceiveMsgHook` 时，gRPC 混合流可以直接沿用按消息决定是否回复的逻辑。

| Java 回调结果 | Rust 专用回调 | Rust gRPC 混合流 `open_mixed` |
| --- | --- | --- |
| `Optional.empty()` | `NotificationHandler::notify` 返回 `Ok(())` | `Ok(None)`，不发送业务回复 |
| `Optional.of(reply)` | `RequestHandler::handle_request` 返回 `Ok(reply.into())` | `Ok(Some(reply.into()))`，发送业务回复 |
| 抛出异常 | `Err(error)`，按传输处理 | `Err(error)`，流结束，`join()` 报错 |

Java gRPC 的 `getProtocolType()` 不再有对应方法，由收到的 `Message` variant 表达消息类型。
handler 必须满足 `Send + Sync + 'static`，也可以使用符合约束的异步闭包。
业务失败可用 `.map_err(eventmesh::Error::handler)?` 包装为 `Error::Handler`，原始错误可以从 `source()` 读取。
日志建议只记录 `message.kind()`、业务 ID 和处理结果，避免直接打印完整的 CloudEvent。
SDK 托管的 HTTP webhook 实现 `webhook::NotificationHandler`，可直接传入[参数类型为 `Message` 的异步闭包](examples/http/consumer_server.rs)，返回 `Result<()>`。成功时确认收到消息，失败时请求 Runtime 重投。需要返回业务消息时使用 gRPC 流或 TCP。

异步原生消息消费者可以写成下面的完整程序。它同时等待消费任务结束与 Ctrl-C，避免后台已经失败却仍只等退出信号：

```rust,ignore
use eventmesh::{
    config::{Endpoint, GrpcConfig, GrpcConsumerOptions, Identity},
    GrpcChannel, GrpcStreamConsumer, Message, NotificationHandler, Subscription,
};

struct Orders;

impl NotificationHandler for Orders {
    async fn notify(&self, message: Message) -> eventmesh::Result<()> {
        let message = message.into_event_mesh()?;
        println!("received topic={}", message.topic());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let config = GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)
        .with_identity(Identity::default().with_system("sys123"));
    let channel = GrpcChannel::connect(config).await?;
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("orders-consumer"),
        [Subscription::new("orders.created")],
        Orders,
    )
    .await?;

    tokio::select! {
        result = consumer.join() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            consumer.shutdown();
            consumer.join().await
        }
    }
}
```

### 订阅与同步回复

| Java | Rust |
| --- | --- |
| `SubscriptionItem` | `Subscription::new(topic)`，默认 Cluster + Async |
| `SubscriptionMode.CLUSTERING` / `BROADCASTING` | `DeliveryMode::Cluster` / `Broadcast`，通过 `with_delivery_mode` 设置 |
| `SubscriptionType.ASYNC` / `SYNC` | `DeliveryType::Async` / `Sync`，通过 `with_delivery_type` 设置 |

同组同主题的 Java 和 Rust gRPC 订阅者需要使用相同的投递模式。Runtime 1.12 的每个节点沿用首次注册的模式。
例如，Java 先注册了集群消费，随后注册广播的 Rust 实例即使使用独立身份、注册成功，也可能只收到部分消息。
切换模式前先清除该组在此主题上的全部旧注册，或使用新消费组并规划消费起点和去重。

gRPC 流和 webhook 的广播范围由 Runtime 决定。Runtime 1.12 优先在本节点的 IDC 内广播，找不到匹配的订阅者时才回退到全部 IDC。
Java 和 Rust 客户端的 IDC 默认值都是 `default`，随附 Runtime 的 `eventMesh.server.idc` 为 `DEFAULT`。匹配区分大小写。
如果仅把 Rust 的 `Identity::with_idc` 改成 `DEFAULT`，同组仍用 `default` 的 Java 客户端可能收不到广播。
混合部署时请协调同组配置。每个 IDC 需要独立副本时，可使用不同消费组并分别管理消费进度。

仅处理请求时，使用集群订阅和返回 `Result<Message>` 的请求回调。TCP 要求 `DeliveryType::Sync`。
gRPC 的 `open_requests` 会把整条流的消息交给请求回调，也可以使用默认的 `Subscription::new(topic)`。
下面的 `reply` 可以直接传给 `GrpcStreamConsumer::open_requests` 或 `TcpClient::request_consumer`。

```rust,ignore
use eventmesh::{DeliveryType, EventMeshMessage, Message, Subscription};

fn subscription() -> Subscription {
    Subscription::new("orders.query").with_delivery_type(DeliveryType::Sync)
}

async fn reply(request: Message) -> eventmesh::Result<Message> {
    let request = request.into_event_mesh()?;
    let response = EventMeshMessage::new(request.topic(), r#"{"status":"ok"}"#)?;
    Ok(Message::from(response))
}
```

请求方用 `request_reply(message).await`，或 `request_reply_with_timeout(message, Duration::from_secs(10)).await`。
完整工作流见 [gRPC request/reply](examples/grpc/request_reply.rs) 与 [TCP request/reply](examples/tcp/request_reply.rs)。
返回新业务消息即可，SDK 自动恢复当前请求的回复路由，不需要应用手工复制 correlation 属性。

如果原 Java 回调有时返回空、有时返回业务消息，请按传输方式选择入口。

- `TcpClient::consumer_with_requests(group, notify, reply)` 按实际帧命令分派。只有 `REQUEST_TO_CLIENT` 调用 `reply`。
  Runtime 沿用同组先订阅者的主题设置。Java 和 Rust 使用同一个消费组时要协调订阅类型。收到没有对应回调的帧时，
  Rust 停止消费且不发 ACK，`join()` 返回 `Error::Unsupported`。
- `GrpcStreamConsumer::open_mixed(channel, options, subscriptions, handler)` 接收一个异步回调。
  回调接收 `Message`，按与 Java 发送方约定的主题或业务字段处理消息，再返回 `Result<Option<Message>>`。
  SDK 用当前请求的路由发送 `Some(reply)`。对请求返回 `None` 可能导致调用方超时。
  Java 发布和请求使用相同的消息构造逻辑，Runtime 的流式投递没有可靠的逐条请求标志。
  同一个异步订阅也可能收到请求，不能用订阅类型或 RocketMQ 的关联字段判定。

在 Runtime 1.12.0 和 RocketMQ 上，新生产组首次发布后立即向同一主题发起 gRPC 请求时，Broker 可能尚未建立回复通道，
请求会超时。此时可为发布和请求配置不同的生产组，两个生产者可以复用同一条 `GrpcChannel`。

### 并发和错误处理并不相同

| 传输 | Rust 调度 / 成功结果 | handler 失败后的行为 |
| --- | --- | --- |
| gRPC 流 | 默认串行，`with_max_concurrent_handlers(n)` 可增加并发并改变回复顺序。通知处理成功后不发送独立业务 ACK 帧 | 返回错误或任务 panic 会结束当前消费流，由 `join()` 报告；不会自动重建流 |
| TCP | 每个角色串行调用 handler；成功后发送对应 TCP ACK | 返回错误或 unwind panic 不发送回复/ACK，关闭该投递所属会话，按重连策略恢复 |
| SDK 托管 HTTP | HTTP 请求可并发调用 handler；成功返回 `WebhookReply::ok()` | 返回错误时发送 `WebhookReply::retry(...)`；由 Runtime 决定重投 |

Java gRPC `SubStreamHandler` 捕获 handler 异常后记录日志并继续；Rust 的终止行为需要应用明确处理。
Rust 在 handler 或解码失败时停止分派，等待在途 handler 完成，并在流仍可用时限时发送已入队的回复。`join()` 保留最初的失败。
不要把所有 handler 失败都理解为自动重试：TCP 的恢复不恢复业务状态，HTTP/gRPC 的处理方式也不同。
TCP 的 panic 捕获仅适用于 unwind，`panic = "abort"` 无法捕获；应用副作用仍需幂等。

## 6. 迁移 HTTP 回调与 TCP 初始化

### HTTP：保留已有服务，或交给 SDK 托管

Java HTTP consumer 本身负责注册 URL，不为应用启动回调服务器。迁移时有两种选择：

- 已有 Web 服务：使用 `client.webhook_registration(group, url)?` 管理一个 URL 的订阅和心跳，`http-client` feature 即可。
  用 `eventmesh::http::codec::parse_push_body(body)?.to_message(&headers)?` 解码，传入请求的 `http::HeaderMap`。
  成功/失败分别返回 JSON 格式的 `WebhookReply::ok()` / `WebhookReply::retry(...)`。
  不能只解析 `content` 后一律构造成原生消息，否则会丢失 CloudEvents 方言。
- 新建托管回调：使用 `HttpClient::consumer(group, webhook, subscriptions, handler).await`，启用 `http-server`。
  SDK 先绑定回调 socket，再注册订阅，并持有 server、心跳和订阅生命周期。
  注册期间可能已有回调进入。注册失败时，SDK 会先取消正在执行的 handler，并在连接可用时回复 RETRY。

托管服务检查回调表单的 `extFields.rsp0group`。组名与注册组不一致时直接返回 RETRY，缺少该字段时仍检查主题。
外层表单表示本次投递目标，内层 CloudEvent 可能带有上次投递的组名。这项检查只用于路由。
独立 `WebhookServer` 不检查注册的主题或组，请为每个注册使用专用 URL。其 CloudEvent handler 看不到外层表单。
如需自行筛选，请自建回调端点，在 `to_message` 前检查 `parse_push_body` 返回的 `topic` 和 `extfields` JSON 里的 `rsp0group`。

托管注册和补偿退订都失败时，`HttpClient::consumer` 返回 `Error::Cleanup`，调用方拿不到句柄。
如需保留重试清理的能力，可[单独绑定 `WebhookServer`](src/transport/http/server.rs)，将 `server.url()` 传给
`client.webhook_registration`。先持有注册句柄，再调用 `subscribe_all`。失败或取消后仍可用同一句柄在原节点调用 `close()`。

外部回调注册前，应用须已提供 Runtime 可达的 HTTP(S) URL。HTTP 和 gRPC 均会检查主机和显式端口（1–65535）。监听通配地址时，请单独配置对外 URL。
注册和注销期间保持回调服务运行，见[自托管示例](examples/http/consumer_custom.rs)。取消独立 `WebhookServer` 的服务 future 会停止分派并取消待完成的回调。正常停机可触发 graceful shutdown 信号并等待服务退出。
注册后同时等待 `registration.join()` 和 Ctrl-C。若 Runtime 永久拒绝心跳，`join()` 会返回错误，应用应调用 `close()` 注销订阅。

```rust,ignore
use eventmesh::{
    combine_cleanup_results,
    config::{Endpoint, HttpConfig},
    HttpClient, Subscription,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let endpoint = Endpoint::new("127.0.0.1", 10_105)?;
    let client = HttpClient::new(HttpConfig::new(endpoint))?;
    let url = "http://127.0.0.1:8081/eventmesh/callback";
    let registration = client.webhook_registration("orders-consumer", url)?;
    let result: eventmesh::Result<()> = async {
        registration.subscribe_all([Subscription::new("orders.created")]).await?;
        tokio::select! {
            result = registration.join() => result,
            signal = tokio::signal::ctrl_c() => signal.map_err(eventmesh::Error::from),
        }
    }
    .await;
    // 即使订阅响应丢失，Runtime 也可能已登记该回调。
    combine_cleanup_results(result, registration.close().await)
}
```

回调 URL 必须从 Runtime 所在网络可达；容器中的 `127.0.0.1` 不指向宿主机应用。
托管方式用 `WebhookOptions::with_advertise_url` 设置可达地址。默认监听上报 URL 的路径，未设置时使用 `/eventmesh/callback`。
Rust 内置服务按字面路径匹配。请对路径段中的非 ASCII 字符做百分号编码，避免重复斜杠。
例如，Runtime 1.12 会将 `/orders//events` 改成 `/orders/events`，注册成功后回调仍可能返回 404。
若代理将 `/orders` 改写为 `/internal`，同时配置 `with_local_path("/internal")`，对外地址仍保留 `/orders`。
内置服务对编码后的完整表单默认限制为 2 MiB，超限返回 HTTP 413。按需用
`WebhookOptions::with_max_body_bytes` 或 `WebhookServer::with_max_body_bytes` 调整，计算时要计入百分号转义和元数据。
完整实现见 [托管 HTTP consumer](examples/http/consumer_server.rs) 与 [应用自托管回调](examples/http/consumer_custom.rs)。

gRPC webhook 注册同样需要一个 HTTP 回调服务。仅启用 `grpc` 不会启动服务器；
若使用 SDK 的 `webhook::WebhookServer`，还需启用 `http-server`。
**不支持用 gRPC webhook 接收完整 CloudEvent。** 1.12.0 和上游 `da665d1d3` 的回调都只保留数据，
缺少顶层事件属性。Rust 解码时返回 `Error::Unsupported`，应用应改用 `GrpcStreamConsumer`。
HTTP 发布的 CloudEvent 仍从 HTTP 回调的 `content` 解码。即使 HTTP 或 TCP 发布成功，原生消息和 CloudEvent 也可能无法投递到 gRPC 流。需要 gRPC 流时请使用 gRPC 发布。

### TCP：由角色创建完成握手和接收准备

消费通知时，Java 的 `init → registerBusiHandler → subscribe → listen` 改为
`TcpClient::consumer(group, handler).await → consumer.subscribe(subscription).await`。
创建消费者时已完成 HELLO 和 LISTEN；不再手工调用 `init`、`listen` 或维护心跳。
生产者也在 `client.producer(group).await` 时连接并握手。

**在同一 TCP 主题上切换到 CloudEvent 前，先升级所有读取端。** Java 1.12 在[创建客户端](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/EventMeshTCPClientFactory.java)时固定消息类型。
[原生消费者](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/impl/eventmeshmessage/EventMeshMessageTCPSubClient.java)收到 CloudEvent 后可能解出 `topic=null`、`body=null` 的 `EventMeshMessage`。
异步回调若正常返回，Java 仍会[发送 ACK](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/impl/AbstractEventMeshTCPSubHandler.java)，业务可能漏处理这条消息。

1. 混部期间继续发布原生消息。Rust 消费者启用 `tcp,cloud_events`，按帧中的 `protocoltype` 解码，在回调中处理 `Message::EventMesh` 和 `Message::CloudEvent`。
2. 核对所有订阅该主题的消费组，确认旧原生消费者都已退出，验证新消费者能处理两种消息后再切换生产者。无法同步升级时，将 CloudEvent 发往独立主题。
3. 回滚时先停发 CloudEvent，保留兼容消费者处理积压、重试和死信，再恢复 Java 原生消费者。使用独立主题时，回滚期间保持隔离。

Java 生产者会先调用回调再完成已匹配的请求。Rust 将匹配的回复直接交给请求 future。
把正常回复的业务操作移到 `request_reply().await?` 后。迟到的成功回复可由 `producer_with_handler` 处理，
迟到的 `RESPONSE_TO_CLIENT` 错误响应直接丢弃。新请求头的 `seq` 是 UUID，按不透明字符串处理。

**TCP 投递 ACK 的正文有变化。** Java SDK 1.12 的 [`MessageUtils`](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/common/MessageUtils.java) 会复制收到的正文。
Rust 对异步、广播、请求和响应这四类 `*_TO_CLIENT_ACK` 都发送空正文，使用对应的 ACK 命令和原始 `seq`，不复制投递属性。
Runtime 1.12 在原会话上按命令和序列号处理这两种 ACK。自定义代理若依赖回显正文，请调整关联逻辑。
业务回复 `RESPONSE_TO_SERVER` 仍然携带 handler 返回的正文。Runtime 发给生产者的发布回执也保持原样。

Runtime 1.12.0 上，Java 和 Rust 并发 TCP 发布都可能超时或收到错配的 ACK。
Rust 在处理 ACK 的成功或拒绝状态前核对回显字段。原生消息用帧序号核对事件 ID，CloudEvent 逐项核对 `source` 和 `id`。
身份不符或字段重复时返回 `Error::Protocol`。没有可核验字段时按帧序号关联。
`TcpConfig::with_serialized_publish(true)` 可把一个 Rust producer 的 `publish` 串行化，默认关闭。
排队和等待 ACK 共用请求超时。其他连接和迟到的请求仍可能影响服务端。超时或 ACK 错配后请先按业务 ID 查证结果。

Runtime 对 TCP 内容另有 `eventMesh.server.maxEventSize` 限制。配套配置是 1000 个 UTF-16 码元，超长回复可能令请求方超时。
Rust 可按部署开启 `TcpConfig::with_max_event_size(1000)`，超限发送返回 `Error::InvalidArgument`。
超限回复会停止消费者，不发送回复或 ACK，`join()` 报告该错误。JSON 数字在两端的格式可能不同，建议为临界长度预留空间。

Rust 默认启用断线重连，重试次数不设上限，指数退避从 1 秒增长到最多 30 秒。
TCP 业务帧必须声明 `protocoltype`。缺少或无法识别该值会返回 `Error::Protocol`，
缺少 CloudEvents 功能会返回 `Error::Unsupported`。JSON 解码错误由 `Error::Codec` 保留，
原生字段校验失败返回 `Error::InvalidMessage`。请求回复直接返回这些错误。
推送解码失败时不调用 handler，也不发送 ACK。重连禁用或次数耗尽时，`join()` 返回原始解码错误。
Java 重连时先重放订阅再执行 LISTEN。Rust 先执行 LISTEN，再逐项恢复订阅。已确认主题可以先投递，新主题等待确认。
生产者在 HELLO 成功后重置重试次数，消费者在 LISTEN 和全部订阅恢复成功后重置。反复在重放期间断线会耗尽有限的重试次数。
Java 心跳只在通道已失活时触发重连。Rust 收到匹配序号的心跳拒绝，或连续两次等待响应超过控制超时，也会按重连策略恢复。
重放订阅或 LISTEN 遭拒或超时会终止消费者。`join()` 返回的 `Error::TcpReplay` 保留原始错误，操作为 `TcpReplayOperation::Subscribe { topic }` 或 `TcpReplayOperation::Listen`。

`unsubscribe_all()` 对应 Java 无参数 `unsubscribe()`，清空当前会话的全部订阅；会话就绪且无订阅时在本地直接成功。
完全相同的订阅只有在当前连接完成 LISTEN 和订阅恢复后才会在本地成功。重放开始前，请求可能返回 `Error::ChannelClosed`。
相同 topic 更改模式或类型、广播搭配 `Sync` 都会返回 `Error::Unsupported`。
同组修改模式或类型时，先协调旧实例全部退出该主题，再注册新集合。Runtime 会保留该组该主题的首个配置直到最后一个会话离开。
旧 Java 客户端退订后可能在重连时重放旧订阅，应停止旧实例。使用新组并行升级时，先规划起始位点和重叠期间的去重。
切换到同步投递后应验证请求方可收到业务回复。

已入队的订阅或退订如果遭拒、超时或被取消，SDK 会关闭原会话，
重连后仅重放已确认的订阅。已开始的业务操作仍可能产生副作用。
如需保留部分 topic，应重新规划会话，而不是尝试向 TCP unsubscribe 传入子集。
参考 [TCP consumer](examples/tcp/consumer.rs)、[生产者](examples/tcp/producer.rs) 与 [广播](examples/tcp/broadcast.rs)。

## 7. 明确元数据、内容类型和连接归属

以下是有意保留的 Java/Rust 行为差异：

| 场景 | Java SDK 源码行为 | Rust 行为与迁移动作 |
| --- | --- | --- |
| 转发收到的 CloudEvent | gRPC 只在扩展缺失时补身份/认证，可能沿用原发送方的凭据和路由 | 新发布、广播、请求从副本中过滤已知传输/投递属性，使用目标客户端配置；需要另一身份时配置另一客户端 |
| 构造业务回复 | gRPC 先复制请求属性再合并回复属性。TCP 发送回调返回的消息 | gRPC 和 TCP 都从当前请求恢复已知路由。业务属性只取自返回的消息，需要回传的字段请显式复制 |
| gRPC 回复纯文本或二进制 | `SubStreamHandler` 无条件标为 `application/json`，并未转换内容 | 保留声明的内容类型与 payload，按 Runtime 规则选择 protobuf oneof；Rust `Data` variant 可能归一化 |
| gRPC 原生请求收到 CloudEvent 回复 | 原生 producer 按原生类型读取 | 按回复协议返回 `Message::CloudEvent`，需要 `cloud_events` feature |
| TCP 请求的 CloudEvent 整数 TTL | 原样发送 JSON 数字，Runtime 上行路径要求字符串 | 仅在请求副本中改成十进制字符串，无法解析的 TTL 在本地报错 |
| TCP 通知回调返回消息 | 异步、广播和生产者收到的未匹配响应也可能触发回复 | 仅请求帧能回复。通知回调返回 `Result<()>`，不能返回业务消息 |
| TCP handler 跨过一次重连后完成 | 回复使用回调 channel，ACK 使用客户端当前 channel，可能跨会话确认旧投递 | 投递绑定 socket generation，旧结果不会在新连接发送回复/ACK；旧 handler 失败也不关闭新的健康连接 |

原生消息的 `DeliveryContext` 只读，生产者开启新操作时忽略它。不要把它复制到业务 properties；
回复路由由 SDK 从当前请求恢复，ACK 仍关联原接收帧。保留键按确切名称分类，不是按前缀过滤，
例如业务属性 `requestid` 不会因为以 `req` 开头而被删除。
业务消息里的 `url`、`clienttype` 和 `consumergroup` 可按普通属性读写，不改变订阅或心跳设置。
HTTP Runtime 会把命令头 `code` 和 `version` 写进事件，这两个键在三种协议上都保留。

**应用决定哪些插件属性随消息转发。** Rust 原生消息的 `properties()` 和 CloudEvent 的扩展会保留这些字段。
转发原生消息时可用 `message.retain_properties(|key, _| matches!(key, "tenant" | "orderid"))` 只保留指定属性。
移除单个属性用 `message.remove_prop("uniq99key")`，CloudEvent 用 `event.remove_extension("uniq99key")`。
gRPC 和 TCP 回复仍自动继承当前请求的 `correlation99id` 和 `reply99to99client`。Runtime 还会读取
`store99time`、`leave99time` 和 `arrive99time` 计算 TCP 重试时限，这些字段只属于原投递。

使用 RocketMQ 时，以下插件扩展可能改变目标端行为。Java 原生 HTTP 的固定表单不传递这些自定义属性，
迁到 Rust 后它们会进入 `extFields`。Java 原生 gRPC、TCP 和 CloudEvent 也可以携带这些属性。

| 插件扩展 | 迁移时核对的行为 |
| --- | --- |
| `uniq99key` | 映射为 `UNIQ_KEY`。直接转发可能复用旧的 RocketMQ 客户端消息 ID，与业务 `unique_id()` 相互独立 |
| `delay`、`tran99msg`、`wait` | 控制延时级别、事务标志和是否等待存储确认。业务含义不同的同名字段请改名，例如 `orderdelayms` |
| `msg99type` | 可能覆盖 RocketMQ 回复标记。与 TCP 的 `msgtype` 用途不同 |
| `retry99topic`、`origin99message99id`、`reconsume99time` | 可能携带原来的重试信息。按目标主题的需要筛选 |

Java HTTP 消费者注册应用自己的回调地址，接收端自行决定保留哪些头。Rust 原生 HTTP 回调会在
`DeliveryContext::attribute` 中保留 `eventmeshcluster`、`eventmeship`、`eventmeshenv`、`eventmeshidc`。
同名正文属性仍可用 `get_prop` 读取。路由属性 `cluster` 和实例头 `eventmeshcluster` 含义不同。
百分号解码后含非法 UTF-8 的表单会在进入 handler 前被拒绝。带参数的 `+json` 回调保留原媒体类型与 JSON 值。
Java 1.12 的 HTTP CloudEvent 生产者根据 `datacontenttype` 查找整个事件的序列化器。
在默认配置下，省略媒体类型或使用 `application/octet-stream`、`application/problem+json` 都可能在发出 POST 前失败。
请分别验证 Java 和 Rust 发送端以及接收端。

Rust CloudEvents 模型直接支持 `String`、`Boolean`、`Integer` 扩展，[其他扩展类型支持有限](README.md#cloudevent-扩展字段类型)。
Java gRPC 发来的 URI、URI 引用和有效 UTF-8 字节扩展会转成字符串，时间戳扩展转成纳秒精度的 RFC 3339 字符串。
转发时这些扩展仍为字符串。标准 `time` 字段保持时间类型。
若非 UTF-8 的 `ce_bytes` 扩展到达 Rust 消费流，流会在调用 handler 前终止，`join()` 返回 `Error::InvalidMessage`。
需要传递二进制扩展时，两端请约定使用 Base64 字符串。此限制不适用于 gRPC 二进制正文。

发送过滤不修改原始事件。
新发送会去掉空白的流水号别名，避免有效 ID 旁边的空 `seqnum` 或 `bizseqno` 导致 Runtime 拒绝整条消息。
Java HTTP CloudEvent 生产者会重新生成 `bizseqno` 和 `uniqueid`，Java gRPC CloudEvent 生产者只补缺失的
`seqnum` 和 `uniqueid`。混部时请在收件端核对实际 ID。发送方已经覆盖的值无法在下游还原。
CloudEvent 的 `id`、`source`、`type`、`time` 和 `data` 由应用设置。
如果 Java gRPC 调用方依赖回复自动带回 `tenant`，迁移时请在新回复中显式设置该扩展。
直接返回收到的请求会保留业务扩展，handler 删除的扩展不会被补回。
gRPC 和 TCP 回复都可以省略 `subject`，由 SDK 填入请求主题。TCP 从请求补齐缺失的业务流水号、唯一 ID 和 TTL。
gRPC 为缺失的业务 ID 生成新值，TTL 默认 4000 毫秒。
对 CloudEvent 的 `subject`、`data` 等字段请使用标准 setter。使用同名扩展时，Rust 会在发送前返回 `Error::InvalidMessage`。
gRPC 支持 0.3 和 1.0。请求的 `ttl` 扩展只接受 `1..=i32::MAX` 毫秒的整数或十进制整数字符串。

**向现有 Java gRPC 原生消费者发送 JSON 时，请使用 `application/json`。** Java SDK 1.12 的原生解码器只读取
`text_data`。`application/json; charset=utf-8` 和 `application/octet-stream` 会选用 `binary_data`，
这两种消息均可能在发布成功后被 Java 读成空字符串。传递任意字节时，请让收发双方使用支持二进制的 CloudEvent。
Rust 原生 gRPC 流会校验二进制字段及序列化后的 `Any`。无法无损解码为 UTF-8 时返回 `Error::InvalidMessage`。
gRPC webhook 由 Runtime 1.12.0 先将 `Any` 转成文本再投递。无论回调服务使用 Java 还是 Rust，收到的文本都可能已经丢失字节。
需要保留二进制内容时，请用 CloudEvent 和 gRPC 流。

gRPC handler 应声明真实的内容类型：文本用 `text/plain`，JSON 提供合法 JSON 数据与对应类型。
Java 的 `SubStreamHandler` 会把纯文本回复也标成 `application/json`。有投递 ID 且带
`submessagetype=subscription_reply` 的此类回复按 JSON 解析，失败时保留标签并将文本放入 `Data::String`。
原始媒体类型无法恢复。普通 JSON 文本默认严格解析。若旧客户端对普通 gRPC CloudEvent 也有同类误标，
可以使用 `GrpcConsumerOptions::with_json_text_fallback(true)`。兼容模式下合法 JSON 仍为 `Data::Json`。
回送或转发错标的纯文本前，引入 `cloudevents::AttributesWriter` 并调用 `event.set_datacontenttype(Some("text/plain"))`。
SDK 对出站 gRPC CloudEvent 的 JSON 文本进行校验，非法内容返回 `Error::InvalidMessage`。

gRPC 一元业务回复需要 `submessagetype=subscription_reply` 标记和投递 ID（`seqnum` 或 `uniqueid` 至少一个非空）。
此时 CloudEvent 的 `statuscode` 和 `responsemessage` 可作为业务扩展，原生消息的这两个字段则保存在 `DeliveryContext` 中。
缺少标记或投递 ID 时，SDK 会按服务端状态检查一元响应中的 `statuscode`。订阅流中带标记和状态的帧表示 Runtime 对回复的处理结果。
新回复不隐式继承请求的状态、时间或 schema，需要这些值时请显式设置。
RocketMQ 的回复可能使用专用回复主题，不能假定它与请求主题一致。
gRPC 按声明的内容类型选择 protobuf 数据字段。UTF-8 字节可以作为文本或 JSON 发送。`application/protobuf` 的数据必须是完整序列化的 `google.protobuf.Any`。非法 UTF-8 文本和无法解码的 Any 在本地返回错误。Rust 重新编码 Any 时会丢弃未知字段，需逐字节保留时请使用双方约定的二进制类型。

Java CloudEvent builder 把 `Long` 扩展编码成十进制字符串。Rust 在出站转换后检查整数扩展是否在 i32 范围内。
较大的业务 ID 请显式传字符串。gRPC 发送时优先用 `seqnum`，HTTP 优先用 `bizseqno`，缺失或空白时回退到另一个字段。
Java 1.12 HTTP 生产者会重新生成 `bizseqno` 和 `uniqueid`。若依赖跨语言去重，先在消费端核实实际收到的键。

Rust 原生消息通过 `biz_seq_no()` 读取业务流水号。gRPC 和 TCP 优先选用非空白的 `seqnum`，再看 `bizseqno`。
HTTP 回调依次查找表单 `bizseqno`、`extFields.bizseqno` 和 `extFields.seqnum`。TCP 帧头的 `seq` 单独用于请求关联。
gRPC 和 TCP 回复已有流水号时，不再从请求补入另一种拼写。

Java TCP 示例中的 `msgtype=persistent` 可用 Rust 原生消息的 `.with_property("msgtype", "persistent")?`
或 CloudEvent 的 `.extension("msgtype", "persistent")` 表达。收到的原生值保留在 `DeliveryContext`，重新发送时需显式设置。
转发 CloudEvent 到 TCP 时会保留此扩展，可用 `event.remove_extension("msgtype")` 移除。
HTTP 和 gRPC 新发送时会过滤它，回复使用当前请求的值。此字段本身不保证消息持久化。

HTTP 发布时 `protocolversion` 取 CloudEvent 自身的 `specversion`，HTTP 命令头 `version` 保持 1.0。
CloudEvent 的 `source` 需要合法的 URI 引用，可以使用相对路径。
Rust 默认的 `serde_json` 和 Java Runtime 在转换 JSON 时都可能舍入数字。大整数 ID 和精确金额请使用十进制字符串。
用 Rust HTTP 发布二进制正文时，请自行设置媒体类型，包括[从 gRPC 转发](README.md#http-发布)的场景。
没有更具体的类型时可用 `application/octet-stream`。若省略类型，Runtime 1.12 可能将字节当作 JSON，改变正文或生成无法解析的回调。
对于 0.3 和 1.0 结构化 HTTP 回调，若正文仍使用显式 Base64 编码，在媒体类型缺省或为 `application/json-seq` 等非单个 JSON 文档类型时，Rust 按二进制解码。
RocketMQ 可将布尔和整数扩展转成字符串。

**TCP CloudEvents 仍受 Java Runtime codec 限制：** `datacontenttype` 必须为 `application/cloudevents+json`。
Rust 会在发送前验证；通常意义上的 `application/json` 或 `text/plain` 不能替代此值。
请用 `serde_json::json!({"id": 42})` 表达 JSON 对象，`serde_json::json!("hello")` 表达字符串值。
标为 JSON 的文本或字节必须是完整 JSON 文档，非法数据会在本地返回 `Error::InvalidMessage`。
任意字节可由应用约定 Base64 字段，或通过 gRPC CloudEvent 发送。gRPC 二进制数据未声明媒体类型时，Rust 和 Java 都保留缺省状态。
TCP CloudEvent 必须提供 data。新建回复省略 subject 时会沿用请求主题，空白 subject 会被拒绝。
回复编码失败时不会向 Runtime 发送成功 ACK。回复写入成功只代表本地写出，Runtime 未提供业务回复的处理确认。
Rust 收到非零状态的 `RESPONSE_TO_SERVER` 时记录 WARN 日志，包含回复帧的 `seq`、状态码和服务端描述，不会自动重发。
空闲连接关闭时 Rust 最多用 100 毫秒或更短的控制超时写入 GOODBYE，Java 客户端还会等待响应。

## 8. 显式关闭资源并观察失败

| Rust 角色 | 推荐结束方式 | 远端订阅处理 |
| --- | --- | --- |
| `GrpcStreamConsumer` | `shutdown()`，再 `join().await` | 停止流和心跳，不调用逐项 unsubscribe RPC；流限制见下一节 |
| `GrpcWebhookConsumer` | `close().await` | 按 URL 注销已确认订阅，失败项可以重试。单独停止本地任务不注销远端 |
| `HttpConsumer` / `WebhookRegistration` | `close().await` | 等待已提交心跳，停止后续调度，注销跟踪的订阅，再等待本地任务 |
| `TcpConsumer` | 需要排空时先 `unsubscribe_all().await` 和 `drain().await`，再 `shutdown()` 和 `join().await` | 退订只改变当前会话的订阅，排空单独等待本地投递 |
| `TcpProducer` | `shutdown()`，再 `join().await` | 没有消费订阅；join 仍用于观察终止的连接/推送 handler 错误 |

gRPC 的每批主题须唯一。活动主题变更模式或投递类型时返回 `Error::Unsupported`。
同一客户端身份的同一主题若注册多个回调，Runtime 的心跳可能只刷新首项，建议拆分消费组。
同一个 `GrpcChannel` 及其克隆会拒绝第二条流占用同组同主题，改变模式也会返回 `Error::Unsupported`。
不同连接请显式区分 IP 和 PID 的组合，否则 Runtime 可能覆盖原有流。流和 webhook 也应分组。
与 Java SDK 一样，Rust 在每次 gRPC webhook 心跳返回 30（`CLIENT_RESUBSCRIBE`）时按 URL 分组重放订阅。
Rust 会记录警告，只重放当前活动订阅。某个 URL 的注册 RPC 遇到临时错误或超时时，Rust 会继续尝试本轮剩余 URL。
下一轮重放仍由心跳返回 30 触发。
更换 webhook 实例前应注销旧地址。Runtime 1.12 可能保留该地址关联的旧 IP 和 PID，导致重放成功后心跳仍返回 30。
若警告持续出现，请检查消费组归属，调用 `close()` 清理残留注册，重建角色并验证实际投递。
gRPC 心跳或重订阅遇到拒绝、无效响应或 `PermissionDenied`、`Unauthenticated` 等永久错误时，`join()` 返回错误。网络错误或超时后仍会尝试下一次心跳。
调用 `unsubscribe(items, url).await` 时需要提供原始 URL、主题、模式和投递类型。
gRPC 注册超时、在途取消或收到可能部分生效的错误后，原句柄保留新主题，不发心跳，禁止更换地址。关闭前通常可以用原参数重试。
若返回状态 17，Runtime 可能已登记但未完成 broker 消费者重启。对未确认主题，Rust 要求先核实消费组归属，
用原参数显式退订并等待成功，再重新注册。Java 也受这一 Runtime 行为影响，请用真实投递验证恢复。
状态 17、18、响应丢失和在途取消都可能影响整个消费组。即使心跳或重试成功，也请给同组其他已确认主题发送探测消息。
在途退订的结果不确定时，只能继续清理，无法直接重订。`close()` 会重试已确认注册的退订，清理成功后通过
`Error::UnconfirmedSubscriptions` 报告其余主题。对这些未确认主题，关闭后仍可按原参数显式退订。
Runtime 1.12 的退订可能移除同组同主题同模式其他地址的心跳记录。先确认消费组归属，并考虑迟到的注册仍可能生效。

Java HTTP 的订阅、心跳和退订分别调用 `selectEventMesh()` 选址。Rust 在创建句柄时校验并绑定一个回调 URL，
可用 `registration.webhook_url()` 读取。首次通过本地校验的订阅选择一个 Runtime 节点，后续请求始终使用该节点，
即使首次请求失败或退订后重新注册也不切换。代理需配置会话保持。HTTP 发布仍按请求选择节点。

每个回调 URL 单独创建句柄，心跳和关闭互相独立。建议每个句柄使用独立消费组。
若多个句柄共享 RocketMQ 消费组，应用要通过 `HttpConfig::new(endpoint)` 分别指定不同的实际节点，
并在各节点注册相同的主题和模式。句柄之间不做检查。同一节点上重复注册同一组可能使整组停止接收，跨节点订阅不一致可能漏投。

Java HTTP 退订使用主题和 URL。Runtime 部分退订可能删除整个组，Rust 用 `unsubscribe_all()` 退订当前句柄完整批次。
更换主题时再调用 `subscribe_all(items)`，托管服务保持监听，两次操作间可能暂停投递。
重复提交已确认的完整主题和模式集合会在本地直接成功，顺序不限。直接修改活动批次会返回 `Error::Unsupported`。
确认 Runtime 重启并丢失注册后，调用 `resubscribe().await?` 恢复原节点上的完整批次。
心跳无法恢复丢失的订阅。请勿对健康节点周期性重订。

Java HTTP `close()` 只关闭本地资源和调度器，不自动注销订阅，也不等待已提交心跳。
Rust HTTP `close()` 做远端清理，可能耗时更久并返回错误。失败的注销仍被跟踪，可再次 `close()` 重试。
若只想停止本地 HTTP 任务，使用 `shutdown()` 后 `join()`；关闭开始后或 shutdown 后不能再修改订阅，
会返回 `Error::ChannelClosed`，重启须创建新角色。HTTP 客户端遇到 3xx 会返回 `Error::Http`，请直接配置最终地址。
注册或退订的结果不确定时，SDK 会保留节点和主题、暂停该批次的心跳并阻止重复注册。
请重试整批退订或用 `close()` 清理。退订成功后，之前延迟的注册请求仍有可能到达。

`shutdown()` 是停止信号，`join()` 才等待任务并报告错误。取消一次 `join()` 等待不会丢掉任务或待报告结果，
可以再次等待。请指定一个任务收集终止结果。首次完成的 `join()`（包括 `close()` 内部的等待）取走该结果，
其他并发或后续 `join()` 均返回 `Ok(())`。对于提供 `close()` 的角色，用 `combine_cleanup_results(result, handle.close().await)`
保留首次结果和本次清理错误。drop 会中止剩余任务，不能替代需要等待或远端清理的关闭流程。
gRPC 流关闭时停止分派新消息，等待已开始的 handler，每条回复入队受请求超时限制。若该流有过回复入队，SDK 随后关闭发送端，
最多再等一次请求超时，让 Runtime 结束响应流。超时或拒绝由 `join()` 报告。
若等待期间读到了业务帧，驱动会跳过这些帧并汇总输出一条 WARN，包含 `group` 和 `skipped_deliveries`。
未读取的消息不计入统计。Runtime 可能已推进消费进度，`join()` 成功也无法保证所有在途消息都已处理。
TCP consumer 直接停机时丢弃排队消息并忽略新增业务推送，均不发 ACK。SDK 等待当前 handler 结束，再用一个控制超时写完回复和 ACK，写入失败由 `join()` 报告。
退订成功后仍可能开始处理已接收的推送。切换业务状态前可调用 `drain().await` 等待当前连接已接收的消息和本地写入。
之后的推送不延长等待。排空之前断线会中断等待，重连后调用只覆盖新连接。Runtime 的过期计时包含 SDK 内的排队时间。
TCP producer 的推送 handler 可在重连期间继续执行，显式关闭或连接最终终止会取消它。
取消 HTTP 托管消费者的启动 future 会停止本地 server 与心跳，但不能撤销 Runtime 已接受的注册。

HTTP 托管消费者在退订成功后会对旧主题的新投递返回 RETRY。
心跳被永久拒绝时，`join()` 返回原始错误，托管回调服务器停止，应用仍应调用 `close()` 注销。
HTTP 托管消费者正常关闭会等待回调结束。正常关闭和启动失败清理都可能等待 axum 读完请求体，出站请求超时不限制这段等待。
直接 drop 会通知 SDK 取消回调 future，已提交的操作和应用自行创建的任务不受影响。

TCP 发布、广播和请求编码后的完整帧（含两个长度字段）若超过 4 MiB，Rust 会在入队前返回 `Error::InvalidArgument`。
其他请求和连接继续工作。TCP 省略缺失或空白的原生业务流水号和去重键，协议序号由 SDK 单独生成。
SDK 发送前会编码完整回复和 ACK。任一帧无效时消费者停止，不发回复或 ACK，`join()` 返回原始错误。
服务端重定向会产生 `Error::TcpRedirect { ip, port }`，由应用决定是否连接。
如果最后一次连接或 HELLO 失败，`join()` 通过 `Error::TcpReconnect { attempts, source }` 报告次数和具体原因。
已建立的连接在没有剩余重试次数时发生 I/O、帧解码或写入超时错误，`join()` 会保留原始错误。更早保留的投递或心跳错误在两种情况下均优先返回。

Rust 网络操作返回结构化 `Error`：区分 `Config` / `InvalidArgument`、`InvalidMessage`、`Timeout`、
`Server { code, message }`、`ChannelClosed` 和传输错误。发布成功返回 `PublishReceipt`，不表示消费者业务已完成。
`server_time_millis` 是服务端响应时间的 Unix 毫秒时间戳，未提供时为 `None`，计时请使用本地 `Instant`。
Java 的不同调用路径可能抛异常、返回 `null`、返回非成功响应码或只记录日志；迁移时逐个替换这些分支。

## 9. 仍需遵守的协议限制

- **HTTP 发布错误 15 无法确定最终投递结果。** Java Runtime 可能在返回错误 10 秒后向 broker 重试一次。
  应用重试时复用首次发送的 `unique_id` 和 `biz_seq_no`，并按约定去重。
- **gRPC 同一主题的独立回调应使用不同组。** 同一 Rust 句柄对同一主题注册第二个 URL 会返回 `Error::Unsupported`。
  Runtime 只刷新同一客户端身份和主题下首个匹配的注册。

- **gRPC 流订阅成功返回不证明已接受。** `open()` 只建立流，`subscribe()` 只排队请求。
  Rust 接收循环会把收到的订阅或回复拒绝通过 `join()` 报告为 `Error::Server`。Java 流消费者不会向调用方传播这些状态。
- **同组退订可能结束其他流。** Runtime 1.12.0 会影响同组、同主题、同模式的其他实例。Java 1.12 的完成回调只写日志，Rust 的 `join()` 对意外 EOF 返回 `Error::ChannelClosed`。请显式重建流并重新订阅。
- **gRPC 流不支持部分退订。** Java Runtime 会在退订任一主题时结束共享流。
  需要独立控制时分开建流，或调用 `unsubscribe_all().await?` 和 `join().await?` 后再建立新流。
- **切换协议前先验证积压消息。** Runtime 1.12.0 按记录里的 `protocoldesc` 转换投递格式。TCP 或 HTTP 发布的原生消息和 CloudEvent 可能无法直接投递到 gRPC 流或 gRPC webhook。请保留原协议读取端，必要时用稳定业务 ID 重发到新主题。见[直接投递兼容表](README.md#带积压消息切换传输协议)和[迁移步骤](MIGRATION.md#跨协议迁移积压消息)。
- **TCP 不支持用长 TTL 保证慢处理失败后重投。** Runtime 下行清理器读取大写 `TTL` 而非消息中的 `ttl`，
  可能在默认 3 秒期限后确认仍在处理的消息。需要可靠恢复时请另行持久化处理进度。
- **恢复连接不等于保证重投或恰好处理一次。** TCP 未 ACK 的消息是否重投取决于 Runtime、存储、
  订阅模式、可用会话和 TTL。重连、超时或广播完成都不能作为业务处理恰好一次的依据。

实现依据与运行约束见 [ARCHITECTURE.md](ARCHITECTURE.md#grpc-流订阅限制) 和
[README 的传输说明](README.md#传输协议指南)。

## 10. 迁移验证与源码入口

迁移时至少核对：原部署的身份/组名、异步消费、同步回复、业务扩展与内容类型、超时处理、
断线后的幂等行为，以及退出时是否完成预期的远端注销。

在 Rust SDK 目录运行本地检查与现场测试：

```bash
# 本地测试，不要求 Runtime
cargo test --features full
cargo check --examples --features full

# 需要 Docker 或可达的外部 Runtime
cargo test --features e2e

# 还需要 Java 和 Maven
cargo test --features interop_e2e --test e2e interop
```

双向用例覆盖 gRPC、HTTP、TCP 原生消息发布与消费。Java peer 默认使用 Maven 的
`org.apache.eventmesh:eventmesh-sdk-java:1.12.0-release`。要验证当前 Java SDK 源码，
按 [互操作测试步骤](CONTRIBUTING.md#端到端测试e2e) 运行 Gradle 任务构建测试对端，并通过
`EVENTMESH_E2E_JAVA_CLASSPATH` 指定它。如需复用已启动的专用测试 Runtime，须设置 `EVENTMESH_E2E_EXTERNAL=1`。
默认模式下管理端口被占用会导致测试失败。测试会创建主题并断开测试客户端。

以下入口可用于复核本文对照，链接均指向本仓库源码：

| 对照项 | Java | Rust |
| --- | --- | --- |
| 公开配置与角色 | [gRPC 配置](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/config/EventMeshGrpcClientConfig.java)、[HTTP 配置](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/http/conf/EventMeshHttpClientConfig.java) | [config](src/config/client.rs)、[gRPC](src/grpc.rs)、[HTTP](src/http.rs)、[TCP](src/tcp.rs) |
| 发布与超时 | [gRPC 原生 producer](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/producer/EventMeshMessageProducer.java)、[CloudEvent producer](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/producer/CloudEventProducer.java)、[HTTP 原生 producer](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/http/producer/EventMeshMessageProducer.java) | [gRPC client](src/transport/grpc/client.rs)、[HTTP codec](src/transport/http/codec.rs) |
| 消息字段与元数据 | [gRPC CloudEvent builder](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/util/EventMeshCloudEventBuilder.java) | [消息模型](src/model/message.rs)、[保留键](src/common/metadata.rs)、[元数据策略](src/transport/metadata.rs) |
| 回调与回复 | [gRPC stream handler](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/consumer/SubStreamHandler.java)、[TCP handler](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/impl/AbstractEventMeshTCPSubHandler.java) | [NotificationHandler 和 RequestHandler](src/handler.rs)、[gRPC consumer](src/transport/grpc/consumer.rs)、[TCP delivery](src/transport/tcp/delivery.rs) |
| HTTP 生命周期 | [HTTP consumer](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/http/consumer/EventMeshHttpConsumer.java) | [HTTP registration](src/transport/http/consumer.rs) |
| TCP 连接与恢复 | [TcpClient](../eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/tcp/common/TcpClient.java) | [连接管理](src/transport/tcp/connection.rs)、[consumer](src/transport/tcp/consumer.rs) |
| 互操作范围 | [Java peer 依赖](interop/java-peer/pom.xml) | [双向测试](tests/e2e/interop.rs)、[运行示例](examples/README.md) |
