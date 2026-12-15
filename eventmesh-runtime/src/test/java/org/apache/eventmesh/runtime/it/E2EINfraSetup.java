/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package org.apache.eventmesh.runtime.it;

/**
 * Reference broker setup for the real-infrastructure E2E suites (documentation only — no tests).
 *
 * <p>The ITs in this package auto-detect their broker via {@link E2EConfig} TCP probes and skip
 * when it is down. The commands below start a local broker/Nacos that make the full suite pass.
 * Each backend must be reachable from the JVM running Gradle (host networking, so publish the
 * container data ports to localhost).</p>
 *
 * <h2>RocketMQ 5.x — LiteTopic MUST be enabled on the broker</h2>
 * <p>Since 5.5.0 LiteTopic (RIP-83) is opt-in. Without the three switches below the broker accepts
 * {@code +message.type=LITE} but never routes {@code __LITE_TOPIC} into a LMQ:
 * {@code pullLite} reports {@code NO_MESSAGE_IN_QUEUE} and the streaming-session tests time out.
 * This is a <b>server configuration</b> issue, not an EventMesh defect — the same tests pass on
 * 5.3.1 (LMQ on by default) and on 5.5 started as below. The suite detects this via
 * {@link E2EConfig#rocketmq5LiteEnabled()} and skips lite cases with an actionable message when
 * the switches are off; override with {@code -Dit.rocketmq5.lite=true} if the broker hides its
 * config from the admin RPC.</p>
 * <pre>{@code
 * # broker.conf  (RocketMQ 5.5+)
 * brokerClusterName = DefaultCluster
 * brokerName = broker-a
 * brokerId = 0
 * brokerIP1 = 127.0.0.1          # publish data ports to localhost; broker registers this IP
 * listenPort = 10911
 * enableLmq = true               # RIP-83 LiteTopic — required
 * enableMultiDispatch = true     # required for LMQ dispatch on send
 * storeType = defaultRocksDB     # required LMQ store
 * autoCreateTopicEnable = true
 *
 * docker network create em-e2e
 * docker run -d --name em5-namesrv --network em-e2e -p 9876:9876 \
 *   apache/rocketmq:5.5.0 sh mqnamesrv
 * docker run -d --name em5-broker --network em-e2e -p 10911:10911 -p 10912:10912 \
 *   -v $PWD/broker.conf:/home/rocketmq/rocketmq-5.5.0/conf/lite-broker.conf \
 *   apache/rocketmq:5.5.0 sh mqbroker -n em5-namesrv:9876 \
 *   -c /home/rocketmq/rocketmq-5.5.0/conf/lite-broker.conf
 *
 * gradle :eventmesh-runtime:e2eTest5x -Dit.namesrv5=127.0.0.1:9876
 * }</pre>
 *
 * <h2>RocketMQ 4.x</h2>
 * <p>4.9.5 broker with {@code brokerIP1=127.0.0.1}, ports 9876/10911/10912 published. The suite
 * runs in an isolated classpath ({@code e2eTest4}) that excludes the 5.x plugin.</p>
 *
 * <h2>Kafka</h2>
 * <p>Kafka 3.7+/4.x KRaft single node with SASL_PLAINTEXT/PLAIN, user {@code e2e/e2e-secret};
 * pass {@code -Dit.kafka.bootstrap=127.0.0.1:9092 -Dit.kafka.user=e2e -Dit.kafka.password=e2e-secret}.</p>
 *
 * <h2>Nacos (cluster suites)</h2>
 * <p>Nacos 2.x needs its gRPC ports published as well as the HTTP port — nacos-client 2.x
 * registers over gRPC, so mapping only 8848 leaves the service registry empty and every cluster
 * test times out on heartbeat:</p>
 * <pre>{@code
 * docker run -d --name em-e2e-nacos --network em-e2e \
 *   -p 8848:8848 -p 9848:9848 -p 9849:9849 \
 *   -e MODE=standalone nacos/nacos-server:v2.3.2
 *
 * gradle :eventmesh-runtime:e2eTest5x -Dit.nacos=127.0.0.1:8848 \
 *   -Dit.namesrv5=127.0.0.1:9876 -Deventmesh.admin.token=e2e-admin-token
 * }</pre>
 *
 * <h2>Control-plane credential</h2>
 * <p>Cross-instance delivery ({@code POST /internal/forward}) and {@code /session/recommend}
 * are admin-gated. {@link ClusterE2EHarness} injects a deterministic token into every app and
 * sends it as a Bearer credential, so the cluster suites work without extra flags. To use your
 * own, pass {@code -Deventmesh.admin.token=<secret>} consistently to the Gradle JVM.</p>
 */
final class E2EINfraSetup {

    private E2EINfraSetup() {
    }
}
