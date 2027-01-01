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
import org.apache.eventmesh.common.protocol.tcp.Package;
import org.apache.eventmesh.common.protocol.tcp.UserAgent;
import org.apache.eventmesh.common.protocol.tcp.codec.Codec;
import org.apache.eventmesh.common.util.EventMeshThreadFactory;
import org.apache.eventmesh.common.util.ThreadPoolFactory;

import java.io.Closeable;
import java.net.InetSocketAddress;
import java.security.NoSuchAlgorithmException;
import java.security.SecureRandom;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

import io.netty.bootstrap.Bootstrap;
import io.netty.buffer.PooledByteBufAllocator;
import io.netty.channel.AdaptiveRecvByteBufAllocator;
import io.netty.channel.Channel;
import io.netty.channel.ChannelDuplexHandler;
import io.netty.channel.ChannelFuture;
import io.netty.channel.ChannelFutureListener;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.ChannelInitializer;
import io.netty.channel.ChannelOption;
import io.netty.channel.EventLoopGroup;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioSocketChannel;
import io.netty.util.concurrent.Future;

import com.google.common.base.Preconditions;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public abstract class TcpClient implements Closeable {

    protected static int CLIENTNO = 0;

    static {
        try {
            CLIENTNO = SecureRandom.getInstanceStrong().nextInt(1000);
        } catch (NoSuchAlgorithmException e) {
            log.error("Failed to generate a random number!", e);
        }
    }

    protected final transient ConcurrentHashMap<Object, RequestContext> contexts = new ConcurrentHashMap<>();

    private final transient AtomicReference<Thread> callbackThreadRef = new AtomicReference<>();

    private final transient BlockingQueue<Runnable> callbackQueue = new LinkedBlockingQueue<>();

    protected final transient ExecutorService callbackExecutor = createCallbackExecutor();

    private static final long CALLBACK_EXECUTOR_SHUTDOWN_TIMEOUT_SECONDS = 5L;

    protected final transient String host;
    protected final transient int port;
    protected final transient UserAgent userAgent;

    private final transient Bootstrap bootstrap = new Bootstrap();

    private final transient EventLoopGroup workers = new NioEventLoopGroup();

    private transient volatile Channel channel;

    private transient volatile ScheduledFuture<?> heartTask;

    protected static final ScheduledExecutorService scheduler = ThreadPoolFactory.createScheduledExecutor(Runtime.getRuntime().availableProcessors(),
        new EventMeshThreadFactory("TCPClientScheduler", true));

    /**
     * Virtual-thread executor for offloading blocking response waits in {@link #io}. Previously
     * {@code CompletableFuture.supplyAsync} ran these on the shared {@code ForkJoinPool.commonPool},
     * starving it under many concurrent blocking waits. A virtual-thread-per-task executor parks each
     * wait on its own carrier-free thread instead.
     */
    private static final ExecutorService asyncPool = Executors.newVirtualThreadPerTaskExecutor();

    public TcpClient(EventMeshTCPClientConfig eventMeshTcpClientConfig) {
        Preconditions.checkNotNull(eventMeshTcpClientConfig, "EventMeshTcpClientConfig cannot be null");
        Preconditions.checkNotNull(eventMeshTcpClientConfig.getHost(), "Host cannot be null");
        Preconditions.checkState(eventMeshTcpClientConfig.getPort() > 0, "port is not validated");
        this.host = eventMeshTcpClientConfig.getHost();
        this.port = eventMeshTcpClientConfig.getPort();
        this.userAgent = eventMeshTcpClientConfig.getUserAgent();
    }

    protected synchronized void open(SimpleChannelInboundHandler<Package> handler) throws Exception {
        bootstrap.group(workers);
        bootstrap.channel(NioSocketChannel.class);
        bootstrap.option(ChannelOption.CONNECT_TIMEOUT_MILLIS, 1_000)
            .option(ChannelOption.SO_KEEPALIVE, true)
            .option(ChannelOption.SO_SNDBUF, 64 * 1024)
            .option(ChannelOption.SO_RCVBUF, 64 * 1024)
            .option(ChannelOption.RCVBUF_ALLOCATOR, new AdaptiveRecvByteBufAllocator(1024, 8192, 65536))
            .option(ChannelOption.ALLOCATOR, PooledByteBufAllocator.DEFAULT);
        bootstrap.handler(new ChannelInitializer<SocketChannel>() {

            @Override
            public void initChannel(SocketChannel ch) {
                ch.pipeline().addLast(new Codec.Encoder(), new Codec.Decoder())
                    .addLast(handler, newExceptionHandler());
            }
        });

        ChannelFuture f = bootstrap.connect(host, port).sync();
        channel = f.channel();
        InetSocketAddress localAddress = (InetSocketAddress) channel.localAddress();
        if (localAddress != null) {
            log.info("connected|local={}:{}|server={}", localAddress.getAddress().getHostAddress(), localAddress.getPort(), host + ":" + port);
        }
    }

    @Override
    public synchronized void close() {
        ScheduledFuture<?> currentHeartTask = heartTask;
        if (currentHeartTask != null) {
            currentHeartTask.cancel(false);
            heartTask = null;
        }
        Channel currentChannel = channel;
        Object remoteAddress = remoteAddress(currentChannel);
        try {
            shutdownCallbackExecutor(remoteAddress);
            if (currentChannel != null) {
                if (currentChannel.isActive()) {
                    try {
                        goodbye();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        log.warn("send goodbye failed when closing tcp client.|remote address={}", remoteAddress, e);
                    } catch (Exception e) {
                        log.warn("send goodbye failed when closing tcp client.|remote address={}", remoteAddress, e);
                    }
                }
                if (currentChannel.isOpen()) {
                    ChannelFuture closeFuture = currentChannel.close();
                    if (!Thread.currentThread().isInterrupted()) {
                        closeFuture.sync();
                    }
                }
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            log.warn("close tcp client failed.|remote address={}", remoteAddress, e);
        } catch (Exception e) {
            log.warn("close tcp client failed.|remote address={}", remoteAddress, e);
        } finally {
            channel = null;
            if (!workers.isShuttingDown()) {
                try {
                    Future<?> shutdownFuture = workers.shutdownGracefully();
                    if (!Thread.currentThread().isInterrupted()) {
                        shutdownFuture.sync();
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    log.warn("shutdown tcp client workers failed.|remote address={}", remoteAddress, e);
                } catch (Exception e) {
                    log.warn("shutdown tcp client workers failed.|remote address={}", remoteAddress, e);
                }
            }
        }
    }

    protected void heartbeat() {
        if (heartTask == null) {
            synchronized (TcpClient.class) {
                heartTask = scheduler.scheduleAtFixedRate(() -> {
                    try {
                        if (!isActive()) {
                            reconnect();
                        }
                        Package msg = MessageUtils.heartBeat();
                        io(msg, EventMeshCommon.DEFAULT_TIME_OUT_MILLS);
                        log.debug("heart beat start {}", msg);
                    } catch (Exception e) {
                        // ignore
                    }
                }, EventMeshCommon.HEARTBEAT, EventMeshCommon.HEARTBEAT, TimeUnit.MILLISECONDS);
            }
        }
    }

    protected synchronized void reconnect() throws Exception {
        ChannelFuture f = bootstrap.connect(host, port).sync();
        channel = f.channel();
    }

    protected boolean isActive() {
        Channel currentChannel = channel;
        return currentChannel != null && currentChannel.isActive();
    }

    protected void send(Package msg) throws Exception {
        Channel currentChannel = channel;
        if (currentChannel == null) {
            throw new IllegalStateException("TCP channel is not initialized");
        }
        if (currentChannel.isWritable()) {
            currentChannel.writeAndFlush(msg).addListener((ChannelFutureListener) future -> {
                if (!future.isSuccess()) {
                    log.warn("send msg failed", future.cause());
                }
            });
        } else {
            currentChannel.writeAndFlush(msg).sync();
        }
    }

    protected Package io(Package msg, long timeout) throws Exception {
        Object key = RequestContext.key(msg);
        RequestContext context = RequestContext.context(key, msg);
        RequestContext previousContext = contexts.putIfAbsent(key, context);
        if (previousContext != null) {
            log.info("duplicate key : {}", key);
        }
        try {
            send(msg);
            Supplier<Package> supplier = () -> {
                try {
                    return context.getResponse(timeout);
                } catch (ExecutionException | InterruptedException | TimeoutException exception) {
                    throw new RuntimeException(exception);
                }
            };
            return CompletableFuture.supplyAsync(supplier, asyncPool).get();
        } finally {
            contexts.remove(key, context);
        }
    }

    // todo: remove hello
    protected void hello() throws Exception {
        Package msg = MessageUtils.hello(userAgent);
        this.io(msg, EventMeshCommon.DEFAULT_TIME_OUT_MILLS);
    }

    // todo: remove goodbye
    protected void goodbye() throws Exception {
        Package msg = MessageUtils.goodbye();
        this.io(msg, EventMeshCommon.DEFAULT_TIME_OUT_MILLS);
    }

    private ExecutorService createCallbackExecutor() {
        EventMeshThreadFactory delegate = new EventMeshThreadFactory("EventMeshTCPCallback", true);
        return new ThreadPoolExecutor(
            1,
            1,
            0L,
            TimeUnit.MILLISECONDS,
            callbackQueue,
            runnable -> {
                Thread thread = delegate.newThread(runnable);
                callbackThreadRef.set(thread);
                return thread;
            });
    }

    private void shutdownCallbackExecutor(Object remoteAddress) {
        if (callbackExecutor.isShutdown()) {
            return;
        }
        callbackExecutor.shutdown();
        if (Thread.currentThread() == callbackThreadRef.get()) {
            callbackQueue.clear();
            return;
        }
        if (Thread.currentThread().isInterrupted()) {
            callbackExecutor.shutdownNow();
            return;
        }
        try {
            if (!callbackExecutor.awaitTermination(CALLBACK_EXECUTOR_SHUTDOWN_TIMEOUT_SECONDS, TimeUnit.SECONDS)) {
                log.warn("tcp client callback executor did not terminate in time, forcing shutdown.|remote address={}",
                    remoteAddress);
                callbackExecutor.shutdownNow();
            }
        } catch (InterruptedException e) {
            callbackExecutor.shutdownNow();
            Thread.currentThread().interrupt();
            log.warn("shutdown tcp client callback executor failed.|remote address={}", remoteAddress, e);
        } catch (Exception e) {
            log.warn("shutdown tcp client callback executor failed.|remote address={}", remoteAddress, e);
        }
    }

    private Object remoteAddress(Channel currentChannel) {
        if (currentChannel != null && currentChannel.remoteAddress() != null) {
            return currentChannel.remoteAddress();
        }
        return host + ":" + port;
    }

    private ChannelDuplexHandler newExceptionHandler() {
        return new ChannelDuplexHandler() {

            @Override
            public void exceptionCaught(ChannelHandlerContext ctx, Throwable cause) {
                log.info("exceptionCaught, close connection.|remote address={}", ctx.channel().remoteAddress(), cause);
                ctx.close();
            }
        };
    }
}
