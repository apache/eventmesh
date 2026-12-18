# Apache EventMesh Rust SDK

`eventmesh` is the Rust SDK for [Apache EventMesh](https://eventmesh.apache.org). It provides separate, feature-gated gRPC, HTTP, and TCP clients over a shared message and configuration API.

## Requirements

- Rust 1.89.0 or newer. See the [migration guide](MIGRATION.md#1-先调整工具链和-cargo-features) for existing projects.
- `protoc` 3.15 or newer when enabling `grpc` (including `full` or `e2e`)
- A compatible EventMesh runtime for network operations. The [transport guide](#transport-guide) covers limitations observed on the 1.12.0 release and upstream `master` at `da665d1d3`.

## Features

The default feature set is empty. Enable the transports your application uses. `full` is convenient for local verification.

Enable Tokio's `rt-multi-thread` in your application for the default `#[tokio::main]` runtime, or use the `current_thread` flavor. Add `signal` if your application handles Ctrl-C.

| Feature | Provides |
| --- | --- |
| `grpc` | `GrpcChannel`, producer, stream consumer, and webhook registration |
| `http-client` | `HttpClient`, producer, external webhook registration, and framework-independent webhook codec helpers |
| `http-server` | `http-client` plus the managed axum callback server |
| `http` | Convenience aggregate of `http-client` and `http-server` |
| `tcp` | `TcpClient`, connected producer/consumer, broadcast, and reconnect |
| `cloud_events` | `Message::CloudEvent(cloudevents::Event)` support. Use `cloudevents-sdk = "0.9"` to build events in your application. |
| `full` | All transports and CloudEvents support |
| `e2e` | Live-runtime integration tests; implies all runtime features |
| `interop_e2e` | Bidirectional Rust/Java gRPC, HTTP, and TCP tests using the release or [checkout Java SDK](CONTRIBUTING.md#end-to-end-tests). Implies `e2e` |

```toml
[dependencies]
eventmesh = { version = "2", features = ["grpc"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

To test a checkout before upgrading a registry dependency, use `eventmesh = { path = "../eventmesh/eventmesh-sdks/eventmesh-sdk-rust", features = ["grpc"] }` instead. Adjust the path relative to your application's `Cargo.toml`. See the [migration guide](MIGRATION.md) for version and rollout checks.

## Quick start

All transports share `Message`, `EventMeshMessage` and `Subscription`. Pass the group name directly when creating a producer, consumer or webhook registration. For a gRPC stream, use `GrpcConsumerOptions::new(group)` to configure dispatch and replies. gRPC roles share a `GrpcChannel`. HTTP and TCP roles are created through their transport clients.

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

Pass an `EventMeshMessage`, a `Message` or, with `cloud_events` enabled, a `cloudevents::Event` directly to the producer. The same applies to `broadcast` and `request_reply` on transports that support them. Handlers receive a `Message` so they can inspect the actual dialect.

Choose the callback by the kind of work your consumer handles. Async functions and closures implement the corresponding trait automatically. For a closure, annotate the parameter as in `|message: Message| async move { log(message).await }`.

| Subscriptions | Callback | `GrpcStreamConsumer` | `TcpClient` |
| --- | --- | --- | --- |
| Notifications | `NotificationHandler` returns `Result<()>` | `open` | `consumer` |
| Requests | `RequestHandler` returns `Result<Message>` | `open_requests` | `request_consumer` |
| Both | gRPC takes one callback returning `Result<Option<Message>>`. TCP takes both callbacks above. | `open_mixed` | `consumer_with_requests` |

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

The gRPC `open` and `open_requests` methods each use one handler for every message, regardless of the subscription's delivery type. Reserve `open_requests` for request-only topics. On TCP, use `Async` (the default) for notifications and `Sync` for requests. Single-purpose TCP consumers reject incompatible subscriptions with `Error::Unsupported`. A request handler can return a fresh message. The SDK restores routing from the current request. Return `Err(_)` to report application failure.

See the runnable transport-specific consumer programs in [examples/README.md](examples/README.md).

## Transport guide

| Transport | Client | Consumer model | Notable operations |
| --- | --- | --- | --- |
| gRPC | `GrpcChannel` | `GrpcStreamConsumer` dispatches stream deliveries to the selected callbacks | batch publish, request/reply, stream subscriptions with the limitations below |
| HTTP | `HttpClient` | `consumer` binds and runs an axum callback server; `webhook_registration` supports application-owned endpoints | publish, weighted endpoint selection |
| TCP | `TcpClient` | `TcpConsumer` dispatches by frame command | broadcast, request/reply, automatic reconnect |

### Changing transports with a backlog

Runtime 1.12.0 uses the stored `protocoldesc` to convert a message for delivery. A successful publish does not guarantee that a consumer on another transport can read it. The table covers direct delivery of native messages and CloudEvents that meet the destination's [payload requirements](#message-types-and-metadata). The two webhook columns refer to the protocol used to register the callback.

| Published via | HTTP webhook | gRPC stream | gRPC webhook | TCP consumer |
| --- | --- | --- | --- | --- |
| HTTP (`http`) | Both | Unsupported | Unsupported | Unsupported |
| gRPC (`grpc-cloud-event`) | Unsupported | Both | [Native text](#grpc-streams-and-webhooks) | Unsupported |
| TCP (`tcp`) | Unsupported | Unsupported | Unsupported | Both |

For example, Runtime can fail to convert TCP records before a gRPC stream receives them. Keep a TCP reader for the old topic until the backlog, retries and dead letters are handled. To move records, [republish through the destination transport](tests/e2e/tcp_subscribe.rs) to a new topic, preserve stable business IDs and verify them at the new consumer. Test both directions before switching or rolling back.

### HTTP publishing

**Set `datacontenttype` before publishing binary CloudEvents over HTTP.** Use the actual media type or `.data("application/octet-stream", bytes)` for opaque bytes. The SDK leaves a missing type unset. For both CloudEvents 0.3 and 1.0, Runtime 1.12 can treat untyped bytes as JSON when generating a callback. A successful publish of `b"42"` can deliver a JSON number, while `b"abc"` can produce invalid JSON and trigger retries.

When forwarding a CloudEvent received over gRPC, fill in the type only for untyped binary data.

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

Producers created from the same `HttpClient` or its clones share a connection pool by default. Each HTTP subscribe, unsubscribe and heartbeat request opens a fresh connection to the registration's selected node.

**For synchronous storage callbacks, use `HttpConfig::new(endpoint).with_publish_connection_reuse(false)`.** Runtime 1.12.0 can send two responses to one publish when a callback completes before the request processor returns. This can happen with standalone storage and RabbitMQ. On a reused connection, the next publish can then appear to succeed even if Runtime rejects it. Disabling reuse opens a new connection for each publish, adding TCP and any TLS handshake costs. If you use a proxy, check its connection reuse policy toward Runtime separately.

When a 2xx response includes a `code` header, it must match the request command. A mismatch returns `Error::Protocol` and leaves the outcome uncertain. This check cannot distinguish two publishes.

Runtime responses must contain an integer `retCode` in the signed 32-bit range. Invalid JSON returns `Error::Codec`. A valid JSON response with an invalid envelope or status returns `Error::Protocol`. An explicit nonzero status returns `Error::Server`.

An HTTP publish returning `Error::Server { code: 15, .. }` has an uncertain outcome. Java Runtime can retry the broker send once after ten seconds. Before the first attempt, set stable `unique_id` and `biz_seq_no` values (CloudEvent extensions `uniqueid` and `bizseqno`). Reuse them on application retries and deduplicate on the consumer. The SDK generates missing IDs separately for each publish.

### HTTP callbacks and registration

`HttpClient::consumer` (requires `http-server` or `http`) binds its callback socket before registration and owns the server, heartbeat and registration lifecycle. Managed HTTP callbacks implement `webhook::NotificationHandler`. Pass a closure such as `|message: Message| async move { log(message).await }`. The return type is `Result<()>` because HTTP callbacks cannot send a business reply. An error requests redelivery. Register distinct topics with asynchronous delivery. A startup error triggers a cleanup attempt if registration might have taken effect. Cancelling the startup future stops local work only.

For both HTTP and gRPC registrations, advertise an absolute HTTP(S) URL with a reachable host and a valid port (1–65535 if specified). A server may bind to `0.0.0.0` or `[::]`, but its advertised address must identify a host. Java can reject a malformed path such as `/cb%zz` at delivery time.

**Use the path Runtime will actually request.** Percent-encode non-ASCII and reserved characters within path segments and avoid repeated slashes. Runtime 1.12 sends `/回调` as `/%E5%9B%9E%E8%B0%83` and `/orders//events` as `/orders/events`. The built-in server matches the path literally, so registration can succeed while callbacks return 404.

The built-in server listens on `/eventmesh/callback` by default. Setting `with_advertise_url("https://example.org/orders")` also selects `/orders` locally. If a proxy rewrites that path, use `with_local_path("/internal/orders")` on `WebhookOptions` or `WebhookServer` to match its local target. Only the local path is served. Query parameters stay in the registered URL.

For an application-owned endpoint, create a handle with `client.webhook_registration(group, webhook_url)?` and call `registration.subscribe_all(items).await?`. The handle validates and stores the callback URL at creation. Read it with `registration.webhook_url()`. The `http-client` feature provides `eventmesh::http::codec::{parse_push_body, WebhookReply}` without axum. Decode deliveries with `parse_push_body(body)?.to_message(&headers)?`, passing the request's `http::HeaderMap`. See the [custom webhook example](examples/http/consumer_custom.rs).

**To retry cleanup after a failed startup**, keep the registration handle yourself. If managed startup and its cleanup both fail, `HttpClient::consumer` returns `Error::Cleanup` without a handle. With `http-server`, you can still use the built-in server.

1. Bind a standalone `WebhookServer` and call `client.webhook_registration(group, server.url())?` with its resolved URL.
2. Run the server while calling `registration.subscribe_all(items)`. Keep the handle outside any timeout or cancellation around that call.
3. Even if registration fails, call `registration.close().await`. Retry failed removal on the same handle while you still own the group. Shut down the server separately.

See the [standalone server example](src/transport/http/server.rs) for the shutdown sequence. Keep serving through registration and removal. Dropping the serving future cancels pending callbacks and prevents new dispatch on keep-alive connections. For a graceful drain, trigger the shutdown signal and keep awaiting the server.

The decoder rejects invalid UTF-8 in percent-encoded form fields before dispatch. HTTP CloudEvents retain the original media type of JSON data. For types such as `application/merge-patch+json` that Runtime 1.12 treats as text, the SDK sends the complete JSON document as Base64. Native callbacks expose the Runtime headers `eventmeshcluster`, `eventmeship`, `eventmeshenv` and `eventmeshidc` through `DeliveryContext::attribute`. Same-named body properties remain in `properties()`.

The built-in server limits the complete form-encoded body to 2 MiB by default. A request above the limit receives HTTP 413 before handler dispatch. Percent encoding can triple the size of UTF-8 input. Include form fields and metadata when setting `WebhookOptions::with_max_body_bytes` for a managed consumer or `WebhookServer::with_max_body_bytes` for a separately bound server.

**One HTTP consumer or registration handle owns one callback URL and one Runtime endpoint.** The first valid subscription selects a node through the client's load balancer. The handle keeps that endpoint even if the request fails or you unsubscribe and register again. Heartbeats and cleanup use the same endpoint. HTTP publishes still select a node per request. Use the final Runtime address and configure session affinity behind a proxy. Redirects return `Error::Http`.

Create a separate handle for each callback URL. Each has its own heartbeat and shutdown. Prefer a dedicated consumer group per handle. If several handles share a RocketMQ group, target a different Runtime node with `HttpConfig::new(endpoint)` for each and supply the same complete set of topics and modes. Handles do not coordinate node selection or check each other's subscriptions. Registering the same group twice on one node can stop delivery, and inconsistent subscriptions across nodes can miss messages.

Register all topics in one batch. The same operations apply to `HttpConsumer` and `WebhookRegistration`.

- Repeating `subscribe_all(items)` with the same confirmed topics and modes succeeds locally in any order. A subset, an addition or a mode change returns `Error::Unsupported`.
- To change topics, call `unsubscribe_all().await?` followed by `subscribe_all(items).await?`. The managed server stays bound, but delivery can pause between calls. Runtime can remove an entire group on a single-topic unsubscribe.
- After confirming that the Runtime lost the registration, call `resubscribe().await?` to restore the batch on the original node. Heartbeats alone cannot restore a subscription. Periodic resubscription can interrupt a healthy group.
- If a registration or removal times out, is cancelled in flight, or receives an ambiguous response, the handle keeps the batch and pauses heartbeats. Registration attempts return `Error::Unsupported` until cleanup. Retry `unsubscribe_all().await` or call `close().await`. The Runtime may still process a delayed registration after acknowledging the removal.
- Call `close().await` on each handle to unregister and stop local tasks, including after a failed registration attempt. Retry failed unregisters with another `close()`.

A managed consumer accepts callbacks for the requested topics as soon as registration starts. Before invoking the handler it returns RETRY for an unsubscribed topic, a mismatch between the form topic and CloudEvent subject, or an explicit `extFields.rsp0group` in the callback form that differs from the registered group. A missing group is accepted for compatibility. The group check is a routing check and provides no authentication.

Give each standalone `WebhookServer` registration a dedicated URL. The server skips these checks and passes only `Message` to the handler. For CloudEvents the outer form's topic and group are lost, and the event's own `rsp0group` can refer to a previous delivery. For automatic checks use `HttpClient::consumer`. To implement your own checks, host the endpoint, call `parse_push_body` and inspect `push.topic` and `rsp0group` in the JSON string `push.extfields` before calling `push.to_message(&headers)`.

If registration fails, the SDK cancels pending handlers before cleanup and returns RETRY where the connection allows it. Successful unsubscribe lets already dispatched handlers finish.

HTTP registration handles check for confirmed subscriptions every 30 seconds, starting 30 seconds after creation. A permanent heartbeat rejection such as an ACL error stops the heartbeat and the managed callback server. `join().await` reports the error. Call `close().await` to unregister. Timeouts, network errors and overload allow another heartbeat.

Use `close().await` to drain managed callbacks. During both normal close and startup cleanup, axum waits for active connections, including incomplete request bodies. The HTTP client's outbound timeout does not bound this wait. For a read deadline, configure the reverse proxy or host the endpoint yourself. Dropping the consumer signals cancellation of pending handler futures. It cannot undo completed work, stop tasks spawned by the application, or unregister remotely.

The native HTTP form can encode an empty body, but RocketMQ rejects it. A native webhook may omit `data_content_type()` even when sent. Runtime 1.12 with RocketMQ forwards only the CloudEvent extensions in `extFields`, omitting the standard media type.

### TCP delivery

Runtime 1.12.0 can misroute ACKs during concurrent TCP publishes. Before accepting success or rejection, `publish()` checks the identity fields echoed by the ACK. A native event ID must match the frame sequence. A CloudEvent must match each available field of the `(source, id)` pair. Mismatched or duplicate identity fields return `Error::Protocol`. ACKs with no usable identity still rely on the frame sequence. A mismatch or timeout leaves delivery uncertain. Check your deduplication key before retrying. The SDK never resends automatically.

TCP publishes are concurrent by default. `TcpConfig::with_serialized_publish(true)` lets a producer wait for each ACK before starting the next publish on the same socket. The request timeout includes queueing. A disconnect wakes calls waiting for their turn with `Error::ChannelClosed`. They never move to the new socket. Other clients and late ACKs can still interfere.

On reconnect the consumer sends LISTEN, then restores confirmed subscriptions. A topic can receive messages as soon as its subscription succeeds. Adding a topic holds back its early deliveries while previously confirmed topics continue. Repeating a subscription succeeds locally only after the current socket finishes recovery. An operation that arrives before replay starts can return `Error::ChannelClosed`. Replay in progress serializes subscription changes. Call `unsubscribe_all()` before changing a topic's mode or delivery type. Broadcast subscriptions only support asynchronous delivery. If a queued subscribe or unsubscribe is rejected, times out or is cancelled, the SDK closes that session. A rejection returns `Error::Server` to the caller. Reconnect replays only confirmed subscriptions. An in-flight handler can already have performed work.

Runtime keeps the first mode and delivery type for a group and topic until the last session leaves that topic. Coordinate all instances before changing either setting, or switch to a new group after planning for offsets and duplicate deliveries.

`unsubscribe_all()` clears the session’s subscriptions. It succeeds locally if the session is ready and already has none. TCP `broadcast().await` waits for the local socket write. A subsequent `shutdown()` will not discard a completed broadcast from the SDK queue. Queueing and writing share the TCP control timeout. The SDK consumes Runtime broadcast ACKs without waiting for them.

TCP schedules its first heartbeat after one interval (30 seconds by default). Set the interval with `TcpConfig::with_heartbeat_interval`. A rejected heartbeat or two consecutive heartbeat timeouts trigger the configured reconnect policy. Use `ReconnectPolicy::default().with_max_retries(0)` to disable reconnects. Each probe uses the control timeout. A successful response resets the count. A producer resets its retry budget after HELLO. A consumer resets it only after LISTEN and all subscription replays succeed, so repeated disconnects during replay count toward the same limit. A rejection or timeout during subscription replay or LISTEN ends the consumer with `Error::TcpReplay`, including the original error and a `TcpReplayOperation` of `Subscribe { topic }` or `Listen`.

A publish, broadcast or request that exceeds the TCP frame limit (4 MiB including protocol overhead) returns `Error::InvalidArgument` locally. The connection and other pending calls remain usable. A server redirect ends the session. The role constructor reports `Error::TcpRedirect { ip, port }` during HELLO or the consumer's initial LISTEN. Later redirects reach `join()`. The SDK does not follow redirects automatically.

Runtime also checks `eventMesh.server.maxEventSize` in UTF-16 code units. The bundled configuration uses 1000. An oversized reply can cause a requester timeout even after a successful local write and ACK. Set `TcpConfig::with_max_event_size(1000)` to match that deployment. The optional check rejects oversized sends with `Error::InvalidArgument`. An oversized handler reply stops the consumer without a reply or ACK and returns that error through `join()`. JSON data is measured after normalization, including quotes around JSON strings. Leave room for differences in Java number formatting. A local check cannot confirm Runtime acceptance.

TCP prepares the entire reply and ACK before writing either frame. A zero-byte native reply, an invalid CloudEvent or a frame exceeding 4 MiB stops the consumer without sending either frame. `join()` returns the validation or encoding error. Whitespace-only native replies with at least one byte are allowed. A handler that returns `Err` still follows the configured session recovery policy.

**TCP requests have two timeouts.** Runtime 1.12.0 gives the broker request 3 seconds by default. Set the message `ttl` in milliseconds to change it. The SDK waits locally for 20 seconds by default. `request_reply_with_timeout` changes only this local wait. The [request/reply example](examples/tcp/request_reply.rs) allows 15 seconds for the broker and 20 seconds locally.

TCP `request_reply()` reports decoding errors directly. `Error::Protocol` indicates a missing or unsupported `protocoltype`. A CloudEvent received without the `cloud_events` feature yields `Error::Unsupported`. `Error::Codec` retains the JSON deserializer error. An unexpected body or an invalid native field such as `ttl` yields `Error::InvalidMessage`.

The driver attempts to acknowledge a matched reply before body decoding. An ACK write failure closes that socket. The caller can still receive the reply within its original deadline. For consumer and publisher pushes, a decoding failure skips both the handler and the ACK and triggers session recovery. If reconnect is disabled or attempts run out, `join()` returns the original decoding error. Successful recovery clears it. A corrupt frame header remains a connection failure.

Rust sends header-only TCP delivery ACKs (`*_TO_CLIENT_ACK`) with the ACK command and original `seq`. Java SDK 1.12 echoes the delivery body. Runtime 1.12 accepts both forms. Custom proxies should correlate by session, command and sequence. Business replies (`RESPONSE_TO_SERVER`) still carry the reply payload.

If Runtime explicitly rejects a `RESPONSE_TO_SERVER` frame, the SDK logs a warning with the reply frame's sequence, status code and description. The original delivery may already be acknowledged. Runtime sends no success receipt for a business reply, and the SDK does not retry it.

The SDK checks a pushed frame's status before decoding its body. A rejected push follows the same recovery path and preserves the server code and description in `Error::Server`, even for an empty frame.

Only `REQUEST_TO_CLIENT` invokes a request handler. Async pushes, broadcasts and unmatched successful responses received by `producer_with_handler` use a `NotificationHandler`. Matched replies go to the requesting future. Late `RESPONSE_TO_CLIENT` errors are discarded. TCP CloudEvents require data and a nonblank subject. A fresh reply may omit the subject to inherit it from the current request.

An in-flight producer push handler can continue during reconnect. Explicit shutdown or a terminal connection failure cancels it without an ACK. Await `TcpProducer::join()` to observe the terminal error, including a redirect or exhausted retries.

Coordinate delivery types across Java and Rust consumers in the same group. Runtime keeps the first subscription's settings for a topic. If the peer sends a command the consumer has no callback for, the consumer stops without an ACK or reconnect. `join()` reports `Error::Unsupported`.

**To finish queued work before switching topics or stopping**, call `unsubscribe_all().await?` and then `drain().await?`. A push queued during unsubscribe can start its handler after unsubscribe returns. A drain waits for the current socket's deliveries accepted by the SDK at the time of the snapshot, including deferred pushes, the running handler and local reply and ACK writes. See the [TCP consumer example](examples/tcp/consumer.rs).

You can also call `drain()` while subscribed. The snapshot fixes which deliveries must finish. A later push on a confirmed topic can run ahead of a delivery awaiting subscription confirmation. Because handlers run serially, that later handler can delay the drain.

The SDK imposes no handler timeout. Cancelling the wait leaves delivery running. Never await it from the same consumer's handler. An unready socket, shutdown or disconnect before the snapshot finishes returns `Error::ChannelClosed`. If the socket has already been replaced between unsubscribe and drain, the new drain covers only the replacement. Runtime can still send late pushes.

TCP consumer `shutdown()` discards queued work and ignores new pushes without ACKs. It interrupts reconnect backoff and stops any in-progress reconnect handshake. The consumer lets an in-flight handler finish and waits for the reply (if any) and ACK to be written to the original socket. Both writes share the control timeout. A failure during shutdown surfaces through `join()`. Successful local writes do not establish remote receipt. On an idle socket the driver allows up to 100 ms (or the shorter control timeout) to write GOODBYE during shutdown. It does not wait for a GOODBYE response.

TCP consumers and publisher push handlers treat unwinding handler panics and returned errors alike: they log the failure, send no reply or ACK for that delivery, and close its failed session. With reconnect enabled, they reconnect using the configured backoff and retry limit. Consumers re-issue LISTEN and restore confirmed subscriptions. Every delivery is bound to its socket generation. Buffered old deliveries and results of handlers that outlive that socket cannot send ACKs or replies on a replacement session; late failures also leave a healthy replacement session intact. Disabled or exhausted reconnect stops the role; a rejected subscription replay or LISTEN stops the consumer. `TcpProducer::join()` reports terminal socket/handler failures, including after `shutdown()`. Redelivery depends on the Runtime and storage backend, including subscription mode, available sessions, and TTL. The SDK does not restore handler-owned state after a panic, and `panic = "abort"` cannot be caught.

**A longer TTL cannot guarantee TCP redelivery.** Runtime can acknowledge an outstanding delivery after its 3-second default, including time spent waiting behind earlier handlers. TCP processes one delivery at a time per consumer. Overflow of the 256-frame socket inbox closes the connection and triggers the configured recovery policy. The SDK logs `unfinished` when a socket retires with incomplete deliveries. Use idempotent processing and an application-level recovery mechanism if a missed retry is unacceptable.

### Role lifecycle

Keep the returned handle alive for as long as the role should run. The compiler warns if you discard a consumer, webhook registration, webhook server or TCP producer immediately after creation.

All consumers and `TcpProducer` use the same local lifecycle contract. `shutdown()` signals background work to stop. `join().await` waits for it and reports task or transport failures. Cancelling the wait keeps pending results available for another `join()`. Dropping the handle aborts unfinished tasks.

**Choose one task to collect the result.** Only the first completed `join()` receives the terminal result, including a join inside `close()`. Other concurrent or later joins return `Ok(())` even if that first call reported a failure.

Managed HTTP consumers and both HTTP and gRPC webhook registrations provide `close().await`, which drains a submitted heartbeat, stops further scheduling, attempts remote cleanup and joins local work. After a completed `join()`, `close()` reports only its cleanup result. Preserve the earlier result with `combine_cleanup_results(result, handle.close().await)`. Retry failed unregisters with another `close()`. Remove any remaining unconfirmed gRPC webhook registrations explicitly with `unsubscribe`.

### gRPC streams and webhooks

The default receive limit is 8 MiB per protobuf message, including Runtime and broker metadata. Use `GrpcConfig::with_max_decoding_message_size(bytes)` to tune it for all responses on a channel. Allow space beyond the largest published body. An oversized delivery ends the stream before the handler runs and `join()` reports `Error::Grpc` with code 11. Changing the receive limit leaves server and broker limits unchanged.

As in the Java SDK, gRPC consumers schedule the first heartbeat after 10 seconds and subsequent heartbeats every 30 seconds by default. Ticks with no active subscriptions skip the RPC. Set `GrpcConfig::with_heartbeat_interval` before connecting to change the period for both roles. A period shorter than 10 seconds also advances the first tick. Leave room for scheduling and network delays below Runtime's session expiry (`eventMesh.server.session.expiredInMills`, default 60000 ms).

Java publishers and the Runtime provide no reliable per-delivery request flag on a gRPC stream. Even a single asynchronous subscription can receive both requests and notifications. For mixed traffic, agree on a topic or business field with the publishers and pass one async function to `GrpcStreamConsumer::open_mixed(channel, options, subscriptions, handler)`. The handler can parse the payload once, perform the work and return `Ok(Some(reply))` to send a reply or `Ok(None)` to finish without one. Returning `None` for a request can leave the caller waiting until timeout.

`Err(error)` ends the stream and surfaces through `join()`. A gRPC stream has no per-message handler ACK. Runtime can commit delivery before the handler finishes, so a handler error does not guarantee a retry.

On Runtime 1.12.0 with RocketMQ, a new producer group that publishes and immediately requests on the same topic can time out while the broker is still missing its reply channel. For this startup pattern use separate producer groups for publishing and requesting. They can share a `GrpcChannel`.

Create each `GrpcChannel` inside the Tokio runtime that will drive it. The ten-second connection timeout includes DNS resolution. Clone that
channel to share one multiplexed HTTP/2 connection among producers and consumers
in the same runtime. If an application uses another Tokio runtime, call
`GrpcChannel::connect` again from that runtime instead of carrying over an
existing channel. Both current-thread and multi-thread Tokio runtimes are supported;
keep the owning runtime running to drive the channel and consumer tasks. Opening
a subscription stream waits up to 15 seconds for response headers; this timeout
does not limit the lifetime of an established stream.

**Use distinct identities for independent streams on the same group and topic.** Runtime identifies a subscriber by IP and PID. Opening or extending another stream for the same group and topic on a cloned or shared channel returns `Error::Unsupported`, even across delivery modes. Separate connections cannot detect conflicts. Reusing the default identity on a new connection can silently replace an existing subscriber.

- To run simultaneous broadcast subscribers, use separate connections with distinct `Identity::with_process_id` or `Identity::with_ip` settings. Give streams and webhooks different groups on the same topic.
- **Keep one delivery mode per group and topic.** Each Runtime 1.12 node uses the first registration's mode. A `Broadcast` subscriber joining a `Cluster` group can register successfully and receive only a share of the messages. To change modes, remove all subscribers for that group and topic first, or use a new group and plan its starting offsets.
- **Check the IDC before relying on gRPC broadcast.** For streams and webhooks, Runtime 1.12 broadcasts to subscribers matching its own IDC. Only when none match does it include all IDCs. The bundled Runtime uses `DEFAULT` and both Java and Rust clients default to `default`. Matching is case-sensitive. Coordinate `Identity::with_idc` across the group before changing one client. Use separate groups when each IDC needs an independent copy.
- To replace a stream, wait for any pending unsubscribe and then await `join()`. An in-flight unsubscribe keeps its topics reserved even after local shutdown. A cancelled or timed-out removal may still take effect on Runtime. Verify delivery after reopening.

When a slow handler stops a stream from reading, HTTP/2 connection flow control can delay unrelated publish responses on the same channel. For bursty consumers or tight publish deadlines, call `GrpcChannel::connect(config.clone()).await?` for the producer and `GrpcChannel::connect(config).await?` separately for the consumer. Load-test with your peak payload sizes and handler latency.

- **Subscription acceptance is asynchronous.** `open()` waits for response headers and `subscribe()` queues a request. A subscription or reply rejection received by the driver ends the stream and surfaces through `join()` as `Error::Server`. A rejection never reaches the handler as a new delivery. The default serial driver checks each handler result before dispatching the next message.
- **Call `shutdown()` and await `join()` to finish replies.** Running handlers can finish without an SDK deadline. Each reply has up to the configured request timeout to enter the queue. If the stream has queued any replies, the SDK then closes the sending side and waits up to one more request timeout for Runtime to end the stream. A local handler or decoding failure also triggers this drain, with the original error preserved for `join()`. A closed or failed transport cannot flush pending replies. Stream completion does not guarantee broker delivery.
- **Shutdown stops new dispatch.** Runtime can advance the offset before a handler runs. If the driver skips business frames while draining replies, it emits one `tracing` warning with `group` and `skipped_deliveries`. This counts only frames read during that drain. Streams that never queued a reply skip the drain entirely. A successful `join()` or the absence of a warning cannot confirm that all in-flight messages were handled.
- **Watch `join()` for disconnection.** Unexpected remote EOF returns `Error::ChannelClosed`. Runtime 1.12.0 can close peers in the same group with the same topic and mode when one unsubscribes. Coordinate removal across instances. Open a new stream and subscribe again to recover. Verify actual delivery.
- **Stream unsubscribe removes all topics.** Runtime closes the shared stream when removing any topic. Call `unsubscribe_all().await`, wait for `join().await`, then open a new stream with the remaining topics. This interrupts delivery. Use separate consumers for independent lifecycles.

See [gRPC stream behavior](ARCHITECTURE.md#grpc-stream-subscription-limitations) for the corresponding Runtime and Java SDK paths.

Each time a gRPC webhook heartbeat returns code 30 (`CLIENT_RESUBSCRIBE`), the SDK replays active subscriptions by callback URL and emits a `tracing` warning with the fields `group` and `code`. The SDK tries each URL in turn. After a timeout or transient RPC error, it continues with the remaining URLs in the same round. Another replay requires a new status 30. A permanent error ends the heartbeat and reaches `join()`.

Before replacing a webhook instance, close the old registration. Runtime 1.12 can retain the old IP and PID for a reused URL, causing repeated replay requests even when registration succeeds. If the warnings persist, check group ownership, remove stale registrations with `close()`, then register again and verify delivery to the whole group.

Use `GrpcWebhookConsumer::close().await` to unregister confirmed subscriptions by callback URL and stop the heartbeat. You can retry failed removals with `close()`. Use `unsubscribe(items, url)` to remove selected webhook subscriptions while keeping the handle active. Use the original URL, mode and delivery type. Neither `shutdown()` nor dropping the handle unregisters remote subscriptions.

If a gRPC webhook registration times out, is cancelled in flight or could have partially succeeded, the handle reserves each new topic without sending heartbeats for it. While the handle is active you can retry with identical parameters, except after `Error::Server { code: 17, .. }`. This code can indicate a registration persisted before broker restart failed. Verify ownership, explicitly unsubscribe the affected unconfirmed topics with the original parameters, then register again and check delivery. An uncertain removal suspends heartbeats and prevents re-registration until cleanup succeeds.

After cleaning up confirmed registrations, `close()` reports unresolved topics in `Error::UnconfirmedSubscriptions`. It leaves these topics available for explicit `unsubscribe(items, url)` even after shutdown. Runtime 1.12 can remove other callbacks' heartbeat records for the same group, topic and mode. Verify group ownership before removing a registration. A delayed registration may still arrive after a successful unsubscribe.

**Check the entire consumer group after an uncertain webhook change.** Runtime restarts the group when registrations change. If registering or removing topic B fails with status 17 or 18, or the outcome is unknown, topic A may also stop receiving. Verify delivery to every expected topic and callback even after a successful retry or heartbeat.

Use distinct topics within a gRPC subscription batch. An active topic cannot change mode or delivery type. The same handle rejects a second URL for that topic with `Error::Unsupported`. Use a separate consumer group for each independent callback on the same topic. The Runtime can refresh only the first matching registration for one client identity. A Runtime rejection or invalid status during heartbeat or replay ends the consumer and reaches `join()`. Permanent gRPC failures such as `PermissionDenied`, `Unauthenticated` and `Unimplemented` also reach `join()`. Transient errors and timeouts allow another heartbeat at the next tick.

Both HTTP and gRPC webhook registration reject `DeliveryType::Sync` with `Error::Unsupported` before registering any topic. Use a gRPC stream or TCP for request/reply. A gRPC reply can have a different message type from the request. Match on the returned `Message` and enable `cloud_events` to receive CloudEvent replies.

On gRPC, an identified CloudEvent reply marked `submessagetype=subscription_reply` can carry business `statuscode` and `responsemessage` extensions. Set these explicitly on a new reply. Java may label plain text as `application/json`. If this marked reply contains invalid JSON text, the SDK preserves the label and returns `Data::String`. Ordinary CloudEvent JSON text must parse by default. For streams receiving mislabeled text from other senders, `GrpcConsumerOptions::with_json_text_fallback(true)` preserves malformed JSON text as `Data::String` with its original label. Valid JSON is still `Data::Json`. Choose the producer group for replies with `with_reply_producer_group("orders-replies")`. It defaults to `DefaultProducerGroup`.

Before forwarding or replying with mislabeled plain text, use `cloudevents::AttributesWriter` and call `event.set_datacontenttype(Some("text/plain"))`. All outgoing gRPC CloudEvents encoded as JSON text must contain valid JSON. Invalid text produces `Error::InvalidMessage` even with the stream fallback enabled. A handler returning an invalid reply ends its stream.

**gRPC CloudEvents cannot be decoded from webhook callbacks.** The Runtime sends the data without the required event attributes. The webhook decoder returns `Error::Unsupported` before the business handler runs. Use `GrpcStreamConsumer` to receive the full event. HTTP-published CloudEvents delivered to HTTP webhooks remain supported.

**Use gRPC webhooks for native text.** Runtime 1.12.0 converts native Protobuf `Any` bytes to a string before posting. It can replace invalid UTF-8, so the handler may receive altered text and acknowledge it successfully. Keep a [legacy reader](MIGRATION.md#原生-protobuf-切换步骤) for 1.9 Protobuf messages. For new binary traffic, send CloudEvents and use a gRPC stream.

Publish via gRPC for stream delivery. For HTTP or TCP topics, see [Changing transports with a backlog](#changing-transports-with-a-backlog).

### gRPC publishing

- Pass a nonempty collection or iterator of owned messages to `publish_batch`, for example `producer.publish_batch([first, second]).await?`. A batch must contain either all native messages or all CloudEvents. The SDK checks the dialect even for a collection of `Message` values.
- A `publish_batch` receipt confirms that Runtime accepted the batch. Individual broker writes can still fail asynchronously. Use `publish` per message when you need separate acknowledgements.
- When sending native JSON to a Java SDK 1.12 consumer, use `application/json`. Adding `; charset=utf-8` selects the binary field, which the Java native consumer reads as an empty string. The same applies to `application/octet-stream`. Use CloudEvents and a compatible consumer for arbitrary bytes.
- gRPC preserves CloudEvents 0.3 and 1.0 and their respective schema attributes. On ordinary publishes, express `ttl` as a decimal number of milliseconds. Java webhook timeout handling parses the value as a signed 64-bit integer. For CloudEvent request/reply, an explicit `ttl` must be an integer or a decimal integer string in `1..=2147483647` milliseconds. The caller's RPC deadline is independent of this value. An unrepresentable deadline such as `Duration::MAX` is rejected locally.

### Message types and metadata

`Message` distinguishes the two message types. The selected transport owns protobuf, HTTP form, or TCP frame serialization. `Message::into_event_mesh()` returns `Error::Unsupported` for a CloudEvent. For a native message, use `content()` to borrow the text or `into_content()` to take its `String` without copying it.

When sending CloudEvents, follow these rules across transports.

- Use a valid URI reference as the CloudEvent source. Relative paths such as `/orders` are allowed. Escape spaces as `%20`.
- For JSON objects, use `.data("application/json", serde_json::json!({"id": 42}))`. TCP requires `application/cloudevents+json`. A string or byte buffer labeled as JSON must contain a complete JSON document. Use `serde_json::json!("hello")` for a literal JSON string. Invalid JSON fails locally, including before acknowledging a TCP request with an invalid reply.
- Forwarding JSON can change formatting, reorder keys and drop duplicate keys. By default, `serde_json` may round high-precision decimals and integers below `i64::MIN` or above `u64::MAX`. The Java Runtime can also round numbers. Use decimal strings for large IDs and exact amounts.
- For arbitrary bytes, use gRPC CloudEvents with a compatible consumer. Binary data without a content type keeps the type absent. On TCP, agree on a JSON envelope such as an object with a Base64 field.
- For [HTTP publishing](#http-publishing), set a media type on binary data. If the callback still contains explicit Base64 with a missing or non-JSON media type such as `application/json-seq`, the decoder preserves it as `Data::Binary`. Plain text with a non-JSON media type stays `Data::String` unless Runtime converts it to Base64.
- Use signed 32-bit integers for numeric extensions. Encode wider business IDs explicitly as decimal strings. The SDK checks the final wire extensions after transport filtering and operation-specific TTL conversion.
- A gRPC publish prefers a nonblank `seqnum` and HTTP prefers `bizseqno`. Each falls back to the other spelling before generating a value. If both are present, align them before forwarding. Set a stable `uniqueid` separately for deduplication.

`EventMeshMessage` is a business model without a stable serde JSON contract. Topic, content, message IDs, TTL, and payload content type have dedicated fields. Use `EventMeshMessage::new(topic, content)?` with a nonblank topic. Chain `with_ttl_millis` and `with_data_content_type` to set the optional TTL and media type. Native decoders preserve any TTL that parses as `i64`. New publishes, broadcasts, and requests require a positive TTL in milliseconds when supplied. Only gRPC request/reply limits it to `i32::MAX`. gRPC and TCP reject zero-byte native messages on these operations and preserve whitespace.

#### CloudEvent extension types

The Rust CloudEvents model directly supports `String`, `Boolean` and `Integer` extensions. Support for other extension types is limited. Storage plugins can also change types. For example, RocketMQ can turn booleans and integers into strings.

| Incoming gRPC extension | Rust value and forwarding behavior |
| --- | --- |
| URI or URI reference | String, forwarded as text |
| Timestamp | RFC 3339 string with nanosecond precision, forwarded as text |
| Bytes containing valid UTF-8 | String, forwarded as text |
| Bytes containing invalid UTF-8 | `Error::InvalidMessage`. A subscription stream stops before calling the handler and reports the error through `join()`. |

For a binary extension such as a digest, agree on a Base64 **string** at the producer and decode it in the application. The SDK does not apply Base64 automatically. These limits concern extensions. The standard `time` attribute remains a timestamp, and gRPC selects the payload field from `datacontenttype`.

#### Which properties travel with a message?

The SDK recognizes [exact EventMesh reserved names](src/common/metadata.rs). **Your application chooses which other extensions to forward**, including any supplied by a storage plugin. For example, `url`, `clienttype` and `consumergroup` are ordinary properties on business messages. Setting them does not change subscriptions or heartbeat settings. The HTTP Runtime copies `code` and `version` from command headers into events, so both names stay reserved across transports.

| Operation | Properties and CloudEvent extensions | Routing |
| --- | --- | --- |
| Publish or forward | Keep the properties on the supplied message | Drop the old route and use the destination client |
| Return a new gRPC or TCP reply | Include only properties set on the reply | Restore the current request's route |
| Return the received message | Keep its properties, including edits. Removed keys stay absent | Restore the current request's route |

For example, to return `requestid` without disclosing `tenant`, create a fresh reply and copy only `requestid`. A CloudEvent reply can omit `subject` to use the request topic. TCP uses the request's sequence, unique ID and TTL as defaults. gRPC generates missing IDs and defaults a missing TTL to 4000 ms. Both protocols use the reply's payload and content type.

For native messages, `biz_seq_no()` returns the first nonblank sequence. gRPC and TCP check `seqnum` before `bizseqno`. HTTP callbacks check the form's `bizseqno`, then `extFields.bizseqno`, then `extFields.seqnum`. The TCP frame sequence is independent. On send, gRPC and HTTP generate missing or blank business sequences and unique IDs separately. TCP omits missing or blank native IDs from the frame header and body. A reply that supplies its own sequence does not inherit the other spelling from the request.

CloudEvent sends drop blank sequence aliases from the outbound copy, including an unused alias alongside a valid business ID. Nonblank aliases keep their original values. Native gRPC stream payloads must decode as UTF-8, including the bytes of a serialized protobuf `Any`. Invalid bytes yield `Error::InvalidMessage`. Use CloudEvents for arbitrary bytes.

`properties()` and `get_prop()` expose application properties and received extensions, including storage plugin fields. Received protocol descriptors, identity, and known routing attributes live in the separate, read-only `DeliveryContext` returned by `message.delivery_context()`. It is `None` on locally built messages. Use `context.protocol_description()` for the source protocol and `context.attribute("cluster")` for received routing metadata. Producers ignore this context and rebuild transport metadata from the destination client. Consumer replies restore the original request's routing. TCP delivery ACKs reuse only the original sequence.

For compatibility with Java TCP examples, use `.with_property("msgtype", "persistent")?` on a native message or `.extension("msgtype", "persistent")` on a CloudEvent. A received native value stays in `DeliveryContext`. Set it explicitly for a new TCP send. TCP preserves the extension on a forwarded CloudEvent, so call `event.remove_extension("msgtype")` to drop it. HTTP and gRPC omit it on new sends. Replies use the current request's value. The field alone does not guarantee persistence.

EventMesh delivery fields such as `queueid`, `queueoffset` and `messageid` stay in the native message's `DeliveryContext`. The SDK strips these fields from outgoing CloudEvents too. For gRPC and TCP replies it restores `correlation99id` and `reply99to99client` from the current request when present.

Use `message.retain_properties(|key, _| matches!(key, "tenant" | "orderid"))` to forward selected native properties, or `message.remove_prop("uniq99key")` to drop one. For a CloudEvent use `event.remove_extension("uniq99key")`. A fresh reply only carries the extensions you put on it.

Use nonempty lowercase ASCII letters and digits for extension names. Encoding a key such as `order_id` or `orderId` for Java Runtime returns `Error::InvalidMessage` with the offending name. Map these keys explicitly to avoid merging unrelated fields.

**RocketMQ** rejects blank property values and can truncate values containing `U+0002`. This includes CloudEvent extensions. A TCP reply with a rejected property can leave the caller waiting even after the handler succeeded.

CloudEvent extensions must not shadow standard attributes or payload fields such as `subject`, `data` and `data_base64`. Outbound encoding rejects these conflicts with `Error::InvalidMessage`. The exact key `timeout` controls Runtime push timing. Native messages reserve it for delivery context, and outgoing CloudEvents omit it. Use a distinct business key such as `ordertimeout`.

**Check the destination before reusing a received message.** RocketMQ can reuse an existing `uniq99key` as its client message ID, independently of the business `unique_id()`. It interprets `delay`, `tran99msg` and `wait` as delay level, transaction flag and storage confirmation settings. A supplied `msg99type` can override its reply marker. These and other plugin fields pass through the SDK on both native messages and CloudEvents. See the [RocketMQ migration notes](MIGRATING_FROM_JAVA.md#7-明确元数据内容类型和连接归属).

The TCP `msgtype` option is the sole exception to reserved property validation. `set_prop` and `with_property` immediately return `Error::InvalidArgument` for reserved keys.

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

`retarget` consumes the message, checks that the new topic is nonblank and clears the previous delivery context. The payload, all remaining properties, IDs, TTL and media type move with the message. Set new IDs explicitly if the new publish represents a different event.

For upgrades from 1.9, [verify past gRPC CloudEvent deliveries](MIGRATION.md#核对旧版-cloudevents-的投递结果) against storage or consumer records. The old producer could report success when Runtime rejected a JSON or binary payload.

Drain or isolate [legacy native Protobuf messages](MIGRATION.md#原生-protobuf-切换步骤) before switching consumers. The old body is the value inside `Any`. Reading the full envelope as native text can change the body or stop the stream. Choose `open`, `open_requests` or `open_mixed` for the gRPC consumer before sending binary data. Replace `add_prop` with `with_property(...)?` or `set_prop(...)?` for business properties. Use typed accessors for message fields and `delivery_context()` for routing. See the [migration guide](MIGRATION.md).

## Configuration and errors

Chain `with_*` calls or save their return values. Configuration and subscription builders consume their input and warn on unused results. Inspect the configured identity through `config.identity()` and its `env()`, `idc()`, `system()`, `process_id()` and `ip()` accessors. Credential values remain private.

When overriding `Identity::with_process_id`, use a nonempty string of ASCII digits for HTTP and gRPC. Leading zeros are preserved. TCP requires a signed 32-bit integer.

Use ASCII host names (Punycode for international names) or IP literals and a separate port with `Endpoint`. `HttpConfig::new` accepts a single `Endpoint` or a non-empty `EndpointSet`. Use `with_*` methods to set optional identity, credentials, timeouts, HTTP TLS, proxy, and reconnect settings. EventMesh Runtime's gRPC endpoint is plaintext and the gRPC client intentionally does not expose TLS configuration. `Debug` output redacts secrets.

`GrpcConfig::new` supplies the Java SDK's `username` / `passwd` defaults because Runtime validates non-empty gRPC credentials even with authentication disabled. Explicit credentials replace them; HTTP, TCP, and generic `Credentials::default()` keep empty defaults. With RocketMQ storage, HTTP publishing also requires non-empty basic credentials because the storage client rejects empty user properties, even when authentication is disabled. Configure these explicitly for your deployment; the HTTP examples use the bundled Runtime credentials.

**Credential visibility.** Runtime 1.12.0 can persist gRPC and HTTP publisher passwords as message extensions and send them to subscribers. Use nonsecret placeholders when authentication is disabled. When it is enabled, treat storage and subscribers as having access to those credentials. The Rust message decoders discard `passwd` and `token` for both dialects. Raw HTTP requests and other clients may still expose them. A nonempty gRPC token returns `Error::Config` before connecting. `with_token` sets a TCP HELLO field or an HTTP header.

Default request timeouts are 5 seconds (gRPC), 15 seconds (HTTP), and 20 seconds (TCP). Call `with_request_timeout(Duration)` on `GrpcConfig`, `HttpConfig`, or `TcpConfig` to change that default. gRPC and TCP producers also have `request_reply_with_timeout` for one call. The gRPC deadline covers the entire unary call, including the response body and trailers. TCP separately has a 1-second connect timeout and a 20-second control timeout.

Match `eventmesh::Error` by variant and use `..` to ignore diagnostic fields. The [migration guide](MIGRATION.md) includes a complete matching example.

- `Error::Grpc { code: 14, .. }` indicates gRPC UNAVAILABLE. `Error::GrpcTransport(_)` reports a channel failure. `Error::Server` carries a separate EventMesh error code whose meaning depends on the protocol and operation.
- `Error::Http { status: 503, .. }` identifies a response. A request that fails before receiving a response yields `Error::HttpTransport(_)`. SDK timeouts use `Error::Timeout(duration)`.
- If an established TCP socket fails with no retries left, `join()` preserves the original I/O, frame decoding or write timeout error. A final connect or HELLO failure yields `Error::TcpReconnect { attempts, source }`. A retained delivery or heartbeat error takes precedence in both cases.
- `Error::TcpReplay { operation, source }` retains the underlying SDK error, so a caller can match `source.as_ref()` against `Error::Server { code, .. }` or `Error::Timeout(_)`.

Use `.map_err(eventmesh::Error::handler)?` to retain an application error as the source of `Error::Handler`. For delivery logs, prefer `message.kind()`. `Message` and `PushMessageRequestBody` omit payloads and extension values from `Debug`. Avoid logging the underlying CloudEvent or callback body directly.

Use `std::error::Error::source()` for diagnostics. The original gRPC status, channel error or HTTP transport error is available without parsing a message. A completed HTTP error response has no underlying transport error. A failed body read retains its cause. A transient failure can occur after Runtime accepts a request. Check idempotency before retrying.

See [Migrating from the master Rust SDK (中文)](MIGRATION.md) for API and behavior changes from `master` to the refactored v2 SDK.
See [Migrating from the Java SDK](MIGRATING_FROM_JAVA.md) for behavior changes and callback, metadata, and shutdown migration guidance.

## API documentation

Generate and open the API documentation for every supported feature:

```bash
cargo doc --features full --no-deps --open
```

The crate root documents the public API map. Module-level rustdoc documents configuration, message models, subscriptions, and each transport. Keep these comments current when changing public behavior; see [CONTRIBUTING.md](CONTRIBUTING.md).

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for prerequisites, required checks, and live-runtime tests. Implementation boundaries and protocol details are recorded in [ARCHITECTURE.md](ARCHITECTURE.md).

## License

Apache License 2.0.
