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

import org.apache.eventmesh.client.tcp.common.RequestContext;
import org.apache.eventmesh.common.protocol.tcp.Command;
import org.apache.eventmesh.common.protocol.tcp.Header;
import org.apache.eventmesh.common.protocol.tcp.Package;
import org.apache.eventmesh.common.util.EventMeshThreadFactory;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Assertions;
import org.junit.jupiter.api.Test;

import io.netty.channel.ChannelHandlerContext;
import io.netty.channel.embedded.EmbeddedChannel;

public class AbstractEventMeshTCPSubHandlerTest {

    private ExecutorService executor;

    @AfterEach
    void tearDown() {
        if (executor != null) {
            executor.shutdownNow();
            executor = null;
        }
    }

    private static ExecutorService newSingleTestExecutor() {
        return Executors.newSingleThreadExecutor(new EventMeshThreadFactory("TestSubCallback", true));
    }

    @Test
    void pushMessagesRunOffEventLoopInOrderSendExpectedAckAndDoNotTouchContexts() throws Exception {
        executor = newSingleTestExecutor();
        ConcurrentHashMap<Object, RequestContext> contexts = new ConcurrentHashMap<>();
        RequestContext unrelated = new RequestContext("seq-1", new Package(new Header(Command.HEARTBEAT_REQUEST, 0, null, "seq-1")));
        contexts.put("seq-1", unrelated);

        CountDownLatch handled = new CountDownLatch(3);
        List<Command> ackCommands = new ArrayList<>();
        List<String> receivedOrder = new ArrayList<>();
        List<Thread> callbackThreads = new ArrayList<>();

        AbstractEventMeshTCPSubHandler<String> handler = new AbstractEventMeshTCPSubHandler<String>(contexts, executor) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                return String.valueOf(tcpPackage.getBody());
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                callbackThreads.add(Thread.currentThread());
                receivedOrder.add(protocolMessage);
            }

            @Override
            public void response(Package tcpPackage) {
                ackCommands.add(tcpPackage.getHeader().getCmd());
                handled.countDown();
            }
        };

        EmbeddedChannel channel = new EmbeddedChannel(handler);
        Thread callerThread = Thread.currentThread();
        try {
            channel.writeInbound(new Package(new Header(Command.REQUEST_TO_CLIENT, 0, null, "seq-1"), "req"));
            channel.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, "seq-2"), "async"));
            channel.writeInbound(new Package(new Header(Command.BROADCAST_MESSAGE_TO_CLIENT, 0, null, "seq-3"), "broadcast"));

            Assertions.assertTrue(handled.await(5, TimeUnit.SECONDS));
            Assertions.assertEquals(3, callbackThreads.size());
            for (Thread t : callbackThreads) {
                Assertions.assertNotSame(callerThread, t);
            }
            Assertions.assertEquals(Arrays.asList("req", "async", "broadcast"), receivedOrder);
            Assertions.assertEquals(Arrays.asList(
                Command.REQUEST_TO_CLIENT_ACK,
                Command.ASYNC_MESSAGE_TO_CLIENT_ACK,
                Command.BROADCAST_MESSAGE_TO_CLIENT_ACK), ackCommands);
            Assertions.assertSame(unrelated, contexts.get("seq-1"), "Push message must not consume RequestContext");
            Assertions.assertFalse(unrelated.future().isDone());
        } finally {
            channel.finishAndReleaseAll();
        }
    }

    @Test
    void heartbeatResponseCompletesImmediatelyWhileCallbackIsBlocked() throws Exception {
        executor = newSingleTestExecutor();
        ConcurrentHashMap<Object, RequestContext> contexts = new ConcurrentHashMap<>();
        CountDownLatch callbackEntered = new CountDownLatch(1);
        CountDownLatch releaseCallback = new CountDownLatch(1);

        AbstractEventMeshTCPSubHandler<String> handler = new AbstractEventMeshTCPSubHandler<String>(contexts, executor) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                return String.valueOf(tcpPackage.getBody());
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                callbackEntered.countDown();
                try {
                    releaseCallback.await(10, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }

            @Override
            public void response(Package tcpPackage) {
                // no-op
            }
        };

        EmbeddedChannel channel = new EmbeddedChannel(handler);
        try {
            channel.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, "push-1"), "slow"));
            Assertions.assertTrue(callbackEntered.await(5, TimeUnit.SECONDS));

            Package hbReq = new Package(new Header(Command.HEARTBEAT_REQUEST, 0, null, "hb-1"));
            RequestContext hbCtx = new RequestContext("hb-1", hbReq);
            contexts.put("hb-1", hbCtx);

            Package hbResp = new Package(new Header(Command.HEARTBEAT_RESPONSE, 0, "ok", "hb-1"));
            channel.writeInbound(hbResp);

            Assertions.assertSame(hbResp, hbCtx.getResponse(1, TimeUnit.SECONDS));
            Assertions.assertNull(contexts.get("hb-1"));
        } finally {
            releaseCallback.countDown();
            channel.finishAndReleaseAll();
        }
    }

    @Test
    void rejectedExecutionAfterExecutorShutdownIsHandledWithoutThrowing() {
        executor = newSingleTestExecutor();
        executor.shutdown();

        ConcurrentHashMap<Object, RequestContext> contexts = new ConcurrentHashMap<>();
        AtomicReference<Boolean> callbackInvoked = new AtomicReference<>(false);

        AbstractEventMeshTCPSubHandler<String> handler = new AbstractEventMeshTCPSubHandler<String>(contexts, executor) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                return String.valueOf(tcpPackage.getBody());
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                callbackInvoked.set(true);
            }

            @Override
            public void response(Package tcpPackage) {
                callbackInvoked.set(true);
            }
        };

        EmbeddedChannel channel = new EmbeddedChannel(handler);
        try {
            Assertions.assertDoesNotThrow(() ->
                channel.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, "push-after-close"), "payload")));
            Assertions.assertFalse(callbackInvoked.get());
        } finally {
            channel.finishAndReleaseAll();
        }
    }

    @Test
    void deserializationFailureIsIsolatedAndSkipsAck() throws Exception {
        executor = newSingleTestExecutor();
        ConcurrentHashMap<Object, RequestContext> contexts = new ConcurrentHashMap<>();
        CountDownLatch attempted = new CountDownLatch(1);
        List<Package> acks = new CopyOnWriteArrayList<>();

        AbstractEventMeshTCPSubHandler<String> handler = new AbstractEventMeshTCPSubHandler<String>(contexts, executor) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                attempted.countDown();
                throw new IllegalArgumentException("bad payload");
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                Assertions.fail("callback should not run when deserialization fails");
            }

            @Override
            public void response(Package tcpPackage) {
                acks.add(tcpPackage);
            }
        };

        EmbeddedChannel channel = new EmbeddedChannel(handler);
        try {
            Assertions.assertDoesNotThrow(() ->
                channel.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, "bad-seq"), "bad")));
            Assertions.assertTrue(attempted.await(5, TimeUnit.SECONDS));
            executor.shutdown();
            Assertions.assertTrue(executor.awaitTermination(5, TimeUnit.SECONDS));
            Assertions.assertTrue(acks.isEmpty());
            Assertions.assertTrue(channel.isActive());
        } finally {
            channel.finishAndReleaseAll();
        }
    }

    @Test
    void singleArgConstructorIsIsolatedPerHandlerSerialAndHandlesNullSeqSafely() throws Exception {
        ConcurrentHashMap<Object, RequestContext> contexts1 = new ConcurrentHashMap<>();
        ConcurrentHashMap<Object, RequestContext> contexts2 = new ConcurrentHashMap<>();
        final int messageCount = 50;
        CountDownLatch handler1Entered = new CountDownLatch(1);
        CountDownLatch releaseHandler1 = new CountDownLatch(1);
        CountDownLatch handler2Done = new CountDownLatch(messageCount);
        AtomicInteger handler2Active = new AtomicInteger();
        AtomicInteger handler2MaxConcurrency = new AtomicInteger();
        List<String> handler2Order = new ArrayList<>(messageCount);
        AtomicReference<Thread> handler2Thread = new AtomicReference<>();

        AbstractEventMeshTCPSubHandler<String> handler1 = new AbstractEventMeshTCPSubHandler<String>(contexts1) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                return String.valueOf(tcpPackage.getBody());
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                handler1Entered.countDown();
                try {
                    releaseHandler1.await(10, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }

            @Override
            public void response(Package tcpPackage) {
                // no-op
            }
        };

        AbstractEventMeshTCPSubHandler<String> handler2 = new AbstractEventMeshTCPSubHandler<String>(contexts2) {

            @Override
            public String getProtocolMessage(Package tcpPackage) {
                return String.valueOf(tcpPackage.getBody());
            }

            @Override
            public void callback(String protocolMessage, ChannelHandlerContext ctx) {
                int active = handler2Active.incrementAndGet();
                handler2MaxConcurrency.accumulateAndGet(active, Math::max);
                try {
                    if (handler2Order.size() % 5 == 0) {
                        Thread.yield();
                    }
                    handler2Thread.set(Thread.currentThread());
                    handler2Order.add(protocolMessage);
                } finally {
                    handler2Active.decrementAndGet();
                }
            }

            @Override
            public void response(Package tcpPackage) {
                handler2Done.countDown();
            }
        };

        EmbeddedChannel channel1 = new EmbeddedChannel(handler1);
        EmbeddedChannel channel2 = new EmbeddedChannel(handler2);
        try {
            channel1.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, "h1-1"), "blocked"));
            Assertions.assertTrue(handler1Entered.await(5, TimeUnit.SECONDS));

            List<String> expectedOrder = new ArrayList<>(messageCount);
            for (int i = 0; i < messageCount; i++) {
                String payload = "msg-" + i;
                expectedOrder.add(payload);
                channel2.writeInbound(new Package(new Header(Command.ASYNC_MESSAGE_TO_CLIENT, 0, null, null), payload));
            }
            Assertions.assertTrue(handler2Done.await(5, TimeUnit.SECONDS),
                "Second 1-arg handler must not be blocked by first 1-arg handler");
            Assertions.assertNotSame(Thread.currentThread(), handler2Thread.get());
            Assertions.assertEquals(1, handler2MaxConcurrency.get());
            Assertions.assertEquals(expectedOrder, handler2Order);

            Assertions.assertDoesNotThrow(() ->
                channel2.writeInbound(new Package(new Header(Command.HEARTBEAT_RESPONSE, 0, "ok", null))));
            Assertions.assertDoesNotThrow(() ->
                channel2.writeInbound(new Package(new Header(Command.SERVER_GOODBYE_REQUEST, 0, null, null))));
        } finally {
            releaseHandler1.countDown();
            channel1.finishAndReleaseAll();
            channel2.finishAndReleaseAll();
        }
    }
}
