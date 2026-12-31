# EventMesh Rust SDK 架构设计

本文档记录 SDK 内部的实现约束与协议边界。对外用法请看 [README.md](README.md)，构建与测试命令请看 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 公开 API 边界

- `src/lib.rs` 全局禁止 `unsafe` 代码（`#![deny(missing_docs, unsafe_code)]`）。
- 回调接口按消息语义区分：`NotificationHandler::notify` 返回 `Result<()>`，用于 gRPC、TCP 和托管 HTTP 的通知类消息；`RequestHandler::handle_request` 返回 `Result<Message>`，用于 gRPC 和 TCP 的同步请求。两者都直接支持闭包，并消耗传入的 `Message`。gRPC 混合流则接收单个异步回调，返回 `Result<Option<Message>>` 由业务自行决定是否回复。TCP 按帧命令分派回调，且在订阅前校验投递类型是否与已注册回调匹配。Webhook 只允许异步订阅。
- 公开协议模块直接重导出真实的 `GrpcProducer`、`HttpProducer`、`TcpProducer` 和流消费者实现。每个角色自行选择消息方言并持有自己的协议操作，具体编解码交给对应的 codec 模块。每种角色只有一套实现，不套无意义的转发门面，也不为不支持的操作强行抽内部 trait。消费者句柄和 `WebhookServer` 本身不带泛型，构造函数会把回调直接 move 进内部持有的后台任务里。
- 单条发送接口统一接收 `impl Into<Message>`，方便直接传入原生消息或 CloudEvent。gRPC 批量发送接收可转换为 `Message` 的 `IntoIterator`，并在发出 RPC 之前就拦截空批次或混杂了不同消息方言的批次。收到的投递消息和 Request/Reply 返回值统一是 `Message`。
- 订阅接口刻意按协议各自设计。每个消费者按自身协议特点管理接收循环并暴露合适的生命周期方法。
- `src/common/` 存放协议键名、状态码、常量和 HTTP 的 `LoadBalanceSelector`。选择器返回预计算 URL 列表的下标；内部使用 `i128` 累加计数器，能完整承接所有正的 `u32` 权重。克隆出来的 `HttpClient` 共享加权轮询计数器。
- `model` 负责业务数据与只读投递上下文。发送前由 `transport/validation.rs` 执行发送端校验；共享的原生编码器同时服务于回调回复，因此不能在编码器里硬套发送端专用的正文或 TTL 规则。`model` 不依赖任何具体传输协议（gRPC / HTTP / TCP）。`common/metadata.rs` 统一划分保留键分类，同时服务于业务属性校验与线协议元数据剥离。
- 内部传输辅助函数与重导出按实际使用方做 feature 门控；`common` 和 `model` 不放模块级的 `allow(dead_code)` 豁免。只保留受支持操作实际会用到的协议键与状态/请求码，并在消费处做 feature 门控。

```mermaid
flowchart TD
    API["公开传输层 API"] --> Lifecycle["传输生命周期与投递驱动"]
    Lifecycle --> Codec["协议编解码与校验"]
    Codec --> Model["业务模型与只读 DeliveryContext"]
    Lifecycle --> Config["公开配置与组名"]
    Model --> Common["共享元数据分类"]
    Codec --> Common
```

## 错误边界

`Error` 把数值型的 gRPC 状态码、HTTP 状态码和 EventMesh 业务状态码分开暴露。底层传输库错误藏在 `dyn std::error::Error + Send + Sync` 后面，调用方直接走标准的 `source()` 链就能排查根因，无需在业务项目里引入 tonic、reqwest 等传输层 crate。

HTTP 在收到响应头前或读取 2xx 响应体时超时，返回 `Error::Timeout(Duration)`。一旦收到非 2xx 状态码，即使读取响应体超时也返回 `Error::Http`，以便心跳重试策略按状态码判断。`Error::Http` 保留状态码和响应正文，正文读取失败时通过 `source()` 保留读取错误。

对于 gRPC 一元调用返回的 `CANCELLED`，只有当其 `source()` 链里包含 `tonic::TimeoutExpired` 时，才视为本地超时。

## 生成的 Protobuf 代码

`build.rs` 通过 `tonic-prost-build` 把 `proto/eventmesh-{service,cloudevents}.proto` 编译到 Cargo 的 `OUT_DIR` 中，只生成客户端 stub，并开启 `--experimental_allow_proto3_optional`。生成出来的客户端通过 `tonic-prost` 做编解码。仓库里只提交这两份 `.proto` 文件和手写的封装模块 `src/proto_gen.rs`，生成的 Rust 文件留在 `OUT_DIR` 中由 `tonic::include_proto!` 引入。需要别名或辅助定义时，请加在 `proto_gen.rs` 里，不要改构建产物。

## 线协议格式

`EventMeshMessage` 是纯业务模型，不是共享的线协议 DTO。各传输协议各自负责自己的序列化：

| 传输协议 | 边界模块 | 编码方式 |
| --- | --- | --- |
| gRPC | `src/transport/grpc/codec.rs` | CloudEvents Protobuf |
| HTTP | `src/transport/http/codec.rs` | Form URL 编码，`content` 字段里放 JSON |
| TCP | `src/transport/tcp/message.rs` | 带 `EventMesh` 魔数的长度前缀二进制帧 |

原生消息把业务数据和投递上下文拆开管理：

- `EventMeshMessage` 持有 Topic、正文、业务/唯一 ID、TTL、内容类型和扩展属性。`new(topic, content)` 要求两者都传入且拒绝空白 Topic；`with_*` 系列方法按值消耗并返回消息自身；`retarget(topic)` 校验新 Topic，保留全部属性并清掉旧的投递上下文，应用可以按需用 `retain_properties` 过滤属性。出站编码器会消耗消息并在原地剔除保留的 CloudEvent 扩展，在此之前不提前复制或丢弃载荷。
- `src/model/delivery.rs` 中的 `DeliveryContext` 保存收到的协议描述符及已知的身份/路由属性。其公开 API 全是只读的，只有 SDK 内部解码器可以挂载它。原生解码会从正文属性和请求头两边清掉 `passwd` 和 `token`；结构化 CloudEvents 解码同样丢弃这两个扩展。原始网络请求和落盘存储消息不在此边界范围内。
- [`common::metadata::classify`](src/common/metadata.rs) 对业务帧上的精确键名做分类：`Transport` 属性由发送端或 Runtime 写入；`Delivery` 只属于那一次原始投递；`ReplyRoute` 只来自当前请求；其余默认归为 `Message`（包含类型化字段和应用扩展）。控制类 RPC 用到的扩展名（如 `url`、`clienttype`、`consumergroup`）在业务消息里仍是普通业务属性；但因为 HTTP Runtime 会把命令头里的 `code` 和 `version` 写进事件，这两个名字始终算作传输属性。
- `Delivery` 覆盖 EventMesh Common 的投递字段（队列、位点、目标、消息 ID、主机与时间戳）、Runtime 回发状态，以及 Runtime 用于计算 TCP 重试过期的时间戳（`store99time`、`leave99time`、`arrive99time`）。
- `src/transport/metadata.rs` 中的 `decode_native_message` 统一为所有原生解码器拆分线协议属性，并集中管理私有的提取和回复上下文逻辑。HTTP 表单里的 ID 字段优先级高于 `extFields` 中重复的同名 ID。各协议私有的线协议结构不对外暴露。
- 三个编解码器共用 `common::ProtocolKey` 的描述符键名和 `model::EventMeshProtocolType` 的 `protocoltype` 取值，但每条帧上哪些描述符必填由各自编解码器决定。
- SDK 不维护一份“Broker 系统属性清单”。存储插件既可能在接收时附带自定义扩展，也可能在发送时解释某些扩展。只要某个键不是 EventMesh 自己用来做协议元数据或回复路由的，就按普通扩展走同一条路径，由调用方自己决定两种消息方言下要不要转发。
- CloudEvent 编码器会从出站副本里去掉空白的 `seqnum` 和 `bizseqno` 别名——因为哪怕目标消息已经有合法序号，Runtime 还是会校验你传上去的每一个属性；而非空白的值在重新发布时会原样保留。原生 gRPC 解码在调业务回调前就会拒绝 `binary_data` 里非法的 UTF-8 或序列化后的 `proto_data`；CloudEvents 则原样保留字节。
- `with_property` 和 `set_prop` 依据 `src/common/metadata.rs` 拦截保留键名，唯一例外是 Java TCP 的 `msgtype`：原生解码时收到的值放进 `DeliveryContext`，新的 TCP 发送只有显式设置才会带上；TCP 转发 CloudEvent 时保留该扩展；HTTP 和 gRPC 新发送时过滤它；回复则直接继承当前请求的值。
- 面向 Java CloudEvents 的扩展名规则只在出站编码时检查；解码阶段保留未知业务字段供应用读取。如果某个键无法发送，直接在本地报错并附带原始键名，不做有损改名或悄悄合并。
- CloudEvent 编码器在序列化前会校验对应版本的标准属性名和结构化数据字段，发现用户扩展名冲突直接报错。精确键名 `timeout` 属于 Runtime 推送元数据，和消息本身的 TTL 分开管理。
- gRPC 和 TCP 的请求回调都会保留当前请求的完整路由，包括 Runtime 的请求/响应字段和 `cluster`。Runtime 1.12 搭配 RocketMQ 时，就算回调返回的是全新构造的消息，也必须同时带上 `correlation99id` 和 `reply99to99client` 才能把回复送回去。
- CloudEvent 回复如果没有填 `subject`，会自动回退用请求的 Topic。gRPC 会保留路由属性的 Protobuf 类型并由 SDK 自行补上 `submessagetype`；TCP 则对业务流水号、唯一 ID 和 TTL 沿用请求值作为默认。两种协议都不会把请求的业务扩展自动混进回调返回的回复里。

原生消息的 TTL 有独立的 `i64` 字段。新的发布、广播和请求如果填了 TTL，必须为正数；只有 gRPC Request/Reply 会进一步把它收紧到正 `i32`（受 Runtime 限制）。未填时 HTTP 和 gRPC 默认发 4000 ms，TCP 留空交给 Runtime。内容类型同样是独立字段，按协议分别编码到 gRPC 属性、TCP 消息头或 HTTP `extFields` 中。解码时会拒绝格式错误或超出 `i64` 范围的 TTL，合法数值则一直保留到出站校验阶段。CloudEvents 沿用其标准属性和扩展。TCP 回复保持回调返回的消息方言与正文不变，元数据继承不会把原生回复偷换成 CloudEvent。

出站 CloudEvents 遵循与原生消息一致的元数据归属原则：新操作会过滤已知的传输和投递扩展，并从目标客户端配置填入身份与凭据；其余所有扩展（包括存储插件属性）均以回调返回的消息为准。如果回调返回的是另一条外部事件，它的路由会被当前请求的路由整体替换（当前请求里没有的路由键也会被清掉）。

gRPC 回复打标时保持内容类型和载荷不变，Protobuf `oneof` 分支严格对齐 Runtime 的 `ProtoSupport`：`text/*`、`application/json`、`application/xml` 以及以 `+json` 或 `+xml` 结尾的类型走 UTF-8 文本，`application/protobuf` 走序列化的 `google.protobuf.Any`，其余走原始字节。匹配时保留媒体类型参数，因此 `application/json; charset=utf-8` 走原始字节。非法 UTF-8 文本或损坏的 `Any` 会在本地被拦截。标准 `subject` 在解码和跨协议转发中始终保持为单个属性。与 Java 的兼容差异详见 [MIGRATING_FROM_JAVA.md](MIGRATING_FROM_JAVA.md)。

`transport/metadata.rs` 把 `seqnum` 和 `bizseqno` 视作别名。原生解码器同时消费两者，并按协议优先级取第一个非空白值：gRPC 和 TCP 优先 `seqnum`；HTTP 先看表单 `bizseqno`，再看 `extFields`（同样优先 `bizseqno`）。发送时 gRPC 和 HTTP 会为缺失的业务 ID 自动补值，TCP 帧关联则用自己的 `seq`。gRPC 回复编码器总会填好序号；TCP 回复只有在两个别名都缺失或为空白时才从请求继承。

整数扩展在完成协议相关转换后会检查是否落在 `i32` 范围内。`transport/validation.rs` 还会为 HTTP 和 TCP（含回复）规范化 JSON 文档；gRPC 对未声明媒体类型的二进制数据保持媒体类型缺失。

`Data::Json` 底层使用 `serde_json::Value`。由于 Cargo 会在依赖图中统一 feature，SDK 不替应用决定数字表示方式。默认配置下，`serde_json` 会用 `f64` 表示小数以及超出 `i64`/`u64` 范围的整数，这类数字可能丢精度或在越界时解析失败；JSON 排版格式与重复键也不在契约保证范围内。

TCP CloudEvents 使用 `protocoltype=cloudevents` 加原始 `application/cloudevents+json` 字节，与 Java Runtime 编解码路径保持一致。业务帧必须显式声明受支持的 `protocoltype`，命令名在线上使用 Java 枚举名称，不做数字命令或缺失方言的兜底猜测。

## 配置设计

- 各传输层直接使用 `GrpcConfig`、`HttpConfig`、`TcpConfig`，角色工厂方法直接收组名。gRPC 流使用 `GrpcConsumerOptions` 配置分派并发与回复行为；纯通知流会跳过回复生产组的校验。TCP 在禁用重连时跳过退避参数校验。
- `GrpcChannel::connect` 在当前 Tokio runtime 上创建 tonic channel，再显式传给各个角色；克隆出的 channel 共享同一条多路复用的 HTTP/2 连接。如果应用有多个 Tokio runtime，请在各自的 runtime 里重新连接。发布、消费和心跳 stub 都会对每条入站 Protobuf 消息应用 channel 的接收上限（默认 8 MiB）——注意 Runtime 加上的元数据可能让投递包比发布时更大。
- `HttpConfig` 会把单个 `Endpoint` 包装成 `EndpointSet`。同一个 `HttpClient`、它的克隆以及创建出的所有角色共享同一个端点选择器。身份和凭据走 HTTP 请求头。默认只有发布会复用 reqwest 连接池；调用 `with_publish_connection_reuse(false)` 可对所有出站请求禁用连接复用。`http-client` 不引入任何回调 Web 框架，`http-server` 才加上 axum 和托管服务 API，`http` 是两者的聚合 feature。
- HTTP 和 gRPC 在连接前校验 PID 为非空十进制数字字符串；TCP 则使用 HELLO 帧的有符号 32 位整数字段。
- 只有 `GrpcConfig` 自带与 Java 兼容的默认 `username` / `passwd`，通用 `Credentials` 和其他传输层默认都为空。gRPC 配置校验会拒绝非空 token，因为 Runtime 会把它当普通事件属性处理。
- `TcpConfig` 与 Java 保持一致，把建连、协议控制、业务请求、心跳和重连超时分开配置。关闭时，如果驱动当前空闲，会给 `GOODBYE` 留出最多 100 ms（若控制超时更短则取控制超时）的刷写时间；如果正在写的业务帧被打断，则直接跳过 `GOODBYE`，避免把半截帧刷出去。每条 socket 同时最多只挂一个在途心跳，只有序号匹配的响应才能清零连续超时计数；遇到拒绝或连续两次控制超时就触发重连恢复。关闭 socket 时直接丢弃该心跳的状态。

## 响应状态码处理

HTTP 要求响应是包含有符号 32 位整数 `retCode` 的 JSON 对象：JSON 语法损坏返回 `Error::Codec`；语法合法但信封结构或状态字段不合规范返回 `Error::Protocol`。反序列化失败时解码器会单独检查 JSON 语法，以便区分字段错误和响应被截断。

`PublishResponse::ensure_success` 要求发布回执和普通控制响应显式返回 `0`；越界或格式异常的状态码返回 `Error::Protocol`；非零服务端状态码原样保留在 `Error::Server` 中（注意即使报错，消息仍有可能投递成功，例如 HTTP 发布返回错误码 15 时，`SendAsyncMessageProcessor` 会排一次 Broker 延时重试）。gRPC 业务回复可以完全不带状态属性；普通流投递上也可能带有业务自己的 `statuscode` 扩展，因此解码器会先判定是不是控制帧，再决定要不要解释状态码。

gRPC 批量发送 RPC 只返回一个整体受理状态——Runtime 可能在 Broker 回调还没完成时就先回了成功，SDK 拿不到逐条发送结果。

HTTP 和 gRPC 用 CloudEvent 版本号填充 `protocolversion`，而 HTTP 命令头里的 `version` 固定保持 `1.0`；gRPC 还会同步设置 Protobuf 信封版本。Schema 键名在 0.3 下是 `schemaurl`，在 1.0 下是 `dataschema`。只有出站的 Request/Reply 会按 Runtime 的正 32 位毫秒范围校验 CloudEvent 上显式设置的 TTL。一元 RPC 在交给 tonic 前还会先检查 gRPC 协议的 8 位十进制超时上限。

## 角色生命周期与等待

所有消费者和 TCP Producer 都通过同步的 `shutdown()` 发出取消信号，后台任务所有权统一封装在 `transport::task::BackgroundTask` 中。等待结束时只借用内部的 `JoinHandle`，任务完成后的结果会暂存在 owner 里，直到其余清理步骤也跑完——因此哪怕调用方中途 cancel 了 `join()`，未完成的任务和尚未取走的错误都不会丢；只有把 owner 整个 drop 掉时才会 abort 未完成的任务。

第一个完整走完的 `join()` 会在最后一个 `await` 之后把暂存结果取走，后续再调 `join()` 都直接返回 `Ok(())`。这让 `close()` 能够只上报一次后台任务错误，后续重试失败的远端退订时不会把同一个后台错误重复报一遍。

## gRPC 订阅控制

gRPC 编码器会按值消耗每条消息（含回复和批次元素），原生文本和二进制数据直接 move 进 Protobuf `oneof`；`Event::take_data` 一次性取出内容类型、schema 和载荷，随后校验信封并按版本写入对应的 schema 键。

gRPC 解码器仅在 Protobuf `data` 有值时调用 `data` 或 `data_with_schema` 构造事件。`data` 未设置时，解码器会保留事件版本和正文缺失的状态。此时 schema 和 `datacontenttype` 不会写入事件，也不会作为扩展保留。

同一个 channel 的所有克隆共享一张 `(group, topic)` 租约表（因为它们对外报的都是同一组 IP 和 PID）。表在首次建流时做冲突防护，新增订阅时等到出站队列有空位才占坑；正在退订的 RPC 也会一直握着同一份租约，直到 RPC 返回或 future 被 drop。只有最后一个引用释放时才会清掉对应 Topic，防止延迟清理误伤后来新建的替代流。注意这张表只覆盖共享同一连接的克隆，看不到跨独立连接或跨进程的订阅。

`grpc/subscription.rs` 将流订阅和 Webhook 订阅的状态分开维护：`StreamSubscriptions` 追踪单条流的 Topic 集合、租约和弱发送端（强发送端归驱动持有，用来在退出时关闭请求流；流 URL 占位符只在线协议编解码层才补上）。`WebhookSubscriptions` 按 URL 各维护一个 `WebhookBatch`，并在内部记录每个 Topic 的状态。由于 Runtime 心跳对同一客户端身份只刷新匹配到的第一个 Topic，单个 Webhook 句柄会拒绝为已活跃的 Topic 绑定第二个 URL；同时 Runtime 注销时除了 Topic 和客户端外还会匹配投递模式，因此两种角色都不允许在活跃 Topic 上直接修改模式或投递类型。

`StreamExit` 区分本地停止、远端 EOF 和传输失败。驱动会等正在跑的回调结束，再丢掉最后一个发送端，让 tonic 半关闭请求流。如果是本地主动停止（包括回调报错或解码报错），且这条流之前往队列里塞过回复，驱动会排空响应流——过早丢弃流会导致 HTTP/2 直接 reset，还没走完流控的回复就发不出去了。排空期间驱动仍会检查晚到的控制帧，并统计跳过的业务帧数，直到遇到 EOF、错误或再等满一个请求超时；只要跳过的数量非零，就打一条包含 `group` 和 `skipped_deliveries` 的 warning。同时最先发生的错误始终优先保留；一旦遇到 EOF 或传输失败，驱动绝不会再去 poll 这条流。

两种角色都在各自的锁下串行化远端控制操作、本地状态提交、心跳和重放，`Control` 复用 RPC 构造和超时控制。`grpc/heartbeat.rs` 对两种角色都读取 channel 上的 `GrpcConfig::heartbeat_interval()`（默认 30 秒，对齐 Java 的 `EventMeshCommon.HEARTBEAT`），首次心跳在 10 秒和心跳周期两者取较短者后触发。收到 `CLIENT_RESUBSCRIBE`（状态码 30）时，重放走和显式注册相同的提交路径：每收到一次 30，Webhook 驱动就按 URL 串行重放所有活跃 Topic，并打一条 warning，即使上一轮重放成功了也会保持正常心跳调度——因为 Runtime 在刷新 URL 时可能还留着上一个客户端的身份，导致重放成功后依然继续回 30。遇到可重试 RPC 失败时，驱动会在本轮继续尝试其余 URL，跑完再把第一个瞬时错误报给调度器；若遇到永久性错误则立即中止重放并优先上报。每个 URL 各自独立计时，因此如果挂了好几个慢 URL，等待控制锁的 `close()` 耗时也会相应拉长。无效或被拒绝的控制响应、以及永久性 gRPC 状态失败会终止消费者并传给 `join()`；传输故障、超时和可重试 gRPC 状态则允许下一个周期继续发心跳。流订阅请求塞进发送队列并不等于远端已接受。`GrpcWebhookConsumer::close` 先拿到控制锁，再停心跳并按 URL 逐批注销，只有注销成功的批次才移出重试集；单纯调本地 `shutdown()` 不会发注销请求。

Webhook 状态精确到每个 Topic：变更其中一个 Topic 时，同组已确认的其他 Topic 的心跳和清理记录完好保留。发出 RPC 前，新注册先进入 `Unconfirmed` 状态；成功后转活跃；如果遇到明确的注册前拒绝（状态码 6、7 或 20），只释放本次新占的坑。状态码 17 可能表示注册表已经改了但 Broker 重启失败，受影响的未确认 Topic 会转入 `CleanupRequired { confirmed: false }`——直接重试可能跳过失败的重启步骤，必须先显式退订；其他被取消或结果不明的尝试则保留占坑。显式退订在 I/O 前就进入 `CleanupRequired`，保留原有确认标记，且在结果不明时阻止重新订阅。只有活跃 Topic 会参与心跳和重放。

由于 Runtime 可能先改注册表再重启整个消费者组并失败，一旦发生结果不明确的 Webhook 变更（包括状态 17、18 或中途取消），务必验证所有预期 Topic 和 URL 的真实投递，哪怕后续重试成功也不能掉以轻心。

`close()` 只对先前已确认的 Topic 重试退订；确认项全清掉之后，如果还有未确认的 Topic，会通过 `Error::UnconfirmedSubscriptions` 报出来——即使在 `shutdown()` 之后，仍可以用原始参数显式调用 `unsubscribe` 清理它们。在开始退订前，活跃句柄允许用完全相同的参数重试不确定的注册。注意在 Runtime 1.12 里，注销操作可能会把同组、同 Topic、同模式下其他客户端的心跳记录一并删掉，而且网络上延迟到达的旧订阅请求仍可能在注销成功后才生效。

## gRPC 流订阅限制

驱动通过暂停读取流来限制回调并发度。如果几条流同时积压，可能吃满整条 HTTP/2 连接的接收窗口，连带拖慢同 channel 克隆上的发布响应；对发布延迟敏感的场景，应单独 `GrpcChannel::connect` 隔离生产与消费的流控。此外，gRPC 流没有 TCP 那种逐帧请求命令，Runtime 的流订阅路径也不强制校验订阅的投递类型：专用流会把所有业务消息交给构造时指定的通知或请求回调；混合流则把解码后的 `Message` 交给单个异步回调，业务解析一次就能按需决定要不要回复（哪怕都在同一个 Topic 下）——返回 `Ok(Some(reply))` 自动带上当前消息的回复元数据，返回 `Ok(None)` 不发回复，返回错误则停止分派。控制帧不会进入业务回调。

一元 Request/Reply RPC 通过 `submessagetype=subscription_reply` 标记和投递 ID（`seqnum` 或 `uniqueid` 至少一个非空）识别业务回复。此时 `statuscode` 和 `responsemessage` 在 CloudEvent 中是业务扩展，在原生消息中归入 `DeliveryContext`。Runtime 报错时可能会把整个未打标的请求原样回显（同样带着 ID），这类响应上的状态码仍会被检查。在订阅流上，同样的标记搭配状态码表示一条回复被 Runtime 拒绝。

新建回复不会隐式继承原请求的 status、event time 或 schema。默认情况下，Java 文本回退（把非法 JSON 文本保留为 `Data::String`）只针对带投递 ID 且打了回复标记的 `application/json` 回复；流消费者如需兼容其他发送方标错类型的普通消息，可显式开启 `with_json_text_fallback(true)`。所有出站 gRPC CloudEvents（含回调回复）在编码阶段都会严格校验 JSON 文本。转发消息时会自动清掉原来的回复标记，应答流使用自己配置的回复生产组。

`codec::decode_message` 对流投递和一元回复统一按收到的 `protocoltype` 选择解码器，解码过程直接消耗 Protobuf 帧。只有支持回复的流才会把回复元数据随消息一起留下来，纯通知流直接跳过这份拷贝。Timestamp 扩展转成 Rust CloudEvents 模型支持的 RFC 3339 字符串。驱动每次读下一帧前都会先收割已完成的回调结果，并把“运行中 + 待收割”的任务一并计入并发上限，防止串行模式下上一条的失败和下一条的分派发生竞态。请求超时用来限制回复入队以及整个一元 RPC future，不限制订阅流本身的存活时间或业务回调的执行时间。

- 建流或追加订阅不会阻塞等待远端受理：`SubscribeStreamProcessor` 发回的状态帧不带投递 ID；`ReplyMessageProcessor` 也可能通过 `ServiceUtils.sendStreamResponseCompleted` 拒绝回复（会回显原始投递 ID 和 `submessagetype=subscription_reply`）。解码器会在分派前识别控制帧，把缺失/无效的订阅状态或非零响应码传给 `join()`。只要 `uniqueid` 或 `seqnum` 至少存在一个，就足以认定为业务投递；普通投递上孤零零带一个业务 `statuscode` 扩展不会被误判成控制帧。
- 非预期的正常 EOF 会作为致命的 `Error::ChannelClosed` 上报。驱动在把 EOF 归类前，最多会给正在进行的退订留出一个请求超时去在控制锁下完成提交；同时排空在途回调并优先保留具体的回调错误。如果心跳和驱动同时报错，`join()` 返回包含两者的 `Error::Cleanup`。
- Runtime 1.12.0 退订时可能会把同组、同 Topic、同模式下其他身份的流一起关掉；上游 `da665d1d3` 开始同时比对 IP 和 PID，但共享同一身份的流仍然需要协调。
- 每个 Runtime 1.12 节点上，首次 gRPC 注册决定了该组该 Topic 的投递模式，后续注册即使成功也不会改写它。`StreamPushRequest` 和 `WebhookPushRequest` 先按 IDC 筛选目标，再应用投递模式：广播时如果本机 IDC 下有订阅者就只发给本 IDC，否则回退到全部 IDC 的所有订阅者。
- Runtime 的 `ConsumerManager.deregisterClient` 会对被移除 Topic 的 emitter 调用 `closeEventStream`，而一条订阅流上的所有 Topic 共用同一个 emitter（上游 #5429 改进了断线恢复，但退订时依然会关流）。因此 `GrpcStreamConsumer` 只暴露 `unsubscribe_all`：在控制锁下把所有已追踪 Topic 一次性发出去退订，成功后停掉驱动和心跳，如需继续消费则显式重开新流。

对应的 Java 参考源码位于本仓库的 `eventmesh-sdks/eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/` 和 `eventmesh-runtime/src/main/java/org/apache/eventmesh/runtime/core/protocol/grpc/`。面向使用者的约束详见 README 和 `GrpcStreamConsumer` 的 rustdoc。

## HTTP 生命周期与路由

每次 `SUBSCRIBE`、`UNSUBSCRIBE` 和 `HEARTBEAT` 都会向固定下来的节点开一条全新连接。因为在 Runtime 1.12.0 中，处理器可能通过 `AsyncContext.onComplete` 提前排好响应并标记完成，赶在 `AbstractHTTPServer` 检查之前——随后分发器会再发第二份响应，客户端如果复用连接，就会把这第二份响应错当成下一个请求的结果。同步回调提前完成的发布请求也可能撞上这个问题，而连续发布又共用同一个 HTTP `code` 头，无法靠 header 区分。

发布请求默认复用连接池，避免每条消息都做一次 TCP/TLS 握手；如果后端存储是 standalone 或 RabbitMQ 这类同步回调，建议关掉发布连接复用以隔离每次发布。

内置回调服务默认监听上报 URI 的路径，也支持单独配置字面量本地路径以适配反代改写；托管启动在注册前就会先校验路由。表单解码器会在 `serde_urlencoded` 之前校验百分号解码后的 UTF-8，避免非法字节被悄悄替换。解结构化 HTTP CloudEvents 时，解码器会先按 SDK 的 JSON 规则把声明的媒体类型临时映射为 `application/json` 或 `application/octet-stream`（让 `application/json-seq` 文本保持字符串、显式 Base64 保持二进制；未声明类型时仅给 Base64 设临时二进制类型），解完后再把原始媒体类型（含参数）原样还原，或保持缺失。原生回调会把四个 Runtime 响应头（`eventmeshcluster`、`eventmeship`、`eventmeshenv`、`eventmeshidc`）记进 `DeliveryContext`，正文里的同名字段仍是普通业务数据。

托管的 `HttpConsumer` 先绑定 axum 回调服务，再去注册，并统一管理服务、心跳和关闭。自建回调端点的应用使用 `WebhookRegistration` 搭配公开编解码工具 `parse_push_body`、`PushMessageRequestBody::to_message` 和 `WebhookReply`。`to_message` 根据 HTTP 头和 `extFields` 判断消息方言，内置服务走的也是同一套解码器。`src/transport/http/webhook.rs` 里的 `WebhookHandler` 和 `WebhookState` 属于内部实现细节。

HTTP 和 gRPC 的 Webhook 注册都会整批校验并直接拒绝 `DeliveryType::Sync`。Runtime 的 `WebhookPushRequest` 只往 `content` 里塞 CloudEvent 的数据部分，它的 `extFields` 丢掉了 Protobuf 顶层的 ID、source、type 和 specversion——所以遇到 gRPC 来源的 CloudEvent 时，解码器哪怕看到 payload 碰巧像另一条合法事件，也会直接返回 `Error::Unsupported`。HTTP 来源的回调则在 `content` 里携带标准结构化 CloudEvents JSON，走常规解码。

对于原生 gRPC Protobuf，Runtime 1.12.0 在拼表单前就已经把序列化的 `Any` 字节转成了 UTF-8 字符串，Webhook 解码器只能原样收下这份文本——被替换掉的字节找不回来，也不能靠检测 `U+FFFD` 区分，因为正常业务文本里也可能出现它。

托管 Consumer 在等待注册前就先拿到了已启动的服务和心跳任务所有权，所以中途 drop 启动 future 会执行和 drop 活跃 Consumer 一样的本地清理。服务持有已绑定的 listener；`close()` 时先用子取消令牌停掉心跳，让回调服务继续撑到远端退订完成。

Java CloudEvents 的 Jackson 绑定只认一小部分 JSON 媒体类型。碰到其他 JSON 媒体类型时，HTTP 编码器会把规范化后的 JSON 文档按字节发送，同时保留原始媒体类型标签（CloudEvents 1.0 用 `data_base64`，0.3 用 `datacontentencoding=base64`），这样既能保住 JSON 字符串外层的引号，也不会让 JSON 对象落到纯文本解码器里。

发布 CloudEvent 时直接拼装包含 `producerGroup` 和 `content` 的表单，不绕道构造原生消息，也不会白白生成多余 ID。HTTP 发布和订阅走 `/` 路径配合 `code` 头路由，正文是 `application/x-www-form-urlencoded`（不能发给 Runtime 基于路径路由的处理器，否则会落到不兼容的 JSON 模型）；心跳仍走 `/eventmesh/heartbeat`，由绑定了 `CancellationToken` 的后台 Tokio 任务每 30 秒固定触发一次（首次也是 30 秒后）。每个句柄同时最多发一次心跳，遇到致命错误通过各自的 `join()` 上报。

`WebhookRegistration` 保存一个校验过的回调 URL。第一次合法 `subscribe_all` 在发 `SUBSCRIBE` 前会调一次共享选择器，选出的节点就此绑定到该句柄整个生命周期（包括失败重试、清理重试以及退订后再订阅）。发布端则依然每次请求重新选节点。HTTP 重定向直接返回 `Error::Http`，避免把 POST 误重放到别的节点。

每个句柄最多管理一批订阅。`subscribe_all` 无视顺序比较完整的 `(topic, mode)` 集合，重复提交同一批已确认订阅直接在本地返回成功；`unsubscribe_all` 一次性退订该 URL 下所有已记录 Topic，同时保留托管服务和心跳任务供下一批订阅复用。注意在 Runtime 里，重复 `SUBSCRIBE` 刷新 RocketMQ 消费者时可能返回成功却中断投递，单个 Topic 退订也可能把整个消费者组删掉。

不同句柄之间不共享注册状态。如果多个句柄在 RocketMQ 下共用同一个消费者组，必须分别指向不同的 Runtime 节点且保持 Topic 和模式完全一致，否则 Broker 可能把队列分到根本没注册过该 Topic 的节点上。

托管服务持有固定的消费者组名，并通过无锁快照读取当前已注册的 Topic（不需要等控制锁）。快照在发 `SUBSCRIBE` 之前就会生效，在明确的注册前失败或退订成功后清空；结果不明的注册仍可能收到推送。独立 `WebhookServer` 没有注册快照，也不做组名校验。

遇到永久性心跳失败时，托管服务会被一并取消；正常的 `close()` 则只先停心跳，确保退订完成前回调服务仍可响应。

axum 把连接处理和优雅关闭信号放在不同任务里跑。服务 future 持有一个 drop guard，用来取消回调并在被 drop 时唤醒关闭信号任务；优雅关闭会一直握着这个 guard 直到服务排空（独立服务的 keep-alive 连接也受此保护）。

托管 HTTP 回调额外监听一个专门用于“owner 被 drop 或启动失败”的取消令牌——因为 axum 可能已经把请求派发到连接任务上了。启动注册失败时，会先取消在途回调，再去做远端退订和等待服务退出（避免回调本身还在等启动完成）；正常优雅关闭则让已在执行的回调跑完。注意 axum 会先收完请求体，回调才能看到取消信号，因此两种关闭路径都可能等未读完的请求体。

内置服务在提取请求体阶段就按编码后的表单字节数做上限拦截，超限直接回 HTTP 413 而不进回调。解码器只解析一次 `extFields`，一次性完成组名校验、方言判定和原生元数据提取。Runtime 的 `AsyncHTTPPushRequest` 会把目标组写在外层表单的 `extFields.rsp0group` 里：托管服务遇到明确不匹配就回 RETRY，缺失则兼容放行。解 CloudEvent 时外层表单会被丢弃，嵌套的 CloudEvent 内部可能还留着上一次投递的旧组名。

显式调用 `resubscribe` 会沿用原来的节点、回调 URL 和完整 Topic/模式集合，前提是调用方已经确认远端丢了注册（Runtime 重启后心跳依然可能返回成功，即使注册已经不在了）。如果恢复请求在生效前明确失败，状态 `NeedsResubscribe` 允许再次显式恢复；结果不明确则必须先走清理。只有已确认的批次才会发心跳。

发出注册或退订请求前，句柄先把批次标为未确认，同时用控制锁挡住并发操作。成功则提交新状态；如果在发送前就因构造或建连失败，或者收到明确的注册前拒绝，则回滚到上一个批次状态（但已选定的节点不变）。如果中途被打断或收到含糊响应（例如 Runtime 报订阅错误 19 时可能已经改了组状态），批次就留在未确认态：保留 Topic 列表、暂停心跳、等待显式清理。托管启动失败时会在 drop 句柄前尝试自动清理；但若直接中途 drop 启动 future，就只能保证本地取消。

取消令牌会拦截一切新注册；一把控制锁同时串行化远端注册操作、本地状态提交和心跳请求。`close()` 会先拿这把锁，等已经在途的心跳跑完（最多等一个请求超时），再停掉后续调度并执行退订。取消在途请求无法撤回远端已经发生的副作用，超时同样会让远端状态不明；退订失败可以反复再调 `close()` 重试。`shutdown()` 和 `close()` 都会阻止新订阅。

## TCP 连接生命周期

socket 驱动在每个连接世代（generation）内按接收顺序给消费推送编号。一旦消费者 `shutdown()` 取消了 `stop_reconnect`，驱动就会在编号和入队前直接忽略新推送，防止当前回调还没跑完就把收件箱撑爆；控制帧和待写数据仍走原 socket。

`TcpConsumer::drain()` 记录当前最新编号作为快照，然后在不持订阅锁的情况下等待该世代的 watch channel。接收循环在每次把本地回复和 ACK 写出去后推进“已完成前缀”——如果某个已确认 Topic 的消息越过了排在前面的延后 Topic，前缀就会停在第一条尚未完成的延后推送前面。快照锁死了本次要等的目标位置，但不会改动调度策略（防止待确认订阅卡死已确认 Topic），因此晚来的回调可能会顺带拉长前面延后推送的等待时间；独立的完成计数保证 `unfinished` 告警依然准确。旧 socket 淘汰时会关掉自己的 watch channel，新连接绝不会误把旧的 `drain()` 标记为完成。

Runtime 会一直沿用某个 Topic 上的首次订阅设置，并影响到同组的其他会话；要改模式必须等该组所有会话都离开这个 Topic。消费者只有在当前连接世代处于就绪态时，才会在本地直接短路重复订阅或空 `unsubscribe_all`。重连时必须先发 `LISTEN` 再逐个重放 `SUBSCRIBE`，好让 Runtime 在真正开始消费前先挑中这条会话；刚完成 `HELLO` 还没就绪的 socket 上不允许执行用户订阅变更。用户订阅变更一旦入队，就会挂上取消守卫：只要遇到超时、取消或拒绝，就立刻淘汰当前 socket（只有拿到明确成功状态才撤防），因为远端可能已经部分生效。消费者始终保留最近一次已确认的订阅集用于重放，重放期的控制 RPC 都绑定在该世代上。失败时 `Error::TcpReplay` 会记录 `TcpReplayOperation::Subscribe { topic }` 或 `TcpReplayOperation::Listen` 以及底层错误；如果驱动和连接双双报错，则由 `Error::Cleanup` 同时保留两者。

`tcp/message.rs` 负责给请求回复、消费投递和 Producer 推送解码业务消息。它会先检查帧状态码——因为被拒绝的推送可能只有命令、错误码和描述；状态正常后再看声明的协议：缺失或未知协议返回 `Error::Protocol`，没开 `cloud_events` feature 却收到 CloudEvent 返回 `Error::Unsupported`，JSON 反序列化失败（含字段类型不符）返回带原始错误的 `Error::Codec`。帧体类型不符或原生字段校验失败（如缺少 `body`、`ttl` 字符串无法解析）返回 `Error::InvalidMessage`。

socket 驱动把帧格式损坏（如魔数不对、包头畸形）一律当连接故障处理。对于匹配上在途请求的 `RESPONSE_TO_CLIENT`，驱动直接就地写 ACK（如果排进自己的出站队列会死锁）；写 ACK 失败会淘汰 socket，但驱动仍会把收到的帧交给等待中的 future——只要赶在超时前到达，调用方就能照常检查状态并解码正文，正文出错只影响那一条请求。消费推送则必须等解码和回调全部成功之后才会发 ACK。

Runtime 的 `MessageAckProcessor` 只看当前会话、ACK 命令和原始 `seq`。因此 Rust 构造所有 `*_TO_CLIENT_ACK` 时只带全新包头（默认状态、空属性）和零字节正文，不像 Java SDK 1.12 的 `MessageUtils.getPackage` 那样把原始正文再拷回去——既避免回调期间一直捏着原始大消息，又能防止接近 4 MiB 上限的消息在回 ACK 时超限。只有响应 `SERVER_GOODBYE_REQUEST` 时才保留收到的原帧。

只有 `REQUEST_TO_CLIENT` 会采集回复元数据并调用请求回调；异步推送、广播和Producer 收到的未匹配成功响应统一走通知回调。Producer 会丢弃未匹配的错误响应。如果活跃连接上收到了当前没有对应回调的命令，消费者直接不发 ACK、也不重连，直接以 `Error::Unsupported` 停止（重连重放一遍同样的订阅和回调还是无解）。

`tcp/delivery.rs` 负责请求元数据继承与回调分派，`tcp/message.rs` 负责编码出站消息与回复。把请求交给回调前只截取回复元数据，不复制整个载荷。`catch_unwind` 边界同时包住回调 future 的构造和每次 poll。解码、回调或 socket 写入失败都会触发会话恢复；回调 panic 走相同的回调失败路径。如果回调本身成功了，但后面的回复校验或帧编码报错，消费者会直接带着原始错误终止——回复和 ACK 只要准备阶段出错，两帧一概不发。SDK 无法帮应用恢复回调内部状态。Producer 通过 `BackgroundTask` 持有自己的响应任务。

`DeliveryFailure` 区分入站解码错误和后续处理错误：当重连被禁用或次数耗尽时，`join()` 会保留原始解码错误或显式的 `Error::Handler` 及其 `source()`；如果回调自己返回了 `Error::Codec`，则按普通回调失败走。一旦角色重新就绪（Producer 完成 `HELLO`，Consumer 完成 `LISTEN` 且重放完所有已确认订阅），先前的失败记录和退避计数就会清零。socket 驱动在读下一帧之前就先记录最后一次成功的控制响应，保证紧跟着发生 EOF 时重连预算算得准确。

`on_socket_exit` 决定是给出最终结果还是发起下一次重连。主动 `shutdown()` 可以打断排队中的恢复，但不会抹掉 socket 上已经记录下来的致命错误；如果重连被禁用、且在角色来得及上报失败前 `shutdown()` 就先把唯一 socket 淘汰了，角色仍会保留该错误给 `join()`。

构造函数会把收件箱直接交给唯一的接收方，Consumer 构造时还会拿到重连通知 watch；Producer 则在构造时确定是否带推送回调。`ConnectionSupervisor` 持有校验过的 `TcpConfig`、HELLO 身份、重连通知和共享生命周期状态；`DriverChannels` 跨重连保存出站队列、待处理取消接收端和入站发送端；每个 `SocketDriver` 独占一条 socket、对应的世代号和取消令牌，直到这条 socket 退出前都借用共享通道、配置和在途 RPC 分派器。连接层对 `LISTEN` 和订阅控制（包括绑定在特定世代上的重放）统一套用控制超时。

每条 socket 都有自己的子取消令牌，这样投递恢复连阻塞中的写操作都能直接打断，先丢掉旧 socket 再进入重连退避。重连策略同时覆盖 I/O 故障和投递失败。watch channel 只保留最新的已连接世代，让 Consumer 在恢复期间能忽略过期的重连通知。单独的重放任务在和用户变更同一把控制锁下发 `LISTEN` 并重放已确认订阅；另有一个 watch channel 标记哪些 Topic 还在等确认，接收循环只需粗读 `topic` 或 `subject`，就能把未确认 Topic 上的提前推送暂存进有界队列，在保证各 Topic 内部有序的同时继续分派已确认的 Topic。`unsubscribe_all` 影响所有 Topic；`shutdown()` 会立刻打断重放（包括等锁）。重连被禁用或耗尽时关闭通道并结束角色；如果重放途中 socket 断了，supervisor 继续恢复或报原错；如果 `LISTEN` 或订阅重放被拒或超时，Consumer 停止并通过 `join()` 返回 `Error::TcpReplay`。Consumer `shutdown()` 会立刻取消重连令牌以打断退避或正在进行的 `HELLO`，但留着当前 socket 的令牌让正在跑的回调把回复和 ACK 写完，再由接收循环关掉连接；完全关闭连接时才会把两把令牌一并取消。未 ACK 的消息会不会重投，最终还是由 Runtime 和存储策略决定。

每条入站包都带着它的 socket 世代号。分派回调前会检查一遍，回调跑完再检查一遍，回复和 ACK 入队时还会放在与 supervisor 清理、出站排空同一把生命周期锁下再查一遍；重放 RPC 同样校验原始世代。这样能彻底杜绝旧队列里的积压消息、或者跨重连挂起的回调把回复/ACK 误写进新连接里。在两条 socket 驱动交接的空档，supervisor 会趁唯一发送端空闲把有界入站队列排空；角色只在 poll 队列时才短时加锁，避免卡住的回调把一整队旧帧带进新连接。新 socket 启动后则不再排空，以保留重放期间的提前推送。socket 驱动会在把业务帧交给上层之前先处理 `SERVER_GOODBYE` 和 `REDIRECT`；遇到重定向时，即使紧跟着就是 EOF，supervisor 也会以 `Error::TcpRedirect { ip, port }` 结束。Consumer 和 Producer 都会一直保留 supervisor 的结果直到 `join()` 走完所有等待，旧 socket 晚到的失败信息不会覆盖更新的致命原因。

Producer 的推送回调同时监听显式关闭和出站通道关闭。supervisor 跨重连持有接收端，最终退出时会取消卡住的回调，确保 `join()` 能顺利把连接错误报出来。

调用方发起的请求和广播会先编成 `EncodedFrame` 再进出站队列，大小校验和序列化全在登记在途 RPC 之前完成，因此本地校验失败只影响那一次调用；而 socket 写入失败仍会拆掉当前世代。回调返回的回复不合法时，连带阻止发送 ACK。可选的内容大小检查按 UTF-16 码元统计原生文本或压缩后的 CloudEvent JSON 数据；回调回复超限属于致命错误，因为重连再多次这条回复也塞不进去。

开启 `with_serialized_publish(true)` 后，Producer 会为每个 socket 世代维护一个容量为 1 的信号量许可。旧 socket 淘汰时关闭该信号量，立刻唤醒所有排队中的调用方；新连接 `HELLO` 完成后建新信号量，哪怕上一个旧连接的调用方还没读走自己的 ACK，新发布也不受阻塞。等许可、排队入出站队列和等 ACK 共用同一个请求超时；广播、Request/Reply 和其他连接互不干扰。由于 Runtime 1.12.0 在并发压测下可能把发布 ACK 路由错人，Producer 在解读 ACK 状态前会逐一核对顶层身份字段：原生事件 ID 必须等于关联帧的 `seq`，CloudEvent 只要出现了 `source` 或 `id` 就必须一一匹配；不带身份字段的对端仍回退到纯包头关联。一旦不匹配或超时，结果视为不确定，SDK 绝不自动重发。

在途 RPC 按 `(socket 世代, 期望响应命令, seq)` 精确匹配。新生成的 `seq` 统一用 UUID，因为 Runtime 也会把原生消息的 `seq` 当作 CloudEvent ID。重复登记在写入前就拦截；取消操作必须匹配到同一笔在途 RPC。没匹配上的 ACK 和迟到的 `RESPONSE_TO_CLIENT` 错误在进入入站队列前就直接丢弃。业务回复不登记在途 RPC；如果收到非零状态的 `RESPONSE_TO_SERVER`，记录一条含 `seq`、`code` 和 `desc` 的 warning，不打断正常投递。出站 4 MiB 帧长上限包含头尾两个 4 字节长度字段（线协议自身的长度字段值不包含它们）。

Consumer 在同一个控制超时内等待可选回复和 ACK 依次刷出到原 socket；关闭阶段如果写入失败，错误会传给 `join()`。TCP CloudEvent 请求为了兼容 Runtime 的 `SessionSender`，会在不修改调用方原始事件的前提下把整数 TTL 编成十进制字符串。新建的 CloudEvent 回复如果没填 `subject`，自动继承当前请求的 Topic。缺少正文、空白 `subject`、非法 JSON 或越界的整数扩展都会在发 ACK 之前因编码失败被挡下来。Runtime 不会回报业务回复是否被对端成功处理。

在下游投递侧，Runtime 的 `DownStreamMsgContext` 查找的是大写 `TTL`，而 EventMesh 消息带的是小写 `ttl`，默认过期时间只有 3 秒；后台定期清理器可能在失败回调来得及断连前就把该条记录当已确认清掉。因此在这版 Runtime 上，调大消息 TTL 并不能延长重投窗口。

广播通过驱动侧的完成通道等待 `Framed::send`（包含 socket flush）结束，不等待服务端 ACK；排队占坑和写入完成共用一个控制超时。还在出站队列里就被取消的广播会直接跳过；已经开始往 socket 写的则可能已经送到服务端了。

每条 socket 按序号追踪一笔在途心跳，控制超时从写入完成后开始算。收到匹配的成功响应就清零连续超时计数；收到匹配拒绝或连续两次超时则淘汰 socket；迟到或无关响应直接忽略。如果重连被禁用或耗尽，`join()` 上报原始心跳失败。

在最后一条 socket 上，`IoExitReason::IoError` 会把原始 I/O、帧解析或写超时错误带进 `join()`，排队中的写操作也能收到这份错误（尽量保留 OS 错误码）。如果 supervisor 打算继续重连，就会丢掉这次的 socket 错误；若最后一次重连在建连或 `HELLO` 阶段失败，则通过 `Error::TcpReconnect` 把根因挂在 `source` 里。无论哪种情况，之前保留下来的投递错误或心跳错误优先级都更高；`HELLO` 之后发生 `LISTEN` 或 `SUBSCRIBE` 拒绝/超时，则统一报 `Error::TcpReplay`。

socket 驱动每轮循环开头都会先检查取消状态，随后公平轮询出站队列、入站帧、在途取消和心跳，避免源源不断的写请求把事件循环饿死。
