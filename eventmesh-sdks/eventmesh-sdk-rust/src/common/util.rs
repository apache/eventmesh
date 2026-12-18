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

//! 轻量工具函数：本机 IP 探测与随机业务 ID 生成。

#[cfg(any(feature = "grpc", feature = "http-client"))]
use rand::RngExt;

/// 尽力探测本机的出站 IPv4 地址（用于填充请求中的 `ip` 属性/请求头）。
/// 若无法获取合适地址，则回退为 `127.0.0.1`。
pub fn local_ip_v4() -> String {
    // 通过对公网地址调用 UDP connect 让操作系统选出默认出站网卡 IP
    // （UDP 的 connect 只是绑定路由，不会真的发出任何网络包）。
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr().map(|a| a.ip().to_string())
        })
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// 为 HTTP 和 gRPC 生成 30 位纯数字业务 ID。
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn generate_business_id() -> String {
    let mut rng = rand::rng();
    (0..30)
        .map(|_| char::from(rng.random_range(b'0'..=b'9')))
        .collect()
}

#[cfg(test)]
mod tests;
