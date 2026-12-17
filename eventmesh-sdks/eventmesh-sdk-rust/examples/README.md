# Rust SDK examples

Start a compatible Runtime on the default EventMesh ports before running the network examples.

| Transport | Example | What it demonstrates | Command |
| --- | --- | --- | --- |
| Local | `migrate_v1` | Convert stored 1.9 native messages and isolate records that need manual conversion | `cargo run --example migrate_v1` |
| gRPC | `grpc_producer` | Publish a native EventMesh message | `cargo run --example grpc_producer --features grpc` |
| gRPC | `grpc_consumer` | Stream consumption with `NotificationHandler` | `cargo run --example grpc_consumer --features grpc` |
| gRPC | `grpc_webhook_consumer` | Register an application-owned webhook and explicitly unregister it on exit | `cargo run --example grpc_webhook_consumer --features grpc` |
| gRPC | `grpc_producer_cloud_events` | Publish a CloudEvent | `cargo run --example grpc_producer_cloud_events --features grpc,cloud_events` |
| gRPC | `grpc_batch` | Submit a batch and check Runtime acceptance | `cargo run --example grpc_batch --features grpc` |
| gRPC | `grpc_request_reply` | Use `open_requests` with a `RequestHandler` | `cargo run --example grpc_request_reply --features grpc` |
| HTTP | `http_producer` | Publish over HTTP | `cargo run --example http_producer --features http-client` |
| HTTP | `http_producer_cloud_events` | Publish a CloudEvent over HTTP | `cargo run --example http_producer_cloud_events --features http-client,cloud_events` |
| HTTP | `http_consumer_server` | SDK-managed axum callback with a custom form size limit and a `Result<()>` notification handler | `cargo run --example http_consumer_server --features http-server` |
| HTTP | `http_consumer_custom` | Application-owned axum webhook endpoint | `cargo run --example http_consumer_custom --features http-server` |
| TCP | `tcp_producer` | Connected TCP publish | `cargo run --example tcp_producer --features tcp` |
| TCP | `tcp_consumer` | Connected TCP subscribe | `cargo run --example tcp_consumer --features tcp` |
| TCP | `tcp_producer_cloud_events` | Publish a CloudEvent over TCP | `cargo run --example tcp_producer_cloud_events --features tcp,cloud_events` |
| TCP | `tcp_broadcast` | Send a fire-and-forget broadcast | `cargo run --example tcp_broadcast --features tcp` |
| TCP | `tcp_request_reply` | Set a 15-second message TTL and a 20-second local wait with a typed request handler | `cargo run --example tcp_request_reply --features tcp` |

For notifications, create the topic for your transport if your broker requires it. Start a consumer, then run a producer for the same transport. Each consumer example uses its own group so it can receive notifications independently.

| Transport | Notification topic | Producer group | Consumer groups |
| --- | --- | --- | --- |
| gRPC | `rust-sdk-grpc-events` | `rust-sdk-grpc-producer` | `rust-sdk-grpc-stream`, `rust-sdk-grpc-webhook` |
| HTTP | `rust-sdk-http-events` | `rust-sdk-http-producer` | `rust-sdk-http-managed`, `rust-sdk-http-custom` |
| TCP | `rust-sdk-tcp-events` | `rust-sdk-tcp-producer` | `rust-sdk-tcp-consumer` |

For a CloudEvent producer, start a matching consumer with CloudEvent decoding enabled.

- gRPC uses `cargo run --example grpc_consumer --features grpc,cloud_events`.
- TCP uses `cargo run --example tcp_consumer --features tcp,cloud_events`.
- Managed HTTP uses `cargo run --example http_consumer_server --features http-server,cloud_events`.

On Ctrl-C, `tcp_consumer` unsubscribes and calls `drain()` before shutdown and join. This waits for the current socket's queued deliveries, including local ACK writes. The [TCP delivery guide](../README.md#tcp-delivery) explains late pushes, reconnects and expiry while queued.

Run `grpc_request_reply` or `tcp_request_reply` on its own with RocketMQ. Each starts its own responder and prints `reply: pong`. Create `rust-sdk-grpc-requests` or `rust-sdk-tcp-requests` first if your broker requires explicit topic creation. These examples use separate request topics and groups so a notification consumer cannot take a request. TCP waits 45 seconds for route refresh.

The HTTP examples listen on ports 8080 (built-in server) and 8081 (custom endpoint). They advertise `host.docker.internal` for the bundled Docker Runtime. Set the advertised URL to an address reachable from your own Runtime. If you also run `grpc_webhook_consumer`, set `EVENTMESH_WEBHOOK_URL` to a separate callback endpoint because its default URL uses port 8080.

The offline `migrate_v1` example prints `2 migrated, 12 quarantined`. It accepts a native delivery and an unmarked record that the application knows is native. It isolates a CloudEvent stored by the 1.9 listener and both valid-looking and malformed legacy `application/protobuf` records. See the [migration guide](../MIGRATION.md) before replaying stored data.

The built-in server listens on the advertised URL path unless `with_local_path` sets a different proxy target.

Runtime may store and forward basic credentials with gRPC and HTTP events. Use nonsecret placeholders on the bundled deployment. The HTTP examples explicitly use the bundled Runtime credentials (`eventmesh` / `eventmesh`); replace them for your deployment. RocketMQ rejects empty username/password message properties even with authentication disabled. The examples intentionally use minimal configuration. For timeouts, identity, credentials, HTTP TLS, endpoint weights, and TCP reconnect tuning, consult the public rustdoc with `cargo doc --features full --no-deps --open`.

The two HTTP consumer examples handle Ctrl-C and call `close().await`, which drains an in-flight heartbeat, stops further scheduling, unregisters remote subscriptions, and joins local background work. Use the same shutdown pattern in long-running applications.

The custom HTTP example drives the axum server while `registration.subscribe_all(items)` runs because Runtime can deliver callbacks before registration returns. On Ctrl-C, failed registration or terminal heartbeat failure, it keeps serving until `registration.close()` finishes its unregister attempt. It then stops accepting connections and drains in-flight callbacks. The example uses `combine_cleanup_results` to preserve both errors in `Error::Cleanup` if cleanup also fails.

The custom HTTP webhook uses `PushMessageRequestBody::to_message` with the request headers to detect the message dialect. To receive CloudEvents as well as native messages, run `cargo run --example http_consumer_custom --features http-server,cloud_events`.

To keep a handle for cleanup retries while using the built-in server, follow the [standalone `WebhookServer` example](../src/transport/http/server.rs). It binds the callback first and keeps the registration alive if the subscription fails or is cancelled. Use a dedicated URL per registration. For CloudEvents, its handler cannot see the outer form's topic or delivery group. Use the managed consumer for automatic routing checks, or adapt the custom endpoint to inspect `push.topic` and the `rsp0group` field in `push.extfields` before calling `to_message`.

Start your own HTTP callback endpoint before running `grpc_webhook_consumer`. This example registers the URL and maintains the heartbeat. It uses `http://host.docker.internal:8080/eventmesh/callback` for the bundled Docker Runtime. Set `EVENTMESH_WEBHOOK_URL` to an address reachable from your Runtime for other deployments. Inside a container, `127.0.0.1` points to the container itself. Use a gRPC stream for CloudEvents because Runtime omits CloudEvent attributes in gRPC webhook callbacks.

The example calls `close().await` to unregister confirmed topics by URL and join the heartbeat task. Retry failed removals with another `close()`. If registration was uncertain, `Error::UnconfirmedSubscriptions` lists topics left for explicit cleanup. Check that your application owns the group before calling `unsubscribe` with the original parameters. After an uncertain change, test delivery for every active topic in the group, even if a later heartbeat succeeds. Dropping the handle stops local work only.

Pass native messages and CloudEvents directly to the producer. For mixed gRPC traffic, see the [single-topic integration test](../tests/e2e/request_reply.rs). Its `open_mixed` handler returns `Ok(None)` for a notification or `Ok(Some(reply))` for a request.

Native handlers can inspect source protocol and routing information through `message.as_event_mesh().and_then(|message| message.delivery_context())`. Application and storage plugin extensions remain in `properties()`. The SDK restores the current request's route when sending a reply. Copy any business properties you want on a fresh reply explicitly. To forward a native message, choose properties with `message.retain_properties(|key, _| key == "tenant")` if needed. Calling `message.retarget(topic)?` clears the old delivery context and keeps all remaining properties. Set TTL and content type with `with_ttl_millis` and `with_data_content_type`. Handle the `Result` from `set_prop` or `with_property` when changing business properties.

The `http` feature is a convenience aggregate enabling both `http-client` and `http-server`. Producer-only programs and application-owned webhook registrations/codecs can use `http-client` without axum. The custom example enables `http-server` because the example itself uses axum. See [Migrating from Java](../MIGRATING_FROM_JAVA.md) for credential defaults, reply content types, and lifecycle differences.
