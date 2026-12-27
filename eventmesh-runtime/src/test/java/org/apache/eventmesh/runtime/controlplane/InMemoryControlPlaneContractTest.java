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

import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.cluster.MetaListener;
import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException;

import java.util.Map;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Runs the shared {@link ControlPlaneStore} contract against {@link InMemoryMetaStore}.
 */
class InMemoryControlPlaneContractTest extends AbstractControlPlaneContractTest {

    @Override
    protected Fixture createFixture() {
        FaultInjectingMetaStore meta = new FaultInjectingMetaStore();
        AtomicLong clock = new AtomicLong(1_000L);
        Faults faults = new Faults() {
            @Override
            public void failReads(boolean fail) {
                meta.failReads.set(fail);
            }

            @Override
            public void failWrites(boolean fail) {
                meta.failWrites.set(fail);
            }

            @Override
            public void failWatch(boolean fail) {
                meta.failWatch.set(fail);
            }
        };
        return new Fixture() {
            @Override
            public ControlPlaneStore newStore() {
                return new MetaBackedControlPlaneStore(meta, clock::get);
            }

            @Override
            public MetaStore newRawMeta() {
                return meta;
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
            }
        };
    }

    private static final class FaultInjectingMetaStore extends InMemoryMetaStore {

        final AtomicBoolean failReads = new AtomicBoolean();
        final AtomicBoolean failWrites = new AtomicBoolean();
        final AtomicBoolean failWatch = new AtomicBoolean();

        @Override
        public void watch(String prefix, MetaListener listener) {
            checkWatch();
            super.watch(prefix, listener);
        }

        @Override
        public void put(String key, String value) {
            checkWrites();
            super.put(key, value);
        }

        @Override
        public boolean putIfAbsent(String key, String value) {
            checkWrites();
            return super.putIfAbsent(key, value);
        }

        @Override
        public String get(String key) {
            checkReads();
            return super.get(key);
        }

        @Override
        public Map<String, String> getWithPrefix(String prefix) {
            checkReads();
            return super.getWithPrefix(prefix);
        }

        @Override
        public boolean delete(String key) {
            checkWrites();
            return super.delete(key);
        }

        @Override
        public boolean deleteIfValue(String key, String expectedValue) {
            checkWrites();
            return super.deleteIfValue(key, expectedValue);
        }

        @Override
        public boolean tryAcquire(String key, String expectedOldValue, String newValue) {
            checkWrites();
            return super.tryAcquire(key, expectedOldValue, newValue);
        }

        private void checkReads() {
            if (failReads.get()) {
                throw new MetaStoreUnavailableException("simulated Meta read outage");
            }
        }

        private void checkWrites() {
            if (failWrites.get()) {
                throw new MetaStoreUnavailableException("simulated Meta write outage");
            }
        }

        private void checkWatch() {
            if (failWatch.get()) {
                throw new MetaStoreUnavailableException("simulated Meta watch outage");
            }
        }
    }
}
