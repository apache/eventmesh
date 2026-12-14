# EventMesh Rust SDK architecture

This document records implementation constraints and protocol boundaries. For public usage, see [README.md](README.md); for build and test commands, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Public API boundaries

- `src/lib.rs` denies unsafe code.
- Consumers and webhook servers invoke the public `MessageHandler` directly with `Message`. Transport-private helpers decode and encode that envelope; there is no separate listener trait or handler adapter with an associated message type.
- Public protocol modules re-export the actual `GrpcProducer`, `HttpProducer`, `TcpProducer`, and stream consumer implementations. Each role selects the message dialect and owns its protocol operations; the codecs own wire encoding. There is one implementation per role, with no forwarding facade or internal trait for unsupported operations. Consumer handles and `WebhookServer` are non-generic; their constructors accept a `MessageHandler` and move it into the owned task.
- Subscription is intentionally transport-specific. Each consumer owns its receive loop where applicable and exposes lifecycle methods suited to its protocol.
- `src/common/` contains protocol keys, status codes, constants, and the shared `LoadBalanceSelector`.
- `model` owns business data and read-only received context. Producer operations apply `transport/validation.rs` policies before encoding; shared native encoders also serve handler replies and must not apply producer-only content or TTL checks. The model does not depend on gRPC, HTTP, or TCP. `common/metadata.rs` classifies reserved keys for both business-property validation and wire metadata separation.
- Internal transport helpers and re-exports are gated by their consuming features; `common` and `model` have no module-wide unused-code exemptions. Only wire keys and status/request codes used by supported operations are retained, with feature gates at their consumers.

```mermaid
flowchart TD
    API[Public transport APIs] --> Lifecycle[Transport lifecycle and delivery drivers]
    Lifecycle --> Codec[Protocol codecs and validation]
    Codec --> Model[Business model and read-only delivery context]
    Lifecycle --> Config[Public configuration and role options]
    Model --> Common[Shared metadata classification]
    Codec --> Common
```

## Generated protobuf code

`build.rs` uses `tonic-build` to compile `proto/eventmesh-{service,cloudevents}.proto` into Cargo's `OUT_DIR`. It creates client stubs only and enables `--experimental_allow_proto3_optional`. The two `.proto` inputs and the hand-written `src/proto_gen.rs` wrapper are checked in. The generated Rust files remain in `OUT_DIR` and are loaded by `tonic::include_proto!`; under the current build setup, those generated files are not checked in. Add convenience aliases to `proto_gen.rs` rather than editing build output.

## Wire formats

`EventMeshMessage` is a business model, not a shared wire DTO. Each transport owns its serialization:

| Transport | Boundary | Encoding |
| --- | --- | --- |
| gRPC | `src/transport/grpc/codec.rs` | CloudEvents protobuf |
| HTTP | `src/transport/http/codec.rs` | Form URL encoding, with JSON in `content` |
| TCP | `src/transport/tcp/message.rs` | Length-prefixed binary frames with `EventMesh` magic |

Native messages separate business data from delivery context:

- `EventMeshMessage` owns topic, content, business/unique IDs, TTL, content type, and business properties.
- `DeliveryContext` in `src/model/delivery.rs` owns received protocol descriptors and known identity/routing attributes. Its public API is read-only; only SDK decoders can attach it. Credentials are redacted in Debug output.
- `decode_native_message` in `src/transport/metadata.rs` separates wire attributes for every native decoder. The same module owns private extraction and reply-context methods. HTTP form fields take precedence over duplicated IDs in `extFields`. Protocol-specific wire representations remain private.
- Property builders and setters reject reserved names using the shared classification in `src/common/metadata.rs`. Encoders retain the same guard as defense in depth and never serialize a delivery context during normal publish, broadcast, or a new request.
- TCP `RESPONSE_TO_SERVER` encoding restores known reply-routing attributes from the original request context, including Runtime `req0*`/`rsp0*`, cluster, and RocketMQ `correlation99id`/`reply99to99client`. The consumer attaches the original request context even if the handler returns a message received elsewhere. gRPC replies retain routing from their original protobuf request. ACK correlation continues to use the original wire frame.

TTL has one business source: its dedicated field. HTTP/gRPC retain their 4000 ms outbound default; TCP leaves an unset TTL to the Runtime. Content type is also a dedicated field, encoded as a gRPC attribute, TCP message header, or HTTP `extFields` entry. Decoders reject malformed or out-of-i64-range TTL while preserving numeric values until outbound validation. CloudEvents keep their standard attributes/extensions. TCP replies retain the handler's message dialect and payload; metadata inheritance does not convert a native reply into a CloudEvent.

Outbound CloudEvent metadata follows the same ownership policy as native messages. A new operation filters known transport/delivery extensions from a copy; destination configuration supplies credentials and identity. Inbound events and business extensions are preserved. A reply takes internal routing from its current request, even if the handler returns a foreign event, while explicit reply business extensions win. gRPC reply tagging preserves content type and payload rather than applying Java's unconditional JSON label. The protobuf oneof follows Runtime `ProtoSupport`: text/JSON types use UTF-8 text, `application/protobuf` uses a serialized `google.protobuf.Any`, and other types use bytes. Invalid UTF-8 text or malformed `Any` is rejected locally. Standard `subject` stays a single attribute when decoding and forwarding across protocols; it is never duplicated as an extension. These intentional Java compatibility differences are recorded in [MIGRATING_FROM_JAVA.md](MIGRATING_FROM_JAVA.md).

TCP CloudEvents use `protocoltype=cloudevents` and raw `application/cloudevents+json` bytes, matching the Java runtime codec path. Business frames require an explicit supported `protocoltype`; commands use the Java enum name on the wire. There is no numeric-command or missing-dialect fallback.

## Configuration

- Every transport consumes the public configuration types directly:
  `GrpcConfig`, `HttpConfig`, and `TcpConfig`, together with the role
  options (`ProducerOptions`, `ConsumerOptions`) passed to each role
  factory. There are no transport-private configuration adapters.
- `GrpcChannel::connect` creates the tonic channel on the current Tokio
  runtime. Roles receive the channel explicitly and clones share its
  multiplexed HTTP/2 connection. Applications using multiple Tokio runtimes
  create a separate channel in each runtime.
- `HttpConfig` carries an `EndpointSet`; endpoint weights feed the shared
  load balancer and identity/credentials ride as HTTP headers. One `HttpClient`
  builds one reqwest pool and stateful selector; its roles and clones share both.
  `http-client` enables no callback framework; `http-server` adds axum and managed
  server APIs. The existing `http` aggregate includes both.
- `GrpcConfig` alone supplies Java-compatible `username` / `passwd` defaults.
  Generic credentials and other transport defaults remain empty.
- `TcpConfig` keeps connect, protocol-control, business request, heartbeat,
  and reconnect timeouts separate for Java compatibility. Heartbeats and
  GOODBYE are fire-and-forget.

## Consumer lifecycle waits

Consumer lifecycle waits keep task ownership in `transport::task::BackgroundTask`. Waiting borrows the `JoinHandle`; completed results stay in the owner until the remaining cleanup has finished. Cancelling `join()` therefore preserves both unfinished tasks and pending failures for a later wait. Dropping the owner aborts any unfinished task.

gRPC subscription state lives in `grpc/subscription.rs`, shared by the consumer
and heartbeat driver; heartbeat does not import the consumer implementation.
One control lock spans subscription RPC/enqueue, local commit, heartbeat snapshot,
and replay. The stream-sender mutex is released before bounded-channel waits so
stream teardown stays independent. Shutdown interrupts heartbeat lock waits and
network/backpressure waits. This ordering does not turn stream enqueue into a
server acceptance acknowledgement; the limitations below still apply.

## gRPC stream subscription limitations

`codec::decode_message` selects the decoder from the received `protocoltype` for both stream deliveries and unary replies. The driver checks completed handler results before reading more frames. It counts unfinished and unreaped tasks against the concurrency limit so a serial failure cannot race the next dispatch. The per-request timeout bounds reply enqueue and the entire unary future. It does not apply to a subscription stream's lifetime or to user code.

- Opening or extending a stream does not wait for acceptance. `SubscribeStreamProcessor` sends status frames without delivery IDs. `ReplyMessageProcessor` can also reject a reply through `ServiceUtils.sendStreamResponseCompleted`. This echoes the original delivery IDs and `submessagetype=subscription_reply`. The decoder recognizes these status frames before dispatch and reports nonzero codes through `join()`. Either `uniqueid` or `seqnum` is sufficient for a business delivery. A lone business `statuscode` extension on an ordinary delivery does not make it a control frame.
- Runtime `ConsumerManager.deregisterClient` calls `closeEventStream` on the removed topic's emitter. All topics on a subscription stream share that emitter. Upstream #5429 improves recovery on disconnect but still closes it on unsubscribe. `GrpcStreamConsumer` rejects partial removal under the same control lock used by subscribe and heartbeat. `unsubscribe_all` sends a single RPC with the tracked topics and stops the driver and heartbeat on success. Reopening a stream is explicit.

The relevant Java sources are under `eventmesh-sdks/eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/` and `eventmesh-runtime/src/main/java/org/apache/eventmesh/runtime/core/protocol/grpc/` in this repository. Public usage constraints are documented in the README and `GrpcStreamConsumer` rustdoc.

## HTTP lifecycle and routing

The managed `HttpConsumer` binds its axum callback server before registration, then owns registration, heartbeat, and shutdown. Applications that host their own endpoint use `WebhookRegistration` and the public codec helpers `parse_push_body`, `PushMessageRequestBody::to_message`, and `WebhookReply`. `to_message` resolves the dialect from the HTTP headers and `extFields`; the built-in handler calls the same decoder. `WebhookHandler` and `WebhookState` in `src/transport/http/webhook.rs` are internal implementation details.

HTTP and gRPC webhook registration validate the whole batch and reject synchronous delivery. Runtime `WebhookPushRequest` puts only the CloudEvent data in `content`. Its `extFields` omit the protobuf top-level ID, source, type and spec version. For a gRPC CloudEvent, the decoder returns `Error::Unsupported` even if the payload happens to be another valid event. HTTP-origin callbacks carry structured CloudEvents JSON in `content` and use the regular decoder.

The consumer owns the spawned server and heartbeat before awaiting registration, so dropping the startup future runs the same local cleanup as dropping an active consumer. The server holds a bound listener. A child cancellation token stops heartbeats during close while keeping the callback available until remote unregister finishes.

CloudEvent publishing serializes directly into a form with `producerGroup` and `content`, without constructing a native message or generating unused IDs. HTTP publish and subscription operations use code-header routing at `/`. The bodies are `application/x-www-form-urlencoded`, so sending them to a Runtime path-based handler can select an incompatible JSON model. Heartbeat retains `/eventmesh/heartbeat` and runs every 30 seconds in a background Tokio task tied to a `CancellationToken`.

Each HTTP registration handle tracks one batch per Runtime endpoint. The batch retains its callback URL and topic modes. Repeated identical subscriptions are local no-ops. Runtime can return success while stopping delivery when a second SUBSCRIBE refreshes a RocketMQ consumer. It can also remove a whole group on a single-topic unsubscribe. New batches require an unused endpoint and unregisters operate on the whole batch. Heartbeats and close retries retain the accepting node. The SDK cannot detect other handles sharing the same group, address aliases for a single node or a request accepted before a network timeout.

Registration state has `Running`, `Closing`, and `Closed` phases. One lock spans
remote registration operations, their local commits, and heartbeat requests.
`close()` acquires that lock to drain a submitted heartbeat before stopping
scheduling and sending final unregisters. The lock orders acknowledged heartbeats
before final unregister. Submitted heartbeats are bounded
by the request timeout, not cancelled mid-request, since dropping the future
cannot undo a remote side effect. A network timeout can still leave remote
acceptance uncertain. Failed unregisters remain tracked for a later close retry;
new subscription operations are rejected after shutdown or closing.

## TCP connection lifecycle

`tcp/delivery.rs` owns dialect decoding, request metadata inheritance, reply encoding, and handler dispatch for both consumer and producer push callbacks. The public role owns its task and connection lifecycle directly. The shared asynchronous `catch_unwind` boundary covers both future construction and polling. An unwinding handler panic and an explicit handler error use the same recovery path: log the failure, skip reply/ACK, and cancel that delivery's socket without cancelling the connection supervisor. Parsing, reply encoding and socket write failures also trigger this recovery path. The boundary does not restore application state. The producer owns its response task through `BackgroundTask`; `join()` observes terminal task/connection errors, including after explicit shutdown.

`ConnectionSupervisor` establishes sockets and performs HELLO; `SocketDriver` handles one socket's I/O and heartbeat. Each socket has a child cancellation token, so delivery recovery interrupts even a blocked write and drops the old socket before reconnect backoff. The configured reconnect policy applies to both I/O failures and failed deliveries. A watch channel retains the latest connected generation, allowing the consumer to ignore a stale reconnect notification while recovering. The consumer pauses delivery dispatch, replays confirmed subscriptions, and waits for a successful LISTEN before resuming. One subscription control lock covers replay/LISTEN and user subscription RPCs through their local commits. Shutdown interrupts replay, including lock acquisition. Disabled or exhausted reconnect closes the channels and ends the role. Replay rejection or failure ends the consumer with a shutdown error. Explicit shutdown and drop cancel the supervisor as well, including during backoff. Runtime/storage policy still determines whether an unacknowledged message is redelivered.

Inbound packages carry their socket generation. Dispatch checks it before invoking
the handler and again after completion; reply/ACK enqueue rechecks it under the
same lifecycle lock used by supervisor teardown and outbound draining. Replay
RPCs also require their original generation. This prevents queued work or a
handler suspended across reconnect from writing into a replacement socket.
Old business frames are ignored individually, without draining fresh-generation
frames from the inbound queue. Redirect control frames remain observable after
their sender closes the socket.

Pending RPCs are matched by socket generation, expected response command and sequence. Unmatched ACKs, including broadcast ACKs, are discarded before the inbound queue. The consumer waits for the optional reply and then the ACK to flush on the same socket under one control timeout. Failed writes during shutdown reach `join()`. TCP CloudEvent requests encode integer TTL as a decimal string for Runtime `SessionSender` without mutating the caller's event.

Downstream, Runtime `DownStreamMsgContext` looks up uppercase `TTL`, while EventMesh messages carry lowercase `ttl`. The default expiry is 3 seconds. The periodic cleaner can acknowledge and remove the entry before a failed handler disconnects. Sending a longer TTL does not extend this redelivery window on the affected Runtime.

Broadcasts use a driver completion channel to await `Framed::send`, including its socket flush, without waiting for a server ACK. Queue reservation and completion share one control-timeout deadline. A cancelled broadcast still waiting in the outbound queue is skipped; a write already in progress may have reached the server.
