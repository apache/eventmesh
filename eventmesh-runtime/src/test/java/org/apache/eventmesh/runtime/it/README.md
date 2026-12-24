# Broker setup for the external E2E suites

The runtime integration tests outside `a2aHaTest` auto-detect their broker via `E2EConfig` TCP probes and skip
when it is down. The commands below start a local broker/Nacos that make the full suite pass.
Each backend must be reachable from the JVM running Gradle (host networking, so publish the
container data ports to localhost).

## RocketMQ 5.x — LiteTopic MUST be enabled on the broker

Since 5.5.0 LiteTopic (RIP-83) is opt-in. Without the three switches below the broker accepts
`+message.type=LITE` but never routes `__LITE_TOPIC` into a LMQ:
`pullLite` reports `NO_MESSAGE_IN_QUEUE` and the streaming-session tests time out.
This is a **server configuration** issue, not an EventMesh defect — the same tests pass on
5.3.1 (LMQ on by default) and on 5.5 started as below. The suite detects this via
`E2EConfig#rocketmq5LiteEnabled()` and skips lite cases with an actionable message when
the switches are off; override with `-Dit.rocketmq5.lite=true` if the broker hides its
config from the admin RPC.
```sh
# broker.conf  (RocketMQ 5.5+)
brokerClusterName = DefaultCluster
brokerName = broker-a
brokerId = 0
brokerIP1 = 127.0.0.1          # publish data ports to localhost; broker registers this IP
listenPort = 10911
enableLmq = true               # RIP-83 LiteTopic — required
enableMultiDispatch = true     # required for LMQ dispatch on send
storeType = defaultRocksDB     # required LMQ store
autoCreateTopicEnable = true

docker network create em-e2e
docker run -d --name em5-namesrv --network em-e2e -p 9876:9876 \
  apache/rocketmq:5.5.0 sh mqnamesrv
docker run -d --name em5-broker --network em-e2e -p 10911:10911 -p 10912:10912 \
  -v $PWD/broker.conf:/home/rocketmq/rocketmq-5.5.0/conf/lite-broker.conf \
  apache/rocketmq:5.5.0 sh mqbroker -n em5-namesrv:9876 \
  -c /home/rocketmq/rocketmq-5.5.0/conf/lite-broker.conf

gradle :eventmesh-runtime:e2eTest5x -Dit.namesrv5=127.0.0.1:9876
```

## RocketMQ 4.x

4.9.5 broker with `brokerIP1=127.0.0.1`, ports 9876/10911/10912 published. The suite
runs in an isolated classpath (`e2eTest4`) that excludes the 5.x plugin.

## Kafka

Kafka 3.7+/4.x KRaft single node with SASL_PLAINTEXT/PLAIN, user `e2e/e2e-secret`;
pass `-Dit.kafka.bootstrap=127.0.0.1:9092 -Dit.kafka.user=e2e -Dit.kafka.password=e2e-secret`.

## Nacos (cluster suites)

Nacos 2.x needs its gRPC ports published as well as the HTTP port — nacos-client 2.x
registers over gRPC, so mapping only 8848 leaves the service registry empty and every cluster
test times out on heartbeat:
```sh
docker run -d --name em-e2e-nacos --network em-e2e \
  -p 8848:8848 -p 9848:9848 -p 9849:9849 \
  -e MODE=standalone nacos/nacos-server:v2.3.2

gradle :eventmesh-runtime:e2eTest5x -Dit.nacos=127.0.0.1:8848 \
  -Dit.namesrv5=127.0.0.1:9876 -Deventmesh.admin.token=e2e-admin-token
```

## Control-plane credential

Cross-instance delivery (`POST /internal/forward`) and `/session/recommend`
are admin-gated. `ClusterE2EHarness` injects a deterministic token into every app and
sends it as a Bearer credential, so the cluster suites work without extra flags. To use your
own, pass `-Deventmesh.admin.token=<secret>` consistently to the Gradle JVM.
