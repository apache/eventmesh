// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! Small utility helpers: local IP discovery and random string generation.

#[cfg(any(feature = "grpc", feature = "http-client"))]
use rand::RngExt;

/// Best-effort local IPv4 (used to populate the `ip` attribute / header).
/// Falls back to `127.0.0.1` when nothing suitable is found.
pub fn local_ip_v4() -> String {
    // Resolve the OS-assigned outbound IP by opening a UDP socket to a public
    // address (no packets are actually sent for UDP connect).
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr().map(|a| a.ip().to_string())
        })
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// Generate a 30-digit business ID for HTTP and gRPC.
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn generate_business_id() -> String {
    let mut rng = rand::rng();
    (0..30)
        .map(|_| char::from(rng.random_range(b'0'..=b'9')))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "grpc", feature = "http-client"))]
    #[test]
    fn business_id_is_thirty_digits() {
        let s = generate_business_id();
        assert_eq!(s.len(), 30);
        assert!(s.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn local_ip_returns_something() {
        let ip = local_ip_v4();
        assert!(!ip.is_empty());
    }
}
