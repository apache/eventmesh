# Contributing to the EventMesh Rust SDK

This guide covers `eventmesh-sdks/eventmesh-sdk-rust`. Repository-wide Apache EventMesh contribution requirements still apply.

## Prerequisites

- Rust 1.89.0 or newer (the crate MSRV)
- `protoc` on `PATH` for builds that enable `grpc`, `full`, or `e2e`
- Docker and a compatible EventMesh runtime only for live end-to-end tests
- Java 8 and either Maven (published Java SDK) or the Gradle wrapper (checkout Java SDK) for the optional cross-SDK tests

`build.rs` invokes `tonic-prost-build`. Generated protobuf code lives in `OUT_DIR` and must not be edited or committed.

## Local checks

Run these before submitting a Rust SDK change:

```bash
cargo fmt --check
cargo clippy --no-default-features --lib -- -D warnings
cargo clippy --features full --all-targets -- -D warnings
cargo test --features full
cargo run --example migrate_v1
cargo doc --features full --no-deps
```

Verify feature isolation as well as `full`, especially after moving shared code:

```bash
cargo check --no-default-features --lib
cargo check --no-default-features --features grpc --all-targets
cargo check --no-default-features --features http-client --all-targets
cargo check --no-default-features --features http-server --all-targets
cargo check --no-default-features --features tcp --all-targets
```

Repeat transport checks with `cloud_events` when changing dialect handling. Run
these with Rust 1.89.0 to verify the MSRV. Neither `grpc` nor `http-client` should
pull axum into its normal dependency tree. The `http` aggregate includes the managed server. Tokio signal handling and the multithreaded runtime are enabled for tests and examples through the dev dependency. The TCP codec uses `futures-util` for streams and sinks without pulling in a separate executor.

Use `cargo test --features full --test codec_test` for the codec test binary. Examples are feature-gated in `Cargo.toml`; compile the one you changed with its documented `cargo run --example ... --features ...` command, or compile all supported paths with `cargo check --examples --features full`.

### Verify a fresh install at the MSRV

After dependency changes, run this from the SDK directory with Rust 1.89.0 installed.
The SDK's local `Cargo.lock` is ignored by Git. A new edition 2021 application
resolves its own dependencies without Cargo's edition 2024 MSRV fallback.
Use Cargo's default resolver settings for this check.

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

The [Rust SDK workflow](../../.github/workflows/rust-sdk.yml) runs formatting, Clippy, MSRV library checks, the full local suite, the migration example and rustdoc for SDK pull requests. Run it manually to include the Docker, Java and mixed Rust version tests.

## End-to-end tests

The e2e suite is opt-in so a normal `cargo test` never requires Docker:

```bash
cargo test --features e2e
```

By default the harness starts the local `rocketmq` Docker Compose profile with a unique project name and private copies of the three configuration files. Container read permissions apply to the copies. The harness attempts `down --volumes` for its own project on startup failure and normal exit. Container names are project-specific. The published ports still require exclusive access. An occupied admin port fails setup. Set `EVENTMESH_E2E_EXTERNAL=1` explicitly to reuse a dedicated test Runtime. The suite creates topics and asks the admin API to disconnect its test clients. In external mode set `EVENTMESH_E2E_HOST` to use a host other than `127.0.0.1` (standard protocol ports), and `EVENTMESH_E2E_WEBHOOK_HOST` to an address that Runtime can reach for callbacks. An absent runtime is a failure by default. `EVENTMESH_E2E_ALLOW_SKIP=1` is only for an intentional local skip and must not be used for release verification.

The bundled compose file pins the Runtime to `apache/eventmesh:v1.12.0`. Run the bidirectional Rust/Java gRPC, HTTP, and TCP checks with:

```bash
cargo test --features interop_e2e --test e2e interop
```

By default the tests build `interop/java-peer` with Maven against `org.apache.eventmesh:eventmesh-sdk-java:1.12.0-release`. To test the Java SDK from this checkout, start the Runtime you want to verify with RocketMQ and run the following from the repository root with JDK 8 active.

```bash
./gradlew -I eventmesh-sdks/eventmesh-sdk-rust/interop/java-peer/checkout.gradle rustInteropPeer
cd eventmesh-sdks/eventmesh-sdk-rust
EVENTMESH_E2E_EXTERNAL=1 \
EVENTMESH_E2E_JAVA_CLASSPATH="$(cat interop/java-peer/target/checkout/classpath.txt)" \
cargo test --features interop_e2e --test e2e
```

The init script builds only the peer and its SDK dependencies. It does not launch or replace the Runtime. The classpath override bypasses Maven entirely, so a missing class fails the test. The `interop` cases cover native publish and consume in both directions across all transports, plus gRPC and TCP request/reply with the Java peer. Other cases exercise the Rust client against the Runtime, including a mixed gRPC stream that receives notifications and requests on a single asynchronous subscription.

### Rust 1.9 upgrade and rollback

Run `bash interop/rust-1.9/verify.sh` from this directory with Bash, Git, tar, Cargo and protoc available. The checkout must contain the pre-rewrite commit `da665d1d386f30e03e9138f0128e815b339f5f32`. The script extracts only the old Rust SDK into a temporary directory and adds it as a test dependency there. Normal cargo builds do not resolve the legacy dependency graph.

The tests exchange native gRPC text with the working tree SDK in both directions and verify Unicode payloads, topics, business sequences and unique IDs. They also check the 1.9 native Protobuf boundary with short and long strings, then verify a replay on a separate gRPC CloudEvent topic by comparing the decoded `Any.value` bytes and IDs. They use the usual dedicated Docker stack or `EVENTMESH_E2E_EXTERNAL=1`. Run the Docker suites one at a time because they bind the same host ports. The migration example separately exercises persisted records, including legacy Protobuf quarantine.

### Coverage

The HTTP CloudEvent test checks binary `application/json-seq` payloads on 0.3 and 1.0. Local peers exercise standalone webhook cancellation on keep-alive connections, strict HTTP response codes and the gRPC receive limit on unary and streaming RPCs. TCP drain tests hold handlers open so they can verify the snapshot boundary, ordering across deferred topics, cancellation and socket replacement without relying on broker timing.

The native gRPC and HTTP delivery cases also check that decoded credentials stay out of both business properties and delivery context. The HTTP CloudEvent regression checks that 0.3 and 1.0 callbacks carry the matching `protocolversion` extension. The gRPC CloudEvent regressions check 0.3 version and schema preservation, the Runtime content-type/oneof matrix, protobuf Any, cross-protocol subject forwarding, request/reply routing, and default credentials. The Rust-to-Java native gRPC test checks both default text and bare `application/json`. The forwarding regression receives via gRPC, republishes via HTTP, and checks the actual JSON value, subject, sequence, unique ID and TTL on the HTTP webhook. A binary delivery also checks absence of a media type. Both Runtime 1.12.0 and upstream `da665d1d3` fail to deliver an HTTP CloudEvent directly to a gRPC stream. The Runtime attempts to cast `HttpCommand` to `EventMeshCloudEventWrapper`. Native HTTP messages also failed to reach a gRPC stream on 1.12.0. An HTTP publish receipt alone cannot verify this route.

The gRPC webhook regression captures a real callback, checks that the data arrived and requires `Error::Unsupported` from the decoder. A delivery timeout fails the test. The gRPC stream test checks both topics still receive messages after a conflicting stream is rejected and unregisters them together.

The managed HTTP test verifies that a rejected subset leaves both topics active, then unregisters both topics and receives a new batch on the same callback server. The external webhook test uses one client and two consumer groups on the same topic. Closing one handle must leave the other registered and receiving messages.

Local callback tests cover mismatched and missing `extFields.rsp0group` on native and CloudEvent deliveries. Local gRPC peers verify the skipped delivery count during reply shutdown on EOF, rejection and timeout. TCP peers verify header-only delivery ACKs and keep a publish pending while sending 4 MiB responses to the same producer. A local write shutdown verifies that ACK failure retires the socket and preserves a matched response.

The CloudEvent publish tests also exercise blank sequence aliases on HTTP and gRPC, a parameterized `+json` HTTP callback and explicit removal of the old `uniq99key` before forwarding. The native publish tests verify that a TTL above `i32::MAX` survives all three transports. TCP also preserves a whitespace-only payload. The native HTTP subscription test checks the four Runtime instance headers. Local gRPC control peers simulate status 17 and 18 and uncertain webhook changes across URLs. Confirm recovery on a live deployment by sending a probe to each expected topic, including topics registered before the failed change.

The RocketMQ forwarding regression checks that forwarding unchanged reuses `uniq99key` and that selecting only `tenant` with `retain_properties` gives the next publish a new RocketMQ client message ID. The business ID stays the same throughout. Use the bundled RocketMQ profile for this test. The `tcp_subscribe_and_receive` case republishes a TCP delivery over gRPC to a new topic and checks the payload, business sequence and unique ID there. Native gRPC and TCP round trips verify that a fresh reply can change `url` and omit `tenant`. CloudEvent cases cover business status extensions independently of Runtime rejections, request-only properties, and a fresh TCP reply with no subject. Local HTTP tests use two endpoints to verify that a registration stays on its first selected node across heartbeats, retries and re-registration. Check load-balanced publishing separately from registration affinity.

The same-group gRPC regression requires a peer to receive another delivery or report unexpected EOF after unsubscribe. The serialized TCP publish test checks all eight caller receipts and the distinct payloads on the consumer. Run it on an otherwise idle Runtime. Concurrent publishers on other connections can interfere with ACKs on 1.12.0.

The TCP request/reply test switches a group from two asynchronous sessions to synchronous delivery. It checks the session count after each unsubscribe and requires a business reply from the replacement session.

Local TCP peers cover mismatched publish ACK identities on both success and rejection, early pushes on a pending topic, continued delivery on confirmed topics, LISTEN before replay, retry limits during partial recovery and oversized replies without an ACK. The TCP reconnect test runs in the normal e2e suite. It uses a unique client subsystem and the Runtime admin API to disconnect only its own TCP sessions, so it does not restart or disrupt the shared Runtime container.

TCP handler failure tests verify redelivery to another session after a prompt failure, followed by reconnect and replay. One optional capability probe checks whether a long TTL keeps an unacknowledged delivery eligible for retry past the default expiry. It is expected to fail on 1.12.0 and upstream `da665d1d3`, which look up `TTL` instead of `ttl`. Run it separately when evaluating other Runtime versions.

```bash
EVENTMESH_E2E_EXTERNAL=1 cargo test --features e2e --test e2e tcp_explicit_ttl -- --ignored
```

Each test uses a unique topic and consumer group. The manual CI job uses `--test-threads 4` to limit simultaneous RocketMQ consumer creation. If a stream closes before delivery, check its join error and Runtime's broker connection logs. TCP cases are serialized because Runtime route refresh and RocketMQ rebalance state are shared. The harness creates and warms topics through the admin API before publishing.

The standalone in-memory broker requires a topic and subscription before the first publish and does not implement request/reply. Use a runtime profile with request/reply support for complete release verification. Topic creation uses form URL encoding at `POST /topic`.

## Documentation responsibilities

Keep each document in its intended layer.

| Change | Update |
| --- | --- |
| Installation, feature choice, or common behavior | `README.md` |
| Public type, method, feature-gated API, or behavior | rustdoc in `src/` |
| Runnable workflow or transport use | the matching file in `examples/` and `examples/README.md` |
| Validation, e2e, or contributor workflow | this file |
| Protocol boundary or internal architecture | `ARCHITECTURE.md` |
| Java compatibility or migration behavior | `MIGRATING_FROM_JAVA.md` |

Public rustdoc should state feature requirements, ownership/lifecycle rules, and error or acknowledgement behavior where relevant. Prefer an executable doctest when it has no runtime dependency; otherwise mark the snippet `rust,ignore` and point users to a runnable example.

## Code conventions

- Add the Apache license header to every new `.rs` file.
- Mirror the established consuming builder style for configuration additions.
- Keep transport wire formats behind the public v2 API. Transports consume the public configuration types (`GrpcConfig`, `HttpConfig`, `TcpConfig`, `GrpcConsumerOptions`) directly — do not reintroduce transport-private configuration adapters.

Follow the additional protocol boundaries and internal constraints in [ARCHITECTURE.md](ARCHITECTURE.md).
