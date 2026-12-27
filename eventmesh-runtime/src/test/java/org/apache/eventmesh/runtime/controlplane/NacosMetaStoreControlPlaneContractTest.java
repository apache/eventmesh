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

import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.NacosTestMetaBackend;

import java.util.concurrent.atomic.AtomicLong;

/**
 * Runs the shared {@link ControlPlaneStore} contract against {@code NacosMetaStore}.
 */
class NacosMetaStoreControlPlaneContractTest extends AbstractControlPlaneContractTest {

    @Override
    protected Fixture createFixture() {
        NacosTestMetaBackend backend = new NacosTestMetaBackend();
        AtomicLong clock = new AtomicLong(1_000L);
        Faults faults = new Faults() {
            @Override
            public void failReads(boolean fail) {
                backend.failReads(fail);
            }

            @Override
            public void failWrites(boolean fail) {
                backend.failWrites(fail);
            }

            @Override
            public void failWatch(boolean fail) {
                backend.failWatch(fail);
            }
        };
        return new Fixture() {
            @Override
            public ControlPlaneStore newStore() {
                return new MetaBackedControlPlaneStore(backend.newStore(), clock::get);
            }

            @Override
            public MetaStore newRawMeta() {
                return backend.newStore();
            }

            @Override
            public AtomicLong clock() {
                return clock;
            }

            @Override
            public Faults faults() {
                return faults;
            }

            @Override
            public void close() {
                backend.close();
            }
        };
    }
}
