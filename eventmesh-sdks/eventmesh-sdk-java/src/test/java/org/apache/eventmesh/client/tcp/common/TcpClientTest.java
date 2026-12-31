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

import org.apache.eventmesh.client.tcp.conf.EventMeshTCPClientConfig;
import org.apache.eventmesh.common.protocol.tcp.Command;
import org.apache.eventmesh.common.protocol.tcp.Header;
import org.apache.eventmesh.common.protocol.tcp.Package;
import org.apache.eventmesh.common.protocol.tcp.codec.Codec;

import java.io.IOException;
import java.lang.reflect.Field;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Test;

import io.netty.bootstrap.ServerBootstrap;
import io.netty.channel.Channel;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.ChannelInitializer;
import io.netty.channel.EventLoopGroup;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioServerSocketChannel;

public class TcpClientTest {

    private TestTcpServer server;
    private TestTcpClient client;

    @AfterEach
    void tearDown() throws Exception {
        Thread.interrupted();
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
    void closeAfterConnectFailureReleasesWorkersWithoutNpe() throws Exception {
        int port = findClosedPort();
        client = new TestTcpClient(buildConfig(port));

        try (TestTcpClient ignored = client) {
            Assertions.assertThrows(Exception.class, () -> client.open(client.newResponseHandler()));
            Assertions.assertFalse(client.isActive());
        }

        Assertions.assertEquals(0, client.goodbyeCount.get());
        Assertions.assertTrue(getField(client, "workers", EventLoopGroup.class).isShutdown());
        Assertions.assertTrue(getField(client, "callbackExecutor", ExecutorService.class).isShutdown());
        Assertions.assertFalse(Thread.currentThread().isInterrupted());

        Assertions.assertDoesNotThrow(client::close);
        Assertions.assertEquals(0, client.goodbyeCount.get());
    }

    @Test
    void closeAfterNormalConnectSendsGoodbyeClosesChannelAndCancelsHeartbeat() throws Exception {
        server = new TestTcpServer();
        client = new TestTcpClient(buildConfig(server.port));

        client.open(client.newResponseHandler());
        client.heartbeat();
        final ScheduledFuture<?> heartTask = getField(client, "heartTask", ScheduledFuture.class);

        Assertions.assertTrue(client.isActive());
        Assertions.assertNotNull(heartTask);

        Assertions.assertDoesNotThrow(client::close);

        Assertions.assertEquals(1, client.goodbyeCount.get());
        Assertions.assertTrue(server.receivedCommands.contains(Command.CLIENT_GOODBYE_REQUEST));
        Assertions.assertTrue(server.disconnectedLatch.await(5, TimeUnit.SECONDS));
        Assertions.assertFalse(client.isActive());
        Assertions.assertTrue(heartTask.isCancelled());
        Assertions.assertNull(getField(client, "heartTask", ScheduledFuture.class));
        Assertions.assertTrue(getField(client, "workers", EventLoopGroup.class).isShutdown());
        Assertions.assertTrue(getField(client, "callbackExecutor", ExecutorService.class).isShutdown());
        Assertions.assertFalse(Thread.currentThread().isInterrupted());

        Assertions.assertDoesNotThrow(client::close);
        Assertions.assertEquals(1, client.goodbyeCount.get());
    }

    @Test
    void closeReleasesResourcesWhenGoodbyeFails() throws Exception {
        server = new TestTcpServer();
        client = new TestTcpClient(buildConfig(server.port));
        client.goodbyeFailure = new IOException("simulated goodbye failure");

        client.open(client.newResponseHandler());
        client.heartbeat();
        final ScheduledFuture<?> heartTask = getField(client, "heartTask", ScheduledFuture.class);
        Channel channel = getField(client, "channel", Channel.class);
        AtomicBoolean channelClosedBeforeWorkersShutdown = new AtomicBoolean(false);
        channel.closeFuture().addListener(f -> channelClosedBeforeWorkersShutdown.set(!channel.eventLoop().isShuttingDown()));

        Assertions.assertDoesNotThrow(client::close);

        Assertions.assertEquals(1, client.goodbyeCount.get());
        Assertions.assertTrue(channelClosedBeforeWorkersShutdown.get());
        Assertions.assertTrue(server.disconnectedLatch.await(5, TimeUnit.SECONDS));
        Assertions.assertFalse(client.isActive());
        Assertions.assertTrue(heartTask.isCancelled());
        Assertions.assertTrue(getField(client, "workers", EventLoopGroup.class).isShutdown());
        Assertions.assertFalse(Thread.currentThread().isInterrupted());
    }

    @Test
    void closeSkipsGoodbyeWhenServerAlreadyDisconnected() throws Exception {
        server = new TestTcpServer();
        client = new TestTcpClient(buildConfig(server.port));

        client.open(client.newResponseHandler());
        Assertions.assertTrue(client.isActive());

        server.closeAcceptedChannels();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (client.isActive() && System.nanoTime() < deadline) {
            Thread.sleep(20);
        }
        Assertions.assertFalse(client.isActive());

        Assertions.assertDoesNotThrow(client::close);

        Assertions.assertEquals(0, client.goodbyeCount.get());
        Assertions.assertTrue(getField(client, "workers", EventLoopGroup.class).isShutdown());
        Assertions.assertTrue(getField(client, "callbackExecutor", ExecutorService.class).isShutdown());
        Assertions.assertFalse(Thread.currentThread().isInterrupted());
    }

    @Test
    void closePreservesInterruptStatusAndInitiatesShutdown() throws Exception {
        server = new TestTcpServer();
        client = new TestTcpClient(buildConfig(server.port));
        client.goodbyeFailure = new InterruptedException("simulated interrupt");

        client.open(client.newResponseHandler());
        client.heartbeat();
        final ScheduledFuture<?> heartTask = getField(client, "heartTask", ScheduledFuture.class);

        Assertions.assertDoesNotThrow(client::close);

        boolean wasInterrupted = Thread.interrupted();
        Assertions.assertTrue(wasInterrupted);
        Assertions.assertTrue(heartTask.isCancelled());
        EventLoopGroup workers = getField(client, "workers", EventLoopGroup.class);
        Assertions.assertTrue(workers.isShuttingDown());
        Assertions.assertTrue(getField(client, "callbackExecutor", ExecutorService.class).isShutdown());
        Assertions.assertTrue(server.disconnectedLatch.await(5, TimeUnit.SECONDS));
        workers.terminationFuture().sync();
        Assertions.assertTrue(workers.isShutdown());
    }

    @Test
    void sendBeforeOpenThrowsIllegalStateException() throws Exception {
        int port = findClosedPort();
        client = new TestTcpClient(buildConfig(port));
        try (TestTcpClient ignored = client) {
            Assertions.assertThrows(IllegalStateException.class, () -> client.send(MessageUtils.heartBeat()));
        }
    }

    @Test
    void ioTimeoutAndSendFailureRemoveRequestContextWithoutLeak() throws Exception {
        server = new TestTcpServer();
        client = new TestTcpClient(buildConfig(server.port));

        Package failedBeforeOpen = MessageUtils.heartBeat();
        Assertions.assertThrows(IllegalStateException.class, () -> client.io(failedBeforeOpen, 200L));
        Assertions.assertFalse(client.contexts.containsKey(RequestContext.key(failedBeforeOpen)));

        client.open(client.newResponseHandler());
        Package timedOutRequest = MessageUtils.heartBeat();
        ExecutionException timeoutEx = Assertions.assertThrows(ExecutionException.class,
            () -> client.io(timedOutRequest, 200L));
        Assertions.assertTrue(hasCause(timeoutEx, TimeoutException.class),
            "Expected TimeoutException in cause chain, got: " + timeoutEx);
        Assertions.assertFalse(client.contexts.containsKey(RequestContext.key(timedOutRequest)));
    }

    private static boolean hasCause(Throwable throwable, Class<? extends Throwable> expectedType) {
        Throwable current = throwable;
        while (current != null) {
            if (expectedType.isInstance(current)) {
                return true;
            }
            current = current.getCause();
        }
        return false;
    }

    private static EventMeshTCPClientConfig buildConfig(int port) {
        return EventMeshTCPClientConfig.builder()
            .host("127.0.0.1")
            .port(port)
            .userAgent(EventMeshTestUtils.generateClient1())
            .build();
    }

    private static int findClosedPort() throws IOException {
        try (ServerSocket socket = new ServerSocket(0)) {
            return socket.getLocalPort();
        }
    }

    private static <T> T getField(TcpClient client, String fieldName, Class<T> type) throws Exception {
        Field field = TcpClient.class.getDeclaredField(fieldName);
        field.setAccessible(true);
        return type.cast(field.get(client));
    }

    private static final class TestTcpClient extends TcpClient {

        private final AtomicInteger goodbyeCount = new AtomicInteger();
        private Exception goodbyeFailure;

        TestTcpClient(EventMeshTCPClientConfig config) {
            super(config);
        }

        @Override
        protected void goodbye() throws Exception {
            goodbyeCount.incrementAndGet();
            if (goodbyeFailure != null) {
                throw goodbyeFailure;
            }
            super.goodbye();
        }

        private SimpleChannelInboundHandler<Package> newResponseHandler() {
            return new SimpleChannelInboundHandler<Package>() {

                @Override
                protected void channelRead0(ChannelHandlerContext ctx, Package msg) {
                    RequestContext context = contexts.remove(RequestContext.key(msg));
                    if (context != null) {
                        context.finish(msg);
                    }
                }
            };
        }
    }

    private static final class TestTcpServer implements AutoCloseable {

        private final EventLoopGroup bossGroup = new NioEventLoopGroup(1);
        private final EventLoopGroup workerGroup = new NioEventLoopGroup(1);
        private final Channel serverChannel;
        private final int port;
        private final List<Channel> acceptedChannels = new CopyOnWriteArrayList<>();
        private final List<Command> receivedCommands = new CopyOnWriteArrayList<>();
        private final CountDownLatch acceptedLatch = new CountDownLatch(1);
        private final CountDownLatch disconnectedLatch = new CountDownLatch(1);

        TestTcpServer() throws InterruptedException {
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
                                    Command cmd = msg.getHeader().getCommand();
                                    receivedCommands.add(cmd);
                                    if (cmd == Command.CLIENT_GOODBYE_REQUEST) {
                                        Package response = new Package(new Header(
                                            Command.CLIENT_GOODBYE_RESPONSE, 0, "ok", msg.getHeader().getSeq()));
                                        ctx.writeAndFlush(response);
                                    }
                                }

                                @Override
                                public void channelInactive(ChannelHandlerContext ctx) {
                                    disconnectedLatch.countDown();
                                }
                            });
                        acceptedLatch.countDown();
                    }
                });
            serverChannel = bootstrap.bind("127.0.0.1", 0).sync().channel();
            port = ((InetSocketAddress) serverChannel.localAddress()).getPort();
        }

        void closeAcceptedChannels() throws InterruptedException {
            Assertions.assertTrue(acceptedLatch.await(5, TimeUnit.SECONDS));
            for (Channel ch : acceptedChannels) {
                if (ch.isOpen()) {
                    ch.close().sync();
                }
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
