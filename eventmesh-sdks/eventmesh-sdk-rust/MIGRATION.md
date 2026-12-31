# Rust SDK 迁移指南（1.9 → 2.0）

本文面向使用 Rust SDK 1.9 的应用。升级到 2.0 需要调整配置、消息、生产者、消费回调和订阅 API。

## 对比范围

旧版取自 Apache EventMesh `master` 的 `da665d1d3`，新版以当前 Rust SDK 源码为准。
互操作复查使用同一上游提交的 Runtime 和 Java SDK，无需修改 Java 代码。

| 项目 | 旧版 | 新版 |
| --- | --- | --- |
| SDK `Cargo.toml` 版本 | `1.9.0` | `2.0.0` |
| Rust 版本声明 | `msrv = "1.75.0"` | Cargo 标准字段 `rust-version = "1.89.0"` |
| 协议实现 | gRPC | gRPC、HTTP、TCP |

`2.0.0` 是源码版本声明，不表示该版本已经发布到 crates.io，也不要求 Runtime 的版本号为 2。
在仓库根目录运行 `git diff da665d1d3 -- eventmesh-sdks/eventmesh-sdk-rust` 可对比当前工作区和旧版源码。

### 先按存量数据选择迁移方式

| 存量数据 | 切换前的操作 |
| --- | --- |
| 原生 UTF-8 文本 | [双向验证正文和 ID](#上线与回滚顺序)，混部期间保持原有格式 |
| 1.9 原生 `application/protobuf` | 用旧读取端排空，或[转换后发到独立主题](#原生-protobuf-切换步骤) |
| 1.9 gRPC CloudEvents | [核对实际入库和收件记录](#核对旧版-cloudevents-的投递结果)，按原业务键补发缺失事件 |
| 应用保存的 1.9 消息 JSON | [检查协议标记](#原生消息模型变化)，隔离被旧消费者转成原生结构的 CloudEvent |
| 切换传输协议的主题积压 | [保留原协议读取端](#跨协议迁移积压消息)，验证重发后的实际投递 |

### 已使用 2.0 开发版的应用

**检查直接转发和原样回复。** SDK 现在透传存储插件扩展。以前从 `delivery_context()` 读取的
`uniq99key` 等插件字段改用 `get_prop`。原生消息允许显式设置 `delay`、`tran99msg` 和 `wait`，
CloudEvent 发送时也会保留它们。依赖先前自动过滤行为的应用需要[显式选择转发的属性](#原生消息模型变化)。

| 原调用 | 现在的写法 |
| --- | --- |
| `EventMeshMessageBuilder`、`EventMeshMessage::builder()` | `EventMeshMessage::new(topic, content)?`，再调用 `with_biz_seq_no`、`with_unique_id`、`with_ttl_millis` 和 `with_data_content_type` |
| `builder.prop(k, v)`、`builder.props(map)` | 单个属性用 `with_property(k, v)?`。批量设置时遍历属性，逐个调用 `message.set_prop(k, v)?` |
| `message.into_builder().topic(topic).build()?` | 转发用 `message.retarget(topic)?`。若正文也变了，用 `new` 创建新消息并显式保留所需字段 |
| `producer.publish(message.into())` | `producer.publish(message)`。广播、请求和批次元素也可直接传消息，删除多余的 `.into()` 可避免类型推断歧义 |
| `GrpcStreamConsumer::open_mixed(channel, options, subscriptions, classify, notify, reply)` | 末尾三个参数合并为一个异步回调，接收 `Message`，返回 `Result<Option<Message>>` |
| `ProducerOptions::new(group)`、`ConsumerOptions::new(group)` | 直接向角色构造函数传 `group`。gRPC 流保留 `GrpcConsumerOptions::new(group)` |
| `notification_handler(...)`、`request_handler(...)` | 直接传异步函数或标注参数类型的闭包，例如 `\|message: Message\| async move { log(message).await }` |
| HTTP `consumer.subscribe(item)`、`consumer.unsubscribe(item)` | `consumer.subscribe_all([item])`、`consumer.unsubscribe_all()`，整批退订后保留回调服务 |
| HTTP `client.webhook_registration(group)?` | `client.webhook_registration(group, url)?`，创建时校验并绑定回调 URL，每个 URL 单独持有句柄 |
| HTTP `registration.subscribe(item, url)`、`registration.subscribe_all(items, url)` | `registration.subscribe_all(items)`，单个主题传 `[item]` |
| HTTP `registration.unsubscribe(item, url)`、`registration.unsubscribe_all(url)`、`registration.resubscribe(url)` | 同一句柄上调用 `unsubscribe_all()` 或 `resubscribe()`，操作整个批次 |
| TCP `producer.shutdown().await` | `producer.shutdown(); producer.join().await?;` |
| `config.with_options(ClientOptions::default().with_request_timeout(d))` | `config.with_request_timeout(d)`，用 `config.request_timeout()` 读取 |
| `policy.with_enabled(false)` | `policy.with_max_retries(0)`，用 `policy.max_retries() > 0` 判断是否启用 |
| `receipt.code == 0` | 直接处理 `publish(...).await?` 的结果，拒绝码在 `Error::Server` 中 |
| `message.create_time()` | 原值只记录本地构造时间。需要时由应用记录并持久化 |
| `stream.unsubscribe(subscription).await?` | gRPC 流统一用 `stream.unsubscribe_all().await?` 退订全部主题 |
| `GrpcWebhookConsumer::new(...).await?` | 在 Tokio 运行时内调用 `GrpcWebhookConsumer::new(...)?` |
| `consumer.delivery_needs_verification()` | 注册变更结果不明或返回状态 17、18 时，验证整组投递 |

## 1. 先调整工具链和 Cargo features

升级到 Rust 1.89.0 或更高版本。启用 `grpc`、`full` 或 `e2e` 时还需要 `protoc` 3.15 或更高版本，
仅使用原生消息模型、HTTP 或 TCP 时不需要生成 gRPC 代码。

gRPC 和 TCP 使用的 `uuid 1.29.3` 要求 Rust 1.89.0。SDK 对所有 feature 统一声明这个最低版本。
此前在 Rust 1.86 上使用 Cargo 兼容回退的应用需要升级工具链，并同步调整应用的 `rust-version` 和 CI。
使用 Rust 1.89.0 时无需专门配置依赖回退。升级依赖后先运行 `cargo +1.89.0 check`，审核应用的
`Cargo.lock` 变更，再用 `cargo +1.89.0 check --locked` 验证可重复构建。

| 旧版 feature / 默认行为 | 新版 | 迁移动作 |
| --- | --- | --- |
| 默认启用 `grpc`、`eventmesh_message` | `default = []` | 显式启用应用需要的传输协议 |
| `eventmesh_message` | 已移除；原生消息始终可用 | 从依赖的 feature 列表删除 |
| `grpc` | 按需启用 gRPC 依赖和代码生成 | 原有 gRPC 应用保留此 feature |
| `cloud_events` | 保留，按需启用 CloudEvents 依赖和 `Message::CloudEvent` | 使用 CloudEvents 时显式保留 |
| `tls` | 已移除 | gRPC 当前只提供明文连接；HTTP TLS 使用 `HttpConfig::with_tls()` |
| `full` 仅含 gRPC 和消息模型 | 包含全部传输和 CloudEvents | 检查依赖体积；普通应用优先选择具体 feature |
| 无 HTTP/TCP features | `http-client`、`http-server`、`http`、`tcp` | 新增传输时按需启用 |
| 无现场集成测试 features | `e2e`、`interop_e2e` | 仅在相应验收阶段启用 |

`http-client` 提供发布、外部 webhook 注册和回调编解码，不引入 axum；`http-server` 增加 SDK 托管的回调服务器。
`http` 是同时启用这两者的便利聚合 feature；旧 `master` 没有 HTTP SDK，它不承担旧接口兼容。

例如，先把应用依赖指向当前分支的本地检出，替换下面的路径：

```toml
[dependencies]
eventmesh = { path = "/path/to/eventmesh/eventmesh-sdks/eventmesh-sdk-rust", features = ["grpc"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }
```

使用 CloudEvents 时改成 `features = ["grpc", "cloud_events"]`；应用自己构造 CloudEvents 时，
还需直接声明 `cloudevents-sdk = "0.9"`。旧版 0.7 和 0.9 的 `Event` 是不同的 Rust 类型，
请同步升级应用中构造或传递这些事件的依赖。SDK 没有重新导出该依赖的 builder。

`#[eventmesh::main]` 和 `eventmesh::eventmesh` 的 Tokio 重新导出已移除，改用直接依赖的 `#[tokio::main]`。
`eventmesh::log::init_logger()` 也已移除，由应用初始化 `tracing` 日志订阅者。
gRPC 依赖由 tonic 0.10 / prost 0.12 升到 tonic 0.14 / prost 0.14。应用应移除对 SDK 内部 protobuf 类型的依赖。

## 2. 公共 API 对照

| 旧版 API / 路径 | 新版 API / 迁移方式 |
| --- | --- |
| `config::EventMeshGrpcClientConfig` | `config::{Endpoint, GrpcConfig, Identity, Credentials}`，角色分组单独配置 |
| `grpc::GrpcEventMeshProducer<M>` | `GrpcChannel` + 无消息类型参数的 `GrpcProducer` |
| `grpc::grpc_producer::EventMeshGrpcProducer` trait | 直接调用 `GrpcProducer` 的固有方法，无需导入生产者 trait |
| `grpc::grpc_consumer::EventMeshGrpcConsumer` | 流消费使用 `GrpcStreamConsumer`；webhook 注册使用 `GrpcWebhookConsumer` |
| `common::ReceiveMessageListener` | crate 根的 `NotificationHandler`、`RequestHandler`，或满足约束的异步闭包 |
| `model::message::EventMeshMessage` | crate 根的 `EventMeshMessage` 或 `message::EventMeshMessage` |
| `model::subscription::SubscriptionItem` | crate 根的 `Subscription` 或 `subscription::Subscription` |
| `SubscriptionMode::{CLUSTERING, BROADCASTING}` | `DeliveryMode::{Cluster, Broadcast}` |
| `SubscriptionType::{ASYNC, SYNC}` | `DeliveryType::{Async, Sync}` |
| `SubscriptionReply`、`HeartbeatItem` | 不再是公共业务模型；回复通过 handler 返回值，心跳由角色管理 |
| `EventMeshResponse` | 发布成功返回 `PublishReceipt`；订阅控制方法通常返回 `Result<()>` |
| `eventmesh::Result<T> = anyhow::Result<T>` | `Result<T, eventmesh::Error>` |
| `model::EventMeshProtocolType` | 用 `Message` / `MessageKind` 区分公开消息类型；协议编码由 SDK 管理 |
| `common::ProtocolKey`、`EventMeshCloudEventUtils`、`proto_cloud_event::*` | 已取消公共访问；使用消息字段、配置和 `DeliveryContext` |

`common`、`model`、生成的 protobuf 和传输实现现在是私有模块。即使内部仍有类似类型名，也不能继续从旧路径导入。

## 3. 拆分连接配置与角色配置

`Endpoint::new` 分开接收主机和端口。可传 IPv4、IPv6 或 ASCII 主机名，国际化域名使用 Punycode。
HTTP 客户端拒绝 `127.1` 等会被 URL 解析器转换成其他写法的数字地址。

旧配置把服务器、身份、认证及生产/消费组放在一个对象里，新版分别由以下对象持有：

- `GrpcConfig`：端点、身份、认证、请求选项。
- `GrpcChannel`：在当前 Tokio runtime 内异步建立的连接。
- 生产者和 webhook 直接接收组名。流消费者用 `GrpcConsumerOptions::new(group)` 配置组名、处理并发度和回复选项。纯通知流不校验回复生产组。

| 旧配置调用 | 新配置调用 |
| --- | --- |
| `set_server_addr(host)` + `set_server_port(port)` | `Endpoint::new(host, port)?`，端口类型由 `u32` 改为 `u16` |
| `set_env` / `set_idc` / `set_sys` | `Identity::default().with_env(...).with_idc(...).with_system(...)`，再传给 `with_identity` |
| `set_user_name` / `set_password` | `Credentials::new().with_basic(user, password)`，再传给 `with_credentials` |
| `set_producer_group` | `GrpcProducer::new(channel, group)?` |
| `set_consumer_group` | 流消费用 `GrpcConsumerOptions::new(group)`；webhook 用 `GrpcWebhookConsumer::new(channel, group)?` |
| `set_time_out(milliseconds)` | `config.with_request_timeout(Duration::from_millis(milliseconds))` |
| `set_use_tls` | 无 gRPC 对应项；当前 `GrpcChannel` 使用明文 HTTP/2 |
| `set_language` | 无公开 setter；新版身份默认语言为 `RUST` |

`Endpoint` 要求非空 host 和非零端口，host 不应带 `http://`、路径或内嵌端口。
角色创建时验证组名非空，请求超时和 gRPC handler 并发上限必须大于零。

### 默认值不是原样沿用

| 配置 | 旧版默认值 | 新版默认值 / 要求 |
| --- | --- | --- |
| 端点 | `localhost:10205` | 必须显式传入 `Endpoint` |
| 环境 | `dev` | `env` |
| 系统 | `evetmesh`（旧代码原值） | `sys` |
| IDC | `default` | `default` |
| 语言 | `Rust` | `RUST` |
| gRPC 用户名 / 密码 | `username` / `password` | `username` / `passwd` |
| 生产组 / 消费组 | `DefaultProducerGroup` / `DefaultConsumerGroup` | 创建角色时显式传入 |
| gRPC 发布请求超时 | 配置存有 `5000` ms，但旧 publish/batch 路径没有应用它 | publish/batch/request-reply 默认实际使用 5 秒 |
| gRPC 消费者心跳 | 每轮等待 20 秒 | 与 Java SDK 一致，默认首次在 10 秒后，随后每 30 秒一次。流和 webhook 均可用 `GrpcConfig::with_heartbeat_interval` 调整 |

升级前核对 Runtime 的 `eventMesh.server.session.expiredInMills`（默认 60000 毫秒）。
如果会话过期时间不超过 30 秒，须显式缩短心跳周期。周期须大于零，并为网络和调度延迟留出余量。例如过期时间为 25 秒时，
配置和订阅的 `with_*` 方法消耗原值。请链式调用或接收返回值，忽略结果会触发 `unused_must_use` 警告。
例如连接前用 `let config = config.with_heartbeat_interval(Duration::from_secs(10));` 设置心跳周期。周期短于 10 秒时，首次心跳也会提前到一个周期后。
通过 `config.identity()` 读取 `env()`、`idc()`、`system()`、`process_id()` 和 `ip()`。凭据内容保持私有。

如果部署依赖旧环境、系统、分组或密码，迁移时显式填入原值。`with_credentials` 会替换整个认证对象，
不会补上默认的用户名和密码。Runtime 即使关闭鉴权也验证 gRPC 用户名和密码非空。
gRPC 在连接前拒绝非空 token 并返回 `Error::Config`。`with_token` 只用于 TCP HELLO 或 HTTP 请求头。

**升级前核对凭据的可见范围。** Runtime 1.12.0 可能把 gRPC 和 HTTP 发布方的密码写入消息并投递给订阅方。
关闭鉴权时请使用非敏感占位值。开启鉴权时，存储和订阅方都可能接触发布凭据。
Rust 解码原生消息和 CloudEvent 时会移除 `passwd`、`token`。这无法清除存储、原始 HTTP 回调或其他 SDK 收到的内容。

HTTP、TCP 以及通用 `Credentials::default()` 的认证默认值为空。

## 4. 迁移发布代码与消息构造

旧版代码形态如下（仅供对照，不能在新版编译）：

```rust,ignore
use eventmesh::config::EventMeshGrpcClientConfig;
use eventmesh::grpc::{grpc_producer::EventMeshGrpcProducer, GrpcEventMeshProducer};
use eventmesh::model::message::EventMeshMessage;

let config = EventMeshGrpcClientConfig::new()
    .set_server_addr("127.0.0.1".into())
    .set_producer_group("orders-producer".into());
let mut producer = GrpcEventMeshProducer::new(config);
let message = EventMeshMessage::default()
    .with_topic("orders.created")
    .with_content(r#"{"id":42}"#)
    .with_biz_seq_no("order-42")
    .with_unique_id("event-42");
let response = producer.publish(message).await?;
```

新版可以写成下面的完整程序。身份和认证配置显式展示了如何保留旧默认值，实际迁移时替换为部署现用值：

```rust,ignore
use std::time::Duration;

use eventmesh::{
    config::{Credentials, Endpoint, GrpcConfig, Identity},
    EventMeshMessage, GrpcChannel, GrpcProducer,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let config = GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)
        .with_identity(Identity::default().with_env("dev").with_system("evetmesh"))
        .with_credentials(Credentials::new().with_basic("username", "password"))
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

`GrpcChannel::connect(...).await?` 在连接阶段报告错误，替代旧构造函数内部的 lazy connect 和 `unwrap()`。
在使用它的 Tokio runtime 中创建 channel。同一 runtime 内的 `channel.clone()` 共享 HTTP/2 连接。
慢 handler 可能使消费流停止读取，进而拖慢同一连接上的发布响应。突发流量大或发布时限紧时，
分别调用两次 `GrpcChannel::connect` 创建生产和消费连接，用峰值消息大小和处理时延做压测。
另一个 Tokio runtime 应重新连接。生产者方法使用 `&self`，不再要求 `mut producer`。

### 原生消息模型变化

| 旧用法 | 新用法 / 影响 |
| --- | --- |
| `EventMeshMessage::default().with_topic(...).with_content(...)` | `EventMeshMessage::new(topic, content)?` |
| 六参数 `EventMeshMessage::new(...)` | 用 `new(topic, content)?` 构造，再按需设置 ID 和业务属性 |
| `with_biz_seq_no` / `with_unique_id` | 在 `new(...)?` 返回的消息上继续调用同名方法 |
| `with_create_time` | 需要审计时，在应用中单独保存原始 `createTime` |
| `add_prop(key, value)` | `message.with_property(key, value)?` / `message.set_prop(key, value)?` |
| `get_prop(...) -> Option<&String>` | `get_prop(...) -> Option<&str>` |
| 读取原生消息正文 | `content()` 借用 `&str`，`into_content()` 消费消息并直接取出 `String`，无需复制 |
| `remove_prop_if_present` | `message.remove_prop(key) -> Option<String>` 返回原值，其他属性、业务 ID、TTL 和投递上下文不变 |
| 直接 serde 序列化/反序列化 `EventMeshMessage` | 不再实现 serde；持久化或接口交换使用应用自己的 DTO，协议序列化交给 SDK |
| 未填或全空白的业务 ID | gRPC 和 HTTP 生成新值，TCP 从帧头和正文中省略。需要稳定幂等键时请显式设置 |

在 SDK 根目录运行 `cargo run --example migrate_v1`，无需启用传输 feature 或启动 Runtime。
[迁移示例](examples/migrate_v1.rs) 用应用 DTO 读取 1.9 原生消息 JSON，核对顶层和 `prop` 中的 ID，
提取 TTL 和内容类型，单独保存旧 `createTime` 和投递信息。示例将 `order_id` 映射为 `orderid`，
请按业务约定调整。示例自行选择将 `uniq99key` 等旧投递字段留作审计，并丢弃旧凭据。
空白主题、缺失正文、字段冲突和未映射属性会触发隔离。原文可能含有 `passwd` 或 `token`，示例只记录原文索引和隔离原因。

1.9 的 gRPC 消费者也会把 CloudEvent 解码为 `EventMeshMessage`。如果记录中有 `prop.protocoltype`，
示例只迁移标记为 `eventmeshmessage` 的记录，其余记录隔离。旧记录可能已丢失 CloudEvent 的 `id`、`source` 和 `type`，
重放前应从原始事件或业务存档恢复。示例假定没有协议标记的记录来自应用自己的原生消息，使用前请核对持久化约定。

示例应输出 `2 migrated, 12 quarantined`。旧版 `application/protobuf` 正文属于 `Any.value`。
即使这些字节恰好能解码成完整的 `Any`，也会改变接收端读到的值。示例将此类记录全部隔离。
如需重放，按原约定构造 `Any`，把旧正文的完整 UTF-8 字节写入 `value`，再序列化整个 `Any`。
序列化结果无法表示为 UTF-8 时，请用支持二进制的 CloudEvent 并先验证接收端。核对时逐字节比较原值。

`new` 要求同时传入 topic 和 content。topic 不能为空白，content 在构造阶段允许为空字符串。
新原生发布、广播和请求在发送阶段进一步验证。gRPC 和 TCP 拒绝零字节正文，允许纯空白正文。
HTTP 表单可以编码空字符串，但 RocketMQ 会拒绝零长度正文。应用应处理 `Error::Server`。
回复有独立的校验规则。TCP 原生回复拒绝零字节正文，允许非零长度的纯空白正文。使用 RocketMQ 时，Runtime 1.12 的原生 HTTP 回调可能没有
`datacontenttype`，此时 `data_content_type()` 返回 `None`。需要传递媒体类型时可选用 gRPC，或与消费方明确约定业务字段。

转发原生消息时，`retarget` 校验新主题并清除旧的 EventMesh 投递上下文，保留正文、所有属性、业务序号、唯一 ID、TTL 和媒体类型。
存储插件添加的属性也会一起转发。需要筛选时，可在发送前只保留业务需要的属性。

```rust
let mut forwarded = message.retarget("orders.v2")?;
forwarded.retain_properties(|key, _| matches!(key, "tenant" | "orderid"));
producer.publish(forwarded).await?;
```

若只需去掉一个键，使用 `message.remove_prop("uniq99key")`。要生成新事件时，请按业务需要重设 ID。

Java Runtime 将业务属性转为 CloudEvents 扩展。扩展名应为非空的小写 ASCII 字母和数字组合。
发送 `order_id`、`orderId` 或 `order-id` 会在本地得到包含键名的 `Error::InvalidMessage`。
请为旧字段指定互不冲突的新名称。SDK 不自动改名，接收时也不会因名称不符合发送规则而丢弃业务属性。
RocketMQ 拒绝空白属性值，遇到 `U+0002` 可能截断属性值。TCP 回复也受影响，处理成功后请求方仍可能超时。

旧业务字段 `timeout` 请改成 `ordertimeout` 等明确的名称。Runtime 将 `timeout` 用作推送时限。
新版原生消息将收到的值放入 `delivery_context()`，禁止把它设为业务属性。CloudEvent 发送时也会移除该扩展。

升级前扫描历史 `prop` 和 CloudEvent 扩展中的 `delay`、`tran99msg` 和 `wait`。RocketMQ 插件会将它们解释为
延时级别、事务标志和存储确认开关。`wait=500` 可能关闭等待存储确认，且接收方取不到原值。
SDK 允许应用设置并转发这三个键。业务属性与目标插件的控制字段同名时，请按实际含义改名，例如 `orderdelayms`。
[迁移示例](examples/migrate_v1.rs) 选择隔离这三类记录。依赖存储插件行为的应用请先在目标环境核对投递结果。

### TTL、内容类型和投递上下文分开处理

旧 gRPC 解码会把收到的协议属性一起放入 `prop`，编码又允许属性覆盖配置字段。
新版 `properties()` 保存应用和存储插件的扩展。迁移时可按下表拆分。

| 旧属性访问 | 新访问 / 设置方式 |
| --- | --- |
| `get_prop("ttl")` / `add_prop("ttl", ...)` | `ttl_millis()` / `with_ttl_millis(i64)` |
| `get_prop("seqnum")` 或 `get_prop("bizseqno")` | `biz_seq_no()`，gRPC 和 TCP 优先取非空白的 `seqnum`，HTTP 优先取表单 `bizseqno` |
| `get_prop("uniqueid")` | `unique_id()` |
| `get_prop("datacontenttype")` | `data_content_type()` / `with_data_content_type(...)` |
| `get_prop("protocoldesc")` | `delivery_context().and_then(|c| c.protocol_description())` |
| 收到的 `cluster`、`req0*` / `rsp0*` 等已知路由字段 | `delivery_context().and_then(|c| c.attribute("cluster"))` 等只读访问 |
| `get_prop("queueoffset")` 等 EventMesh 投递字段 | `delivery_context().and_then(|c| c.attribute("queueoffset"))` |
| 每条消息设置 `sys`、`username`、`passwd` | 在目标客户端的 `Identity` / `Credentials` 中配置，gRPC 不支持 token |

HTTP 和 gRPC 发送时会为缺失或全为空白的业务流水号和 `uniqueid` 分别生成新值。
需要稳定去重键时，显式设置非空白的 `unique_id`。

Java TCP 的 `msgtype` 允许显式设置，例如 `.with_property("msgtype", "persistent")?`。原生消息收到的值在 `delivery_context()` 中，
新发送时需重新设置。转发 CloudEvent 到 TCP 会保留 `msgtype` 扩展，HTTP 和 gRPC 新发送时会移除它。

对于其他保留字段，`set_prop` 和 `with_property` 立即返回 `Error::InvalidArgument`，调用处需要处理 `Result`。
`queueid`、`queueoffset`、`messageid`、`destination` 等 EventMesh 投递字段只描述本次投递，转发和回复时会被移除。
RocketMQ 的 `uniq99key` 可用 `message.get_prop("uniq99key")` 读取。保留它可能复用旧的 RocketMQ 客户端消息 ID。
业务 `unique_id()` 与此键相互独立。
业务消息中的 `url`、`clienttype`、`consumergroup` 按普通属性处理。HTTP Runtime 会将命令头写入事件，`code` 和 `version` 仍是保留键。
完整保留名称分类见 [common/metadata.rs](src/common/metadata.rs)。

本地构造的消息没有 `DeliveryContext`。重新发布收到的原生消息时，SDK 忽略该上下文，
使用目标客户端身份和认证重建协议属性。gRPC 和 TCP 回复自动使用当前请求的路由。
业务属性以 handler 返回的消息为准。新建回复时，按需显式复制 `requestid` 等关联字段。
直接返回请求会保留其余属性，包括插件字段。已通过 `remove_prop` 或 `retain_properties` 去掉的普通属性不会被补回。

原生消息 TTL 的单位是毫秒。接收时保留能解析为 `i64` 的数值。新发布、广播和请求显式设置 TTL 时必须为正数。
只有 gRPC 请求应答要求它不超过 `i32::MAX`。未设置时，gRPC/HTTP 使用 4000 ms，TCP 交由 Runtime 决定。

## 5. 迁移消费回调和订阅

旧 `ReceiveMessageListener` 是同步 trait，使用关联消息类型和 `Box<dyn ...>`。
新版回调都接收 `Message`，要求 handler 为 `Send + Sync + 'static`，
返回的 future 也必须是 `Send`。可用具体类型或异步闭包替代旧 boxed listener。
包含阻塞 I/O 的旧处理逻辑应迁移到异步 API，或在适当位置使用 `spawn_blocking`。

| 用途 | 回调和返回类型 | `GrpcStreamConsumer` 入口 | `TcpClient` 入口 |
| --- | --- | --- | --- |
| 通知，TCP 使用 `Async` | `NotificationHandler::notify` 返回 `Result<()>` | `open` | `consumer` |
| 请求，TCP 使用 `Sync` | `RequestHandler::handle_request` 返回 `Result<Message>` | `open_requests` | `request_consumer` |
| 同时处理两种投递 | gRPC 返回 `Result<Option<Message>>`，TCP 分别提供上述两个回调 | `open_mixed` | `consumer_with_requests` |

如果已使用 2.0 开发版的 `MessageHandler::handle`，gRPC 混合流可在异步回调中保留 `Ok(None)` 和 `Ok(Some(reply))` 分支。
对专用流和 TCP，用通知回调的 `Ok(())` 和请求回调的 `Ok(reply)` 分别替换这两个结果。
TCP 只注册一种回调时，订阅另一种投递类型会返回 `Error::Unsupported`。
gRPC 专用流把所有投递交给开流时选定的回调，`open_requests` 也可以使用默认的 `Subscription::new(topic)`。

下面是完整的异步原生消费示例，收到 Ctrl-C 时停止并等待后台任务：

```rust,ignore
use eventmesh::{
    config::{Credentials, Endpoint, GrpcConfig, GrpcConsumerOptions, Identity},
    GrpcChannel, GrpcStreamConsumer, Message, NotificationHandler, Subscription,
};

struct OrdersHandler;

impl NotificationHandler for OrdersHandler {
    async fn notify(&self, message: Message) -> eventmesh::Result<()> {
        let message = message.into_event_mesh()?;
        println!("topic={}, content={}", message.topic(), message.content());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let config = GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)
        .with_identity(Identity::default().with_env("dev").with_system("evetmesh"))
        .with_credentials(Credentials::new().with_basic("username", "password"));
    let consumer = GrpcStreamConsumer::open(
        GrpcChannel::connect(config).await?,
        GrpcConsumerOptions::new("orders-consumer"),
        [Subscription::new("orders.created")],
        OrdersHandler,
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

`GrpcStreamConsumer::open` 要求至少一个初始订阅；`Subscription::new(topic)` 默认是集群、异步消费。
使用 `subscribe(subscription).await?` 追加订阅，用 `unsubscribe_all().await?` 退订整个流。广播和同步类型使用 `with_delivery_mode(DeliveryMode::Broadcast)`、
`with_delivery_type(DeliveryType::Sync)`。
旧 `UNRECOGNIZED` 枚举值已移除；解析未知值会失败。新版枚举带 `non_exhaustive`，应用的 `match` 需要兜底分支。
线上序列化值仍使用 `CLUSTERING` / `BROADCASTING` 和 `ASYNC` / `SYNC`。

### 不要把旧回调返回值原样搬过来

| handler 结果 | 旧 gRPC consumer 实际行为 | 新版约定 / gRPC 行为 |
| --- | --- | --- |
| `Ok(None)` | 不回发消息 | 通知回调返回 `Ok(())`，gRPC 混合流返回 `Ok(None)`。TCP 发送 ACK |
| `Ok(Some(message))` | 只给原帧设置回复标记并清空 data，返回消息内容未使用 | 请求回调返回 `Ok(message)`，gRPC 混合流返回 `Ok(Some(message))`。SDK 实际编码并发送回复正文 |
| `Err(error)` | 记录日志后继续接收 | gRPC 终止流并经 `join()` 报错；其他传输见第 9 节 |

如果旧 handler 返回 `Some(msg)` 只是为了表示“处理成功”，请改用通知回调。HTTP 托管回调也使用同一个 trait。
请求回调可返回新消息，SDK 自动恢复当前请求的关联和路由信息。
TCP 只把 `REQUEST_TO_CLIENT` 交给请求回调。异步、广播和生产者收到的未匹配成功响应都交给通知回调。
同组的 Java 和 Rust 消费者要约定相同的投递类型。收到缺少相应处理器的帧时，TCP 消费者停止且不发 ACK，
`join()` 返回 `Error::Unsupported`。

Java Runtime 的 gRPC 流没有可靠的逐条请求标志。仅在约定所有消息都是请求时使用 `open_requests`。
同一个异步订阅也可能收到请求，不应靠订阅类型或存储路由字段推断。混合流用一个异步回调处理消息并决定是否回复。
例如，双方约定原生消息带有 `operation=query` 时需要回复，其余消息都是通知。把下面的 `handle` 传给
`GrpcStreamConsumer::open_mixed(channel, options, subscriptions, handle).await?`。

```rust,ignore
use eventmesh::{EventMeshMessage, Message};

async fn handle(message: Message) -> eventmesh::Result<Option<Message>> {
    let message = message.into_event_mesh()?;
    if message.get_prop("operation") == Some("query") {
        let reply = EventMeshMessage::new(message.topic(), "accepted")?;
        Ok(Some(reply.into()))
    } else {
        println!("notification on {}", message.topic());
        Ok(None)
    }
}
```

若判定依赖正文，可在回调内只解析一次，直接使用解析结果完成业务处理。对请求返回 `Ok(None)` 会让调用方等不到回复。
gRPC 按回复自身声明的协议解码，即使请求是原生消息，回复也可以是 `Message::CloudEvent`。
需要接收这类回复时启用 `cloud_events`，否则会得到 `Error::Unsupported`。
原生消息和 CloudEvent 的回复都保留各自声明的内容类型。
gRPC 流没有单条业务 ACK。Runtime 可能在 handler 完成前推进消费进度，handler 失败后不能依赖自动重投。

gRPC handler 默认串行执行；用 `GrpcConsumerOptions::with_max_concurrent_handlers(n)` 启用有界并发时，
完成及回复顺序可能改变。串行模式先检查上一个 handler 的执行结果，再分派下一条消息。
主动停机、handler 失败或本地解码失败时，SDK 停止分派并等待已开始的 handler，每条回复入队最多等待一次请求超时。
业务代码的执行时间需由应用自行限制。若有回复入队，SDK 会关闭发送端，再等待 Runtime 结束响应流，最多再等一次请求超时。
这段等待期间，驱动会跳过新读到的业务帧。跳过至少一帧时，`tracing` 会汇总输出一条 WARN，包含消费组 `group` 和帧数 `skipped_deliveries`。
未读的消息不计入统计。未发过回复的流会直接结束读取。即使 `join()` 成功且没有告警，仍可能有在途消息未被处理。
已有处理或解码错误时，`join()` 保留最初的错误。远端已关闭的流无法补发回复，流正常结束也不能保证 broker 已投递回复。
HTTP 回调可并发执行，TCP 按角色串行分发，不应跨协议假定相同顺序。

### 当前 gRPC 流订阅限制

gRPC 每条入站 protobuf 消息默认上限为 8 MiB，包含 Runtime 及存储追加的元数据。
用 `GrpcConfig::with_max_decoding_message_size(bytes)` 调整流和一元响应的接收限制。
发布成功的消息在投递时可能更大。超限会在调用 handler 前终止流，`join()` 报告 `Error::Grpc`，错误码为 11。

以下情况在本次重构后仍然存在，迁移不能把返回成功作为订阅已生效的证据：

- `open()` 建立流、`subscribe()` 入队请求，都不等待 Runtime 接受订阅。
  驱动收到的订阅或回复拒绝通过 `join()` 返回 `Error::Server`。仅有 `uniqueid` 的业务消息也会投递。
  若心跳和流驱动同时失败，`Error::Cleanup` 的 `operation` 和 `shutdown` 分别保留两项错误。
- 默认身份使用本机 IP 和进程 PID。同一个 `GrpcChannel` 及其克隆上，同组同主题只能有一条流。
  即使模式不同，重复开流或追加冲突主题也会得到 `Error::Unsupported`。替换旧流前应等待退订和 `join()` 完成。
  正在执行的退订会保留本地主题，直到操作结束或 future 被丢弃。被取消或超时的退订仍有可能在远端迟到生效。
  独立连接无法互相检查。用相同身份建第二条流可能覆盖第一条流，旧流却仍然存活。
  需要同时接收广播时，给独立连接配置不同的 `Identity::with_process_id` 或 `with_ip`。
  同一主题上的流和 webhook 应使用不同的消费组。
- 同组同主题的 gRPC 订阅者应使用相同的 `DeliveryMode`。Runtime 1.12 的每个节点沿用首次注册的模式。
  若旧实例使用 `Cluster`，新实例即使以独立身份成功注册 `Broadcast`，也可能只收到部分消息。
  切换模式前让该组所有实例退出这个主题并确认旧注册已清除，或使用新消费组并单独规划消费起点和去重。
- Runtime 1.12 的 gRPC 广播优先发给同组同主题中 IDC 与本节点匹配的订阅者，只有无人匹配时才广播到全部 IDC。
  匹配区分大小写。随附 Runtime 使用 `DEFAULT`，Rust 和 Java 客户端默认使用 `default`。
  逐台切换前请统一规划同组的 `Identity::with_idc` 设置，以免先切换的实例独占广播。
- Runtime 1.12.0 可能因同组、同主题、同模式的其他实例退订而关闭本流。
  意外 EOF 会让 `join()` 返回 `Error::ChannelClosed`。主动关闭或成功退订仍正常结束。
  由应用协调同组实例，显式重建流、订阅并验证实际收件。
- 多个主题共用一个流时，Runtime 会在退订任一主题时关闭整个流。
  需要独立退订时请分开建流，或先 `unsubscribe_all().await?`、`join().await?`，再显式打开只含保留主题的新流。
  重建期间投递会中断。

流建立等待响应头最多 15 秒，该时限只适用于建立连接，订阅确认和已建立流的生命周期另行处理。
详见 [gRPC 限制及实现依据](ARCHITECTURE.md#grpc-流订阅限制)。

## 6. 批量发布、request/reply 与错误处理

`publish`、`publish_batch` 成功返回 `PublishReceipt { message, server_time_millis }`。
`server_time_millis` 表示服务端响应的 Unix 毫秒时间戳，缺失时为 `None`。需要统计耗时时请在调用方使用 `Instant`。
旧发布路径把 Runtime 返回包装成 `EventMeshResponse`，非成功业务码也可能处在 `Ok` 中；
新版发布路径要求明确成功状态，拒绝或不完整响应走错误路径，不应继续解析旧响应的 Display 字符串。

gRPC `publish_batch` 接收集合或迭代器，如 `producer.publish_batch([first, second]).await?`。
元素应能转换为 `Message`。批次须非空，且全为原生消息或全为 CloudEvents。
空批次返回 `InvalidArgument`，混合两种类型返回 `Unsupported`。HTTP/TCP 没有对应的公开批量方法。
批次回执只确认 Runtime 接受了批次，后续仍可能有个别消息写入 broker 失败。需要逐条确认时请逐条调用 `publish`。

不要用 `Duration::MAX` 表示无限等待。超出 gRPC 可编码范围的默认时限会返回 `Error::Config`，单次覆盖会返回 `Error::InvalidArgument`。
旧 `request_reply(message, timeout_ms)` 改为 `request_reply(message)` 使用客户端默认值，
或者 `request_reply_with_timeout(message, Duration)` 覆盖单次调用：

```rust,ignore
use std::time::Duration;

use eventmesh::{EventMeshMessage, GrpcProducer};

async fn request_order(producer: &GrpcProducer) -> eventmesh::Result<EventMeshMessage> {
    let request = EventMeshMessage::new("orders.query", "order-42")?;
    let reply = producer
        .request_reply_with_timeout(request, Duration::from_secs(1))
        .await?;
    reply.into_event_mesh()
}
```

先用 gRPC `open_requests` 或 TCP `request_consumer` 启动集群订阅者，handler 返回 `Ok(reply)`。TCP 需要 `DeliveryType::Sync`。订阅路由就绪后再请求。
上述辅助函数限定原生消息，CloudEvents 应直接处理 `Message::CloudEvent`。
gRPC 发布、批量和 request/reply 的 deadline 覆盖完整响应，包括正文和 trailers。超时返回 `Error::Timeout`，
不会给长连接订阅统一套上业务请求超时。gRPC 连接建立另有 10 秒连接超时。

SDK 的 `Result` 不再自动接收任意 `anyhow` 或第三方错误。应用顶层可以继续使用自己的 `anyhow::Result`；
在回调中可用 `process(message).await.map_err(eventmesh::Error::handler)?` 将业务错误包装为 `Error::Handler`，通过 `std::error::Error::source()` 取回原始错误。已有 `From` 实现的错误仍可使用 `?`。

```rust
use eventmesh::Error;

fn report_error(error: &Error) {
    match error {
        Error::Timeout(duration) => eprintln!("timeout after {duration:?}"),
        Error::Server { code, message } => eprintln!("Runtime error {code} ({message})"),
        Error::InvalidArgument(message) | Error::InvalidMessage(message) => {
            eprintln!("invalid input: {message}");
        }
        Error::ChannelClosed(message) => eprintln!("consumer/channel stopped: {message}"),
        other => eprintln!("eventmesh failure: {other}"),
    }
}
```

`Error` 带 `non_exhaustive`，保留兜底分支。`Error::Grpc` 使用数字状态码和独立的消息字符串，
例如 `Error::Grpc { code: 14, .. }` 表示 gRPC UNAVAILABLE。`Error::Server` 保留 Runtime 业务错误码。
HTTP 收到响应头前的传输错误返回 `Error::HttpTransport`，超时则返回 `Error::Timeout`。读取 2xx 响应体超时也返回 `Error::Timeout`。
非 2xx 响应和其他响应体读取错误返回 `Error::Http`，即使读取非 2xx 响应体超时也能拿到状态码。
`Error::TcpReplay { operation, source }` 将失败操作和原始 SDK 错误分开保存。`Subscribe` 自带主题，`Listen` 无需主题。

**HTTP 发布返回 `Error::Server { code: 15, .. }` 时，投递结果仍未确定。** Java Runtime 可能在报错 10 秒后
向 broker 重试一次。首次发送前就给原生消息设置稳定的 `unique_id` 和 `biz_seq_no`，CloudEvent 使用
`uniqueid` 和 `bizseqno` 扩展。应用重试时复用这两个值，并在消费端去重。留空时 SDK 每次发布都会重新生成缺失的 ID。
状态码含义取决于协议和操作，不能把这一规则套到 gRPC 的同号错误上。

启用 `grpc,http-client,tcp` 后，可以直接按状态码和操作匹配。下面的示例只对错误分类。是否重试还要看请求能否幂等处理。

```rust
use eventmesh::{Error, TcpReplayOperation};

fn classify(error: &Error) -> &'static str {
    match error {
        Error::Grpc { code: 14, .. } => "gRPC 服务不可用",
        Error::GrpcTransport(_) => "gRPC 通道失败",
        Error::Http { status: 503, .. } => "HTTP 服务不可用",
        Error::HttpTransport(_) => "未收到 HTTP 响应",
        Error::TcpReplay {
            operation: TcpReplayOperation::Subscribe { .. },
            source,
        } if matches!(source.as_ref(), Error::Server { .. }) => "订阅重放遭拒",
        Error::TcpReplay { operation: TcpReplayOperation::Listen, .. } => "恢复监听失败",
        _ => "其他错误",
    }
}
```

用 `std::error::Error::source(error)` 追溯原始 gRPC 状态、通道错误和 HTTP 请求或正文读取错误。
HTTP 非成功响应若已完整读出，状态码和正文就是错误信息。SDK 超时仍使用 `Error::Timeout(Duration)`。
若业务操作和关闭同时失败，`Error::Cleanup` 保留 `operation` 和 `shutdown`，标准错误链指向前者。

## 7. 保留 CloudEvents 类型

旧生产者用泛型和运行时类型判断选取编码，旧 consumer 固定输出原生 `EventMeshMessage`。
新版的发布、广播和请求方法接收 `impl Into<Message>`，可直接传入 `EventMeshMessage`、`Message` 或启用
`cloud_events` 后的 `cloudevents::Event`。接收端按 `Message::EventMesh` 和 `Message::CloudEvent` 匹配实际消息类型。
对 CloudEvent 调用 `Message::into_event_mesh()` 返回 `Error::Unsupported`。

例如，启用 `grpc,cloud_events` 并直接依赖 `cloudevents-sdk` 和 `serde_json` 后：

```rust,ignore
use cloudevents::{EventBuilder, EventBuilderV10};
use eventmesh::{Error, GrpcProducer, PublishReceipt};

async fn publish_cloud_event(producer: &GrpcProducer) -> eventmesh::Result<PublishReceipt> {
    let event = EventBuilderV10::new()
        .id("event-42")
        .source("urn:orders:service")
        .ty("orders.created")
        .subject("orders.created")
        .extension("uniqueid", "event-42")
        .data("application/json", serde_json::json!({"id": 42}))
        .build()
        .map_err(|error| Error::InvalidArgument(format!("invalid CloudEvent: {error}")))?;
    producer.publish(event).await
}
```

**切换去重键前先处理 1.9 的历史消息。** Rust 1.9 的 gRPC 生产者默认将 CloudEvent 的 `id` 写入
`uniqueid`，每次发布都生成新的顶层 `id`，并将 `source` 和 `type` 固定为 `/` 和 `org.apache.eventmesh`。
2.0 保留应用设置的顶层属性，缺少 `uniqueid` 时每次发送都会生成新值。因此，即使收发两端都已升级，
同一业务事件的旧记录与新版重发记录仍可能有不同的 `(source, id)`。

1. 若现有消费者按 `uniqueid` 去重，升级期间继续使用该键。新版生产者在首次发送、重试和重放时都显式传入原来的稳定值，如上例中的 `event-42`。
2. 按 `source` 或 `type` 路由时，为旧记录保留处理路径。仅凭旧帧的顶层属性无法还原原始来源和事件类型。
3. 停止旧版写入，处理完积压、重试和死信重放，等最后一条旧记录的去重窗口结束后，再切换到 `(source, id)`。仍需回放历史记录时，继续保留原去重键。

业务流水号与去重键分开核对。gRPC 优先读取非空白的 `seqnum`，HTTP 优先读取 `bizseqno`，
目标字段缺失时回退到另一名称。若两者冲突，请在转发前明确选定值。发出的整数扩展需落在 i32 范围内，
更大的标识请显式传十进制字符串。此限制仅针对扩展。

Rust CloudEvents 模型直接支持 `String`、`Boolean`、`Integer` 扩展，[其他扩展类型支持有限](README.md#cloudevent-扩展字段类型)。
gRPC 将 URI、URI 引用、时间戳和有效 UTF-8 字节扩展解码为字符串。时间戳扩展使用纳秒精度的 RFC 3339，标准 `time` 字段保持时间类型。
非 UTF-8 字节扩展会使消费流在调用 handler 前终止，`join()` 报告 `Error::InvalidMessage`。二进制扩展请由发送方先编码成 Base64 字符串。

gRPC 保留 CloudEvents 0.3 与 1.0 的版本。对端未设置 Protobuf `data` 时，解码后的事件会丢失 schema 和内容类型，详见 [gRPC 发布](README.md#grpc-发布)。
发起 request/reply 时，显式的 `ttl` 扩展
必须是 `1..=i32::MAX` 毫秒的整数或十进制整数字符串。它和客户端等待回复的时限分别生效。
普通发布也请使用十进制毫秒数。Java webhook 超时检查会按有符号 64 位整数解析 `ttl`。
扩展名与标准属性或载荷字段重名时，编码返回 `Error::InvalidMessage`。例如，请使用 `.subject(...)` 设置主题，避免再添加名为 `subject` 的扩展。

旧版原生 `application/protobuf` 编码把字符串字节放入 `Any.value`。新版要求正文包含完整的序列化
`google.protobuf.Any`。任意二进制数据无法无损地通过原生 `String` 表达，请用支持二进制数据的 CloudEvent，并与接收方联调。
在线消息、积压和重试都受影响，见[原生 Protobuf 切换步骤](#原生-protobuf-切换步骤)。

`subject` 提供目标 topic。SDK 按接收帧解析 CloudEvent 标准属性、业务扩展和数据类型。
经过 RocketMQ 后，整数和布尔扩展可能变成字符串。请按业务约定解析，迁移时验证真实存储链路。
新发布会过滤 EventMesh 传输和投递扩展，包括 Runtime 用于计算 TCP 重试时限的 `store99time`、`leave99time`、`arrive99time`。身份和认证来自目标客户端。
应用决定是否转发插件扩展，如 `retry99topic`、`origin99message99id`、`reconsume99time`。用 `event.remove_extension("uniq99key")` 移除不需要的扩展。
注意 RocketMQ 的 `msg99type` 可能覆盖回复标记。新建回复时只复制业务需要的扩展。
回复的已知路由属性来自当前请求，业务扩展和内容类型由回复决定。请求中独有的业务扩展不会自动加入新回复。
gRPC 和 TCP 都可从请求补齐缺失的 `subject`。TCP 还会补齐缺失的业务流水号、唯一 ID 和 TTL。gRPC 为缺失的 ID 生成新值，TTL 默认 4000 毫秒。
新建 gRPC 回复时请显式设置属于回复的 `statuscode`、`responsemessage`、`time` 和 `dataschema`。
一元回复带有 `submessagetype=subscription_reply` 且 `seqnum` 或 `uniqueid` 至少一个非空时，CloudEvent 可将 `statuscode` 和 `responsemessage` 用作业务扩展。原生回复的这两个字段保存在 `DeliveryContext` 中。
Java 把纯文本回复标成 `application/json` 时，这类回复的非 JSON 文本保留为 `Data::String`，标签仍为收到的值。
回复或再次发布错标的纯文本前，引入 `cloudevents::AttributesWriter` 并调用 `event.set_datacontenttype(Some("text/plain"))`。
gRPC 发布、批量发送、请求和回复时，标为 JSON 的 CloudEvent 文本必须是合法 JSON，否则本地返回 `Error::InvalidMessage`。
需要接收其他客户端误标的普通文本时，启用 `GrpcConsumerOptions::with_json_text_fallback(true)`，保留原始标签和正文。
响应端可用 `with_reply_producer_group(...)` 指定回复生产组，默认是 `DefaultProducerGroup`。
原生消息的保留属性禁写规则与 CloudEvent 标准属性/扩展是两个层次，不要把整个 CloudEvent 拆进原生 `props`。

三个协议中，标为 JSON 的字符串或字节必须是完整 JSON 文档。用 `serde_json::json!("hello")` 表达字符串值。
转发时空白、键顺序和重复键可能变化。默认配置下，`serde_json` 可能舍入高精度小数以及小于 `i64::MIN` 或大于 `u64::MAX` 的整数。
Java Runtime 转换 JSON 时也可能舍入。大整数 ID 和精确金额请使用十进制字符串。
CloudEvent 的 `source` 需要合法的 URI 引用，可使用 `/orders`，空格应写为 `%20`。
gRPC 能保留无媒体类型的二进制数据。通过 Rust HTTP 发布或转发 `Data::Binary` 时，请自行设置媒体类型。
没有更具体的类型时使用 `application/octet-stream`，见[转发示例](README.md#http-发布)。SDK 不会自动补齐。
对 CloudEvents 0.3 和 1.0，Runtime 1.12 可能把缺省类型的字节当成 JSON，导致值改变或回调无法解码。
若回调仍使用显式 Base64 编码，在媒体类型缺省或为 `application/json-seq` 等非单个 JSON 文档类型时，解码器会保留 `Data::Binary`。

TCP 要求 `protocoltype=cloudevents`、`datacontenttype=application/cloudevents+json` 以及合法 JSON 数据。
任意字节请约定 JSON 包装方式，或改用支持二进制的 gRPC CloudEvents。
参见 [TCP CloudEvents 示例](examples/tcp/producer_cloud_events.rs)。

## 8. 持有角色并显式关闭

旧 consumer 的接收与心跳任务在创建/订阅时启动，调用者没有公开的 shutdown/join 接口。
新版角色拥有后台任务，需要在整个消费期间保留角色对象。丢弃对象会终止其未完成的任务。
消费句柄、webhook 注册和服务、TCP 生产者均有 `#[must_use]` 提示。请将 `open(...).await?` 的结果绑定到变量。

| 角色 | 关闭方式 | 迁移注意事项 |
| --- | --- | --- |
| `GrpcStreamConsumer` | `shutdown()`，然后 `join().await` | shutdown 只发停止信号；join 等待包括已开始 handler 在内的任务并报告失败 |
| `GrpcWebhookConsumer` | `close().await` | 按 URL 注销已确认订阅并等待心跳任务结束。可再次 close 重试失败项 |
| `HttpConsumer` / `WebhookRegistration` | 需要远端清理时 `close().await` | 等待已提交心跳，停止调度，取消已跟踪注册，再等待本地任务；失败的取消可再次 close 重试 |
| `TcpConsumer` | `shutdown()`，然后 `join().await` | 需要先取消全部订阅时调用 `unsubscribe_all().await` |
| `TcpProducer` | `shutdown()`，然后 `join().await` | 同步发出停止信号，等待时报告连接和推送处理错误 |

用 `eventmesh::combine_cleanup_results(result, consumer.close().await)` 合并操作与清理结果。清理成功时保留操作的返回值，两步都失败时由 `Error::Cleanup` 保留两个错误。

迁移旧 `subscribe_webhook(items, url)` 时，在 Tokio 运行时内同步调用 `GrpcWebhookConsumer::new(channel, group)?`，
再调用 `subscribe(items, url).await?`。同一批次的主题必须唯一。活动主题不能直接变更模式或投递类型。
同一句柄为同一主题注册第二个 URL 会返回 `Error::Unsupported`。独立回调请使用不同的消费组。
注册超时、请求发出后被取消或结果不确定时，新主题保留原地址、模式和类型，暂停心跳。关闭前通常可用原参数重试。
若 gRPC webhook 注册返回状态 17，Runtime 可能已登记主题但未成功重启 broker 消费者。
受影响的未确认主题再次注册会返回 `Error::Unsupported`。确认消费组归属后，用原参数显式退订，
成功后重新注册并发送测试消息验证。
Runtime 会重启整个消费组。注册或退订遇到状态 17、18 或结果不明时，即使重试或心跳成功，也请验证组内所有预期主题和回调的实际收件。
`close()` 成功清理已确认项后，仍有未确认主题时返回 `Error::UnconfirmedSubscriptions`。
Runtime 1.12 退订可能影响同组同主题同模式的其他回调心跳。确认可以清理后，用原始参数显式 `unsubscribe`，关闭后仍允许此操作。
退订结果不确定时，暂停心跳、重放和重新注册。未确认主题请显式重试退订，已确认主题也可用 `close()` 重试。
gRPC webhook 的心跳每次返回状态 30（`CLIENT_RESUBSCRIBE`）时，SDK 都会记录警告，按 URL 逐个重放当前活动订阅。
某个 URL 的注册 RPC 超时或遇到临时错误时，本轮仍会尝试后续 URL。下次心跳再次收到 30 才会重放。
gRPC 心跳或重新注册收到明确拒绝、无效业务码或 `PermissionDenied`、`Unauthenticated` 等永久错误时，`join()` 会返回错误。网络故障或超时后，SDK 会继续尝试下一次心跳。
滚动升级时先对旧实例调用 `close().await` 并核对注销结果。进程崩溃后若新实例换了 IP 或 PID，
复用原 URL 可能只会刷新旧注册的时间戳，导致重放成功后心跳仍返回 30。
若警告持续出现，请确认消费组归属，通过 `close()` 清理注册，重建消费者，再向组内所有预期主题发送探测消息。

该角色只管理注册和心跳，不会自动启动 HTTP 回调端点；
先启动应用自己的服务器，或启用 `http-server` 使用 `webhook::WebhookServer`。
HTTP 和 gRPC webhook 仅支持异步订阅。批次中只要有一项 `DeliveryType::Sync`，整批都会在本地返回 `Error::Unsupported`。
gRPC 发布的 CloudEvent 不支持通过 webhook 还原。Runtime 回调仅携带业务数据，缺失事件标识、来源等必填属性。
`PushMessageRequestBody::to_message` 返回 `Error::Unsupported`。请改用 `GrpcStreamConsumer`。
gRPC webhook 可接收原生文本消息。原生 Protobuf 存在[有损转换风险](#原生-protobuf-切换步骤)。HTTP 发布的 CloudEvent 仍可通过 HTTP 回调接收。
HTTP 和 TCP 发布的原生消息和 CloudEvent 都可能在发布成功后无法投递到 gRPC 流。需要流消费时请使用 gRPC 发布。
参见 [完整 gRPC webhook 注册及清理示例](examples/grpc/webhook_consumer.rs)。

取消一次 `join()` 等待不会丢失角色持有的任务或待报告错误，可以再次等待。
由一个任务负责收集终止结果。只有首次完成的 `join()` 能取到该结果，包括 `close()` 内部的等待。
其他并发或后续的 `join()` 即使在任务失败后也会返回 `Ok(())`。对于提供 `close()` 的角色，请保留首次 `join()` 的返回值并用
`combine_cleanup_results(result, handle.close().await)` 合并本次清理结果。
对于 HTTP 和 gRPC webhook，`shutdown()` 只停止本地任务，`join()` 等待任务结束，`close()` 还会清理远端注册。
托管 HTTP 消费者的 `close().await` 会等待正在处理的回调。正常关闭和启动失败清理都可能等待未读完的请求体，出站请求超时不限制这段等待。
直接 drop 会通知 SDK 取消回调 future，无法撤回已产生的副作用，也无法停止应用自行启动的任务。
HTTP 关闭开始后继续修改订阅会返回 `ChannelClosed`。
HTTP 托管消费者从提交订阅开始接收对应主题。注册失败时，SDK 会先取消仍在执行的回调，在连接可用时返回 RETRY，
再尝试清理可能生效的注册。取消无法撤销已执行的业务操作。成功退订后，旧主题的新回调会返回 RETRY，
已经进入 handler 的请求可以继续完成。回调表单中 `extFields.rsp0group` 与注册组不一致时，托管服务会直接返回 RETRY，
缺少该字段时仍按主题判断。
独立 `WebhookServer` 不做这些检查，请为每个注册使用专用 URL。收到 CloudEvent 时，handler 看不到外层表单的主题和组名，
事件内的 `rsp0group` 可能来自上次投递。需要自动检查时用托管消费者。自建回调端点可在调用 `to_message` 前，
检查 `parse_push_body` 返回的 `topic` 及 `extfields` JSON 中的 `rsp0group`。
HTTP 心跳遇到 ACL 拒绝等永久错误时，托管服务器也会停止。`join()` 返回原始错误，随后还需调用 `close()` 清理远端。
网络故障、超时或过载会等下一次心跳再尝试。

HTTP consumer 启动 future 被取消时会清理本地服务器和心跳，但不会撤销 Runtime 已接受的订阅。
若 `HttpClient::consumer` 注册和补偿退订都失败，调用方只会收到 `Error::Cleanup`。需要保留清理能力时，
先绑定 `WebhookServer`，用 `client.webhook_registration(group, server.url())?` 创建句柄，再运行服务器并调用 `subscribe_all`。
让句柄的生命周期覆盖订阅操作，失败或取消后仍可用它在原节点调用 `close()`，退订失败可以重试。
参见[独立服务器与注册句柄的组合示例](src/transport/http/server.rs)。

## 9. HTTP、TCP 是新增选择，先确认能力差异

从旧 `master` 迁移的 gRPC 应用可以继续使用 gRPC，不需要同时切换传输。
需要新增协议时，复用 `Message`、`Subscription` 和业务处理函数，连接及生命周期仍按协议分别管理：

| 能力 | gRPC | HTTP | TCP |
| --- | --- | --- | --- |
| 入口与默认服务端口 | `GrpcChannel::connect`，10205 | `HttpClient::new`，10105 | `TcpClient::new`，10000 |
| 角色创建 | `GrpcProducer::new` / `GrpcStreamConsumer::open` | `client.producer` / `client.consumer` / `client.webhook_registration` | 异步 `client.producer` / `client.consumer` |
| 原生消息和 CloudEvents | 支持；CloudEvents 需 feature | 支持；CloudEvents 需 feature | 支持；CloudEvents 需 feature |
| 批量发布 | 支持同类型批次 | 无公开方法 | 无公开方法 |
| request/reply | 支持 | 无完整公开 responder 路径 | 支持 |
| broadcast 操作 | 无公开方法 | 无公开方法 | 支持；等待本地 socket 写完，不等待 Runtime ACK |
| 默认业务请求超时 | 5 秒 | 15 秒 | 20 秒；另有连接 1 秒、控制操作 20 秒 |
| 连接与重连 | channel 克隆共享连接；流结束不自动重建消费 | 共享端点选择器，默认仅发布请求复用连接 | 每个角色建立独立 session；自动重连并重放已确认订阅 |
| 取消订阅 | 流只支持整体退订 | 托管和外部回调都用 `unsubscribe_all()` | 会话级 `unsubscribe_all()` |

`HttpConfig::new` 可接收单个 `Endpoint` 或非空 `EndpointSet`，支持权重、TLS 和代理配置。
每次发布独立选择节点。每个 HTTP 注册句柄只管理一个回调 URL，首次通过本地校验的订阅按负载均衡策略选择一个 Runtime 节点。
此后即使首次请求失败或退订后重新注册，句柄也沿用该节点。心跳、退订和清理重试同样如此。
通过代理连接时请配置会话保持，直接配置最终地址。HTTP 3xx 会返回 `Error::Http`。

HTTP 订阅、退订和心跳每次都新建连接。Runtime 1.12.0 使用 standalone、RabbitMQ 等同步完成回调的存储插件时，
同一次发布可能收到两份响应，导致下一次发布误报成功。建议用 `HttpConfig::new(endpoint).with_publish_connection_reuse(false)`
关闭发布连接复用。通过代理时还需单独检查代理到 Runtime 的连接复用策略。

如果曾用一个 2.0 开发版句柄注册多个 URL，请为每个 URL 分别调用 `client.webhook_registration(group, url)?`，
分别用 `join()` 监测任务错误，退出时逐个调用 `close()`。各句柄独立维护心跳，彼此不协调选址，也不校验其他句柄的订阅。
建议每个句柄使用独立消费组。若需共享一个 RocketMQ 消费组，请为每个句柄用 `HttpConfig::new(endpoint)`
指定不同的实际节点，并确保所有节点订阅完全相同的主题和模式。同一节点重复注册同一组可能中断投递，跨节点订阅不一致可能漏投。

用 `HttpClient::consumer` 或 `registration.subscribe_all(items)` 一次注册一个回调的所有主题。
重复提交相同的已确认批次在本地直接成功，主题顺序不限。追加主题、提交子集或变更模式都会返回 `Error::Unsupported`。
Runtime 部分退订可能删除整个组。更换主题时先调用 `unsubscribe_all()`，再用 `subscribe_all(items)` 提交完整批次。
托管服务会保持监听，两次操作之间可能中断投递。注册或退订超时、请求发送后被取消，或响应无法确认结果时，
SDK 保留批次并暂停心跳。清理前，同一句柄再次注册会返回 `Error::Unsupported`。请重试整批退订或调用 `close().await`。
确认节点重启并丢失注册后，调用 `resubscribe().await?` 在原节点恢复整个批次。
心跳和重复调用 `subscribe_all` 都无法恢复。请勿定期向健康节点重放订阅。

HTTP 托管回调实现 `webhook::NotificationHandler`，可直接传入参数类型为 `Message`、返回 `Result<()>` 的异步闭包。
`RequestHandler` 只用于 gRPC 流或 TCP。HTTP 和 gRPC 注册地址必须包含明确主机，显式端口范围为 1–65535。
内置回调服务按表单编码后的请求体计算大小，默认上限 2 MiB。可用 `WebhookOptions::with_max_body_bytes`
或独立服务器的 `WebhookServer::with_max_body_bytes` 调整。超限返回 HTTP 413，不调用 handler。
使用 RocketMQ 时显式配置非空 basic 凭据；即使关闭鉴权，存储客户端也不接受空用户名/密码属性。托管 consumer 需要 Runtime 能访问的 callback URL，
默认监听上报 URL 的路径，未设置时使用 `/eventmesh/callback`。如果反向代理改写路径，用 `with_local_path` 指定本地路由。
内置服务按字面路径匹配。请对路径段中的非 ASCII 字符做百分号编码，避免重复斜杠。
Runtime 1.12 会把 `/orders//events` 改为 `/orders/events`，注册成功后仍应验证实际回调。
应用自己承接 HTTP 回调时可用 `http-client` 的 `parse_push_body(body)?.to_message(&headers)?` 和 `WebhookReply`。
注册和注销期间都要保持服务可用。丢弃独立 `WebhookServer` 的服务 future 会取消待完成的回调，并阻止旧连接继续分派。
HTTP 响应 JSON 语法错误返回 `Error::Codec`，合法 JSON 缺少 `retCode` 或该字段不是有符号 32 位整数时返回 `Error::Protocol`。
HTTP 发布/订阅使用 `/` 上的 code-header 路由与 form body，不应把原生业务消息直接序列化成旧 JSON DTO 发送。

TCP 新增订阅等待确认时，已确认主题仍可投递。重复订阅只有在当前连接完成 LISTEN 和订阅恢复后才可本地幂等成功。重连已握手但尚未开始重放时，调用方可能收到 `Error::ChannelClosed`。
`unsubscribe_all()` 只清理本会话。会话已就绪且订阅为空时，重复退订在本地直接成功。Runtime 会保留组内首个订阅配置，直至最后一个会话退出该主题。
退订期间已经排队的消息可能在退订成功后才开始执行 handler。切换业务状态前可先退订，再调用 `consumer.drain().await?`。
排空快照固定当前连接上需要处理的消息范围，包括回复和 ACK 的本地写入。取消等待不会取消处理。
若仍在增订主题，已确认主题的后续推送可以先于等待订阅确认的消息执行。handler 串行运行，因此后到的慢 handler 也可能延迟排空。
不要在同一消费者的 handler 内等待排空。排空前连接中断会使等待返回 `Error::ChannelClosed`，重连后发起的新等待只覆盖新连接。
升级前协调所有旧实例退订，再按新配置注册完整集合。切换新消费组时应先确认消费位点和重叠期的去重策略。
切换到同步投递后，要验证请求方确实收到回复。
广播仅支持异步投递。订阅或退订入队后收到拒绝、超时或取消，SDK 会关闭结果不确定的会话，按重连策略恢复上次确认的订阅。
HTTP 和 gRPC 的进程 ID 必须是非空 ASCII 数字串，保留前导零。TCP 需要有符号 32 位整数。配置无效时返回 `Error::Config`。
TCP 收到匹配序号的失败心跳，或连续两次心跳超过控制超时，会按配置触发恢复。
TCP 发布、广播和请求的完整帧（含两个长度字段）若超过 4 MiB 限制，返回 `Error::InvalidArgument`，同一连接仍可继续使用。
另请核对 Runtime 的 `eventMesh.server.maxEventSize`。配套配置为 1000 个 UTF-16 码元，超长回复可能令请求方超时。
可用 `TcpConfig::with_max_event_size(1000)` 开启对应的本地检查。超限发送返回 `Error::InvalidArgument`。
超限的 handler 回复不会发出，原请求不发 ACK，消费者停止，`join()` 返回该错误。JSON 数字格式差异可能影响临界长度。
新请求使用 UUID 作为协议序号。匹配的回复交给等待请求的 future，`producer_with_handler` 只处理未匹配的成功回复。
迟到的错误响应会被忽略，不影响同一连接上的其他请求。
若服务器发送重定向，SDK 通过 `Error::TcpRedirect { ip, port }` 报告目标，应用决定如何建立新连接。
重连次数耗尽时，若最后一次连接或 HELLO 失败，`Error::TcpReconnect { attempts, source }` 保存具体原因。
已建立的连接在没有剩余重试次数时发生 I/O、帧解码或写入超时错误，`join()` 会保留原始错误。
以上两种情况下，若已保留更早的投递或心跳错误，`join()` 优先返回该错误。
TCP 请求回复按收到的 `protocoltype` 解码。协议标记缺失或未知时返回 `Error::Protocol`，
未启用 `cloud_events` 却收到 CloudEvent 时返回 `Error::Unsupported`。
JSON 反序列化失败（如原生消息的 `body` 是数字）返回 `Error::Codec` 并保留原始错误。
帧体类型不符、原生消息缺少 `body` 或 `ttl` 字符串无法解析时返回 `Error::InvalidMessage`。
推送解码失败时不调用 handler，也不发送 ACK。若未启用重连或重连次数耗尽，`join()` 返回原始解码错误。
非零状态的推送同样不调用 handler 或发送 ACK，错误保留为 `Error::Server`。
TCP producer 的推送 handler 在重连期间可以继续执行。显式关闭或连接最终终止会取消尚未完成的 handler，不发送 ACK。
已记录的终止错误（例如禁用重连时的推送处理失败）会保留到 `join()`，即使应用随后立即调用 `shutdown()`。

Runtime 1.12.0 上的并发 TCP 发布可能超时或收到其他消息的 ACK。`publish()` 在处理成功或拒绝状态前核对 ACK 中可用的身份字段。
原生消息用帧序号核对事件 ID，CloudEvent 逐项核对回显的 `source` 和 `id`。字段不匹配或重复时返回 `Error::Protocol`。
没有可核验字段时仍按帧序号关联。按需启用 `TcpConfig::with_serialized_publish(true)`，
同一 producer 的 `publish` 会串行等待确认，排队和等待回执共用请求超时。默认仍允许并发。
该选项无法隔离其他连接或已超时的请求。超时或 ACK 错配后先查证投递结果，避免盲目重发。

TCP 默认启用自动重连、重试次数上限为 `usize::MAX`，指数退避从 1 秒到最多 30 秒；
通过 `TcpConfig::with_reconnect(ReconnectPolicy::...)` 调整。handler 返回错误或发生可展开 panic 时，
SDK 不给该投递发送 ACK/reply，并关闭失败 session；重连握手后先执行 LISTEN，再逐个重放已确认的订阅。
生产者在 HELLO 成功后重置重试次数，消费者等到 LISTEN 和全部订阅恢复成功才重置。重放时断线仍消耗同一重试预算。禁用重试或重试耗尽时，`join()` 报告终止错误。
重放订阅或 LISTEN 遭拒或超时会终止消费者，`join()` 返回 `Error::TcpReplay`。
TCP 消费者需要排空队列时，依次执行 `unsubscribe_all().await`、`drain().await`、`shutdown()` 和 `join().await`。
直接调用 `shutdown()` 会丢弃排队消息并忽略后续业务推送，均不发送 ACK，同时停止重连退避或正在进行的 HELLO。已开始的 handler 仍可完成，
随后 SDK 在同一个控制超时内将回复和 ACK 写入原 socket。失败由 `join()` 报告。
空闲 TCP 连接关闭时会尝试写出 GOODBYE，最多等待控制超时和 100 毫秒中的较短者，不等待服务端回复。
TCP 请求发送时会将 CloudEvent 整数 TTL 转成十进制字符串，原始事件保持不变。Runtime 未提供业务回复的处理确认，成功写入本地 socket 无法证明请求方已收到回复。
收到非零状态的 `RESPONSE_TO_SERVER` 时，SDK 记录 WARN 日志，包含回复帧的 `seq`、状态码和服务端描述。SDK 不会自动重发回复或撤回原投递的 ACK。
Runtime 1.12.0 用请求的 `ttl` 设置上行 broker 请求期限，缺省为 3 秒。`request_reply_with_timeout` 只改变调用方的本地等待时间。
[TCP 示例](examples/tcp/request_reply.rs) 分别设置 15 秒 TTL 和 20 秒本地等待。
TCP CloudEvent 必须有 data 和非空白 subject。新建回复省略 subject 时，SDK 从当前请求补齐。
SDK 在发送前编码完整回复和 ACK。任一帧编码失败或超过 4 MiB 时，两帧都不会发出，消费者停止且 `join()` 返回原始错误。
Runtime 计算下行未确认消息的到期时间时查找大写 `TTL`，无法识别小写 `ttl`。即使消息 TTL 更长，
清理任务仍可能在默认的 3 秒期限后提前确认消息。计时包含在 SDK 内排队的时间，尚未执行 handler 的消息也可能已确认。
TCP 接收队列容量为 256 帧，队列溢出会断开连接并按策略恢复。连接关闭时若有未完成的投递，日志会记录 `unfinished` 数量。
跨重连完成的旧 handler 不会向新 session 写入 ACK/reply；实际重投由 Runtime/存储及 TTL 决定，业务仍需幂等处理。
HTTP handler 的错误通过回调失败响应反映；不能把 TCP 的恢复行为推广到 gRPC 或 HTTP。

## 10. 建议迁移与验收顺序

1. 升级 Rust，按协议启用 features，删除 `eventmesh_message` / `tls`，直接依赖 Tokio。
2. 替换旧模块导入；拆分 endpoint、身份、认证和角色配置，显式核对旧默认值。
3. 用 `new(topic, content)?` 创建消息，按归属迁移 TTL、内容类型与路由属性。
4. 用 `GrpcChannel` 和具体 producer 替换泛型生产者；修改 receipt、单次超时及错误处理。
5. 用异步回调替换同步 listener。迁移订阅枚举，确认 gRPC 混合流返回 `Some(reply)` 与 `None` 的业务条件。
6. 持有 consumer，接入停止信号并等待 `join()`；webhook 保存并显式取消远端注册。
7. 在现有 Runtime 上验证发布/接收、业务属性、认证、超时、request/reply、停机及重启订阅。
   CloudEvents 应同时核对 topic、标准属性、业务扩展、内容类型和实际数据。
   同时包含 `seqnum` 和 `bizseqno` 时，发送副本会移除空白别名，非空的两个值均保留。
   HTTP 的 `application/problem+json; charset=utf-8` 回调应保留原媒体类型和 JSON 值。
   HTTP 表单百分号解码或原生 gRPC 流数据遇到非法 UTF-8 时，SDK 会在分派前报错。请单独处理这类样本。

### 核对旧版 CloudEvents 的投递结果

Rust SDK 1.9 的 gRPC 生产者默认把 CloudEvent 标为 `text/plain`。Runtime 1.12 据此检查 `text_data`。
旧版还会用 `status_code` 读取实际名为 `statuscode` 的响应字段，发布返回 `Ok` 不能证明消息已写入存储。

| 1.9 应用传入的正文 | 旧版发送行为及影响 |
| --- | --- |
| `Data::Json` | 省略正文，无法通过 Runtime 的正文校验 |
| `Data::Binary` | 字节写入 `proto_data` 的 `Any.value`，与默认的 `text/plain` 不匹配，Runtime 拒绝发布 |
| `Data::String` | 正文写入 `text_data`，即使应用声明了 JSON，新消费者也可能收到 `text/plain` 字符串 |

切换前，从业务库、发件箱或源事件存档列出应投递的事件。按原业务 ID 核对实际存储和消费记录，结合留存期限确认哪些事件确实缺失。
从原始数据重建缺失事件，显式指定正文类型，沿用[原去重键](#7-保留-cloudevents-类型)并核对收件结果。
未写入存储的正文无法从积压消息中恢复。旧文本是否应解析为 JSON 由业务约定决定。

### 原生 Protobuf 切换步骤

如果 1.9 的 gRPC 生产者用 `datacontenttype=application/protobuf` 发布原生消息，请先处理这些主题。
即使原文全是 ASCII，2.0 也可能读到不同的正文。五个 `A` 会变成 `\x12\x05AAAAA`，128 个 `A` 的长度字段
含有非法 UTF-8 字节，消费流会在调用 handler 前停止，`join()` 返回 `Error::InvalidMessage`。
启用 `cloud_events` 不会改变原生消息的解码方式。

**不要用 gRPC webhook 验收旧版 Protobuf。** Runtime 1.12.0 会先将整个 `Any` 转成文本，再编码 HTTP 表单。
非法 UTF-8 字节可能已经被替换。此时 SDK 可以成功解码表单，handler 也可能确认已经损坏的正文。请用原读取端处理旧消息。

1. 停止旧格式写入，保留旧读取端处理积压、重试和死信。确认排空后再切换该主题的消费者。
2. 无法排空时，将新版流量放到独立主题。转换旧记录时，用原始 UTF-8 字节填充 `Any.value`，保留旧版的空
   `type_url`，将完整 `Any` 序列化成 CloudEvent 二进制数据，以 `application/protobuf` 通过 gRPC 发布。
   复用业务流水号和去重键。不要依据字节能否解码为 `Any` 来猜测版本。
3. 在新主题解码完整 `Any`，逐字节核对 `value` 与原文，同时核对两个 ID。回滚时保持主题隔离，
   避免把新版二进制消息交给 1.9。可参考[转换与投递测试](interop/rust-1.9/upgrade.rs)。

### 跨协议迁移积压消息

Runtime 1.12.0 按存储记录中的 `protocoldesc` 选择投递格式。原生消息和 CloudEvent 都受影响。
例如，TCP 写入的记录保留 `tcp`，协议适配器将其还原为 TCP 帧。gRPC 流和 gRPC 注册的 webhook 都需要 gRPC 消息，
因此可能在调用 Rust handler 前就转换失败。HTTP → gRPC、HTTP → TCP 和反向切换也有风险。
见[各协议直接投递兼容表](README.md#带积压消息切换传输协议)。

1. 保留原协议消费者，处理旧主题的积压、重试和死信。能排空时，停止旧格式写入并确认排空后再切换。
2. 无法排空时，为目标协议创建新主题，先启动新消费者。用原协议读取旧记录，再通过目标协议发布。
   原生消息用 `retarget` 更换主题，CloudEvent 用 `set_subject` 更换主题并核对数据类型。按目标后端筛选扩展，保留业务流水号和去重键。
3. 在新消费者核对正文、主题和两个 ID，重发时按相同业务键去重。回滚期间保持新旧主题隔离。参见 [TCP 消费后通过 gRPC 重发的测试](tests/e2e/tcp_subscribe.rs)。

### 上线与回滚顺序

1. 固定消费组、客户端身份、去重键和业务流水号。先用旧版生产者与新版消费者，再反向用新版生产者与旧版消费者验证原生 UTF-8 文本。收件端要核对正文与 ID。
   对 gRPC CloudEvent，先[核对历史投递结果](#核对旧版-cloudevents-的投递结果)，再用一条已收到的 1.9 记录和同一事件的 2.0 重发记录验证[去重和路由](#7-保留-cloudevents-类型)，确认业务只处理一次。
2. 对已排除旧版原生 Protobuf 的文本主题，先部署能处理 `cloud_events` 的新版消费者。1.9 的 gRPC 消费路径假定字节符合 UTF-8，混部期间保持原有文本格式。所有读取端升级并通过验证后再开启二进制生产。
3. 切换协议时，按[跨协议迁移积压消息](#跨协议迁移积压消息)验证旧消息在新消费者上的实际投递结果。
4. 回滚时先停止新版格式的生产，处理完相关积压、重试和死信后再回退消费者。无法排空时保留兼容读取端。

在应用目录先运行 `cargo check`、应用自己的测试及实际选择的 feature 组合。
在 SDK 目录可检查示例与全功能测试：

```bash
cd eventmesh-sdks/eventmesh-sdk-rust
cargo check --examples --features full
cargo test --features full
cargo doc --features full --no-deps
```

用下列命令分别运行新旧 Rust 客户端双向测试、现场集成和 Java 互通测试。
首条命令从本地 Git 历史读取重写前的 1.9 版本，检查两个方向的 UTF-8 正文、主题、业务流水号和去重键，
并验证原生 Protobuf 混部边界和转换到新主题后的字节与 ID。

```bash
bash interop/rust-1.9/verify.sh
cargo test --features e2e
cargo test --features interop_e2e --test e2e interop
```

测试 harness 默认使用 SDK 自带 compose 的 RocketMQ profile，Runtime 镜像固定为 `apache/eventmesh:v1.12.0`；
Java peer 默认使用 Maven 发布的 `eventmesh-sdk-java:1.12.0-release`。
默认模式下管理端口被占用会导致测试失败。复用已启动的专用测试 Runtime 时，显式设置 `EVENTMESH_E2E_EXTERNAL=1`。
测试会创建主题并断开测试客户端。请用 RocketMQ 验证同步消息，standalone 存储不实现 request/reply。
使用当前源码构建的 Java SDK 时，按 [互操作测试步骤](CONTRIBUTING.md#端到端测试e2e) 生成并设置 `EVENTMESH_E2E_JAVA_CLASSPATH`。

## 源码与示例索引

- 依赖、版本、features：[Cargo.toml](Cargo.toml)、[build.rs](build.rs)。
- 公共入口、配置、错误：[lib.rs](src/lib.rs)、[config/client.rs](src/config/client.rs)、[error.rs](src/error.rs)。
- 消息与上下文：[message.rs](src/message.rs)、[model/message.rs](src/model/message.rs)、[model/delivery.rs](src/model/delivery.rs)。
- 消费与订阅：[handler.rs](src/handler.rs)、[subscription.rs](src/subscription.rs)、[grpc.rs](src/grpc.rs)。
- 旧版对照可用 `git show da665d1d386f30e03e9138f0128e815b339f5f32:eventmesh-sdks/eventmesh-sdk-rust/<path>` 查看
  `src/config/grpc_config.rs`、`src/grpc/impl/grpc_producer_impl.rs`、`src/grpc/grpc_consumer.rs`
  和 `src/common/grpc_eventmesh_message_utils.rs`。
- 可运行程序及各自的 feature 命令：[examples/README.md](examples/README.md)。
- 从 Java SDK 迁移的独立说明：[MIGRATING_FROM_JAVA.md](MIGRATING_FROM_JAVA.md)。
