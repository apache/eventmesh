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

package org.apache.eventmesh.client.http.ssl;

import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.doThrow;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.withSettings;

import java.lang.reflect.Field;
import java.security.cert.CertificateException;
import java.security.cert.X509Certificate;

import javax.net.ssl.X509TrustManager;

import org.junit.jupiter.api.Test;

/** The SDK trust manager must delegate every server chain to the configured truststore. */
class MyX509TrustManagerTest {

    private static MyX509TrustManager managerBackedBy(X509TrustManager delegate) throws Exception {
        MyX509TrustManager manager = mock(MyX509TrustManager.class, withSettings().defaultAnswer(
            org.mockito.Answers.CALLS_REAL_METHODS));
        Field field = MyX509TrustManager.class.getDeclaredField("myTrustManager");
        field.setAccessible(true);
        field.set(manager, delegate);
        return manager;
    }

    @Test
    void singleCertificateChainIsRejectedWhenTrustStoreRejectsIt() throws Exception {
        X509TrustManager delegate = mock(X509TrustManager.class);
        doThrow(new CertificateException("untrusted"))
            .when(delegate).checkServerTrusted(any(X509Certificate[].class), eq("RSA"));
        MyX509TrustManager manager = managerBackedBy(delegate);

        X509Certificate selfSigned = mock(X509Certificate.class);
        assertThrows(CertificateException.class,
            () -> manager.checkServerTrusted(new X509Certificate[]{selfSigned}, "RSA"));
        verify(delegate).checkServerTrusted(any(X509Certificate[].class), eq("RSA"));
    }

    @Test
    void singleCertificateChainIsAcceptedWhenTrustStoreAcceptsIt() throws Exception {
        X509TrustManager delegate = mock(X509TrustManager.class);
        MyX509TrustManager manager = managerBackedBy(delegate);

        X509Certificate trusted = mock(X509Certificate.class);
        manager.checkServerTrusted(new X509Certificate[]{trusted}, "RSA");
        verify(delegate).checkServerTrusted(any(X509Certificate[].class), eq("RSA"));
    }

    @Test
    void clientCertificatesAreDelegatedToo() throws Exception {
        X509TrustManager delegate = mock(X509TrustManager.class);
        doThrow(new CertificateException("untrusted"))
            .when(delegate).checkClientTrusted(any(X509Certificate[].class), eq("RSA"));
        MyX509TrustManager manager = managerBackedBy(delegate);

        X509Certificate cert = mock(X509Certificate.class);
        assertThrows(CertificateException.class,
            () -> manager.checkClientTrusted(new X509Certificate[]{cert}, "RSA"));
        verify(delegate).checkClientTrusted(any(X509Certificate[].class), eq("RSA"));
    }
}
