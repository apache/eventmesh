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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.protocol.a2a.A2AClient;
import org.apache.eventmesh.runtime.a2a.EventMeshA2ATransport;
import org.apache.eventmesh.runtime.a2a.MetaAgentCardRegistry;
import org.apache.eventmesh.runtime.boot.EventMeshApplication;
import org.apache.eventmesh.runtime.cluster.NacosMetaStore;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.RocksDBDeliveryStateStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.storage.kafka.storage.KafkaMeshStoragePlugin;

import java.io.IOException;
import java.net.ServerSocket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.UUID;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.BooleanSupplier;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.MethodOrderer;
import org.junit.jupiter.api.Order;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.TestInstance;
import org.junit.jupiter.api.TestMethodOrder;
import org.junit.jupiter.api.io.TempDir;
import org.testcontainers.containers.GenericContainer;
import org.testcontainers.containers.wait.strategy.Wait;
import org.testcontainers.kafka.KafkaContainer;

@TestInstance(TestInstance.Lifecycle.PER_CLASS)
@TestMethodOrder(MethodOrderer.OrderAnnotation.class)
class A2aContainerHaTest {

    private final KafkaContainer kafka = new KafkaContainer("apache/kafka:3.7.0");
    private final GenericContainer<?> nacos = new GenericContainer<>("nacos/nacos-server:v2.3.2")
        .withEnv("MODE", "standalone").withEnv("JVM_XMS", "256m").withEnv("JVM_XMX", "512m")
        .withExposedPorts(8848, 9848, 9849)
        .waitingFor(Wait.forHttp("/nacos/v1/console/health/readiness").forPort(8848)
            .withStartupTimeout(Duration.ofMinutes(3)));
    private final String token = UUID.randomUUID().toString();
    private final List<EventMeshApplication> apps = new ArrayList<>();
    private final AtomicBoolean interruptCreate = new AtomicBoolean();
    private final CountDownLatch creating = new CountDownLatch(1);
    private final CountDownLatch disconnected = new CountDownLatch(1);
    private String address;
    private NacosMetaStore submitting;
    private A2AClient caller;
    private A2AClient agent;
    private EventMeshA2ATransport transport;
    private String before;
    private String completed;

    @BeforeAll
    void boot(@TempDir Path root) throws Exception {
        before = System.getProperty("eventmesh.admin.token");
        System.setProperty("eventmesh.admin.token", token);
        nacos.setPortBindings(List.of("18848:8848", "19848:9848", "19849:9849"));
        nacos.start();
        kafka.start();
        address = nacos.getHost() + ":" + nacos.getMappedPort(8848);
        submitting = new NacosMetaStore(address) {
            @Override
            public CreateResult createIfAbsent(String key, String value) {
                if (key.startsWith(MetaBackedTaskStore.PREFIX) && interruptCreate.compareAndSet(true, false)) {
                    creating.countDown();
                    try {
                        assertTrue(disconnected.await(30, TimeUnit.SECONDS));
                    } catch (InterruptedException interrupted) {
                        Thread.currentThread().interrupt();
                        throw new IllegalStateException(interrupted);
                    }
                }
                return super.createIfAbsent(key, value);
            }
        };
        start(root.resolve("one"), submitting);
        start(root.resolve("two"), new NacosMetaStore(address));
        start(root.resolve("three"), new NacosMetaStore(address));
        caller = client(0, "caller");
        agent = client(1, "echo");
        transport = new EventMeshA2ATransport(apps.get(1).runtime().ingress(), "agent-two");
        agent.setRequestHandler((taskId, message) -> "reply-" + message);
        agent.setTransport(transport);
        agent.start();
        await(() -> apps.stream().allMatch(app -> app.a2aGatewayService().getAgentCardRegistry().isAgentRegistered("echo")));
    }

    private void start(Path dir, NacosMetaStore meta) throws Exception {
        var props = new Properties();
        props.setProperty("namesrvAddr", kafka.getBootstrapServers());
        props.setProperty("eventmesh.offset.path", Files.createDirectories(dir.resolve("offset")).toString());
        var storage = new KafkaMeshStoragePlugin();
        storage.init(props);
        int port;
        try (var socket = new ServerSocket(0)) {
            port = socket.getLocalPort();
        }
        var runtime = new EventMeshApplication(storage, new InMemoryOffsetStore(), port, 0);
        apps.add(runtime);
        runtime.runtime().withStorageConfig(props);
        runtime.enableCluster(meta, dir.getFileName().toString());
        runtime.withDeliveryState(new RocksDBDeliveryStateStore(Files.createDirectories(dir.resolve("ledger")).toString()));
        runtime.withA2aGateway(0, new MetaBackedTaskStore(meta), token, new MetaAgentCardRegistry(meta));
        runtime.start();
    }

    private A2AClient client(int index, String name) {
        return A2AClient.builder().gatewayUrl("http://127.0.0.1:" + apps.get(index).a2aGatewayPort())
            .agentName(name).bearerToken(token).socketTimeoutMs(35_000).build();
    }

    private static void await(BooleanSupplier ready) throws InterruptedException {
        long limit = System.nanoTime() + TimeUnit.SECONDS.toNanos(90);
        while (!ready.getAsBoolean()) {
            assertTrue(System.nanoTime() < limit, "cluster did not converge in 90 seconds");
            Thread.sleep(250);
        }
    }

    private String roundTrip(String message) throws Exception {
        String taskId = caller.sendTaskAsync("echo", message, null);
        var reader = apps.get(2).a2aGatewayService().getTaskStore();
        await(() -> {
            var task = reader.getTask(taskId);
            return task != null && task.status.isTerminal();
        });
        var result = caller.getTaskStatus(taskId);
        assertEquals("COMPLETED", result.getState());
        assertEquals("reply-" + message, result.getData());
        return taskId;
    }

    @Test
    @Order(1)
    void submitOnFirstReplyOnSecondObserveOnThird() throws Exception {
        completed = roundTrip("before");
    }

    @Test
    @Order(2)
    void staleWriterCannotTransitionLiveTask() throws Exception {
        var writer = apps.getFirst().a2aGatewayService().getTaskStore();
        var peer = apps.getLast().a2aGatewayService().getTaskStore();
        var record = writer.createTask("fence", "echo", "owner", "payload");
        assertNotNull(record);
        await(() -> peer.getTask("fence") != null);
        assertFalse(peer.updateStatus("fence", record.taskEpoch - 1, Status.FAILED, "stale"));
        assertTrue(writer.updateStatus("fence", record.taskEpoch, Status.COMPLETED, "accepted"));
        await(() -> peer.getTask("fence").status == Status.COMPLETED);
        assertFalse(peer.updateStatus("fence", record.taskEpoch, Status.FAILED, "late"));
        assertEquals("accepted", peer.getTask("fence").output);
    }

    @Test
    @Order(3)
    void nacosLossDuringSubmissionReturnsServerError() throws Exception {
        interruptCreate.set(true);
        var docker = nacos.getDockerClient();
        String container = nacos.getContainerId();
        try (var pool = java.util.concurrent.Executors.newVirtualThreadPerTaskExecutor()) {
            var request = pool.submit(() -> assertThrows(IOException.class,
                () -> caller.sendTaskAsync("echo", "outage", null)));
            assertTrue(creating.await(15, TimeUnit.SECONDS));
            try {
                docker.killContainerCmd(container).exec();
                disconnected.countDown();
                var failure = request.get(30, TimeUnit.SECONDS);
                assertTrue(failure.getMessage().contains("got 503"), failure::getMessage);
            } finally {
                disconnected.countDown();
                docker.startContainerCmd(container).exec();
            }
        }
    }

    @Test
    @Order(4)
    void submitsRecoverAfterRestart() throws Exception {
        assertNotNull(completed);
        var reader = apps.get(2).a2aGatewayService().getTaskStore();
        await(() -> {
            try {
                return reader.listByAgent("echo", Status.COMPLETED).stream().anyMatch(task -> completed.equals(task.taskId));
            } catch (IllegalStateException unavailable) {
                return false;
            }
        });
        assertTrue(reader.listByAgent("echo", null).stream().noneMatch(task -> "outage".equals(task.input)));
        await(() -> submitting.tryAcquire("/em/ha-readiness/" + UUID.randomUUID(), null, "ready"));
        roundTrip("after");
    }

    @AfterAll
    void close() throws Exception {
        try (nacos; kafka) {
            try (var registered = agent; var submitter = caller) {
                disconnected.countDown();
            } finally {
                if (transport != null) {
                    transport.shutdown();
                }
                apps.reversed().forEach(EventMeshApplication::shutdown);
            }
        } finally {
            if (before == null) {
                System.clearProperty("eventmesh.admin.token");
            } else {
                System.setProperty("eventmesh.admin.token", before);
            }
        }
    }
}
