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

package org.apache.eventmesh.runtime.controlplane;

import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.util.List;

/**
 * Cluster-wide subscription registry facade (issue #5708) over the {@code /em/subs/} key space.
 *
 * <p>Keys are {@code /em/subs/<topic>/<clientId>}, or {@code /em/subs/#v2/<base64url(topic)>/
 * <base64url(clientId)>} when either id contains a slash — the same encoding as
 * {@code ClusterSubscriptionStore}. Values are {@code clientId|instanceId|mode|filterSpec}
 * ({@code ClusterSub.encode()}).</p>
 *
 * <p>Subscription records carry no stored version: the latest write wins
 * ({@link ConsistencyLevel#LAST_WRITER_WINS}) and the returned {@link Subscription#epoch()} is
 * {@link ControlPlaneEpoch#ZERO}. Point reads are
 * {@link ConsistencyLevel#LINEARIZABLE_READ}; cluster-wide scans are
 * {@link ConsistencyLevel#EVENTUAL_READ}. A routing decision that needs a point lookup therefore
 * never depends on a lagging watch cache.</p>
 */
public interface SubscriptionRegistry {

    /**
     * One cluster-wide subscription record.
     *
     * @param topic      the subscribed topic
     * @param clientId   the subscriber's client id
     * @param instanceId the instance the subscriber lives on
     * @param mode       the distribution mode for matching events
     * @param filterSpec the filter spec ({@code ""} = accept-all, {@code type:<value>} = type match)
     * @param epoch      the record version ({@link ControlPlaneEpoch#ZERO}: unversioned)
     */
    @SuppressWarnings("checkstyle:MethodName")
    record Subscription(String topic, String clientId, String instanceId, DistributionMode mode,
                        String filterSpec, ControlPlaneEpoch epoch) {
    }

    /**
     * Register or update a subscription.
     *
     * @return the stored subscription
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    Subscription put(String topic, String clientId, String instanceId, DistributionMode mode, String filterSpec);

    /**
     * Remove a subscription.
     *
     * @return true if the subscription existed and was removed
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    boolean remove(String topic, String clientId);

    /**
     * @return the subscription, or {@code null} when absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    Subscription subscription(String topic, String clientId);

    /**
     * @return every subscription of {@code topic}, ordered by client id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<Subscription> subscriptions(String topic);

    /**
     * @return every subscription in the cluster, ordered by topic then client id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<Subscription> subscriptions();

    /**
     * @return the unique instance that hosts {@code clientId}, or {@code null} when the client is
     *         unknown or registered on more than one instance
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    String instanceOf(String clientId);

    /**
     * @return the instance that hosts {@code clientId} on {@code topic}, or {@code null} when absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    String instanceOf(String topic, String clientId);
}
