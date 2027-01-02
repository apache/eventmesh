#!/bin/bash
#
# Licensed to Apache Software Foundation (ASF) under one or more contributor
# license agreements. See the NOTICE file distributed with
# this work for additional information regarding copyright
# ownership. Apache Software Foundation (ASF) licenses this file to you under
# the Apache License, Version 2.0 (the "License"); you may
# not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing,
# software distributed under the License is distributed on an
# "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
# KIND, either express or implied.  See the License for the
# specific language governing permissions and limitations
# under the License.
# The admin server is fail-closed: it answers 503 until -Deventmesh.admin.token is set and
# 401 without a matching "Authorization: Bearer <token>" header.
AUTH=()
if [ -n "${EVENTMESH_ADMIN_TOKEN}" ]; then
        AUTH=(-H "Authorization: Bearer ${EVENTMESH_ADMIN_TOKEN}")
fi
if [ $# -eq 0 ]
then
        curl -s "${AUTH[@]}" 'http://127.0.0.1:10106/clientManage/showClient?'
elif [ $# -eq 1 ]
then
        TOPIC=$1
        curl -s "${AUTH[@]}" "http://127.0.0.1:10106/clientManage/showListenClientByTopic?topic=${TOPIC}"
else
        CLIENT_SYSTEM=$1
        curl -s "${AUTH[@]}" "http://127.0.0.1:10106/clientManage/showClientBySystem?subSystem=${CLIENT_SYSTEM}"
fi
