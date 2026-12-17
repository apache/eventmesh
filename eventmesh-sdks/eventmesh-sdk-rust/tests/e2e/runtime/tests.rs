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

use super::*;

#[cfg(unix)]
#[test]
fn container_permissions_apply_to_private_copies_only() {
    use std::os::unix::fs::PermissionsExt;

    // Use a second temporary directory as the checkout fixture.
    let source = Project::prepare(&config_source()).unwrap();
    let original = source.dir.join("broker.conf");
    fs::set_permissions(&original, fs::Permissions::from_mode(0o600)).unwrap();
    let project = Project::prepare(&source.dir).unwrap();
    let copied = project.dir.join("broker.conf");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&project.dir), 0o700);
    assert_eq!(mode(&copied), 0o644);
    assert_eq!(mode(&original), 0o600);
    assert_eq!(fs::read(&original).unwrap(), fs::read(&copied).unwrap());
    assert_ne!(project.name, source.name);

    let dir = project.dir.clone();
    let mode = project.start(|_| true, || true);
    let Mode::Started(project) = mode else {
        panic!("expected a running test project");
    };
    assert!(copied.exists());
    project.stop(|_| true);
    assert!(!dir.exists());
    assert!(original.exists());
    source.stop(|_| true);
}

#[test]
fn failed_start_and_failed_readiness_clean_up_only_their_own_project() {
    for up_succeeds in [false, true] {
        let project = Project::prepare(&config_source()).unwrap();
        let dir = project.dir.clone();
        let name = project.name.clone();
        let mut calls = Vec::new();
        let mode = project.start(
            |command| {
                let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
                assert!(args
                    .windows(2)
                    .any(|pair| pair == ["--project-name", &name]));
                assert!(command.get_envs().any(|(key, value)| {
                    key == "EVENTMESH_E2E_CONF_DIR" && value == Some(dir.as_os_str())
                }));
                assert!(dir.join("broker.conf").is_file());
                if args.ends_with(&["up", "-d", "--wait"]) {
                    calls.push("up");
                    up_succeeds
                } else {
                    assert!(args.ends_with(&["down", "--volumes"]));
                    calls.push("down");
                    false // Even a failed down must not leak the temporary files.
                }
            },
            || {
                assert!(up_succeeds);
                false
            },
        );
        assert!(matches!(mode, Mode::Unavailable));
        assert_eq!(calls, ["up", "down"]);
        assert!(!dir.exists());
    }
}
