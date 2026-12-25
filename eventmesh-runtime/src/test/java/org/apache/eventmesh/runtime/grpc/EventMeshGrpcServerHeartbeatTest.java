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

package org.apache.eventmesh.runtime.grpc;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.client.grpc.config.EventMeshGrpcClientConfig;
import org.apache.eventmesh.client.grpc.util.EventMeshCloudEventBuilder;
import org.apache.eventmesh.common.enums.EventMeshProtocolType;
import org.apache.eventmesh.common.protocol.SubscriptionItem;
import org.apache.eventmesh.common.protocol.SubscriptionMode;
import org.apache.eventmesh.common.protocol.SubscriptionType;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.HeartbeatServiceGrpc;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;
import org.apache.eventmesh.storage.memory.MemoryMeshStoragePlugin;

import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import io.grpc.ManagedChannel;
import io.grpc.ManagedChannelBuilder;
import io.grpc.stub.StreamObserver;

/** The gRPC heartbeat keeps a stream subscriber's subscription alive for as long as its stream is open. */
class EventMeshGrpcServerHeartbeatTest {

    private static final String TOPIC = "grpc-heartbeat";

    private final AtomicLong clock = new AtomicLong();
    private UniIngressService ingress;
    private EventMeshGrpcServer grpc;
    private ManagedChannel channel;
    private CloudEvent subscription;

    @BeforeEach
    void boot() throws Exception {
        ingress = new UniIngressService(new MemoryMeshStoragePlugin(), new InMemoryOffsetStore(),
            new SubscriptionManager(SubscriptionManager.DEFAULT_MAX_IDLE_MS, clock::get),
            new PushService(), 30_000L, 6, clock::get);
        grpc = new EventMeshGrpcServer(ingress, 0, (url, body, headers) -> 200, event -> new byte[0]);
        int port = grpc.start();
        channel = ManagedChannelBuilder.forAddress("127.0.0.1", port).usePlaintext().build();
        EventMeshGrpcClientConfig config = EventMeshGrpcClientConfig.builder()
            .serverAddr("127.0.0.1").serverPort(port).consumerGroup("group").env("env").idc("idc").build();
        subscription = EventMeshCloudEventBuilder.buildEventSubscription(config,
            EventMeshProtocolType.EVENT_MESH_MESSAGE, null,
            List.of(new SubscriptionItem(TOPIC, SubscriptionMode.CLUSTERING, SubscriptionType.ASYNC)));
    }

    @AfterEach
    void shutdown() {
        channel.shutdownNow();
        grpc.stop();
    }

    @Test
    void heartbeatKeepsSubscriptionOfOpenStreamAlive() throws Exception {
        openStream();
        heartbeatAfterOneMinuteThenWaitAnother();
        assertEquals(1, ingress.getSubscriptionManager().activeSubscriptions(TOPIC).size(),
            "a connected stream subscriber that heartbeats must stay subscribed");
    }

    @Test
    void heartbeatDoesNotKeepSubscriptionOfClosedStreamAlive() throws Exception {
        StreamObserver<CloudEvent> stream = openStream();
        GrpcStreamChannel pushChannel = grpc.streamChannelsForTest().values().iterator().next();
        stream.onCompleted();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30);
        while (pushChannel.isOpen() && System.nanoTime() < deadline) {
            Thread.sleep(10);
        }
        heartbeatAfterOneMinuteThenWaitAnother();
        assertEquals(0, ingress.getSubscriptionManager().activeSubscriptions(TOPIC).size(),
            "nothing can be delivered to a closed stream, so its subscription must expire");
    }

    private void heartbeatAfterOneMinuteThenWaitAnother() {
        clock.addAndGet(60_000L);
        HeartbeatServiceGrpc.newBlockingStub(channel).heartbeat(subscription);
        clock.addAndGet(60_000L);
    }

    /** Open the stream and wait for the server's reply, sent once the subscription is registered. */
    private StreamObserver<CloudEvent> openStream() throws InterruptedException {
        CountDownLatch subscribed = new CountDownLatch(1);
        StreamObserver<CloudEvent> stream = ConsumerServiceGrpc.newStub(channel).subscribeStream(
            new StreamObserver<CloudEvent>() {

                @Override
                public void onNext(CloudEvent message) {
                    subscribed.countDown();
                }

                @Override
                public void onError(Throwable t) {
                }

                @Override
                public void onCompleted() {
                }
            });
        stream.onNext(subscription);
        assertTrue(subscribed.await(30, TimeUnit.SECONDS), "the server did not accept the subscription");
        return stream;
    }
}
