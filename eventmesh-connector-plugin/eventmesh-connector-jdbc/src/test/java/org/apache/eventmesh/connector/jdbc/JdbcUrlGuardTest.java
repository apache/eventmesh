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

package org.apache.eventmesh.connector.jdbc;

import static org.junit.jupiter.api.Assertions.assertDoesNotThrow;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

/** URL allow-list and dangerous-property rejection for the JDBC connectors. */
class JdbcUrlGuardTest {

    @Test
    void acceptsPlainMysqlUrls() {
        assertDoesNotThrow(() -> JdbcUrlGuard.validate("jdbc:mysql://localhost:3306/test"));
        assertDoesNotThrow(() -> JdbcUrlGuard.validate(
            "jdbc:mysql://db.internal:3306/test?useSSL=true&serverTimezone=UTC&characterEncoding=utf8"));
        assertDoesNotThrow(() -> JdbcUrlGuard.validate("jdbc:mysql:loadbalance://db1:3306,db2:3306/test"));
        assertDoesNotThrow(() -> JdbcUrlGuard.validate("jdbc:mariadb://localhost:3306/test?useSsl=true"));
    }

    @Test
    void rejectsNonAllowListedDrivers() {
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate("jdbc:h2:mem:test"));
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate("jdbc:postgresql://localhost/test"));
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate("jdbc:derby:memory:test;create=true"));
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate("jdbc:mysqlx://localhost/test"));
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate(""));
        assertThrows(IllegalArgumentException.class, () -> JdbcUrlGuard.validate(null));
    }

    @Test
    void rejectsDeserializationAndFileProperties() {
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?autoDeserialize=true"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?AUTODESERIALIZE=TRUE&detectCustomCollations=true"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?allowLoadLocalInfile=true"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?allowUrlInLocalInfile=true"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?allowLoadLocalInfileInPath=/etc"));
    }

    @Test
    void rejectsClassLoadingProperties() {
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?statementInterceptors=com.evil.Interceptor"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?queryInterceptors=com.evil.Interceptor"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?socketFactory=com.evil.SocketFactory"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?propertiesTransform=com.evil.Transform"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?authenticationPlugins=com.evil.Plugin"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?connectionLifecycleInterceptors=com.evil.Interceptor"));
    }

    @Test
    void detectsForbiddenPropertyBehindDecoyParameters() {
        IllegalArgumentException ex = assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?useSSL=true&autoDeserialize=true&x=1"));
        assertTrue(ex.getMessage().contains("autodeserialize"));
    }

    @Test
    void detectsPercentEncodedPropertyNames() {
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?%61utoDeserialize=true"));
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?allowLoadLocalInfile%3dtrue"));
    }

    @Test
    void detectsSemicolonSeparatedParameters() {
        assertThrows(IllegalArgumentException.class,
            () -> JdbcUrlGuard.validate("jdbc:mysql://h/db?useSSL=true;autoDeserialize=true"));
    }
}
