# EventMesh Rust SDK architecture

This document records implementation constraints and protocol boundaries. For public usage, see [README.md](README.md); for build and test commands, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Public API boundaries

- `src/lib.rs` denies unsafe code.
- `NotificationHandler::notify` returns `Result<()>` for notifications across gRPC, TCP and managed HTTP. `RequestHandler::handle_request` returns `Result<Message>` for gRPC and TCP requests. Both accept closures and consume `Message`. Mixed gRPC streams use one async callback returning `Result<Option<Message>>`. TCP dispatches by frame command and checks the subscription delivery type against the callbacks before subscribing. Webhooks only accept asynchronous subscriptions.
- Public protocol modules re-export the actual `GrpcProducer`, `HttpProducer`, `TcpProducer`, and stream consumer implementations. Each role selects the message dialect and owns its protocol operations; the codecs own wire encoding. There is one implementation per role, with no forwarding facade or internal trait for unsupported operations. Consumer handles and `WebhookServer` are non-generic; their constructors move the appropriate handler into the owned task.
- Producers accept `impl Into<Message>` for single sends. The conversion wraps the native message or CloudEvent in its matching variant. The gRPC batch path accepts an `IntoIterator` of convertible messages and rejects an empty batch or mixed dialects before the RPC. Incoming deliveries and request/reply results use `Message`.
- Subscription is intentionally transport-specific. Each consumer owns its receive loop where applicable and exposes lifecycle methods suited to its protocol.
- `src/common/` contains protocol keys, status codes, constants, and the HTTP `LoadBalanceSelector`. The selector returns an index into the client's precomputed URLs. Its `i128` counters and totals accept all positive `u32` weights. Client clones share the weighted round-robin counters.
- `model` owns business data and read-only received context. Producer operations apply `transport/validation.rs` policies before encoding; shared native encoders also serve handler replies and must not apply producer-only content or TTL checks. The model does not depend on gRPC, HTTP, or TCP. `common/metadata.rs` classifies reserved keys for both business-property validation and wire metadata separation.
- Internal transport helpers and re-exports are gated by their consuming features; `common` and `model` have no module-wide unused-code exemptions. Only wire keys and status/request codes used by supported operations are retained, with feature gates at their consumers.

```mermaid
flowchart TD
    API[Public transport APIs] --> Lifecycle[Transport lifecycle and delivery drivers]
    Lifecycle --> Codec[Protocol codecs and validation]
    Codec --> Model[Business model and read-only delivery context]
    Lifecycle --> Config[Public configuration and group names]
    Model --> Common[Shared metadata classification]
    Codec --> Common
```

## Error boundaries

`Error` exposes numeric gRPC and HTTP codes separately from EventMesh status codes. Transport adapters retain underlying errors behind `dyn std::error::Error + Send + Sync`. Applications can inspect the standard source chain without importing transport crates. A complete non-success HTTP response supplies its status and body. A body read failure retains the status and the read error. SDK timeouts remain `Error::Timeout(Duration)`. A gRPC unary CANCELLED status only denotes a local deadline when its source chain contains `tonic::TimeoutExpired`.

## Generated protobuf code

`build.rs` uses `tonic-prost-build` to compile `proto/eventmesh-{service,cloudevents}.proto` into Cargo's `OUT_DIR`. It creates client stubs only and enables `--experimental_allow_proto3_optional`. The generated clients use `tonic-prost` for message encoding and decoding. The two `.proto` inputs and the hand-written `src/proto_gen.rs` wrapper are checked in. The generated Rust files remain in `OUT_DIR` and are loaded by `tonic::include_proto!`. Add convenience aliases to `proto_gen.rs` rather than editing build output.

## Wire formats

`EventMeshMessage` is a business model, not a shared wire DTO. Each transport owns its serialization:

| Transport | Boundary | Encoding |
| --- | --- | --- |
| gRPC | `src/transport/grpc/codec.rs` | CloudEvents protobuf |
| HTTP | `src/transport/http/codec.rs` | Form URL encoding, with JSON in `content` |
| TCP | `src/transport/tcp/message.rs` | Length-prefixed binary frames with `EventMesh` magic |

Native messages separate business data from delivery context:

- `EventMeshMessage` owns topic, content, business/unique IDs, TTL, content type, and business properties. `new(topic, content)` requires both fields and rejects blank topics. The `with_*` methods consume and return the message. `retarget(topic)` checks the new topic, preserves the other business fields and drops the old delivery context. Outbound encoders consume messages and strip reserved CloudEvent extensions in place, preserving the payload until encoding.
- `DeliveryContext` in `src/model/delivery.rs` owns received protocol descriptors and known identity/routing attributes. Its public API is read-only; only SDK decoders can attach it. Native decoding removes `passwd` and `token` from both body attributes and incoming headers. Structured CloudEvents discard the same extensions. The raw request and stored message remain outside this boundary.
- [`common::metadata::classify`](src/common/metadata.rs) assigns exact keys on business frames. The sending client or Runtime sets `Transport` attributes, `Storage` stays with the original delivery, and only the current request supplies `ReplyRoute`. The default is `Message`. It includes typed fields and application extensions. An extension used in a control RPC, such as `url`, `clienttype` or `consumergroup`, can still be ordinary message data. The HTTP resolvers write `code` and `version` into events, so both remain transport attributes.
- Storage attributes include the broker's `messageid`, `destination`, `queueid` and `queueoffset`, broker hosts and timestamps. RocketMQ maps `UNIQ_KEY` to `uniq99key` and restores it on send. Reusing that value would give a new publish the old message ID. Decoders keep it in native delivery context or received CloudEvent extensions. The SDK deliberately preserves application-set properties such as `keys`, `tags`, `pgroup` and `inner99multi99queue99offset` for [Java compatibility](MIGRATING_FROM_JAVA.md#7-明确元数据内容类型和连接归属). Reserving every key in RocketMQ's `MessageConst.STRING_HASH_SET` would silently drop existing application data.
- `decode_native_message` in `src/transport/metadata.rs` separates wire attributes for every native decoder. The same module owns private extraction and reply-context methods. HTTP form fields take precedence over duplicated IDs in `extFields`. Protocol-specific wire representations remain private.
- All three codecs share the descriptor keys from `common::ProtocolKey` and the `protocoltype` values from `model::EventMeshProtocolType`. Each codec decides which descriptors are required on its own frames.
- The RocketMQ plugin restores `delay`, `tran99msg` and `wait` as `DELAY`, `TRAN_MSG` and `WAIT`. The last flag affects storage confirmation. They have the same inbound and outbound ownership as other storage attributes. Only exact names are reserved. Application-defined names such as `orderdelayms` remain available.
- CloudEvent encoders remove blank `seqnum` and `bizseqno` aliases from the wire copy. Runtime validates every supplied property, even if the destination already has a valid sequence. Both nonblank values survive a new publish. Native gRPC decoding rejects invalid UTF-8 in `binary_data` or a serialized `proto_data` before invoking a handler. CloudEvents preserve the bytes.
- `with_property` and `set_prop` reject reserved names using `src/common/metadata.rs`, with one exception for the Java TCP property `msgtype`. Native decoders put an incoming value in the delivery context. Only an explicit property enters a new TCP send. TCP also preserves this extension on forwarded CloudEvents. HTTP and gRPC filter it on new sends. Replies take it from the current request. The broker key `msg99type` stays reserved.
- Java CloudEvent extension names are checked during outbound encoding. Decoding keeps unknown business fields readable. A key that cannot be sent causes a local error with its original name, avoiding lossy renaming or merging.
- CloudEvent encoders check each version's attribute names and the structured data fields before serialization. Conflicting user extensions are errors. The exact key `timeout` belongs to Runtime push metadata and stays separate from message TTL.
- Both request handlers retain the current route, including the known Runtime request and response fields, `cluster` and RocketMQ's `correlation99id` and `reply99to99client`. A CloudEvent reply can also use the request topic as a fallback. gRPC keeps these attributes in their protobuf types. TCP additionally keeps defaults for the business sequence, unique ID and TTL. Neither transport keeps a second copy of application extensions to merge after the handler returns.
- The RocketMQ plugin sets `MSG_TYPE=reply` before restoring system properties. Copying a received `msg99type` could overwrite that marker. This field and the delivery times `arrive99time` and `push99reply99time` belong to storage. The gRPC marker `submessagetype` is set by the responder.

Native TTL has a dedicated `i64` field. New publishes, broadcasts and requests require a positive value if supplied. Only the gRPC request/reply RPC narrows it to a positive `i32` for Runtime. HTTP and gRPC default to 4000 ms. TCP leaves an unset TTL to Runtime. Content type is also a dedicated field, encoded as a gRPC attribute, TCP message header, or HTTP `extFields` entry. Decoders reject malformed or out-of-i64-range TTL while preserving numeric values until outbound validation. CloudEvents keep their standard attributes/extensions. TCP replies retain the handler's message dialect and payload; metadata inheritance does not convert a native reply into a CloudEvent.

Outbound CloudEvents follow the same ownership policy as native messages. A new operation filters known transport and delivery extensions and takes credentials and identity from the destination configuration. The handler's returned message supplies all business extensions. Returning a foreign event replaces its route with the current request's route, including removal of keys absent from the request.

gRPC reply tagging preserves the content type and payload. The protobuf oneof follows Runtime `ProtoSupport`. Text and JSON types use UTF-8 text, `application/protobuf` uses a serialized `google.protobuf.Any`, and other types use bytes. Invalid UTF-8 text or malformed `Any` is rejected locally. Standard `subject` stays a single attribute when decoding and forwarding across protocols. See [MIGRATING_FROM_JAVA.md](MIGRATING_FROM_JAVA.md) for Java compatibility differences.

`transport/metadata.rs` treats `seqnum` and `bizseqno` as aliases. Native decoders consume both and keep the first nonblank value in protocol order. gRPC and TCP prefer `seqnum`. HTTP checks the form's `bizseqno` before either extension and prefers `bizseqno` in `extFields`. gRPC and HTTP generate missing business IDs on send. TCP frame correlation uses its own `seq`. A gRPC reply encoder always supplies a sequence. TCP inherits one only if the reply lacks both nonblank aliases.

The original `store99time` and `leave99time` stay on the received delivery. Integer extensions are checked against i32 after protocol-specific conversions. `transport/validation.rs` also normalizes JSON documents for HTTP and TCP, including reply data. gRPC leaves the media type absent on untyped binary data.

`Data::Json` uses `serde_json::Value`. The SDK leaves the choice of number representation to the application because Cargo unifies dependency features across consumers. By default, `serde_json` uses `f64` for decimals and integers that fit neither `i64` nor `u64`. These numbers may lose precision or fail to parse if out of range. Exact JSON formatting and duplicate keys are outside this contract.

TCP CloudEvents use `protocoltype=cloudevents` and raw `application/cloudevents+json` bytes, matching the Java runtime codec path. Business frames require an explicit supported `protocoltype`; commands use the Java enum name on the wire. There is no numeric-command or missing-dialect fallback.

## Configuration

- Transports use `GrpcConfig`, `HttpConfig` and `TcpConfig` directly. Role
  factories accept group names. gRPC streams take `GrpcConsumerOptions` for
  dispatch and reply settings. A notification-only stream skips reply group
  validation. TCP skips backoff validation when retries are disabled.
- `GrpcChannel::connect` creates the tonic channel on the current Tokio
  runtime. Roles receive the channel explicitly and clones share its
  multiplexed HTTP/2 connection. Applications using multiple Tokio runtimes
  create a separate channel in each runtime. Publisher, consumer and heartbeat
  stubs apply the channel's receive limit (8 MiB by default) to each incoming
  protobuf message. Runtime metadata can enlarge a delivery after publication.
- `HttpConfig` converts a single `Endpoint` into an `EndpointSet`. An `HttpClient`, its
  clones and all roles share one endpoint selector. Identity and credentials travel
  in HTTP headers. By default, only publishes use the shared reqwest connection pool.
  `with_publish_connection_reuse(false)` disables pooling for all outbound requests.
  `http-client` enables no callback framework; `http-server` adds axum and managed
  server APIs. The existing `http` aggregate includes both.
- HTTP and gRPC validate PID as a nonempty decimal string before connecting. TCP uses the signed 32-bit HELLO field.
- `GrpcConfig` alone supplies Java-compatible `username` / `passwd` defaults.
  Generic credentials and other transport defaults remain empty. gRPC rejects nonempty tokens during configuration validation because Runtime treats them as event attributes.
- `TcpConfig` keeps connect, protocol-control, business request, heartbeat,
  and reconnect timeouts separate for Java compatibility. On shutdown an idle driver allows up to 100 ms or the shorter control timeout to flush GOODBYE. An interrupted business write skips GOODBYE to avoid flushing a partial frame.
  One heartbeat per socket may be outstanding. Only the matching sequence can
  reset the missed-probe count. A rejection or two consecutive control timeouts
  trigger recovery. Closing the socket discards that probe's state.

## Response status

HTTP requires a JSON object with a signed 32-bit integer `retCode`. Invalid JSON syntax produces `Error::Codec`. A syntactically valid response that violates the envelope schema produces `Error::Protocol`. The decoder checks syntax separately on deserialization failure to distinguish a field error from a truncated response.

`PublishResponse::ensure_success` requires an explicit zero for publish receipts and ordinary control responses. Out-of-range or malformed codes produce `Error::Protocol`. A nonzero server response preserves its original code in `Error::Server`. Delivery may still succeed. For HTTP publish error 15, `SendAsyncMessageProcessor` can schedule a delayed broker retry. A gRPC business reply may omit the status attribute altogether. A normal stream delivery can carry a business extension named `statuscode`, so the decoder identifies control frames before interpreting the value.

The gRPC batch RPC returns a single acceptance status. Runtime can report success before the broker callbacks complete. No individual send results are available to the SDK.

HTTP and gRPC use the CloudEvent version for `protocolversion`. The HTTP command header `version` remains 1.0. gRPC also sets the protobuf envelope version. Schema keys are `schemaurl` for 0.3 and `dataschema` for 1.0. Only an outgoing request/reply validates a CloudEvent's explicit TTL against the Runtime's positive 32-bit millisecond range. Unary RPCs check the eight-digit gRPC timeout limit before calling tonic.

## Role lifecycle waits

Consumers and TCP producers signal cancellation synchronously with `shutdown()`. Their lifecycle waits keep task ownership in `transport::task::BackgroundTask`. Waiting borrows the `JoinHandle`; completed results stay in the owner until the remaining cleanup has finished. Cancelling `join()` therefore preserves both unfinished tasks and pending failures for a later wait. Dropping the owner aborts any unfinished task.

The first completed join takes the stored results after the last await. Subsequent joins return success. This lets `close()` report a pending task failure once and retry a failed unregister without reporting the same task failure again.

## gRPC subscription control

gRPC encoders consume each message, including replies and batch entries. Native text and binary data move into the protobuf oneof. `Event::take_data` yields the content type, schema and payload together. The encoder validates the envelope and preserves the schema under the version-specific key.

Clones of a channel share a registry of (group, topic) pairs. They all advertise the same IP and PID. The registry protects an initial open and claims added topics only once the outbound queue has capacity. An in-flight unsubscribe holds the same lease until the RPC returns or its future is dropped. Only the last reference releases the matching topics, so late cleanup cannot remove a replacement stream. The registry has no visibility across independent connections or processes.

`grpc/subscription.rs` separates stream and webhook state. `StreamSubscriptions`
tracks one stream’s topics, its lease and a weak sender. The driver owns the
strong sender so it can end the request stream. Only the wire codec introduces
the stream URL placeholder. `WebhookSubscriptions` keeps one `WebhookBatch` per
URL with a state per topic. Runtime heartbeats only refresh the first matching
topic for one identity, so a webhook handle rejects a second URL for an active
topic. Runtime matches unregisters by mode as well as topic and client. Neither
role permits mode or delivery type changes on an active topic.

`StreamExit` distinguishes local stops, remote EOF and transport failure.
The driver waits for running handlers and drops the last sender so tonic can
half-close the request stream. After a local stop, including a handler or
decoding error, it drains the response stream only if it queued a reply.
Dropping the stream earlier can reset HTTP/2 before a reply clears flow control.
The driver checks late control frames and counts skipped business frames until
EOF, an error or one request timeout. A nonzero count produces one warning
with `group` and `skipped_deliveries`. The first error still wins. The driver
never polls a stream again after EOF or transport failure.

Each role serializes remote operations, local commits, heartbeats and replay
under its own lock. `Control` shares RPC construction and deadlines.
`grpc/heartbeat.rs` uses the channel's `GrpcConfig::heartbeat_interval()` for both roles.
The default period is 30 seconds, matching Java’s `EventMeshCommon.HEARTBEAT`.
The first tick occurs after the shorter of ten seconds and one period. On
`CLIENT_RESUBSCRIBE`, replay uses the same submit path as an explicit registration.
Each webhook heartbeat with status 30 triggers a serial replay of the active topics
grouped by URL. The SDK logs a warning and keeps the heartbeat schedule
even if the previous replay succeeded. Runtime can refresh a URL while retaining
the previous client's identity, so a successful replay can still lead to another 30.
After a retryable RPC failure, the driver tries the remaining URLs in the same round.
It reports the first transient error to the scheduler after the round. A permanent
error takes precedence and ends replay immediately. Each URL has its own deadline,
so several slow registrations can delay `close()` while it waits for the lock.
An invalid or rejected control response stops the consumer and reaches `join()`.
Permanent gRPC status failures stop the task. Transport failures, timeouts and retryable gRPC statuses allow another tick. Enqueueing a stream request
does not establish acceptance. `GrpcWebhookConsumer::close` waits for the control
lock before stopping heartbeats and unregistering by URL. Only successfully
removed batches leave the retry set. Local shutdown alone sends no unregister.
Webhook state is tracked per topic. Changing one topic preserves local heartbeat
and cleanup records for its confirmed siblings. Before awaiting an RPC, new registrations enter `Unconfirmed`.
A success activates them. A pre-registration rejection (6, 7 or 20) releases
only newly reserved items. Status 17 may follow a registry change and broker
restart failure. Affected unconfirmed topics enter `CleanupRequired { confirmed: false }`. A retry
could skip the failed restart, so these topics require explicit removal first.
Other cancelled or ambiguous attempts keep their reservation.
Explicit removal enters `CleanupRequired` before I/O. It retains the prior confirmation
status and blocks resubscription after an uncertain outcome. Only active topics
participate in heartbeats and replay.

Runtime can update its registry and then fail to restart the entire group.
After an ambiguous webhook change, including status 17 or 18 or cancellation
in flight, verify delivery for all expected topics and URLs. A successful
retry may skip the failed restart.

`close` retries removal only for previously confirmed topics. Once these succeed it reports
remaining unconfirmed topics through `Error::UnconfirmedSubscriptions`. These
require explicit removal with their original parameters, even after shutdown.
An active handle can retry an uncertain registration with its original parameters until removal begins. In Runtime
1.12, deregistration can remove other clients' heartbeat records in the same
group, topic and mode. A late subscribe can still arrive after its removal.

## gRPC stream subscription limitations

The driver bounds concurrent handlers by pausing stream reads. Several busy
streams can consume the connection-level HTTP/2 receive window and delay
publish responses on cloned channels. Independent calls to `GrpcChannel::connect`
isolate producer and consumer flow control. The stream lacks TCP's per-frame
request command. Runtime's streaming subscription path does not enforce the
configured delivery type. Dedicated streams dispatch every business delivery
to a notification or request handler selected at construction. A mixed stream
passes the decoded `Message` to one async callback. The application can parse
the payload once and decide whether to reply, even for messages on the same
topic. `Ok(Some(reply))` uses the current delivery's reply metadata. `Ok(None)`
completes without a reply. An error stops dispatch. Control frames bypass the
callback.

On the unary request/reply RPC, the responder marks its reply with `submessagetype=subscription_reply`. A marked reply with delivery IDs may carry its own business status. Runtime errors may echo the entire unmarked request, including the IDs. A status on that response is still checked. On the subscription stream the same marker with a status signals a rejected reply. Fresh replies do not implicitly inherit status, event time or schema. By default, the Java text fallback applies only to identified, marked `application/json` replies with invalid JSON in `text_data`. Streams can opt into `with_json_text_fallback(true)` for ordinary JSON text. Outgoing gRPC CloudEvents, including handler replies, validate JSON text during encoding. Forwarding removes the original reply marker. The responding stream supplies its own producer group.

`codec::decode_message` selects the decoder from the received `protocoltype` for both stream deliveries and unary replies. Decoding consumes the protobuf frame. Request-capable streams keep only reply metadata alongside the decoded message, and notification streams skip this copy. Timestamp extensions use the RFC 3339 string representation supported by the Rust CloudEvents model. The driver checks completed handler results before reading more frames. It counts unfinished and unreaped tasks against the concurrency limit so a serial failure cannot race the next dispatch. The per-request timeout bounds reply enqueue and the entire unary future. It does not apply to a subscription stream's lifetime or to user code.

- Opening or extending a stream does not wait for acceptance. `SubscribeStreamProcessor` sends status frames without delivery IDs. `ReplyMessageProcessor` can also reject a reply through `ServiceUtils.sendStreamResponseCompleted`. This echoes the original delivery IDs and `submessagetype=subscription_reply`. The decoder recognizes control frames before dispatch. Missing or invalid subscription status and nonzero response codes reach `join()`. Either `uniqueid` or `seqnum` is sufficient for a business delivery. A lone business `statuscode` extension on an ordinary delivery does not make it a control frame.
- An unexpected clean EOF is a terminal `Error::ChannelClosed`. The driver gives a pending unsubscribe up to one request timeout to commit under the control lock before classifying EOF. It drains in-flight handlers and preserves a specific handler failure. If heartbeat and driver both fail, `join()` returns `Error::Cleanup` containing both causes.
- Runtime 1.12.0 can remove matching streams across identities in the same group, topic and mode. The implementation at `da665d1d3` checks IP and PID too. Streams sharing the same identity still require coordination.
- Runtime's `StreamPushRequest` and `WebhookPushRequest` select targets by IDC before applying the gRPC delivery mode. Broadcast includes all targets in the local IDC when that set is nonempty. Otherwise it includes all registered targets for that group and topic.
- Runtime `ConsumerManager.deregisterClient` calls `closeEventStream` on the removed topic's emitter. All topics on a subscription stream share that emitter. Upstream #5429 improves recovery on disconnect but still closes it on unsubscribe. `GrpcStreamConsumer` exposes only `unsubscribe_all` for remote removal. It submits all tracked topics in one RPC under the control lock and stops the driver and heartbeat on success. Reopening a stream is explicit.

The relevant Java sources are under `eventmesh-sdks/eventmesh-sdk-java/src/main/java/org/apache/eventmesh/client/grpc/` and `eventmesh-runtime/src/main/java/org/apache/eventmesh/runtime/core/protocol/grpc/` in this repository. Public usage constraints are documented in the README and `GrpcStreamConsumer` rustdoc.

## HTTP lifecycle and routing

Each SUBSCRIBE, UNSUBSCRIBE and HEARTBEAT request uses a fresh connection to the pinned endpoint. In Runtime 1.12.0, a processor can schedule a response through `AsyncContext.onComplete` and mark the operation complete before `AbstractHTTPServer` checks it. The dispatcher then sends a second response, which a client could attribute to the next request on that connection. This can also happen when a publish callback completes early. Successive publishes share the same HTTP `code` header.

Publishing reuses connections by default to avoid a TCP and possible TLS handshake per message. With synchronous callbacks such as standalone or RabbitMQ, disable reuse to isolate each publish.

The built-in server uses the advertised URI path, with a separate literal local path override for proxy rewrites. Managed startup validates the route before registration. The form decoder validates percent-decoded UTF-8 before `serde_urlencoded`
can replace invalid bytes. For structured HTTP CloudEvents the decoder temporarily
maps declared media types to `application/json` or `application/octet-stream`
using the SDK's JSON rules. This keeps `application/json-seq` text as a string
and explicit Base64 as binary. With no declared type, only Base64 data gets
the temporary binary type. The decoder then restores the original media type,
including parameters, or leaves it absent. Native callbacks record four Runtime
headers (`eventmeshcluster`, `eventmeship`, `eventmeshenv`, `eventmeshidc`)
in the delivery context. The same names in the body remain business data.

The managed `HttpConsumer` binds its axum callback server before registration, then owns registration, heartbeat, and shutdown. Applications that host their own endpoint use `WebhookRegistration` and the public codec helpers `parse_push_body`, `PushMessageRequestBody::to_message`, and `WebhookReply`. `to_message` resolves the dialect from the HTTP headers and `extFields`; the built-in handler calls the same decoder. `WebhookHandler` and `WebhookState` in `src/transport/http/webhook.rs` are internal implementation details.

HTTP and gRPC webhook registration validate the whole batch and reject synchronous delivery. Runtime `WebhookPushRequest` puts only the CloudEvent data in `content`. Its `extFields` omit the protobuf top-level ID, source, type and spec version. For a gRPC CloudEvent, the decoder returns `Error::Unsupported` even if the payload happens to be another valid event. HTTP-origin callbacks carry structured CloudEvents JSON in `content` and use the regular decoder.

For native gRPC Protobuf, Runtime 1.12.0 converts serialized `Any` bytes to UTF-8 text before creating the form. The webhook decoder receives that text verbatim. It cannot recover replaced bytes or reliably detect a conversion by looking for `U+FFFD`, which can also occur in valid input.

The consumer owns the spawned server and heartbeat before awaiting registration, so dropping the startup future runs the same local cleanup as dropping an active consumer. The server holds a bound listener. A child cancellation token stops heartbeats during close while keeping the callback available until remote unregister finishes.

The Java CloudEvents Jackson binding recognizes only a subset of JSON media types. For other JSON types the HTTP encoder sends the normalized document as bytes, preserving the original label. CloudEvents 1.0 uses `data_base64` and 0.3 uses `datacontentencoding=base64`. This keeps quotes around JSON strings and avoids sending objects to a text decoder.

CloudEvent publishing serializes directly into a form with `producerGroup` and `content`, without constructing a native message or generating unused IDs. HTTP publish and subscription operations use code-header routing at `/`. The bodies are `application/x-www-form-urlencoded`, so sending them to a Runtime path-based handler can select an incompatible JSON model. Heartbeat retains `/eventmesh/heartbeat`. A background Tokio task tied to a `CancellationToken` schedules it at a fixed rate, first after 30 seconds and then every 30 seconds. Each handle sends at most one heartbeat at a time and reports terminal failures through its own `join()`.

`WebhookRegistration` stores one validated callback URL. The first valid `subscribe_all` uses the shared selector once, before sending SUBSCRIBE. This endpoint stays fixed for the lifetime of the handle, including failed attempts, cleanup retries and new subscriptions after `unsubscribe_all`. Publishers continue to select an endpoint per request. HTTP redirects return `Error::Http` to avoid replaying a POST at a different node.

The handle tracks at most one batch. `subscribe_all` compares the full set of topics and modes without depending on order. Repeated identical confirmed subscriptions are local no-ops. `unsubscribe_all` sends every stored topic for the handle's URL and keeps the managed listener and heartbeat task available for the next batch. Runtime can return success while stopping delivery when a second SUBSCRIBE refreshes a RocketMQ consumer. It can also remove a whole group on a single-topic unsubscribe.

Handles share no registration state. Applications that share a RocketMQ group across handles must select distinct Runtime nodes and use the same topics and modes. Otherwise the broker can assign queues to a node that never registered the topic.

A managed listener holds the fixed consumer group and reads a snapshot of the registration topics without waiting for the control lock. The snapshot becomes visible before SUBSCRIBE and is cleared on a definitive pre-registration failure or successful removal. An uncertain registration may still receive traffic. A standalone listener has no registration snapshot or group check.

A permanent heartbeat failure cancels the managed server. A regular close stops only the heartbeat first so the server remains available during unregister.

Axum runs connections and graceful shutdown signals on separate tasks. The serving future owns a drop guard for handler cancellation and wakes the signal task on drop. Graceful shutdown retains the guard until the server has drained. This also covers keep-alive connections on standalone servers.

Managed HTTP handlers observe a separate cancellation token for owner drop and failed startup. Axum may already have dispatched them on connection tasks. A failed registration cancels handlers before unregistering and joining the server, since a handler can depend on startup returning. Normal graceful shutdown lets these handlers finish. Axum extracts the body before the handler observes cancellation. Both shutdown paths can wait for unfinished body reads.

The built-in server enforces the byte limit on the encoded form during body extraction. An oversized request receives HTTP 413 without invoking the handler. The decoder parses `extFields` once for group validation, dialect selection and native metadata. Runtime's `AsyncHTTPPushRequest` writes the destination group to the outer form's `extFields.rsp0group`. The managed server requests redelivery on an explicit mismatch and accepts a missing group. CloudEvent decoding discards the outer form. A nested CloudEvent may retain a previous delivery's group.

Explicit `resubscribe` uses the original endpoint, callback URL and complete topic/mode set. The caller must know the registration has been lost. A heartbeat can succeed after a restart even when no subscription exists. If a recovery request definitively failed before applying the change, `NeedsResubscribe` permits another explicit recovery attempt. An uncertain outcome requires cleanup. Only confirmed batches receive heartbeats.

The handle marks the batch unconfirmed before awaiting a registration or removal.
The control lock prevents concurrent observers from acting during the request.
Success commits the change. A construction or connection failure before submission,
or a known rejection before registration, restores the previous batch state.
The endpoint selection persists. An interrupted request or uncertain response
leaves an unconfirmed batch. Runtime can report
subscribe error 19 after mutating the group. An unconfirmed batch retains its
topics, receives no heartbeats, and remains eligible for explicit cleanup.
If managed startup returns an error it attempts cleanup before dropping the handle.
Dropping startup midway can only guarantee local cancellation.

The cancellation token stops new registrations. One lock spans remote
registration operations, their local commits, and heartbeat requests.
`close()` acquires that lock to drain a submitted heartbeat before stopping
scheduling and unregistering. The request timeout bounds the wait for the
heartbeat. Cancelling an in-flight request cannot undo its remote side effects,
and a timeout can still leave remote acceptance uncertain. A later `close()`
can retry a failed unregister. Shutdown and close block new subscriptions.

## TCP connection lifecycle

The socket driver numbers consumer pushes in receive order within each generation. Once consumer shutdown cancels `stop_reconnect`, the driver skips new pushes before numbering or queueing them. This keeps the inbox from overflowing while the active handler finishes. Control frames and writes still use the original socket.

`TcpConsumer::drain()` snapshots the last position and waits on that generation's watch channel without holding the subscription lock. The receive loop advances the completed prefix after local reply and ACK writes. If a confirmed topic bypasses a deferred one, the prefix stops before the first remaining deferred push. The snapshot fixes the target position. It leaves scheduling unchanged so a pending subscription cannot stall confirmed topics. A later handler can therefore delay completion of an earlier deferred push. A separate completion count keeps the `unfinished` warning accurate in that case. Retiring the socket closes its watch channel, so a replacement can never complete an older wait.

Runtime retains the first subscription for a topic. The first subscription also determines delivery for other sessions in the same group. Changing modes requires every session to leave the topic. The consumer handles exact repeats and empty `unsubscribe_all` calls locally only when the current generation is ready. On reconnect LISTEN precedes the first SUBSCRIBE so Runtime can select the session before it starts consuming the topic. User subscription mutations cannot run on a socket that has completed only HELLO. Once a user subscription mutation is enqueued, a cancellation guard retires its socket on timeout, cancellation or rejection. Only a successful control status disarms the guard because the remote mutation may have partially succeeded. The consumer retains the last confirmed state for replay. Control RPCs issued during replay are bound to that generation. `Error::TcpReplay` records `TcpReplayOperation::Subscribe { topic }` or `TcpReplayOperation::Listen` and a boxed SDK error. When both the driver and the connection fail, `Error::Cleanup` preserves both results.

`tcp/message.rs` decodes business messages for request replies, consumer deliveries and producer pushes. It checks server status first because a rejected push can contain only a command, code and description. On success it checks the declared protocol before parsing the body. A missing or unknown protocol produces `Error::Protocol`. A CloudEvent received without the required feature produces `Error::Unsupported`. JSON errors retain their source in `Error::Codec`. Native field validation and unexpected body types produce `Error::InvalidMessage`.

The socket driver handles framing errors such as invalid magic bytes or a malformed header as connection failures. For a correlated `RESPONSE_TO_CLIENT`, the driver attempts the ACK directly. Waiting for its own outbound queue would deadlock. A failed ACK write retires the socket and the driver still hands the received frame to the waiting future. If the frame arrives before the deadline, the caller checks the server status and decodes the body. A body error fails only that request. A pushed message reaches the ACK step only after successful decoding and handling.

Runtime's `MessageAckProcessor` uses the current session, ACK command and original `seq`. Rust builds a fresh header with default status and empty properties for each `*_TO_CLIENT_ACK`, and sends zero body bytes. Java SDK 1.12 copies the body in `MessageUtils.getPackage`. Omitting it avoids retaining the raw delivery across a handler and keeps ACKs for near-limit deliveries within the 4 MiB frame limit. The control response to `SERVER_GOODBYE_REQUEST` retains the incoming frame.

Only `REQUEST_TO_CLIENT` captures reply metadata and invokes the request handler. Asynchronous pushes, broadcasts and unmatched producer responses use the notification handler. A command with no matching callback on the active socket stops the consumer with `Error::Unsupported` and no ACK. Reconnecting would replay the same subscriptions with the same callbacks.

`tcp/delivery.rs` owns request metadata inheritance and handler dispatch. `tcp/message.rs` encodes outgoing messages and replies. Before handing a request to the handler it retains only reply metadata, avoiding a copy of the payload. Its `catch_unwind` boundary covers handler future construction and polling. Decoding, handler and socket write failures trigger session recovery. Handler panics follow the handler failure path. Validation and frame encoding errors after a successful handler terminate the consumer with the original error. Neither frame is sent if preparation of the reply or ACK fails. The SDK cannot restore application state. The producer owns its response task through `BackgroundTask`.

`DeliveryFailure` distinguishes inbound decoding from later processing. If recovery is disabled or exhausted, `join()` retains the original decoding error or an explicit `Error::Handler` and its source. A handler returning its own `Error::Codec` follows the ordinary handler failure path. The previous failure and backoff reset when the role is ready. Producers need HELLO. Consumers need a successful LISTEN and every confirmed subscription restored. The socket driver records the last successful control response before reading another frame, so an immediate EOF counts against the correct reconnect budget.

`on_socket_exit` selects a terminal result or a reconnect attempt. A shutdown can interrupt a pending recovery, but cannot erase a terminal failure already recorded on the socket. If shutdown has retired the only socket before the role can report a failure with reconnect disabled, the role retains it for `join()`.

The constructor hands the inbox directly to its single receiver. Consumer construction also takes the reconnect watch. A producer chooses its optional push handler at construction. `ConnectionSupervisor` owns the validated `TcpConfig`, HELLO identity, reconnect notifications and shared lifecycle state. `DriverChannels` keeps the outgoing queue, pending cancellation receiver and inbound sender across reconnects. Each `SocketDriver` owns one socket, its generation and its cancellation token. It borrows the channels, configuration and pending RPC dispatcher until that socket exits. The connection applies the configured control timeout to LISTEN and subscription operations, including replay on a specific generation.

Each socket has a child cancellation token, so delivery recovery interrupts even a blocked write and drops the old socket before reconnect backoff. The configured reconnect policy applies to both I/O failures and failed deliveries. A watch channel retains the latest connected generation, allowing the consumer to ignore a stale reconnect notification while recovering. A separate task sends LISTEN and replays confirmed subscriptions under the same control lock as user changes. A watch channel identifies topics awaiting confirmation. The receive loop reads only `topic` or `subject` to defer early pushes in a bounded queue. It preserves order within each topic while continuing to dispatch confirmed topics. An unsubscribe affects all topics. Shutdown interrupts replay, including lock acquisition. Disabled or exhausted reconnect closes the channels and ends the role. If the socket closes during replay, the supervisor continues recovery or reports the original failure. If a subscription or LISTEN replay is rejected or times out, the consumer stops and `join()` reports `Error::TcpReplay`. Consumer shutdown cancels the reconnect token immediately, interrupting backoff or a pending HELLO. The current socket has its own token so the handler can finish its reply and ACK before the receive loop shuts down the connection. Full connection shutdown cancels both tokens. Runtime/storage policy still determines whether an unacknowledged message is redelivered.

Inbound packages carry their socket generation. Dispatch checks it before invoking
the handler and again after completion; reply/ACK enqueue rechecks it under the
same lifecycle lock used by supervisor teardown and outbound draining. Replay
RPCs also require their original generation. This prevents queued work or a
handler suspended across reconnect from writing into a replacement socket.
Between socket drivers the supervisor drains the bounded inbound queue while
the sole sender is idle. The role locks the receiver only during polling, so a
blocked handler cannot retain an entire queue of stale frames across reconnect.
No drain runs after the replacement socket starts, preserving early pushes
during replay. The socket driver answers SERVER_GOODBYE and
handles REDIRECT before passing business frames to the role. A redirect terminates
the supervisor with `Error::TcpRedirect { ip, port }` even if EOF follows immediately. The consumer
and producer retain the supervisor outcome until `join()` has completed all waits.
Failure details from an old socket cannot replace a later terminal reason.

Producer push handlers observe both explicit shutdown and closure of the outbound
channel. The supervisor owns the receiver across reconnects. Its final exit
cancels a blocked handler so `join()` can return the connection error.

Caller-supplied requests and broadcasts enter the outbound queue as
`EncodedFrame` values. Size checks and serialization finish before registering
pending RPCs. Local failures affect only that operation. A socket write failure
still tears down the generation. An invalid handler reply prevents the ACK. The optional content check measures native text and compact CloudEvent JSON data in UTF-16 code units. Exceeding the configured limit on a handler reply is terminal because reconnecting cannot make that reply fit.

With `with_serialized_publish(true)` a producer uses a single semaphore permit per socket generation. Retiring the socket closes its semaphore and wakes queued callers. After HELLO a new semaphore lets the producer publish even if a previous caller has yet to read its ACK. Waiting for the permit, the outbound queue and the ACK share the request deadline. Broadcast, request/reply and other connections remain independent. Runtime 1.12.0 can misroute ACKs under concurrent load. Before interpreting a publish ACK status, the producer checks each usable top-level identity field. The native event ID must match the correlated frame sequence. For CloudEvents both `source` and `id` must match when present. Peers that omit the identity retain header-only correlation. A mismatch or timeout leaves delivery uncertain and never triggers an automatic resend.

Pending RPCs are matched by socket generation, expected response command and sequence. New sequences are UUIDs because Runtime also uses them as CloudEvent IDs for native messages. Duplicate registrations fail before writing. Cancellation must refer to the same pending operation. Unmatched ACKs and late rejections are discarded before the inbound queue. The outbound limit includes both 4-byte length fields, which the wire length value excludes.

The consumer waits for the optional reply and then the ACK to flush on the same socket under one control timeout. Failed writes during shutdown reach `join()`. TCP CloudEvent requests encode integer TTL as a decimal string for Runtime `SessionSender` without mutating the caller's event. A new CloudEvent reply with no subject inherits the current request topic. Missing data, an empty subject, invalid JSON or an out-of-range integer extension fails encoding before the ACK. The Runtime does not confirm successful business processing of the reply.

Downstream, Runtime `DownStreamMsgContext` looks up uppercase `TTL`, while EventMesh messages carry lowercase `ttl`. The default expiry is 3 seconds. The periodic cleaner can acknowledge and remove the entry before a failed handler disconnects. Sending a longer TTL does not extend this redelivery window on the affected Runtime.

Broadcasts use a driver completion channel to await `Framed::send`, including its socket flush, without waiting for a server ACK. Queue reservation and completion share one control-timeout deadline. A cancelled broadcast still waiting in the outbound queue is skipped; a write already in progress may have reached the server.

Each socket tracks one heartbeat by sequence number. Its control timeout starts after the write. A matched success clears the missed count. A matched rejection or two consecutive timeouts retire the socket. Late or unrelated responses are ignored. If reconnect is disabled or exhausted, `join()` reports the original heartbeat failure.

On the last socket, `IoExitReason::IoError` carries the original I/O, framing or write timeout error into `join()`. A queued write also reports the error to its sender, preserving the OS code when available. The supervisor discards this socket error when starting another attempt. If connect or HELLO fails on the last retry, `Error::TcpReconnect` retains that error as its source. Earlier delivery or heartbeat failures take precedence in both cases. The SDK uses `Error::TcpReplay` for a rejected or timed-out LISTEN or SUBSCRIBE after HELLO.

The driver checks socket cancellation before each iteration. It polls the outbound queue, incoming frames, pending cancellations and heartbeat fairly so a continuous stream of writes cannot monopolize the loop.
