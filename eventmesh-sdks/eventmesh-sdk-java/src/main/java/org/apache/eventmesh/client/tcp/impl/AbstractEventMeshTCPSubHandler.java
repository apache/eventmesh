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

package org.apache.eventmesh.client.tcp.impl;

import org.apache.eventmesh.client.tcp.common.MessageUtils;
import org.apache.eventmesh.client.tcp.common.RequestContext;
import org.apache.eventmesh.common.protocol.tcp.Command;
import org.apache.eventmesh.common.protocol.tcp.Package;
import org.apache.eventmesh.common.util.EventMeshThreadFactory;

import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.SimpleChannelInboundHandler;

import com.google.common.base.Preconditions;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public abstract class AbstractEventMeshTCPSubHandler<ProtocolMessage> extends SimpleChannelInboundHandler<Package> {

    private static final long DEFAULT_CALLBACK_KEEP_ALIVE_SECONDS = 60L;

    protected final ConcurrentHashMap<Object, RequestContext> contexts;

    private final ExecutorService callbackExecutor;

    public AbstractEventMeshTCPSubHandler(ConcurrentHashMap<Object, RequestContext> contexts) {
        this(contexts, createDefaultCallbackExecutor());
    }

    protected AbstractEventMeshTCPSubHandler(ConcurrentHashMap<Object, RequestContext> contexts,
        ExecutorService callbackExecutor) {
        this.contexts = contexts;
        this.callbackExecutor = Preconditions.checkNotNull(callbackExecutor, "callbackExecutor cannot be null");
    }

    private static ExecutorService createDefaultCallbackExecutor() {
        ThreadPoolExecutor executor = new ThreadPoolExecutor(
            1,
            1,
            DEFAULT_CALLBACK_KEEP_ALIVE_SECONDS,
            TimeUnit.SECONDS,
            new LinkedBlockingQueue<>(),
            new EventMeshThreadFactory("EventMeshTCPSubCallback", true));
        executor.allowCoreThreadTimeOut(true);
        return executor;
    }

    @Override
    protected void channelRead0(ChannelHandlerContext ctx, Package msg) throws Exception {
        Preconditions.checkNotNull(msg, "TCP package cannot be null");
        Preconditions.checkNotNull(msg.getHeader(), "TCP package header cannot be null");
        Command cmd = msg.getHeader().getCmd();
        log.info("|receive|type={}|msg={}", cmd, msg);
        switch (cmd) {
            case REQUEST_TO_CLIENT:
                dispatchPushMessage(ctx, msg, MessageUtils.requestToClientAck(msg));
                return;
            case ASYNC_MESSAGE_TO_CLIENT:
                dispatchPushMessage(ctx, msg, MessageUtils.asyncMessageAck(msg));
                return;
            case BROADCAST_MESSAGE_TO_CLIENT:
                dispatchPushMessage(ctx, msg, MessageUtils.broadcastMessageAck(msg));
                return;
            case SERVER_GOODBYE_REQUEST:
                // See AbstractEventMeshTCPPubHandler: no runtime path sends this command yet,
                // so the branch is unreachable today. A server-initiated disconnect should
                // tear the subscription down and surface it to the caller rather than be
                // dropped silently.
                log.warn("received unhandled SERVER_GOODBYE_REQUEST from {}: {}", ctx.channel().remoteAddress(), msg);
                return;
            default:
                break;
        }
        Object key = RequestContext.key(msg);
        RequestContext context = key != null ? contexts.remove(key) : null;
        if (context != null) {
            context.finish(msg);
        } else {
            log.warn("msg ignored,context not found.|{}|{}", cmd, msg);
        }
    }

    private void dispatchPushMessage(ChannelHandlerContext ctx, Package msg, Package ackPackage) {
        try {
            callbackExecutor.execute(() -> {
                try {
                    callback(getProtocolMessage(msg), ctx);
                    response(ackPackage);
                } catch (Throwable t) {
                    log.error("Failed to handle TCP push message|cmd={}|seq={}",
                        msg.getHeader().getCmd(), msg.getHeader().getSeq(), t);
                }
            });
        } catch (RejectedExecutionException ex) {
            log.warn("Dropped TCP push message because callback executor is shut down|cmd={}|seq={}",
                msg.getHeader().getCmd(), msg.getHeader().getSeq(), ex);
        }
    }

    public abstract ProtocolMessage getProtocolMessage(Package tcpPackage);

    public abstract void callback(ProtocolMessage protocolMessage, ChannelHandlerContext ctx);

    public abstract void response(Package tcpPackage);
}
