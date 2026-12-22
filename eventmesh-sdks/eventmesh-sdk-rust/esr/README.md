# Apache EventMesh Rust SDK

`eventmesh` 是 [Apache EventMesh](https://eventmesh.apache.org) 的官方 Rust SDK。它在统一的消息模型与配置 API 之上，按 Cargo feature 拆分为独立的 gRPC、HTTP 和 TCP 客户端，用哪个开哪个。

## 环境要求

- Rust 1.89.0 及以上。已有项目升级请参考 [迁移指南](MIGRATION.md#1-先调整工具链和-cargo-features)。
- 启用 `grpc`（含 `full` 或 `e2e`）时，需要 `protoc` 3.15 及以上。
- 联网运行需要兼容版本的 EventMesh Runtime。在 1.12.0 正式版和上游 `master`（`da665d1d3`）上实测确认过的各类限制，详见下文 [传输协议指南](#传输协议指南)。

## Cargo Features

默认不开启任何 feature，按业务实际使用的传输协议按需勾选；本地联调或验证可以直接开 `full`。

如果你使用 `#[tokio::main]`，记得在应用侧开启 Tokio 的 `rt-multi-thread`（或者显式选用 `current_thread`）；需要监听 Ctrl-C 优雅退出时，再加上 `signal`。

| Feature | 提供的能力 |
| --- | --- |
| `grpc` | `GrpcChannel`、Producer、流式 Consumer 以及 gRPC Webhook 注册 |
| `http-client` | `HttpClient`、Producer、外部 Webhook 注册，以及不绑定 Web 框架的回调编解码工具 |
| `http-server` | 包含 `http-client`，额外提供 SDK 托管的 axum 回调服务 |
| `http` | 同时开启 `http-client` 和 `http-server` 的快捷聚合项 |
| `tcp` | `TcpClient`、长连接 Producer/Consumer、广播以及断线自动重连 |
| `cloud_events` | 支持 `Message::CloudEvent(cloudevents::Event)`。如需在业务代码里构造事件，请搭配 `cloudevents-sdk = "0.9"` |
| `full` | 一次性开启全部传输协议与 CloudEvents 支持 |
| `e2e` | 对接真实 Runtime 的端到端测试；自动包含全部运行时 features |
| `interop_e2e` | Rust 与 Java 之间的双向 gRPC / HTTP / TCP 互操作测试，支持已发布版本或[当前源码分支的 Java SDK](CONTRIBUTING.md#端到端测试e2e)；自动包含 `e2e` |

```toml
[dependencies]
eventmesh = { version = "2", features = ["grpc"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

在还没升级到 crates.io 发布版本之前，可以直接用路径依赖测试本地检出代码（按你的 `Cargo.toml` 位置调整相对路径）：`eventmesh = { path = "../eventmesh/eventmesh-sdks/eventmesh-sdk-rust", features = ["grpc"] }`。版本核对和上线检查请看 [迁移指南](MIGRATION.md)。

## 快速上手

三种传输协议共用 `Message`、`EventMeshMessage` 和 `Subscription`。创建 Producer、Consumer 或 Webhook 注册句柄时直接传入组名即可；只有 gRPC 流消费需要通过 `GrpcConsumerOptions::new(group)` 额外配置分派与回复参数。gRPC 各角色共享一个 `GrpcChannel`，HTTP 和 TCP 角色则由各自的传输客户端创建。

```rust
use eventmesh::{
    config::{Endpoint, GrpcConfig},
    EventMeshMessage, GrpcChannel, GrpcProducer,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let channel =
        GrpcChannel::connect(GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)).await?;
    let producer = GrpcProducer::new(channel, "orders-producer")?;
    let message = EventMeshMessage::new("orders.created", r#"{"id": 42}"#)?
        .with_data_content_type("application/json");
    let receipt = producer.publish(message).await?;
    println!("published: {receipt:?}");
    Ok(())
}
```

调 Producer 发消息时，直接传 `EventMeshMessage`、`Message`，或者（开启 `cloud_events` 后）`cloudevents::Event` 都可以；在支持 `broadcast` 和 `request_reply` 的协议上同样适用。消费回调统一收到 `Message`，方便业务按需区分消息类型。

按消费者要处理的业务形态选回调即可。异步函数和异步闭包都会自动实现对应的 trait；写闭包时把参数类型标出来就行，比如 `|message: Message| async move { log(message).await }`。

| 订阅场景 | 回调类型 | `GrpcStreamConsumer` | `TcpClient` |
| --- | --- | --- | --- |
| 纯通知 | `NotificationHandler`，返回 `Result<()>` | `open` | `consumer` |
| 纯请求（需要回复） | `RequestHandler`，返回 `Result<Message>` | `open_requests` | `request_consumer` |
| 两者兼有 | gRPC 传单个返回 `Result<Option<Message>>` 的回调；TCP 同时传上述两个回调 | `open_mixed` | `consumer_with_requests` |

```rust,ignore
use eventmesh::{EventMeshMessage, Message, Result};

async fn log(message: Message) -> Result<()> {
    println!("received {:?}", message.kind());
    Ok(())
}

async fn answer(message: Message) -> Result<Message> {
    let request = message.into_event_mesh()?;
    Ok(EventMeshMessage::new(request.topic(), "pong")?.into())
}
```

需要注意：gRPC 的 `open` 和 `open_requests` 不管订阅里设的是哪种投递类型，都会把整条流的消息交给同一个回调，所以 `open_requests` 请只用来订阅纯请求 Topic。TCP 则严格按投递类型分派：通知用 `Async`（默认），请求用 `Sync`；单一用途的 TCP Consumer 遇到不兼容的订阅类型会直接返回 `Error::Unsupported`。请求回调里可以直接返回一个新构造的消息，SDK 会自动补回当前请求的路由信息；业务处理失败直接返回 `Err(_)` 即可。

各协议完整可运行的消费示例请看 [examples/README.md](examples/README.md)。

## 传输协议指南

| 传输协议 | 客户端句柄 | 消费模型 | 主要能力 |
| --- | --- | --- | --- |
| gRPC | `GrpcChannel` | `GrpcStreamConsumer` 将流推送分派给对应回调 | 批量发布、Request/Reply、流订阅（限制见下文） |
| HTTP | `HttpClient` | `consumer` 托管运行内置 axum 回调服务；`webhook_registration` 配合应用自建服务使用 | 发布、加权负载均衡选址 |
| TCP | `TcpClient` | `TcpConsumer` 按帧命令类型分派 | 广播、Request/Reply、断线自动重连 |

### 带积压消息切换传输协议

Runtime 1.12.0 会根据消息落盘时的 `protocoldesc` 做投递格式转换——发布成功并不代表换个协议的 Consumer 就能读出来。下表列出了原生消息和满足[载荷要求](#消息类型与元数据)的 CloudEvents 能否直接跨协议投递（两列 Webhook 按注册回调时使用的协议区分）：

| 发布所用协议 | HTTP Webhook | gRPC 流 | gRPC Webhook | TCP Consumer |
| --- | --- | --- | --- | --- |
| HTTP (`http`) | 两者均支持 | 不支持 | 不支持 | 不支持 |
| gRPC (`grpc-cloud-event`) | 不支持 | 两者均支持 | [仅原生文本](#grpc-流订阅与-webhook) | 不支持 |
| TCP (`tcp`) | 不支持 | 不支持 | 不支持 | 两者均支持 |

举个例子，Runtime 可能在把 TCP 写入的消息转给 gRPC 流之前就直接报错。因此切协议时，务必先留着原协议的消费端把旧 Topic 里的积压、重试和死信消化完。如果要搬迁存量数据，请[用目标协议重发](tests/e2e/tcp_subscribe.rs)到新 Topic，保留稳定的业务 ID 并在新消费端核对收件结果；上线和回滚两个方向都要提前测通。

### HTTP 发布

**通过 HTTP 发送二进制 CloudEvent 之前，务必先设置 `datacontenttype`。** 有具体媒体类型就填实际类型，纯二进制字节则用 `.data("application/octet-stream", bytes)`；SDK 不会替你自动补齐。因为在 CloudEvents 0.3 和 1.0 下，Runtime 1.12 生成回调时可能会把没标类型的二进制当 JSON 处理——比如发布 `b"42"` 虽然返回成功，回调收到的却成了 JSON 数字 `42`；发布 `b"abc"` 更会拼出非法 JSON 导致不断重试。

如果业务是把 gRPC 收到的 CloudEvent 转发到 HTTP，只需要在“没填类型且正文是二进制”时补上 `application/octet-stream`：

```rust
use cloudevents::{AttributesReader, AttributesWriter, Data, Event};
use eventmesh::{http::HttpProducer, PublishReceipt, Result};

async fn forward(producer: &HttpProducer, mut event: Event) -> Result<PublishReceipt> {
    if event.datacontenttype().is_none() && matches!(event.data(), Some(Data::Binary(_))) {
        event.set_datacontenttype(Some("application/octet-stream"));
    }
    producer.publish(event).await
}
```

从同一个 `HttpClient`（及其克隆）创建的 Producer 默认共享一个连接池；而每次 HTTP 订阅、退订和心跳请求都会向注册句柄锁定的节点新建独立连接。

**如果后端存储是同步回调模式，请配置 `HttpConfig::new(endpoint).with_publish_connection_reuse(false)`。** 在 Runtime 1.12.0 下（standalone 存储和 RabbitMQ 都可能触发），一旦回调在请求处理器返回前就执行完了，Runtime 可能对同一次发布发回两份响应。如果底层复用了连接，下一条发布就会误拿这份多出来的成功响应，哪怕实际上被 Runtime 拒绝了。关闭连接复用会让每次发布重新建连（多出 TCP/TLS 握手开销）；如果中间还经过反代，也要单独检查反代到 Runtime 之间的连接复用策略。

如果 2xx 响应带了 `code` 头，它必须与当前请求的命令码一致；不一致会返回 `Error::Protocol` 且结果不明（注意这个检查无法区分相邻两次发布）。

Runtime 响应必须是合法 JSON，且包含有符号 32 位整数 `retCode`：JSON 解析失败返回 `Error::Codec`；JSON 合法但信封或状态字段不合规范返回 `Error::Protocol`；服务端显式返回非零错误码则返回 `Error::Server`。

当 HTTP 发布返回 `Error::Server { code: 15, .. }` 时，投递结果并不确定——Java Runtime 可能会在 10 秒后自动向 Broker 重试一次。建议首次发送前就填好稳定的 `unique_id` 和 `biz_seq_no`（CloudEvent 对应扩展 `uniqueid` 和 `bizseqno`），应用侧重试时沿用同一组 ID，并在消费端做好幂等去重（否则 SDK 每次发送都会自动生成新 ID）。

### HTTP 回调与注册

`HttpClient::consumer`（需要 `http-server` 或 `http` feature）会先绑定本地回调端口再去注册，并全权托管回调服务、心跳和生命周期。托管回调实现的是 `webhook::NotificationHandler`，可以直接传异步闭包，例如 `|message: Message| async move { log(message).await }`。因为 HTTP 回调无法回传业务消息，返回值是 `Result<()>`：返回 `Ok(())` 表示处理完成，返回 `Err(_)` 会要求 Runtime 重投。订阅批次内 Topic 不能重复，且投递类型必须是异步。如果启动阶段的注册可能已经生效但最终报错，SDK 会自动尝试清理；但若直接 cancel 启动 future，就只会停掉本地任务。

无论是 HTTP 还是 gRPC 注册 Webhook，上报的都必须是带可达主机名和合法端口（如有端口须在 1–65535 之间）的绝对 HTTP(S) URL。本地监听可以绑 `0.0.0.0` 或 `[::]`，但上报给 Runtime 的地址必须是具体可访问的地址；像 `/cb%zz` 这样畸形的路径可能到真正投递时才被 Java 端拒绝。

**确保本地监听路径与 Runtime 实际请求的路径完全一致。** 路径段里的非 ASCII 字符和保留字符应做好百分号编码，也不要写连续斜杠。Runtime 1.12 会把 `/回调` 转成 `/%E5%9B%9E%E8%B0%83`、把 `/orders//events` 规范成 `/orders/events`；而内置服务按字面量匹配路径，结果可能是注册成功了，回调却全回 404。

内置服务默认监听 `/eventmesh/callback`。如果设置了 `with_advertise_url("https://example.org/orders")`，本地也会自动跟着监听 `/orders`。要是前面有反代改写了路径，可以在 `WebhookOptions` 或 `WebhookServer` 上调用 `with_local_path("/internal/orders")` 指定反代转发过来的实际本地路径（只响应这个本地路径，query 参数仍保留在注册 URL 中）。

如果你自己维护 Web 服务，可以通过 `client.webhook_registration(group, webhook_url)?` 创建注册句柄，再调用 `registration.subscribe_all(items).await?`。句柄在创建时就会校验并保存回调 URL（可用 `registration.webhook_url()` 读取）。只开 `http-client` 不引入 axum 也能使用 `eventmesh::http::codec::{parse_push_body, WebhookReply}`，收到请求后把 `http::HeaderMap` 传给 `parse_push_body(body)?.to_message(&headers)?` 即可解码。完整写法见 [自定义 Webhook 示例](examples/http/consumer_custom.rs)。

**如果需要在启动失败后手动重试远端清理**，请自己持有注册句柄。因为托管模式 `HttpClient::consumer` 在启动和自动清理都失败时，只会返回 `Error::Cleanup` 而不交出句柄。开着 `http-server` 时，你依然可以复用内置回调服务：

1. 先单独绑定 `WebhookServer`，再拿它解析后的 URL 调用 `client.webhook_registration(group, server.url())?`。
2. 在运行回调服务的同时调用 `registration.subscribe_all(items)`，并把注册句柄放在超时或取消作用域外面。
3. 就算注册失败，也要调用 `registration.close().await`；只要应用还拥有该消费者组，退订失败就可以在同一个句柄上继续重试。最后再单独关闭回调服务。

完整的关闭顺序可以参考 [独立 `WebhookServer` 示例](src/transport/http/server.rs)。在注册和退订完成前都要保持服务运行。直接 drop 服务 future 会取消在途回调，也会阻断 keep-alive 连接上的后续派发；要优雅排空，请触发关闭信号并继续 `await` 服务退出。

表单解码器会在派发前拦截百分号解码后的非法 UTF-8。HTTP CloudEvents 会保留 JSON 数据的原始媒体类型；遇到 Runtime 1.12 会误当纯文本处理的 JSON 类型（如 `application/merge-patch+json`），SDK 会自动把完整 JSON 文档做 Base64 编码后发出。原生回调会把四个 Runtime 响应头（`eventmeshcluster`、`eventmeship`、`eventmeshenv`、`eventmeshidc`）放到 `DeliveryContext::attribute` 中，正文里的同名业务属性仍留在 `properties()` 里。

内置服务默认把整份表单编码后的请求体限制在 2 MiB 以内，超限会在进回调前直接回 HTTP 413。注意百分号编码最多可能把 UTF-8 内容撑大到 3 倍，通过 `WebhookOptions::with_max_body_bytes`（托管模式）或 `WebhookServer::with_max_body_bytes`（独立服务）调大上限时，记得把表单字段和元数据都算进去。

**每个 HTTP Consumer 或注册句柄只对应一个回调 URL 和一个 Runtime 节点。** 首次发起合法订阅时，句柄会通过客户端的负载均衡器挑出一个节点并终身锁定——哪怕这次订阅失败，或者后来退订重订，心跳与清理也始终发往这个节点（而 HTTP 发布依然按次负载均衡选节点）。请直接使用最终的 Runtime 地址，经过反代时务必配好会话粘性；HTTP 重定向会直接返回 `Error::Http`。

不同的回调 URL 请各自建独立句柄（各有独立心跳和关闭流程），也尽量给每个句柄配独立的消费者组。如果多个句柄必须在 RocketMQ 下共享同一个组，请分别用 `HttpConfig::new(endpoint)` 指向不同的 Runtime 节点，并确保它们注册的 Topic 集合和模式完全一致——各句柄之间不会互相协调选址或校验订阅，在同一节点重复注册同组可能导致停推，跨节点订阅不一致则可能漏消息。

所有 Topic 请放在同一批次里注册，`HttpConsumer` 和 `WebhookRegistration` 遵循完全一致的规则：

- 用同一批已确认的 Topic 和模式再次调用 `subscribe_all(items)`（顺序任意）会直接在本地返回成功；如果传了子集、新增了 Topic 或改了模式，则返回 `Error::Unsupported`。
- 要增删改 Topic，请先 `unsubscribe_all().await?`，再 `subscribe_all(items).await?`。托管回调服务会一直保持监听，但两次调用间隙可能短暂收不到推送（Runtime 退订单个 Topic 时可能把整组都清掉，所以这里统一整批操作）。
- 只有当你明确知道 Runtime 丢了注册信息时，才调用 `resubscribe().await?` 在原节点上恢复整批订阅。光靠心跳救不回丢失的订阅，但也别拿 `resubscribe()` 当定时任务跑，那样会反复打断健康消费者组。
- 如果注册或退订超时、中途被取消或收到模糊响应，句柄会保留这批 Topic 并暂停心跳；清理完成前再次注册会返回 `Error::Unsupported`，请重试 `unsubscribe_all().await` 或调 `close().await`。注意网络上迟到的注册请求仍可能在 Runtime 确认退订之后才到达生效。
- 退出时请对每个句柄调用 `close().await` 来远端退订并回收本地任务（就算之前注册失败也要调）；退订失败可以继续调 `close()` 重试。

托管 Consumer 从发起注册那一刻起就会接收目标 Topic 的回调。在进入业务回调前，如果遇到未订阅的 Topic、表单 Topic 与 CloudEvent `subject` 不一致、或者表单 `extFields.rsp0group` 明确不等于当前注册组，都会直接回 RETRY（如果没带组名则兼容放行）。注意这只是路由防呆校验，不等同于鉴权。

使用独立 `WebhookServer` 时，请给每个注册句柄分配专属 URL——独立服务不做上述校验，直接把解码后的 `Message` 交给回调。对于 CloudEvent，外层表单里的 Topic 和组名会被丢掉，而事件自带的 `rsp0group` 可能是前一次投递残留的值。需要自动校验请用 `HttpClient::consumer`；如果自建端点，请调用 `parse_push_body`，在调用 `push.to_message(&headers)` 之前自行核对 `push.topic` 和 JSON 字符串 `push.extfields` 中的 `rsp0group`。

如果托管启动阶段的注册失败，SDK 会在清理前先取消在途回调，并在连接允许时回 RETRY；正常的退订成功则会让已经派发出去的回调跑完。

HTTP 注册句柄创建 30 秒后开始，每 30 秒检查一次已确认订阅并发送心跳。遇到永久性拒绝（如 ACL 鉴权错误）会直接停掉心跳和托管回调服务，并通过 `join().await` 报出错误（随后请调 `close().await` 尝试退订）；超时、网络抖动和过载则允许下个周期继续重试。

请用 `close().await` 优雅排空托管回调。无论是正常关闭还是启动失败后的清理，axum 都会等所有活跃连接收尾（包括还没读完的请求体），且这个等待不受客户端出站请求超时约束；如果需要读超时保护，请在反代层配置或自建回调服务。直接 drop Consumer 会向在途回调发取消信号，但无法回滚已经做完的业务、无法停掉应用自己 `spawn` 出来的任务，也不会通知远端退订。

另外注意：原生 HTTP 表单语法上能发出空正文，但 RocketMQ 会直接拒收；原生 HTTP 回调在 RocketMQ 下即使发送时带了 `data_content_type()`，收到时也可能是 `None`（因为 Runtime 1.12 搭配 RocketMQ 只把 CloudEvent 扩展转进 `extFields`，丢掉了标准媒体类型）。

### TCP 投递与连接

Runtime 1.12.0 在并发 TCP 发布时可能把 ACK 回给错的请求。因此 `publish()` 在采信成功或拒绝之前，会核对 ACK 里回显的身份字段：原生消息要求事件 ID 与帧序号 `seq` 一致；CloudEvent 要求 `(source, id)` 中出现的每个字段都匹配。字段不匹配或重复都会返回 `Error::Protocol`；不含可用身份字段的 ACK 仍按帧序号关联。一旦不匹配或超时，投递状态就是不确定的，重试前请先检查去重键——SDK 绝不会替你自动重发。

TCP 发布默认并发发送。可以通过 `TcpConfig::with_serialized_publish(true)` 让 Producer 在同一条 socket 上等上一条 ACK 回来再发下一条（请求超时包含排队等待时间）。如果中途断连，排队中的调用会立刻收到 `Error::ChannelClosed`，不会自动挪到新连接上重发。注意这只能约束当前连接，其他客户端或迟到的 ACK 仍可能带来干扰。

断线重连时，Consumer 会先发 `LISTEN`，再逐个恢复已确认的订阅；某个 Topic 一旦恢复成功就会立刻开始收消息。平时动态新增 Topic 时，新 Topic 上提前推过来的消息会先暂存，不影响已经确认的老 Topic 正常消费。只有等当前 socket 恢复完毕后，重复订阅才会直接在本地短路成功；恢复还没开始时发来的操作可能返回 `Error::ChannelClosed`，重放期间的订阅变更则会串行排队。要修改某个 Topic 的投递模式或类型，必须先调 `unsubscribe_all()`；广播订阅只支持异步投递。订阅或退订一旦排队发出，如果遇到拒绝、超时或被取消，SDK 会直接关闭该会话（被拒时会给调用方返回 `Error::Server`）。重连只会重放已确认的订阅；注意正在跑的回调可能已经产生副作用。

Runtime 会一直沿用某组某 Topic 的首次订阅模式和投递类型，直到最后一个会话退出该 Topic。要改配置请协调好该组所有实例一起切换，或者换一个新消费者组（提前规划好消费位点和重复投递处理）。

`unsubscribe_all()` 会清空整个会话的订阅（如果会话就绪且本来就没订阅，直接在本地返回成功）。TCP `broadcast().await` 只等到数据写进本地 socket 就返回，之后立刻调 `shutdown()` 也不会把刚写完的广播丢掉；排队和写入共用 TCP 控制超时，SDK 会默默吃掉 Runtime 回的广播 ACK，不阻塞等待。

TCP 在建连一个心跳周期（默认 30 秒，可用 `TcpConfig::with_heartbeat_interval` 调整）后发第一次心跳。收到心跳拒绝，或连续两次心跳超时，都会触发重连策略（用 `ReconnectPolicy::default().with_max_retries(0)` 可彻底禁用重连）。每次心跳探测都按控制超时计时，收到正常响应就清零计数。Producer 在 `HELLO` 成功后重置重试预算；Consumer 则必须等到 `LISTEN` 且所有已确认订阅都重放完毕才重置，避免重放期反复断连导致无限重试。如果 `LISTEN` 或订阅重放阶段被拒或超时，Consumer 会直接终止，并在 `join()` 里返回 `Error::TcpReplay`（包含原始错误和 `TcpReplayOperation::Subscribe { topic }` / `Listen`）。

单条发布、广播或请求如果算上协议开销超过 4 MiB 的 TCP 帧上限，会在本地直接返回 `Error::InvalidArgument`，不影响连接和其他在途请求。收到服务端重定向会直接结束会话：发生在建连 `HELLO` 或初始 `LISTEN` 期间，会直接由构造函数返回 `Error::TcpRedirect { ip, port }`；后续发生的重定向则通过 `join()` 上报。SDK 不会自动跟随重定向。

Runtime 还会按 UTF-16 码元长度校验 `eventMesh.server.maxEventSize`（自带配置是 1000）。超长的回复即便本地写出去且发了 ACK，仍可能被 Runtime 拦下导致请求方干等到超时。你可以按目标部署设置 `TcpConfig::with_max_event_size(1000)` 提前在本地拦截：发送端超限直接报 `Error::InvalidArgument`，回调回复超限则会不发回复也不发 ACK、直接停止 Consumer 并在 `join()` 报该错误。注意 JSON 载荷按规范化后的文本计算（字符串两边的引号也算长度），同时要给 Java 的数字格式化差异留一点余量；本地检查通过也不能完全替代 Runtime 侧的最终判断。

TCP 收到请求后，会先把完整的回复帧和 ACK 帧都准备妥当再依次写出。如果原生回复是零字节、CloudEvent 不合法或帧长超 4 MiB，Consumer 会两帧都不发、直接停止并在 `join()` 报校验或编码错误（至少 1 字节的纯空白原生回复是允许的）。业务回调本身返回 `Err` 时，则正常走会话恢复策略。

**TCP Request/Reply 有两个独立的超时时间。** Runtime 1.12.0 默认只给 Broker 请求 3 秒，想延长得通过消息的 `ttl`（毫秒）传给服务端；而 SDK 本地默认等 20 秒，`request_reply_with_timeout` 只改这个本地等待上限。[TCP Request/Reply 示例](examples/tcp/request_reply.rs) 演示了服务端 15 秒 TTL 搭配本地 20 秒等待的写法。

TCP `request_reply()` 直接返回回复解码错误。缺少 `protocoltype` 或协议未知时返回 `Error::Protocol`，未开启 `cloud_events` 却收到 CloudEvent 时返回 `Error::Unsupported`。JSON 语法错误或字段类型不符（如原生消息的 `body` 是数字）会返回 `Error::Codec` 并保留底层错误。帧体类型不符、原生消息缺少 `body` 或 `ttl` 字符串无法解析时返回 `Error::InvalidMessage`。

收到匹配上的请求回复时，驱动会在解码正文前先尝试写回 ACK。哪怕写 ACK 失败把旧 socket 拆了，只要还没超时，调用方依然能拿到这份回复。而对于 Consumer 和 Producer 的推送，解码失败会跳过回调和 ACK，直接触发会话恢复；如果禁用了重连或重试耗尽，`join()` 会返回原始解码错误（恢复成功则清掉）。帧头损坏一律按连接故障处理。

Rust 发送的 TCP 投递 ACK（`*_TO_CLIENT_ACK`）只带包头（ACK 命令和原 `seq`），不像 Java SDK 1.12 那样把原消息正文再回显一遍——Runtime 1.12 两种都认；如果你有自定义代理，请按“会话 + 命令 + 序号”做关联。业务回复帧（`RESPONSE_TO_SERVER`）自然照常携带回复正文。

如果 Runtime 明确拒绝了某条 `RESPONSE_TO_SERVER`，SDK 会打一条包含回复序号、状态码和描述的 warning（此时原请求可能已经 ACK 过了）。Runtime 不会给业务回复发成功回执，SDK 也不会自动重试业务回复。

SDK 在解码推送正文之前会先查帧状态码：被拒绝的推送走同样的恢复路径，就算正文为空也会把服务端错误码和描述原样放进 `Error::Server`。

只有 `REQUEST_TO_CLIENT` 会触发请求回调；异步推送、广播以及 `producer_with_handler` 收到的未匹配成功响应都走 `NotificationHandler`。匹配成功的回复直接交给等待中的 `request_reply` future；迟到的 `RESPONSE_TO_CLIENT` 错误帧会被直接丢弃。TCP CloudEvents 必须同时有正文和非空 `subject`（新建回复省略 `subject` 时自动继承原请求的 Topic）。

Producer 推送回调如果正在运行，重连期间不会被立刻掐断；只有显式 `shutdown()` 或致命连接错误才会取消它（且不发 ACK）。记得 `await TcpProducer::join()`，这样重定向或重连耗尽等致命错误才不会漏掉。

同组的 Java 和 Rust 消费者务必保持投递类型一致（Runtime 锁定首次订阅的设置）。如果对端推来一个当前 Consumer 没有注册对应回调的命令，Consumer 会直接不发 ACK、也不重连，以 `Error::Unsupported` 停止并由 `join()` 上报。

**切 Topic 或停机前如果想把已经收进队列的消息处理完**，请先 `unsubscribe_all().await?`，再调 `drain().await?`。退订期间新进队列的推送仍可能在退订返回后启动回调；`drain()` 会等到快照时刻当前连接里已接收的所有推送（包括延后推送、正在跑的回调，以及把本地回复和 ACK 写出去）全部收尾。示例见 [TCP Consumer 示例](examples/tcp/consumer.rs)。

在保持订阅期间也可以调 `drain()`，快照会锁定需要等完的那批消息。因为待确认 Topic 的消息会被延后、而已确认 Topic 可以继续往前跑，又因为回调是串行执行的，后到的已确认消息可能会稍微拉长这次 `drain()` 的等待时间。

SDK 不给业务回调强加执行超时；cancel `drain()` 不会中断正在跑的投递；切记不要在同一个 Consumer 的回调里 `await drain()`（会自己把自己死锁）。如果在快照完成前遇到连接未就绪、`shutdown()` 或断连，会返回 `Error::ChannelClosed`。要是在退订和 `drain()` 之间刚好换了新连接，新的 `drain()` 只覆盖新连接。此外，Runtime 仍有可能在退订后发来迟到的推送。

调用 TCP Consumer 的 `shutdown()` 后，会直接丢弃队列里还没开始处理的消息，并对新推来的消息不回 ACK 直接忽略，同时立刻打断重连退避或进行中的重连握手；正在跑的那个回调则会等它跑完，并把它的回复（如有）和 ACK 在控制超时内写回原 socket（关闭期间写失败会通过 `join()` 上报，但本地写成功也不代表远端一定收到）。如果 socket 当时是空闲的，驱动会在关闭时花最多 100 ms（若控制超时更短则取控制超时）把 `GOODBYE` 刷出去，不等待对端回包。

无论是 TCP Consumer 还是 Producer 的推送回调，遇到 unwinding panic 和返回 `Err` 的处理方式完全一致：记日志、对该消息不发回复也不发 ACK、直接关闭故障会话；开了重连就按退避策略重连，Consumer 还会自动重新 `LISTEN` 并重放已确认订阅。每条投递都绑定着自己的 socket 世代号，跨重连残留下来的旧队列消息或慢回调，绝对不会把回复/ACK 误写到新连接里，它们晚来的失败也不会打断健康的新连接。重连禁用或耗尽会停止角色，重放失败则会停掉 Consumer。`TcpProducer::join()` 会在 `shutdown()` 后照常上报致命的 socket 或回调失败。未 ACK 消息是否重投取决于 Runtime 和存储后端（订阅模式、可用会话数、TTL 等）；SDK 无法在 panic 后帮应用恢复回调里的业务状态，也抓不住 `panic = "abort"`。

**调大 TTL 并不能保证 TCP 消息一定重投。** Runtime 1.12 往往在默认的 3 秒过期后就提前把在途投递当确认处理了（包括排在前面回调后面干等的时间）。单个 TCP Consumer 每次只串行处理一条消息；如果 256 帧的收件箱被塞满，连接会直接断开并走恢复流程。旧连接退出时如果还有没处理完的投递，SDK 会打印含 `unfinished` 的日志。如果业务绝不允许漏重试，请做好消费幂等并配应用层补偿机制。

### 角色生命周期

请一直持有创建出来的角色句柄，直到你不打算再运行它为止——直接丢弃 Consumer、Webhook 注册句柄、WebhookServer 或 TCP Producer 时编译器会发出 `#[must_use]` 警告。

所有 Consumer 和 `TcpProducer` 共享同一套本地生命周期契约：`shutdown()` 发出停止信号；`join().await` 等待后台任务结束并拿回任务或传输层的错误。如果中途 cancel 了 `join()`，未取走的错误依然保留，下次再 `join()` 还能拿到；直接 drop 句柄则会强制 abort 未完成的后台任务。

**只安排一个任务去收割最终结果。** 只有第一个完整结束的 `join()`（包括 `close()` 内部那次）能拿到致命错误；其余并发或之后再调的 `join()` 都会返回 `Ok(())`。

托管 HTTP Consumer，以及 HTTP 和 gRPC 的 Webhook 注册句柄，都额外提供了 `close().await`：先等在途心跳收尾、停掉后续心跳调度、向远端发起退订清理，最后等待本地任务退出。如果你已经先调过 `join()`，再调 `close()` 就只会返回远端清理的结果；可以用 `combine_cleanup_results(result, handle.close().await)` 把两边的错误合在一起。退订失败可以继续调 `close()` 重试；gRPC Webhook 如果还有未确认的注册，需要用 `unsubscribe` 显式清理。

### gRPC 流订阅与 Webhook

gRPC 默认每条 Protobuf 消息的接收上限是 8 MiB（包含 Runtime 和 Broker 追加的元数据）。通过 `GrpcConfig::with_max_decoding_message_size(bytes)` 可以统一调大整个 channel 的接收上限——记得给元数据留出余量。收到超限消息会在进回调前直接把流弄断，并在 `join()` 报状态码 11 的 `Error::Grpc`。注意这只改客户端上限，不会影响服务端和 Broker 的限制。

对齐 Java SDK，gRPC 消费者默认在 10 秒后发第一次心跳，之后每 30 秒一次；当前没有活跃订阅时跳过发送。建连前可通过 `GrpcConfig::with_heartbeat_interval` 统一修改流和 Webhook 的心跳周期（小于 10 秒时首次心跳也会提前）。设置时要留出调度和网络延迟余量，别撞上 Runtime 的会话超时（`eventMesh.server.session.expiredInMills`，默认 60000 ms）。

Java 发布端和 Runtime 在 gRPC 流上并没有可靠的逐条“是否请求”标记，哪怕是一条普通的异步订阅也可能同时收到通知和请求。遇到混合流量时，请和发布端约定好按 Topic 或业务字段区分，然后给 `GrpcStreamConsumer::open_mixed(channel, options, subscriptions, handler)` 传一个异步函数：解析一次正文，干完活需要回复就返回 `Ok(Some(reply))`，不需要就返回 `Ok(None)`（注意如果对请求误返了 `None`，请求方会一直等到超时）。

回调返回 `Err(error)` 会直接关停整条流并在 `join()` 上报。gRPC 流没有逐条回调 ACK，Runtime 可能在你的回调跑完前就把位点提交了，所以回调报错并不保证一定会重试。

在 Runtime 1.12.0 + RocketMQ 下，如果一个全新的 Producer 组刚往某 Topic 发完普通消息就立刻对同一个 Topic 发起 Request/Reply，很可能因为 Broker 还没建好回复通道而超时。这种场景请给普通发布和 Request/Reply 分别配不同的 Producer 组（它们可以共享同一个 `GrpcChannel`）。

请在负责驱动连接的 Tokio runtime 里调用 `GrpcChannel::connect`（10 秒建连超时包含 DNS 解析）。同一个 runtime 内可以直接 clone 这个 channel，让多个 Producer 和 Consumer 复用同一条 HTTP/2 连接；如果跨了不同的 Tokio runtime，请在新 runtime 里重新 `connect`。单线程（`current_thread`）和多线程（`rt-multi-thread`）Tokio runtime 都支持，只要保持所属 runtime 在运行即可。建立订阅流时会花最多 15 秒等响应头，这个超时不会限制建好后的流存活多久。

**同组同 Topic 下如果要跑多条独立流，必须配不同的客户端身份。** Runtime 用 IP + PID 识别订阅者。在同一个 channel（或其克隆）上给同一 `(group, topic)` 开第二条流或追加订阅会直接返回 `Error::Unsupported`（哪怕投递模式不同）；而独立连接之间彼此看不到冲突，如果在两条连接上复用默认身份，后连上来的会悄悄顶掉先连的订阅者。

- 要同时跑多个广播订阅者，请建立各自独立的连接，并通过 `Identity::with_process_id` 或 `Identity::with_ip` 区分身份；同一个 Topic 下的流订阅和 Webhook 订阅也要用不同的消费者组。
- **同一组同一 Topic 只用一种投递模式。** Runtime 1.12 每个节点都会锁定首次注册的模式：往一个已经按 `Cluster` 注册的组里再加 `Broadcast` 订阅者，就算注册返回成功，实际也只能分到一部分消息。改模式前必须先清掉该组该 Topic 的所有订阅，或者换新组并提前规划位点。
- **依赖 gRPC 广播前先核对 IDC 配置。** Runtime 1.12 对流和 Webhook 做广播时，优先只发给与本节点 IDC 相同的订阅者；只有本 IDC 一个都没匹配到时，才回退到全量 IDC。自带 Runtime 的 IDC 是 `DEFAULT`，而 Java 和 Rust 客户端默认都是 `default`，且严格区分大小写！千万别只把 Rust 的 `Identity::with_idc` 改成 `DEFAULT`，那样同组里还用 `default` 的 Java 客户端就收不到广播了。如果每个 IDC 都需要独立的全量副本，请使用不同的消费者组。
- 重建一条流之前，先等正在执行的退订完成，再 `await join()`。退订还没结束时，就算本地调了 `shutdown()`，对应 Topic 的本地占坑依然还在。被取消或超时的退订在 Runtime 侧仍可能生效，重开后务必验证实际投递。

当慢回调卡住流读取时，HTTP/2 连接级流控可能会顺带拖慢同一条 channel 上无关的发布响应。如果消费有突发流量、或者发布延迟要求严格，请分别调两次 `GrpcChannel::connect` 给 Producer 和 Consumer 各用独立连接，并用业务峰值包大小与回调耗时做压测。

- **订阅受理是异步的。** `open()` 只等到响应头返回，`subscribe()` 只把请求塞进发送队列；如果驱动随后收到 Runtime 对订阅或回复的拒绝，会立刻停流并在 `join()` 报 `Error::Server`（拒绝帧绝不会被当成业务消息推给回调）。默认串行驱动会在收割完上一条回调结果后再派发下一条。
- **调 `shutdown()` 加 `join().await` 让在途回复顺利发出。** 正在执行的回调没有 SDK 强加的超时，可以自然跑完；每条回复最多花一个请求超时进入发送队列。如果这条流确实排过回复，SDK 随后会半关闭发送端，并再花最多一个请求超时等 Runtime 关流。本地回调或解码报错也会触发这段排空逻辑（同时保留最先发生的错误给 `join()`）。传输本身已经断掉时无法刷出待发回复；流正常结束也不等同于 Broker 已落盘。
- **`shutdown()` 会立刻停止派发新消息。** 因为 Runtime 可能在进回调前就推进了消费位点，如果在排空回复期间跳过了业务帧，驱动会打印一条带 `group` 和 `skipped_deliveries` 的 `tracing` warning（只统计排空期间读到的帧；没排过回复的流直接跳过排空）。注意 `join()` 返回成功或没打 warning，并不代表所有在途消息都已经被处理完了。
- **盯紧 `join()` 里的断连信号。** 远端非预期 EOF 会返回 `Error::ChannelClosed`。在 Runtime 1.12.0 下，同组同 Topic 同模式的某个实例退订时，可能顺手把其他实例的流也关掉，因此退订需要跨实例协调；收到断连后重开流并重新订阅，再验证实际投递。
- **流退订会一次性移除全部 Topic。** Runtime 只要收到退订任意一个 Topic 的请求就会关掉整条流，所以 SDK 只提供 `unsubscribe_all().await`：退订后等 `join().await` 收尾，再用剩下的 Topic 重开新流。这会造成短暂消费中断；需要各自独立生命周期的 Topic 请放进不同的 Consumer。

对应 Runtime 和 Java SDK 的源码分析见 [gRPC 流订阅限制](ARCHITECTURE.md#grpc-流订阅限制)。

每次 gRPC Webhook 心跳收到状态码 30（`CLIENT_RESUBSCRIBE`）时，SDK 都会按回调 URL 逐个重放活跃订阅，并打一条带 `group` 和 `code` 的 `tracing` warning。遇到超时或瞬时 RPC 错误时，这一轮会继续尝试剩下的 URL；下次重放需要等下一个状态码 30。遇到永久性错误则直接停掉心跳并在 `join()` 上报。

替换一个 Webhook 实例之前，请先 `close()` 掉旧实例的注册。Runtime 1.12 在复用同一个 URL 时可能还记着旧的 IP 和 PID，导致哪怕新注册成功了还不停触发状态码 30 重放。如果告警一直不停，请核对组归属，调 `close()` 清掉残留注册，重新注册并验证整组投递。

用 `GrpcWebhookConsumer::close().await` 可以按回调 URL 注销所有已确认订阅并停掉心跳（失败可反复调 `close()` 重试）。如果只想在保持句柄活跃的前提下退订部分 Topic，可以调 `unsubscribe(items, url)`，但 URL、投递模式和投递类型必须和注册时完全一致。单纯调 `shutdown()` 或 drop 句柄都不会通知远端退订。

如果某次 gRPC Webhook 注册超时、中途取消或可能部分生效，句柄会先为新 Topic 占坑，但暂不给它们发心跳。句柄活跃期间可以用完全相同的参数重试——唯一的例外是收到 `Error::Server { code: 17, .. }`，它可能意味着注册表改了但 Broker 重启失败；此时请先确认组归属，用原始参数显式 `unsubscribe` 这些受影响的未确认 Topic，再重新注册并验收投递。结果不明确的退订则会暂停心跳，并在清理成功前禁止重新注册。

`close()` 把所有已确认注册都清干净后，如果还有未确认的 Topic，会通过 `Error::UnconfirmedSubscriptions` 报告给你，并允许你在 `shutdown()` 之后依然用原始参数显式调 `unsubscribe(items, url)` 清理。注意 Runtime 1.12 注销时可能会把同组、同 Topic、同模式下其他回调的心跳记录一起删掉，动手前务必确认组归属；另外延迟到达的旧订阅请求仍可能在退订成功后才生效。

**只要发生结果不明确的 Webhook 变更，务必验收整个消费者组。** Runtime 在注册变化时会重启整个消费者组——如果增删 Topic B 时报了状态码 17、18 或者结果不明，连带着原本好好的 Topic A 也可能停推。哪怕后来重试或心跳都成功了，也要逐一验证每个预期 Topic 和回调的真实投递。

单批 gRPC 订阅内 Topic 不能重复，活跃 Topic 不允许直接改模式或投递类型，同一个句柄也不允许给已活跃的 Topic 绑第二个 URL（返回 `Error::Unsupported`）。同一个 Topic 要挂多个独立回调，请用不同的消费者组，因为 Runtime 对同一客户端身份只刷新匹配到的第一条注册。心跳或重放期间遇到 Runtime 拒绝、非法状态，或永久性 gRPC 错误（如 `PermissionDenied`、`Unauthenticated`、`Unimplemented`），都会停止消费者并在 `join()` 报出；瞬时错误和超时则留到下个心跳周期再试。

HTTP 和 gRPC 的 Webhook 注册都会在发请求前拒绝包含 `DeliveryType::Sync` 的订阅（返回 `Error::Unsupported`），同步请求请用 gRPC 流或 TCP。gRPC 回复的消息类型可以和请求不同，请按收到的 `Message` 分支处理，需要收 CloudEvent 回复时记得开启 `cloud_events`。

SDK 通过回复标记和投递 ID 识别 gRPC 一元业务回复。回复必须带有 `submessagetype=subscription_reply`，且 `seqnum` 和 `uniqueid` 至少一个非空。此时 CloudEvent 的 `statuscode` 和 `responsemessage` 会作为业务扩展保留，原生消息的这两个字段则保存在 `DeliveryContext` 中。其余一元响应如有 `statuscode`，SDK 会按 Runtime 状态码检查。

由于 Java 端有时会把纯文本错标成 `application/json`，如果这类 CloudEvent 业务回复里的文本不是合法 JSON，SDK 会保留原标签并返回 `Data::String`。普通 CloudEvent 的 JSON 文本默认严格要求合法 JSON；如果你的流需要兼容其他发送方标错类型的普通文本，可开启 `GrpcConsumerOptions::with_json_text_fallback(true)`，让非法 JSON 保留为 `Data::String`（合法 JSON 依然解成 `Data::Json`）。回复使用的 Producer 组可通过 `with_reply_producer_group("orders-replies")` 指定，默认是 `DefaultProducerGroup`。

如果你要把标错类型的纯文本再转发或作为回复发出去，请先通过 `cloudevents::AttributesWriter` 调用 `event.set_datacontenttype(Some("text/plain"))` 纠正标签。所有出站 gRPC CloudEvents 只要标了 JSON 文本就必须合法，哪怕流开了文本回退也不例外——不合法会报 `Error::InvalidMessage`，回调返回非法回复会直接停掉整条流。

**gRPC Webhook 回调无法解码 CloudEvents。** Runtime 在回调里丢掉了必填的 CloudEvent 属性，解码器会在进业务回调前直接返回 `Error::Unsupported`。要收完整的 gRPC CloudEvent 请改用 `GrpcStreamConsumer`；经 HTTP 发布、再经 HTTP Webhook 投递的 CloudEvent 则照常支持。

**gRPC Webhook 请只用于原生文本消息。** Runtime 1.12.0 在发 HTTP 回调前会把原生 Protobuf `Any` 字节硬转成字符串，非法 UTF-8 会被替换，业务回调可能拿到被篡改的文本还顺手回了成功。1.9 遗留的原生 Protobuf 请保留[旧版读取端](MIGRATION.md#原生-protobuf-切换步骤)；新接入的二进制流量请用 CloudEvents 搭配 gRPC 流。

想走 gRPC 流消费，就请用 gRPC 发布。如果消息积压在 HTTP 或 TCP 的 Topic 里，请看 [带积压消息切换传输协议](#带积压消息切换传输协议)。

### gRPC 发布

- `publish_batch` 接收非空集合或拥有所有权的迭代器，例如 `producer.publish_batch([first, second]).await?`。同一批次里必须全是原生消息，或者全是 CloudEvents（哪怕传入的是 `Message` 集合，SDK 也会逐条检查方言是否一致）。
- `publish_batch` 返回成功只代表 Runtime 受理了这个批次，背后逐条写 Broker 仍可能异步失败；需要每条消息的独立回执请逐条调用 `publish`。
- 给 Java SDK 1.12 原生消费者发 JSON 时，内容类型请填纯 `application/json`。加上 `; charset=utf-8` 会让它落到二进制分支，Java 原生消费者读出来会变成空字符串（`application/octet-stream` 也是如此）。传任意二进制字节请用 CloudEvents 搭配兼容消费端。
- gRPC 支持 CloudEvents 0.3 和 1.0，分别用 `schemaurl` 和 `dataschema` 传递 schema。Runtime 1.12.0 发布时会拒绝缺少正文的事件，文本正文也不能是空字符串。
- **解码无正文的 CloudEvent 时会丢失 schema 和内容类型。** 如果对端没有设置 Protobuf 的 `data`，SDK 会保留事件版本，但 `data()`、`dataschema()` 和 `datacontenttype()` 都返回 `None`。显式传入空字符串属于已设置 `data` 的情况。
- 普通发布时把 `ttl` 写成十进制毫秒数即可（Java Webhook 超时逻辑按有符号 64 位整数解析）；CloudEvent Request/Reply 显式填 `ttl` 时，必须是 `1..=2147483647` 毫秒范围内的整数或十进制整数字符串。调用方的 RPC 超时与消息 TTL 相互独立，像 `Duration::MAX` 这种超出协议表示范围的超时会在本地直接拒绝。

### 消息类型与元数据

`Message` 用来区分原生消息和 CloudEvent，底层 Protobuf、HTTP 表单或 TCP 帧编码全由各传输层自己搞定。对 CloudEvent 调用 `Message::into_event_mesh()` 会返回 `Error::Unsupported`。拿到原生消息后，用 `content()` 借用文本，或用 `into_content()` 零拷贝拿走里面的 `String`。

发送 CloudEvents 时，各协议对正文和元数据有以下要求。

- `source` 必须是合法的 URI 引用，支持 `/orders` 这类相对路径，空格要转义成 `%20`。
- 发送 JSON 对象时，HTTP 和 gRPC 可用 `.data("application/json", serde_json::json!({"id": 42}))`。TCP 发布、广播和回复都要求 `datacontenttype` 为 `application/cloudevents+json`，例如 `.data("application/cloudevents+json", serde_json::json!({"id": 42}))`。TCP 消息缺少该字段或值不符时，SDK 会在本地返回 `Error::InvalidMessage`。
- 只要标了 JSON 类型，传入的字符串或字节缓冲就必须是完整合法的 JSON 文档——想发一个 JSON 字符串字面量请写 `serde_json::json!("hello")`。非法 JSON 会在本地直接失败，包括阻止用非法回复去 ACK 一条 TCP 请求。
- 转发 JSON 时，缩进排版、键顺序可能变化，重复键会被去重。默认配置下，`serde_json` 会对高精度小数以及小于 `i64::MIN` 或大于 `u64::MAX` 的整数做舍入，Java Runtime 同样会舍入大数；涉及大整数 ID 或精确金额时请用十进制字符串。
- 传任意二进制字节优先用 gRPC CloudEvents + 兼容消费端（未设媒体类型的二进制数据会保持类型缺失）；TCP 侧建议约定一个 JSON 包装（比如在对象里放 Base64 字段）。
- [HTTP 发布](#http-发布) 二进制数据时务必声明媒体类型。如果收到的回调带了显式 Base64 且没有媒体类型、或媒体类型不是 JSON（如 `application/json-seq`），解码器会保留为 `Data::Binary`；非 JSON 媒体类型的纯文本只要没被 Runtime 转成 Base64，就保持 `Data::String`。
- 数值型扩展请控制在有符号 32 位整数范围内，更宽的业务 ID 请显式存成十进制字符串。SDK 会在传输层过滤和 TTL 转换之后检查最终线上的扩展值。
- 发送时 gRPC 优先取非空白 `seqnum`、HTTP 优先取 `bizseqno`，缺少时会互为兜底，都没有才自动生成；转发前如果两个字段同时存在，请先对齐它们。幂等去重请另外设置稳定的 `uniqueid`。

`EventMeshMessage` 是纯业务模型，不提供稳定的 serde JSON 序列化契约。Topic、正文、消息 ID、TTL 和内容类型都是独立字段。通过 `EventMeshMessage::new(topic, content)?` 创建（要求 Topic 非空白），再用链式方法 `with_ttl_millis` 和 `with_data_content_type` 补上可选的 TTL 和媒体类型。原生解码会原样保留能解析为 `i64` 的 TTL；新发布、广播和请求只要填了 TTL 就必须为正毫秒数（只有 gRPC Request/Reply 额外卡在 `i32::MAX` 以内）。这些操作在 gRPC 和 TCP 下会拒绝零字节正文，但会完整保留纯空白正文。

#### CloudEvent 扩展字段类型

Rust 的 CloudEvents 模型直接支持 `String`、`Boolean` 和 `Integer` 三种扩展类型，其他类型支持有限；另外存储插件本身也可能改变类型（比如 RocketMQ 会把布尔值和整数转成字符串）。

| 收到的 gRPC 扩展类型 | Rust 解码结果与转发行为 |
| --- | --- |
| URI 或 URI 引用 | 转成字符串，转发时按文本发送 |
| Timestamp | 转成纳秒精度的 RFC 3339 字符串，转发时按文本发送 |
| 合法 UTF-8 字节 | 转成字符串，转发时按文本发送 |
| 非法 UTF-8 字节 | 返回 `Error::InvalidMessage`。订阅流会在进回调前直接停止，并通过 `join()` 上报该错误 |

如果需要传摘要这类二进制扩展，请由发布端先编码成 Base64 **字符串**、消费端再自行解码，SDK 不会自动帮你做 Base64。注意这些限制仅针对扩展字段：标准的 `time` 属性依然是时间戳，gRPC 的正文分支也照常根据 `datacontenttype` 选择。

#### 哪些属性会跟着消息一起走？

SDK 只拦截[明确列出的 EventMesh 保留键名](src/common/metadata.rs)。**其余扩展（包括存储插件带进来的字段）转不转发全由你的应用说了算。** 比如 `url`、`clienttype`、`consumergroup` 在业务消息上就是普通属性，填了也不会干扰订阅或心跳；而因为 HTTP Runtime 会把命令头里的 `code` 和 `version` 写进事件，这两个名字在所有协议下都保持保留。

| 操作 | 业务属性与 CloudEvent 扩展 | 路由信息 |
| --- | --- | --- |
| 发布或转发 | 保留你传入消息上的属性 | 丢弃旧路由，改用目标客户端配置 |
| 返回新构造的 gRPC / TCP 回复 | 只带你在新回复上设置的属性 | 自动还原当前请求的路由 |
| 直接返回收到的消息 | 保留原消息属性（含你的增删改，删掉的不会补回） | 自动还原当前请求的路由 |

比如想在回复里带上 `requestid` 但不想把 `tenant` 漏回去，只要新建一条回复、只拷 `requestid` 即可。CloudEvent 回复可以省掉 `subject`，会自动沿用请求 Topic。TCP 回复默认继承请求的序号、唯一 ID 和 TTL；gRPC 回复则会自动生成缺失 ID，并把缺失 TTL 默认为 4000 ms。两者都采用回复自身携带的正文和内容类型。

原生消息的 `biz_seq_no()` 返回按协议优先级找到的第一个非空白流水号：gRPC 和 TCP 先看 `seqnum` 再看 `bizseqno`；HTTP 回调依次看表单 `bizseqno`、`extFields.bizseqno`、`extFields.seqnum`（TCP 帧本身的 `seq` 与此独立）。发送时，gRPC 和 HTTP 会分别给缺失或空白的业务流水号和唯一 ID 自动生成值；TCP 对缺失或空白的原生 ID 直接留空不写进帧头和正文。只要回复自己设了序号，就不会再从请求里继承另一种拼写。

发送 CloudEvent 时，SDK 会从出站副本里去掉空白的序号别名（哪怕旁边已经有另一个合法业务 ID），非空白的则原样保留。原生 gRPC 流的正文（包括序列化后的 Protobuf `Any` 字节）必须能按 UTF-8 解码，否则直接报 `Error::InvalidMessage`；传任意二进制请改用 CloudEvents。

`properties()` 和 `get_prop()` 暴露的是业务属性以及收到的扩展（包含存储插件字段）。收到的协议描述符、身份和已知路由属性则单独放在只读的 `DeliveryContext` 中，通过 `message.delivery_context()` 读取（本地新建的消息上为 `None`）。可以用 `context.protocol_description()` 看来源协议，用 `context.attribute("cluster")` 读收到的路由元数据。Producer 发送时会直接忽略旧的 `DeliveryContext`，改用目标客户端配置重建传输元数据；Consumer 回复则还原当前请求的路由；TCP 投递 ACK 只复用原帧 `seq`。

为了兼容 Java TCP 示例，原生消息支持 `.with_property("msgtype", "persistent")?`，CloudEvent 支持 `.extension("msgtype", "persistent")`。原生消息收到的 `msgtype` 会放进 `DeliveryContext`，下次走 TCP 发送需要显式重设；TCP 转发 CloudEvent 时会保留这个扩展（不要就调 `event.remove_extension("msgtype")`）；HTTP 和 gRPC 新发消息时会自动过滤它；回复则直接继承当前请求的值。注意这个字段本身并不保证底层一定持久化。

像 `queueid`、`queueoffset`、`messageid` 这类 EventMesh 投递字段在原生消息里只进 `DeliveryContext`，在出站 CloudEvents 里也会被自动剥离。发 gRPC 和 TCP 回复时，只要当前请求里带着 `correlation99id` 和 `reply99to99client`，SDK 就会自动把它们还原回去。

转发原生消息时，可以用 `message.retain_properties(|key, _| matches!(key, "tenant" | "orderid"))` 白名单筛选属性，或者用 `message.remove_prop("uniq99key")` 单独删掉某一个键；CloudEvent 对应调 `event.remove_extension("uniq99key")`。新建回复则只带你自己设上去的扩展。

面向 Java Runtime 的扩展名必须是非空的小写 ASCII 字母和数字组合。编码时遇到 `order_id`、`orderId` 这类名字会直接返回包含原键名的 `Error::InvalidMessage`，请显式映射改名，避免把不同业务字段误合到一起。

**RocketMQ** 拒绝空白属性值，而且遇到包含 `U+0002` 的值可能发生截断（CloudEvent 扩展同样受影响）。一旦 TCP 回复里带着被 RocketMQ 拒绝的属性，哪怕回调返回了成功，请求方仍可能一直等到超时。

CloudEvent 扩展名不能和标准属性或载荷字段（如 `subject`、`data`、`data_base64`）撞车，出站编码会直接报 `Error::InvalidMessage`。精确键名 `timeout` 是 Runtime 用来控制推送超时的，原生消息会把它留在 `DeliveryContext` 里，出站 CloudEvents 会直接过滤掉——业务自己要传超时字段，请换个名字比如 `ordertimeout`。

**复用收到的消息去转发或重发前，先想清楚目标端会不会误解里面的插件字段。** RocketMQ 会把已有的 `uniq99key` 直接当客户端消息 ID 复用（和业务上的 `unique_id()` 无关），还会把 `delay`、`tran99msg`、`wait` 分别解释成延时级别、事务标志和存储确认开关；带了 `msg99type` 还可能覆盖它的回复标记。这些存储插件字段在原生消息和 CloudEvents 上都会被 SDK 原样透传，详见 [RocketMQ 迁移注意事项](MIGRATING_FROM_JAVA.md#7-明确元数据内容类型和连接归属)。

TCP 的 `msgtype` 是保留键校验的唯一例外；其他保留键在调用 `set_prop` 或 `with_property` 时就会立刻返回 `Error::InvalidArgument`。

```rust
use eventmesh::EventMeshMessage;

fn main() -> eventmesh::Result<()> {
    let mut message = EventMeshMessage::new("orders", r#"{"id":42}"#)?
        .with_unique_id("event-42")
        .with_biz_seq_no("order-42")
        .with_ttl_millis(7_000)
        .with_data_content_type("application/json")
        .with_property("tenant", "store-a")?;
    message.set_prop("tenant", "store-b")?;
    message.set_prop("internal", "local")?;
    message.retain_properties(|key, _| key == "tenant");
    assert!(message.set_prop("protocoldesc", "tcp").is_err());

    let forwarded = message.retarget("orders.v2")?;
    assert_eq!(forwarded.unique_id(), Some("event-42"));
    assert_eq!(forwarded.get_prop("tenant"), Some("store-b"));
    assert_eq!(forwarded.get_prop("internal"), None);
    Ok(())
}
```

`retarget` 会消耗原消息，校验新 Topic 非空白并清掉旧的 `DeliveryContext`，同时把正文、剩余属性、ID、TTL 和媒体类型一起带过去。如果转发出去代表一条新业务事件，请记得显式重设新的 ID。

从 1.9 升级过来的项目，请先对照存储或消费记录[核对历史 gRPC CloudEvent 投递结果](MIGRATION.md#核对旧版-cloudevents-的投递结果)——旧版 Producer 在 Runtime 拒绝 JSON 或二进制载荷时也可能错报成功。

切换消费者之前，请先排空或隔离[旧版原生 Protobuf 消息](MIGRATION.md#原生-protobuf-切换步骤)。旧版正文藏在 `Any.value` 里，拿新版的原生文本流去读可能会篡改正文甚至把流弄断。发送二进制数据前先选好 `open`、`open_requests` 或 `open_mixed`；业务属性统一改用 `with_property(...)?` 或 `set_prop(...)?` 替代旧的 `add_prop`；消息字段走类型化 getter，路由信息看 `delivery_context()`。完整变更清单请看 [迁移指南](MIGRATION.md)。

## 配置与错误处理

配置和订阅的 `with_*` 方法都是消耗式 builder（接收 `self` 返回新值），请链式调用或接住返回值，丢弃结果编译器会告警。可以通过 `config.identity()` 及其 `env()`、`idc()`、`system()`、`process_id()`、`ip()` 读取已配置的身份信息；凭据内容对外保密，不会暴露。

自定义 `Identity::with_process_id` 时：HTTP 和 gRPC 要求非空的 ASCII 纯数字字符串（会保留前导零）；TCP 要求能解析为有符号 32 位整数。

`Endpoint` 接收 ASCII 主机名（国际化域名请转 Punycode）或 IP 字面量，外加独立端口。`HttpConfig::new` 既接收单个 `Endpoint` 也接收非空 `EndpointSet`。身份、凭据、超时、HTTP TLS、代理和重连策略都通过 `with_*` 设置。EventMesh Runtime 的 gRPC 端口本身是明文的，因此 gRPC 客户端刻意不暴露 TLS 配置。所有配置对象的 `Debug` 输出都会自动脱敏隐藏密码和 token。

`GrpcConfig::new` 默认自带与 Java SDK 一致的 `username` / `passwd`，因为就算关掉鉴权，Runtime 也会校验 gRPC 凭据不能为空；一旦你显式设了凭据就会整体替换掉这组默认值。HTTP、TCP 以及通用的 `Credentials::default()` 默认都为空。但注意如果后端是 RocketMQ，HTTP 发布同样需要非空的 Basic 凭据（存储客户端会拒绝空用户属性，哪怕鉴权没开），请按实际环境显式配置（HTTP 示例里用的是自带 Runtime 的默认凭据）。

**凭据可见性提醒：** Runtime 1.12.0 可能会把 gRPC 和 HTTP 发布端的密码作为消息扩展存下来并发给订阅者。没开鉴权时请填非敏感占位符；开了鉴权就要把存储和订阅端都视为能看到这组凭据。Rust 解码器在原生消息和 CloudEvents 下都会自动剔除 `passwd` 和 `token`，但原始 HTTP 请求和其他语言的客户端仍可能看到它们。给 gRPC 填非空 token 会在建连前直接报 `Error::Config`；`with_token` 只用于 TCP HELLO 字段或 HTTP 请求头。

各协议默认请求超时分别为：gRPC 5 秒、HTTP 15 秒、TCP 20 秒，都可以在对应的 `GrpcConfig` / `HttpConfig` / `TcpConfig` 上通过 `with_request_timeout(Duration)` 修改。gRPC 和 TCP Producer 还提供 `request_reply_with_timeout` 做单次覆盖。gRPC 的超时覆盖整次一元调用（含响应体和 trailers）；TCP 另外还有独立的 1 秒建连超时和 20 秒控制超时。

处理错误时直接对 `eventmesh::Error` 做模式匹配，并用 `..` 忽略不需要关心的诊断字段即可（[迁移指南](MIGRATION.md) 里有完整示例）：

- `Error::Grpc { code: 14, .. }` 表示 gRPC `UNAVAILABLE`；`Error::GrpcTransport(_)` 表示底层 channel 故障；`Error::Server` 携带 EventMesh 自己的错误码，具体含义随协议和操作而定。
- 收到 HTTP 响应头之前，超时返回 `Error::Timeout(duration)`，其他传输失败返回 `Error::HttpTransport(_)`。
- 收到非 2xx 状态码后，即使读取响应体超时，SDK 也会返回带状态码的 `Error::Http`（如 `Error::Http { status: 503, .. }`）。读取 2xx 响应体时，超时返回 `Error::Timeout(duration)`，其他读取错误返回 `Error::Http`。
- 已建立的 TCP 连接故障且没有重试机会时，`join()` 会保留原始的 I/O、帧解码或写超时错误；最后一次建连或 `HELLO` 失败返回 `Error::TcpReconnect { attempts, source }`。无论哪种情况，先前保留的投递错误或心跳错误优先级都更高。
- `Error::TcpReplay { operation, source }` 保留了底层 SDK 错误，可以用 `source.as_ref()` 继续匹配 `Error::Server { code, .. }` 或 `Error::Timeout(_)`。

在业务回调里可以用 `.map_err(eventmesh::Error::handler)?` 把应用错误包进 `Error::Handler` 并保留原始 `source()`。打消费日志建议只记 `message.kind()`——`Message` 和 `PushMessageRequestBody` 的 `Debug` 实现刻意省略了正文和扩展值，请避免直接打印底层 `cloudevents::Event` 或原始回调正文。

排查根因可以直接顺着 `std::error::Error::source()` 查，不需要去正则解析错误字符串就能拿到原始 gRPC 状态、channel 错误或 HTTP 传输错误。`Error::Http` 的 `source()` 在响应体读取失败时保留底层错误，完整读完时返回 `None`。注意任何瞬时错误都可能发生在 Runtime 已经受理之后，重试前务必确认业务幂等。

- 从旧版 `master` Rust SDK 升级，请看 [Rust SDK 迁移指南（1.9 → 2.0）](MIGRATION.md)。
- 从 Java SDK 迁移，请看 [从 Java SDK 迁移到 Rust SDK](MIGRATING_FROM_JAVA.md)。

## API 文档

生成并打开全量 feature 的本地 API 文档：

```bash
cargo doc --features full --no-deps --open
```

crate 根文档画出了公开 API 总览，各模块 rustdoc 详细说明了配置、消息模型、订阅和各传输层的用法。修改公开行为时请同步更新这些文档注释，分工规范见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 参与开发

环境准备、本地必跑检查和端到端测试步骤见 [CONTRIBUTING.md](CONTRIBUTING.md)；内部协议边界和架构约束记录在 [ARCHITECTURE.md](ARCHITECTURE.md)。

## 许可证

Apache License 2.0。
