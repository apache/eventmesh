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

package org.apache.eventmesh.client.tcp.common;

import org.apache.eventmesh.client.tcp.EventMeshTCPClient;
import org.apache.eventmesh.client.tcp.EventMeshTCPClientFactory;
import org.apache.eventmesh.client.tcp.conf.EventMeshTCPClientConfig;
import org.apache.eventmesh.common.protocol.SubscriptionMode;
import org.apache.eventmesh.common.protocol.SubscriptionType;
import org.apache.eventmesh.common.protocol.tcp.Command;
import org.apache.eventmesh.common.protocol.tcp.EventMeshMessage;
import org.apache.eventmesh.common.protocol.tcp.Header;
import org.apache.eventmesh.common.protocol.tcp.Package;
import org.apache.eventmesh.common.protocol.tcp.codec.Codec;

import java.lang.reflect.Field;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import java.util.UUID;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;
import io.cloudevents.jackson.JsonFormat;
import io.netty.bootstrap.ServerBootstrap;
import io.netty.channel.Channel;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.ChannelInitializer;
import io.netty.channel.EventLoopGroup;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioServerSocketChannel;

public class TcpSubClientHeartbeatIsolationTest {

    private TestPushTcpServer server;
    private EventMeshTCPClient<?> client;

    @AfterEach
    void tearDown() throws Exception {
        if (client != null) {
            client.close();
            client = null;
        }
        if (server != null) {
            server.close();
            server = null;
        }
    }

    @Test
    void heartbeatSucceedsWhileEventMeshMessageCallbackIsBlocked() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        CountDownLatch callbackEntered = new CountDownLatch(1);
        CountDownLatch releaseCallback = new CountDownLatch(1);
        emClient.registerSubBusiHandler(msg -> {
            callbackEntered.countDown();
            try {
                releaseCallback.await(10, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            return Optional.empty();
        });

        emClient.getSubClient().init();
        TcpClient subTcpClient = (TcpClient) emClient.getSubClient();

        try {
            Package push = MessageUtils.buildPackage(EventMeshTestUtils.generateSyncRRMqMsg(), Command.ASYNC_MESSAGE_TO_CLIENT);
            server.pushToClient(push);

            Assertions.assertTrue(callbackEntered.await(5, TimeUnit.SECONDS), "Subscription callback was not invoked");

            Package heartbeatResp = subTcpClient.io(MessageUtils.heartBeat(), 1_000L);
            Assertions.assertEquals(Command.HEARTBEAT_RESPONSE, heartbeatResp.getHeader().getCmd());
        } finally {
            releaseCallback.countDown();
        }

        Assertions.assertTrue(server.awaitCommand(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, 5, TimeUnit.SECONDS));
    }

    @Test
    void heartbeatSucceedsWhileCloudEventCallbackIsBlocked() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<CloudEvent> ceClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), CloudEvent.class);
        client = ceClient;

        CountDownLatch callbackEntered = new CountDownLatch(1);
        CountDownLatch releaseCallback = new CountDownLatch(1);
        CloudEvent replyEvent = newCloudEvent("reply");
        ceClient.registerSubBusiHandler(event -> {
            callbackEntered.countDown();
            try {
                releaseCallback.await(10, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            return Optional.of(replyEvent);
        });

        ceClient.getSubClient().init();
        TcpClient subTcpClient = (TcpClient) ceClient.getSubClient();

        try {
            Package push = MessageUtils.buildPackage(newCloudEvent("request"), Command.REQUEST_TO_CLIENT);
            server.pushToClient(push);

            Assertions.assertTrue(callbackEntered.await(5, TimeUnit.SECONDS), "CloudEvent callback was not invoked");

            Package heartbeatResp = subTcpClient.io(MessageUtils.heartBeat(), 1_000L);
            Assertions.assertEquals(Command.HEARTBEAT_RESPONSE, heartbeatResp.getHeader().getCmd());
            Assertions.assertDoesNotThrow(() -> ceClient.subscribe("test-topic", SubscriptionMode.CLUSTERING, SubscriptionType.SYNC));
            Assertions.assertDoesNotThrow(ceClient::listen);
        } finally {
            releaseCallback.countDown();
        }

        Assertions.assertTrue(server.awaitCommand(Command.RESPONSE_TO_SERVER, 5, TimeUnit.SECONDS));
        Assertions.assertTrue(server.awaitCommand(Command.REQUEST_TO_CLIENT_ACK, 5, TimeUnit.SECONDS));
    }

    @Test
    void callbacksExecuteSeriallyInFifoOrderWithMaxConcurrencyOne() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        final int messageCount = 300;
        List<String> nonThreadSafeReceived = new ArrayList<>(messageCount);
        CountDownLatch allHandled = new CountDownLatch(messageCount);
        AtomicInteger activeCallbacks = new AtomicInteger();
        AtomicInteger maxConcurrency = new AtomicInteger();

        emClient.registerSubBusiHandler(msg -> {
            int current = activeCallbacks.incrementAndGet();
            maxConcurrency.accumulateAndGet(current, Math::max);
            try {
                if (nonThreadSafeReceived.size() % 10 == 0) {
                    Thread.yield();
                }
                nonThreadSafeReceived.add(msg.getBody());
            } finally {
                activeCallbacks.decrementAndGet();
                allHandled.countDown();
            }
            return Optional.empty();
        });

        emClient.getSubClient().init();
        TcpClient subTcpClient = (TcpClient) emClient.getSubClient();

        List<String> expectedBodies = new ArrayList<>(messageCount);
        for (int i = 0; i < messageCount; i++) {
            String body = "msg-" + i;
            expectedBodies.add(body);
            EventMeshMessage emMsg = EventMeshTestUtils.generateSyncRRMqMsg();
            emMsg.setBody(body);
            Command cmd = (i % 2 == 0) ? Command.ASYNC_MESSAGE_TO_CLIENT : Command.BROADCAST_MESSAGE_TO_CLIENT;
            server.pushToClient(MessageUtils.buildPackage(emMsg, cmd));
        }

        Package heartbeatResp = subTcpClient.io(MessageUtils.heartBeat(), 1_000L);
        Assertions.assertEquals(Command.HEARTBEAT_RESPONSE, heartbeatResp.getHeader().getCmd());

        Assertions.assertTrue(allHandled.await(10, TimeUnit.SECONDS), "Not all messages were handled in time");
        Assertions.assertEquals(1, maxConcurrency.get(), "Callbacks must execute serially with max concurrency 1");
        Assertions.assertEquals(expectedBodies, nonThreadSafeReceived, "Callbacks must preserve FIFO order");
        Assertions.assertTrue(server.awaitCommandCount(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, messageCount / 2, 5, TimeUnit.SECONDS));
        Assertions.assertTrue(server.awaitCommandCount(Command.BROADCAST_MESSAGE_TO_CLIENT_ACK, messageCount / 2, 5, TimeUnit.SECONDS));
    }

    @Test
    void closeDrainsInFlightCallbackAndDeliversAckBeforeClosingChannel() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        CountDownLatch callbackEntered = new CountDownLatch(1);
        CountDownLatch releaseCallback = new CountDownLatch(1);

        emClient.registerSubBusiHandler(msg -> {
            callbackEntered.countDown();
            try {
                releaseCallback.await(10, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            return Optional.empty();
        });

        emClient.getSubClient().init();

        Package push = MessageUtils.buildPackage(EventMeshTestUtils.generateSyncRRMqMsg(), Command.ASYNC_MESSAGE_TO_CLIENT);
        final String pushSeq = push.getHeader().getSeq();
        server.pushToClient(push);

        Assertions.assertTrue(callbackEntered.await(5, TimeUnit.SECONDS), "Callback did not start");

        AtomicReference<Throwable> closeError = new AtomicReference<>();
        CountDownLatch closeDone = new CountDownLatch(1);
        Thread closer = new Thread(() -> {
            try {
                emClient.close();
            } catch (Throwable t) {
                closeError.set(t);
            } finally {
                closeDone.countDown();
            }
        });
        closer.start();

        try {
            ExecutorService callbackExecutor = getCallbackExecutor((TcpClient) emClient.getSubClient());
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
            while (!callbackExecutor.isShutdown() && System.nanoTime() < deadline) {
                Thread.sleep(10);
            }
            Assertions.assertTrue(callbackExecutor.isShutdown(), "close() should initiate callbackExecutor shutdown");
        } finally {
            releaseCallback.countDown();
        }

        Assertions.assertTrue(closeDone.await(5, TimeUnit.SECONDS), "close() did not finish in time");
        Assertions.assertNull(closeError.get(), "close() threw unexpected error: " + closeError.get());
        Assertions.assertTrue(server.awaitCommandWithSeq(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, pushSeq, 5, TimeUnit.SECONDS),
            "Server must receive ACK from in-flight callback before channel closes");
        Assertions.assertTrue(server.awaitCommand(Command.CLIENT_GOODBYE_REQUEST, 5, TimeUnit.SECONDS));
    }

    @Test
    void nullSeqPushMessagesDeliverAllCallbacksWithoutDisconnecting() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        final int messageCount = 5;
        List<String> receivedBodies = new ArrayList<>(messageCount);
        CountDownLatch allReceived = new CountDownLatch(messageCount);
        emClient.registerSubBusiHandler(msg -> {
            receivedBodies.add(msg.getBody());
            allReceived.countDown();
            return Optional.empty();
        });

        emClient.getSubClient().init();

        List<String> expectedBodies = new ArrayList<>(messageCount);
        for (int i = 0; i < messageCount; i++) {
            String body = "null-seq-" + i;
            expectedBodies.add(body);
            EventMeshMessage emMsg = EventMeshTestUtils.generateSyncRRMqMsg();
            emMsg.setBody(body);
            Package push = MessageUtils.buildPackage(emMsg, Command.ASYNC_MESSAGE_TO_CLIENT);
            push.getHeader().setSeq(null);
            server.pushToClient(push);
        }

        Assertions.assertTrue(allReceived.await(5, TimeUnit.SECONDS), "All null-seq push messages should be delivered");
        Assertions.assertEquals(expectedBodies, receivedBodies);
        TcpClient subTcpClient = (TcpClient) emClient.getSubClient();
        Assertions.assertTrue(subTcpClient.isActive(), "Channel should remain active after null-seq pushes");

        Package heartbeatResp = subTcpClient.io(MessageUtils.heartBeat(), 1_000L);
        Assertions.assertEquals(Command.HEARTBEAT_RESPONSE, heartbeatResp.getHeader().getCmd());
    }

    @Test
    void closeCalledFromCallbackThreadDoesNotStallWaitingForSelfAndDropsQueuedBacklog() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        final int totalMessages = 50;
        CountDownLatch firstCallbackEntered = new CountDownLatch(1);
        CountDownLatch backlogEnqueued = new CountDownLatch(1);
        CountDownLatch closeFinished = new CountDownLatch(1);
        AtomicInteger callbackInvocations = new AtomicInteger();
        AtomicReference<Throwable> closeError = new AtomicReference<>();
        AtomicReference<Long> closeDurationMs = new AtomicReference<>();

        emClient.registerSubBusiHandler(msg -> {
            int count = callbackInvocations.incrementAndGet();
            if (count == 1) {
                firstCallbackEntered.countDown();
                try {
                    backlogEnqueued.await(5, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
                long startNanos = System.nanoTime();
                try {
                    emClient.getSubClient().close();
                } catch (Throwable t) {
                    closeError.set(t);
                } finally {
                    closeDurationMs.set(TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNanos));
                    closeFinished.countDown();
                }
            }
            return Optional.empty();
        });

        emClient.getSubClient().init();
        server.pushToClient(MessageUtils.buildPackage(EventMeshTestUtils.generateSyncRRMqMsg(), Command.ASYNC_MESSAGE_TO_CLIENT));
        Assertions.assertTrue(firstCallbackEntered.await(5, TimeUnit.SECONDS), "First callback did not start");

        for (int i = 1; i < totalMessages; i++) {
            EventMeshMessage emMsg = EventMeshTestUtils.generateSyncRRMqMsg();
            emMsg.setBody("backlog-" + i);
            server.pushToClient(MessageUtils.buildPackage(emMsg, Command.ASYNC_MESSAGE_TO_CLIENT));
        }

        // Wait briefly so pushed frames are read into the client's callbackQueue before self-close runs.
        Thread.sleep(100);
        backlogEnqueued.countDown();

        Assertions.assertTrue(closeFinished.await(5, TimeUnit.SECONDS), "Self-close inside callback did not finish");
        Assertions.assertNull(closeError.get(), "Self-close threw unexpected error: " + closeError.get());
        Assertions.assertTrue(closeDurationMs.get() < 4_000L,
            "Self-close should not wait full 5s awaitTermination timeout, actual=" + closeDurationMs.get() + "ms");

        ExecutorService callbackExecutor = getCallbackExecutor((TcpClient) emClient.getSubClient());
        Assertions.assertTrue(callbackExecutor.isShutdown());
        Assertions.assertTrue(callbackExecutor.awaitTermination(5, TimeUnit.SECONDS),
            "Callback executor should terminate promptly after self-close");
        Assertions.assertEquals(1, callbackInvocations.get(),
            "Queued backlog messages must not invoke user callbacks after self-close");
    }

    @Test
    void callbackExceptionIsIsolatedAndPreservesConnectionAndHeartbeats() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<EventMeshMessage> emClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), EventMeshMessage.class);
        client = emClient;

        AtomicBoolean shouldFail = new AtomicBoolean(true);
        AtomicInteger invocationCount = new AtomicInteger();
        CountDownLatch failedCallbackDone = new CountDownLatch(1);
        CountDownLatch secondCallbackDone = new CountDownLatch(1);

        emClient.registerSubBusiHandler(msg -> {
            invocationCount.incrementAndGet();
            if (shouldFail.compareAndSet(true, false)) {
                try {
                    throw new IllegalStateException("simulated user callback failure");
                } finally {
                    failedCallbackDone.countDown();
                }
            }
            secondCallbackDone.countDown();
            return Optional.empty();
        });

        emClient.getSubClient().init();
        TcpClient subTcpClient = (TcpClient) emClient.getSubClient();

        Package failingPush = MessageUtils.buildPackage(EventMeshTestUtils.generateSyncRRMqMsg(), Command.ASYNC_MESSAGE_TO_CLIENT);
        final String failingSeq = failingPush.getHeader().getSeq();
        server.pushToClient(failingPush);

        Assertions.assertTrue(failedCallbackDone.await(5, TimeUnit.SECONDS));
        Assertions.assertTrue(subTcpClient.isActive(), "Channel should remain active after callback throws");

        Package heartbeatResp = subTcpClient.io(MessageUtils.heartBeat(), 1_000L);
        Assertions.assertEquals(Command.HEARTBEAT_RESPONSE, heartbeatResp.getHeader().getCmd());

        Package healthyPush = MessageUtils.buildPackage(EventMeshTestUtils.generateSyncRRMqMsg(), Command.ASYNC_MESSAGE_TO_CLIENT);
        String healthySeq = healthyPush.getHeader().getSeq();
        server.pushToClient(healthyPush);

        Assertions.assertTrue(secondCallbackDone.await(5, TimeUnit.SECONDS));
        Assertions.assertTrue(server.awaitCommandWithSeq(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, healthySeq, 5, TimeUnit.SECONDS));
        Assertions.assertFalse(server.hasCommandWithSeq(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, failingSeq),
            "Failed callback must not send ACK");
        Assertions.assertEquals(2, invocationCount.get());
    }

    @Test
    void closeShutsDownSubClientCallbackExecutorCleanlyAndIsIdempotent() throws Exception {
        server = new TestPushTcpServer();
        EventMeshTCPClient<CloudEvent> ceClient =
            EventMeshTCPClientFactory.createEventMeshTCPClient(buildConfig(server.port), CloudEvent.class);
        client = ceClient;

        CountDownLatch callbackCompleted = new CountDownLatch(1);
        ceClient.registerSubBusiHandler(event -> {
            callbackCompleted.countDown();
            return Optional.empty();
        });

        ceClient.getSubClient().init();

        server.pushToClient(MessageUtils.buildPackage(newCloudEvent("close-check"), Command.ASYNC_MESSAGE_TO_CLIENT));
        Assertions.assertTrue(callbackCompleted.await(5, TimeUnit.SECONDS));
        Assertions.assertTrue(server.awaitCommand(Command.ASYNC_MESSAGE_TO_CLIENT_ACK, 5, TimeUnit.SECONDS));

        ceClient.close();

        ExecutorService callbackExecutor = getCallbackExecutor((TcpClient) ceClient.getSubClient());
        Assertions.assertTrue(callbackExecutor.isShutdown());
        Assertions.assertTrue(callbackExecutor.isTerminated());
        Assertions.assertDoesNotThrow(ceClient::close);
    }

    private static ExecutorService getCallbackExecutor(TcpClient tcpClient) throws Exception {
        Field field = TcpClient.class.getDeclaredField("callbackExecutor");
        field.setAccessible(true);
        return (ExecutorService) field.get(tcpClient);
    }

    private static CloudEvent newCloudEvent(String payload) {
        return CloudEventBuilder.v1()
            .withId(UUID.randomUUID().toString())
            .withSource(URI.create("eventmesh://test"))
            .withType("test.event")
            .withDataContentType(JsonFormat.CONTENT_TYPE)
            .withData(("{\"payload\":\"" + payload + "\"}").getBytes(StandardCharsets.UTF_8))
            .build();
    }

    private static EventMeshTCPClientConfig buildConfig(int port) {
        return EventMeshTCPClientConfig.builder()
            .host("127.0.0.1")
            .port(port)
            .userAgent(EventMeshTestUtils.generateClient1())
            .build();
    }

    private static final class TestPushTcpServer implements AutoCloseable {

        private final EventLoopGroup bossGroup = new NioEventLoopGroup(1);
        private final EventLoopGroup workerGroup = new NioEventLoopGroup(1);
        private final Channel serverChannel;
        private final int port;
        private final List<Channel> acceptedChannels = new CopyOnWriteArrayList<>();
        private final List<Package> receivedPackages = new CopyOnWriteArrayList<>();
        private final CountDownLatch acceptedLatch = new CountDownLatch(1);

        TestPushTcpServer() throws InterruptedException {
            ServerBootstrap bootstrap = new ServerBootstrap();
            bootstrap.group(bossGroup, workerGroup)
                .channel(NioServerSocketChannel.class)
                .childHandler(new ChannelInitializer<SocketChannel>() {

                    @Override
                    protected void initChannel(SocketChannel ch) {
                        acceptedChannels.add(ch);
                        ch.pipeline().addLast(new Codec.Encoder(), new Codec.Decoder(),
                            new SimpleChannelInboundHandler<Package>() {

                                @Override
                                protected void channelRead0(ChannelHandlerContext ctx, Package msg) {
                                    receivedPackages.add(msg);
                                    Command cmd = msg.getHeader().getCmd();
                                    Command respCmd = responseCommandFor(cmd);
                                    if (respCmd != null) {
                                        Package response = new Package(new Header(
                                            respCmd, 0, "ok", msg.getHeader().getSeq()));
                                        ctx.writeAndFlush(response);
                                    }
                                }
                            });
                        acceptedLatch.countDown();
                    }
                });
            serverChannel = bootstrap.bind("127.0.0.1", 0).sync().channel();
            port = ((InetSocketAddress) serverChannel.localAddress()).getPort();
        }

        void pushToClient(Package pkg) throws InterruptedException {
            Assertions.assertTrue(acceptedLatch.await(5, TimeUnit.SECONDS));
            acceptedChannels.get(0).writeAndFlush(pkg).sync();
        }

        boolean awaitCommand(Command command, long timeout, TimeUnit unit) throws InterruptedException {
            long deadline = System.nanoTime() + unit.toNanos(timeout);
            while (System.nanoTime() < deadline) {
                for (Package pkg : receivedPackages) {
                    if (pkg.getHeader().getCmd() == command) {
                        return true;
                    }
                }
                Thread.sleep(20);
            }
            return false;
        }

        boolean awaitCommandCount(Command command, int expectedCount, long timeout, TimeUnit unit) throws InterruptedException {
            long deadline = System.nanoTime() + unit.toNanos(timeout);
            while (System.nanoTime() < deadline) {
                int count = 0;
                for (Package pkg : receivedPackages) {
                    if (pkg.getHeader().getCmd() == command) {
                        count++;
                    }
                }
                if (count >= expectedCount) {
                    return true;
                }
                Thread.sleep(20);
            }
            return false;
        }

        boolean awaitCommandWithSeq(Command command, String seq, long timeout, TimeUnit unit) throws InterruptedException {
            long deadline = System.nanoTime() + unit.toNanos(timeout);
            while (System.nanoTime() < deadline) {
                if (hasCommandWithSeq(command, seq)) {
                    return true;
                }
                Thread.sleep(20);
            }
            return false;
        }

        boolean hasCommandWithSeq(Command command, String seq) {
            for (Package pkg : receivedPackages) {
                if (pkg.getHeader().getCmd() == command && seq.equals(pkg.getHeader().getSeq())) {
                    return true;
                }
            }
            return false;
        }

        private static Command responseCommandFor(Command cmd) {
            switch (cmd) {
                case HELLO_REQUEST:
                    return Command.HELLO_RESPONSE;
                case HEARTBEAT_REQUEST:
                    return Command.HEARTBEAT_RESPONSE;
                case SUBSCRIBE_REQUEST:
                    return Command.SUBSCRIBE_RESPONSE;
                case UNSUBSCRIBE_REQUEST:
                    return Command.UNSUBSCRIBE_RESPONSE;
                case LISTEN_REQUEST:
                    return Command.LISTEN_RESPONSE;
                case CLIENT_GOODBYE_REQUEST:
                    return Command.CLIENT_GOODBYE_RESPONSE;
                default:
                    return null;
            }
        }

        @Override
        public void close() throws InterruptedException {
            serverChannel.close().sync();
            workerGroup.shutdownGracefully(0, 1, TimeUnit.SECONDS).sync();
            bossGroup.shutdownGracefully(0, 1, TimeUnit.SECONDS).sync();
        }
    }
}
