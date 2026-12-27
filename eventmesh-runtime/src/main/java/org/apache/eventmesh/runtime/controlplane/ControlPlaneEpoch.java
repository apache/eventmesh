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

/**
 * Uniform version carrier for control-plane state (issue #5708).
 *
 * <p>Before this type the runtime carried three incompatible generation models: the lease +
 * random incarnation of {@code MetaBackedTaskStore}, the {@code bootEpoch:counter} fencing token
 * of {@code PartitionOwnership}, and the heartbeat timestamps (plus local pending-write buffers)
 * of {@code SessionRegistry}. Every record returned by a {@link ControlPlaneStore} facade now
 * exposes its version as a {@code ControlPlaneEpoch}:</p>
 *
 * <ul>
 *   <li>{@code epoch} identifies the incarnation that produced the value — a fencing token's
 *       boot epoch, a task's {@code taskEpoch}, or the millisecond timestamp of a heartbeat;</li>
 *   <li>{@code generation} is the counter within that incarnation — a fencing token's counter,
 *       a task's last update timestamp, or {@code 0} for values whose only version is a
 *       timestamp.</li>
 * </ul>
 *
 * <p>Epochs are ordered lexicographically: epoch first, then generation. A write conditioned on
 * an epoch must fail when the stored value carries a newer epoch.</p>
 */
public record ControlPlaneEpoch(long epoch, long generation) implements Comparable<ControlPlaneEpoch> {

    /** The version of a record that carries no native version (write-once or unversioned keys). */
    public static final ControlPlaneEpoch ZERO = new ControlPlaneEpoch(0L, 0L);

    public ControlPlaneEpoch {
        if (epoch < 0L || generation < 0L) {
            throw new IllegalArgumentException("epoch and generation must not be negative: " + epoch + ":" + generation);
        }
    }

    /** An epoch with generation {@code 0} (derived from a timestamp or single-shot incarnation). */
    public static ControlPlaneEpoch of(long epoch) {
        return new ControlPlaneEpoch(epoch, 0L);
    }

    /**
     * Parse the {@code "<epoch>:<generation>"} form used by fencing tokens.
     *
     * @throws IllegalArgumentException when {@code text} is null, has no separator, or is not numeric
     */
    public static ControlPlaneEpoch parse(String text) {
        if (text == null) {
            throw new IllegalArgumentException("epoch must not be null");
        }
        int sep = text.indexOf(':');
        if (sep <= 0 || sep == text.length() - 1) {
            throw new IllegalArgumentException("malformed epoch (expected <epoch>:<generation>): " + text);
        }
        try {
            return new ControlPlaneEpoch(Long.parseLong(text.substring(0, sep)),
                Long.parseLong(text.substring(sep + 1)));
        } catch (NumberFormatException e) {
            throw new IllegalArgumentException("malformed epoch (non-numeric): " + text, e);
        }
    }

    /** The next generation within the same epoch. */
    public ControlPlaneEpoch nextGeneration() {
        return new ControlPlaneEpoch(epoch, Math.addExact(generation, 1L));
    }

    public boolean isNewerThan(ControlPlaneEpoch other) {
        return compareTo(other) > 0;
    }

    @Override
    public int compareTo(ControlPlaneEpoch other) {
        int byEpoch = Long.compare(epoch, other.epoch);
        return byEpoch != 0 ? byEpoch : Long.compare(generation, other.generation);
    }

    @Override
    public String toString() {
        return epoch + ":" + generation;
    }
}
