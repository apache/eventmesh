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

package org.apache.eventmesh.runtime.http;

import org.apache.eventmesh.runtime.edge.AckStateMachine;
import org.apache.eventmesh.runtime.edge.EdgeRequestContext;
import org.apache.eventmesh.runtime.edge.EdgeTraceContext;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.metrics.UniMetrics;
import org.apache.eventmesh.runtime.push.ConnectionPushPump;
import org.apache.eventmesh.runtime.push.WsConnection;
import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;
import org.apache.eventmesh.runtime.security.gate.RequestContext;

import java.net.InetSocketAddress;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.TimeUnit;

import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLEngine;

import io.netty.bootstrap.ServerBootstrap;
import io.netty.channel.Channel;
import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.ChannelInitializer;
import io.netty.channel.ChannelPipeline;
import io.netty.channel.EventLoopGroup;
import io.netty.channel.SimpleChannelInboundHandler;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.SocketChannel;
import io.netty.channel.socket.nio.NioServerSocketChannel;
import io.netty.handler.codec.http.HttpObjectAggregator;
import io.netty.handler.codec.http.HttpServerCodec;
import io.netty.handler.codec.http.websocketx.TextWebSocketFrame;
import io.netty.handler.codec.http.websocketx.WebSocketFrame;
import io.netty.handler.codec.http.websocketx.WebSocketServerProtocolHandler;
import io.netty.handler.ssl.SslHandler;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * WebSocket push transport (§7.2 / §15.6 — default main push transport). A standalone netty server
 * (sibling to {@link UniHttpServer}, because the JDK {@code com.sun.net.httpserver} does not support
 * the WebSocket upgrade). Serves {@code ws://host:port/events/stream?clientId=...}: after the
 * handshake each connection owns a {@link WsConnection} and a {@link ConnectionPushPump} that drains
 * the subscriber's {@link org.apache.eventmesh.runtime.push.PushService} buffer onto it.
 *
 * <p>Inbound text frames are control messages: {@code {"type":"ack","deliveryId":"..."}} advances the
 * reliability layer; {@code {"type":"unsubscribe"}} is best-effort. Outbound push uses the same
 * buffered + ACK-tracked contract as long-polling and SSE, so retry/DLQ (§13.3) is shared.</p>
 */
@Slf4j
public class UniWsServer {

    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final String WS_PATH = "/events/stream";
    private static final long PUMP_INTERVAL_MS = 50L;

    private final UniIngressService ingress;
    private SSLContext sslContext;
    private volatile org.apache.eventmesh.runtime.security.gate.SecurityGate securityGate;
    private volatile boolean needClientAuth;
    private EventLoopGroup boss;
    private EventLoopGroup worker;
    private Channel serverChannel;

    public UniWsServer(UniIngressService ingress) {
        this.ingress = ingress;
    }

    /** Enable TLS (wss://) on the WebSocket port. */
    public UniWsServer withTls(SSLContext sslContext) {
        this.sslContext = sslContext;
        return this;
    }

    /** Require a client certificate (mTLS) on the WebSocket port. No-op when TLS isn't enabled. */
    public UniWsServer withClientAuth(boolean needClientAuth) {
        this.needClientAuth = needClientAuth;
        return this;
    }

    /**
     * Install the ingress security gate (issue #5452). When set, every handshake is checked as a
     * SUBSCRIBE operation before the WebSocket upgrade completes, so an unauthenticated client
     * never gets a {@link WsConnection} or a pump over another subscriber's buffer.
     */
    public UniWsServer withSecurityGate(org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
        this.securityGate = gate;
        return this;
    }

    /**
     * Bind to {@code port} (0 = auto-select) and start serving WS handshakes.
     *
     * @return the actual bound port
     */
    public int start(int port) throws InterruptedException {
        // Daemon netty threads so a JVM that shuts down the server (tests / clean exit) isn't held
        // alive by the event-loop groups — the runtime's stop() still shuts them down gracefully.
        boss = new NioEventLoopGroup(1, new io.netty.util.concurrent.DefaultThreadFactory("uni-ws-boss", true));
        worker = new NioEventLoopGroup(new io.netty.util.concurrent.DefaultThreadFactory("uni-ws-worker", true));
        ServerBootstrap b = new ServerBootstrap();
        b.group(boss, worker)
            .channel(NioServerSocketChannel.class)
            .childHandler(new ChannelInitializer<SocketChannel>() {

                @Override
                protected void initChannel(SocketChannel ch) {
                    ChannelPipeline p = ch.pipeline();
                    if (sslContext != null) {
                        SSLEngine engine = sslContext.createSSLEngine();
                        engine.setUseClientMode(false);
                        engine.setNeedClientAuth(needClientAuth);
                        p.addLast(new SslHandler(engine));
                    }
                    p.addLast(new HttpServerCodec());
                    p.addLast(new HttpObjectAggregator(65536));
                    if (securityGate != null) {
                        // #5452: authenticate before the upgrade, not after.
                        p.addLast(new WsAuthHandler(securityGate));
                    }
                    p.addLast(new WebSocketServerProtocolHandler(
                        io.netty.handler.codec.http.websocketx.WebSocketServerProtocolConfig.newBuilder()
                            .websocketPath(WS_PATH)
                            .checkStartsWith(true)
                            .build()));
                    p.addLast(new WsFrameHandler());
                }
            });
        serverChannel = b.bind(port).sync().channel();
        int bound = ((InetSocketAddress) serverChannel.localAddress()).getPort();
        log.info("uni WebSocket server started on port {} ({})", bound, sslContext != null ? "wss" : "ws");
        return bound;
    }

    public void stop() {
        if (serverChannel != null) {
            serverChannel.close();
        }
        if (boss != null) {
            boss.shutdownGracefully(0, 5, TimeUnit.SECONDS);
        }
        if (worker != null) {
            worker.shutdownGracefully(0, 5, TimeUnit.SECONDS);
        }
    }

    /**
     * Runs the security gate on the handshake request (#5452). A denied handshake gets a plain
     * HTTP error response and the channel is closed — the upgrade never happens, so no
     * {@link WsConnection} and no push pump are created.
     */
    private final class WsAuthHandler extends io.netty.channel.ChannelInboundHandlerAdapter {

        private final org.apache.eventmesh.runtime.security.gate.SecurityGate gate;

        WsAuthHandler(org.apache.eventmesh.runtime.security.gate.SecurityGate gate) {
            this.gate = gate;
        }

        @Override
        public void channelRead(ChannelHandlerContext ctx, Object msg) throws Exception {
            if (msg instanceof io.netty.handler.codec.http.FullHttpRequest) {
                long startedNanos = System.nanoTime();
                boolean failed = false;
                io.netty.handler.codec.http.FullHttpRequest req =
                    (io.netty.handler.codec.http.FullHttpRequest) msg;
                try {
                    var context = subscriptionContext(req, ctx);
                    var decision = gate.authorizeSubscription(context);
                    if (!decision.isAllowed()) {
                        failed = true;
                        UniMetrics metrics = ingress.getMetrics();
                        if (metrics != null) {
                            metrics.incEdgeAuthRejected();
                        }
                        reject(ctx, req, decision.getRejectStatus(), decision.getReason());
                        return;
                    }
                    try {
                        var connection = gate.reserveConnection(context);
                        ctx.channel().closeFuture().addListener(closed -> connection.close());
                    } catch (QuotaExceededException exhausted) {
                        failed = true;
                        reject(ctx, req, 429, exhausted.getMessage());
                        return;
                    }
                } finally {
                    // #5711: the WS handshake is a transport-edge request like an HTTP call, so it
                    // feeds the same edge metrics contract.
                    UniMetrics metrics = ingress.getMetrics();
                    if (metrics != null) {
                        metrics.incEdgeRequest();
                        if (failed) {
                            metrics.incEdgeError();
                        }
                        metrics.addEdgeLatencyNanos(System.nanoTime() - startedNanos);
                    }
                }
            }
            ctx.fireChannelRead(msg);
        }

        private RequestContext subscriptionContext(
            io.netty.handler.codec.http.FullHttpRequest req, ChannelHandlerContext ctx) {
            String clientId = parseClientId(req.uri());
            String credential = req.headers().get("Authorization");
            String remote = ctx.channel().remoteAddress() instanceof InetSocketAddress
                ? ((InetSocketAddress) ctx.channel().remoteAddress()).getAddress().getHostAddress() : null;
            return EdgeRequestContext.builder(
                    RequestContext.Operation.SUBSCRIBE, "ws", null, clientId, null,
                    credential, remote,
                    EdgeTraceContext.extract(name -> req.headers().get(name)))
                .build();
        }

        private void reject(ChannelHandlerContext ctx,
            io.netty.handler.codec.http.FullHttpRequest req, int status, String reason) {
            byte[] body = ("{\"error\":\"" + (reason == null ? "denied" : reason.replace('"', '\'')) + "\"}")
                .getBytes(StandardCharsets.UTF_8);
            io.netty.handler.codec.http.FullHttpResponse response =
                new io.netty.handler.codec.http.DefaultFullHttpResponse(
                    io.netty.handler.codec.http.HttpVersion.HTTP_1_1,
                    io.netty.handler.codec.http.HttpResponseStatus.valueOf(status),
                    io.netty.buffer.Unpooled.wrappedBuffer(body));
            response.headers().set(io.netty.handler.codec.http.HttpHeaderNames.CONTENT_TYPE, "application/json");
            response.headers().setInt(io.netty.handler.codec.http.HttpHeaderNames.CONTENT_LENGTH, body.length);
            ctx.writeAndFlush(response).addListener(io.netty.channel.ChannelFutureListener.CLOSE);
            log.warn("ws handshake denied for {}: {} ({})", req.uri(), reason, status);
            req.release();
        }
    }

    /**
     * Per-channel WS handler. Netty creates one instance per connection (handler is not sharable),
     * so the {@code clientId}/{@code connection}/{@code pump} fields are naturally per-connection.
     */
    private final class WsFrameHandler extends SimpleChannelInboundHandler<WebSocketFrame> {

        private String clientId;
        private WsConnection connection;
        private ConnectionPushPump pump;
        private io.netty.util.concurrent.ScheduledFuture<?> pumpTask;

        @Override
        public void userEventTriggered(ChannelHandlerContext ctx, Object evt) {
            if (evt instanceof WebSocketServerProtocolHandler.HandshakeComplete) {
                WebSocketServerProtocolHandler.HandshakeComplete hs = (WebSocketServerProtocolHandler.HandshakeComplete) evt;
                clientId = parseClientId(hs.requestUri());
                if (clientId == null) {
                    log.warn("ws handshake without clientId ({}), closing", hs.requestUri());
                    ctx.close();
                    return;
                }
                ingress.getPushService().register(clientId);
                connection = new WsConnection(ctx.channel());
                pump = new ConnectionPushPump(ingress.getPushService(), clientId, connection);
                pumpTask = ctx.channel().eventLoop().scheduleAtFixedRate(() -> {
                    try {
                        pump.pumpOnce(100);
                    } catch (Throwable t) {
                        log.debug("ws pump error for {}: {}", clientId, t.toString());
                    }
                }, PUMP_INTERVAL_MS, PUMP_INTERVAL_MS, TimeUnit.MILLISECONDS);
                log.info("ws subscriber connected: clientId={}", clientId);
            }
        }

        @Override
        protected void channelRead0(ChannelHandlerContext ctx, WebSocketFrame frame) {
            if (!(frame instanceof TextWebSocketFrame) || clientId == null) {
                return;
            }
            handleControl(((TextWebSocketFrame) frame).text());
        }

        private void handleControl(String text) {
            try {
                JsonNode node = MAPPER.readTree(text);
                String type = node.has("type") ? node.get("type").asText() : null;
                if ("ack".equals(type) && node.has("deliveryId")) {
                    // #5711: use the shared ACK state machine so the ownership check (#5453) and
                    // the fenced-owner outcome (#5432) apply on the WS transport too.
                    AckStateMachine.Result result =
                        AckStateMachine.acknowledge(ingress, node.get("deliveryId").asText(), clientId);
                    if (!result.accepted()) {
                        log.debug("ws ack not accepted from {}: {} ({})",
                            clientId, result.message(), result.outcome());
                    }
                } else if ("unsubscribe".equals(type)) {
                    log.debug("ws unsubscribe control frame from {}", clientId);
                }
            } catch (Exception e) {
                log.debug("ws control frame parse error from {}: {}", clientId, e.toString());
            }
        }

        @Override
        public void channelInactive(ChannelHandlerContext ctx) {
            if (pumpTask != null) {
                pumpTask.cancel(false);
            }
            if (connection != null) {
                connection.close();
            }
            if (clientId != null) {
                log.info("ws subscriber disconnected: clientId={}", clientId);
            }
        }
    }

    /** {@code clientId} query parameter of the handshake URI, or {@code null} when absent. */
    private static String parseClientId(String requestUri) {
        int q = requestUri.indexOf('?');
        if (q < 0) {
            return null;
        }
        for (String pair : requestUri.substring(q + 1).split("&")) {
            int eq = pair.indexOf('=');
            if (eq > 0 && pair.substring(0, eq).equals("clientId")) {
                return URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8);
            }
        }
        return null;
    }
}
