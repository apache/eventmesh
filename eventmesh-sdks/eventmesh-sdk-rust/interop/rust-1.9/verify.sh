#!/usr/bin/env bash
# Licensed to the Apache Software Foundation (ASF) under one
# or more contributor license agreements.  See the NOTICE file
# distributed with this work for additional information
# regarding copyright ownership.  The ASF licenses this file
# to you under the Apache License, Version 2.0 (the
# "License"); you may not use this file except in compliance
# with the License.  You may obtain a copy of the License at
#
#   http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing,
# software distributed under the License is distributed on an
# "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
# KIND, either express or implied.  See the License for the
# specific language governing permissions and limitations
# under the License.

# 避免 1.9 的旧依赖树污染正常的 2.x 构建：把重写前的精确版本解压到临时目录，
# 同时直接复用当前工作区的 2.x SDK 代码来跑互通测试。
set -euo pipefail
cd "$(dirname "$0")/../.."
revision=da665d1d386f30e03e9138f0128e815b339f5f32
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/legacy"
git -C "$root" archive "$revision:eventmesh-sdks/eventmesh-sdk-rust" | tar -x -C "$work/legacy"

cp Cargo.toml "$work/"
for item in build.rs src proto docker docker-compose.yml tests examples interop; do
    ln -s "$PWD/$item" "$work/$item"
done
cat >> "$work/Cargo.toml" <<'TOML'

[dev-dependencies.legacy]
package = "eventmesh"
version = "=1.9.0"
path = "legacy"

[[test]]
name = "upgrade"
path = "interop/rust-1.9/upgrade.rs"
TOML

CARGO_BUILD_BUILD_DIR="$work/target" cargo test --manifest-path "$work/Cargo.toml" \
    --features e2e --test upgrade rust_1_9
