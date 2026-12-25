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

package org.apache.eventmesh.runtime.cluster;

/**
 * Thrown when a {@link MetaStore} operation cannot be answered because the backing store is
 * unreachable or did not confirm the request (issue #5707).
 *
 * <p>Reads distinguish "absent" from "unavailable": {@link MetaStore#get(String)} returns
 * {@code null} only when the store confirms the key does not exist, and
 * {@link MetaStore#getWithPrefix(String)} returns only the entries the store confirmed. When the
 * backend cannot be reached, both throw this exception instead of returning {@code null} or an
 * empty map, so a caller never mistakes an outage for an empty control plane.</p>
 *
 * <p>Extends {@link IllegalStateException} so callers that already treat a failed store
 * interaction as an illegal state keep working; HTTP surfaces map it to 503.</p>
 */
public class MetaStoreUnavailableException extends IllegalStateException {

    private static final long serialVersionUID = 1L;

    public MetaStoreUnavailableException(String message) {
        super(message);
    }

    public MetaStoreUnavailableException(String message, Throwable cause) {
        super(message, cause);
    }
}
