// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

use spur_core::config::SlurmConfig;

fn config_path() -> PathBuf {
    std::env::var_os("SPUR_CONF").map_or_else(|| "/etc/spur/spur.conf".into(), PathBuf::from)
}

/// The configured controllers as a comma-separated endpoint list, if there is a config file to
/// read them from.
pub fn controller_endpoints() -> Option<String> {
    endpoints_in(&config_path())
}

fn endpoints_in(config: &Path) -> Option<String> {
    let endpoints = SlurmConfig::load_from_file(config)
        .ok()?
        .controller
        .endpoints();
    (!endpoints.is_empty()).then(|| endpoints.join(","))
}

pub fn load_spur_config() -> SlurmConfig {
    match SlurmConfig::load_from_file(&config_path()) {
        Ok(config) => config,
        Err(_) => SlurmConfig {
            cluster_name: "spur".into(),
            controller: Default::default(),
            accounting: Default::default(),
            scheduler: Default::default(),
            auth: Default::default(),
            partitions: Vec::new(),
            nodes: Vec::new(),
            network: Default::default(),
            logging: Default::default(),
            kubernetes: Default::default(),
            cluster: Default::default(),
            notifications: Default::default(),
            power: Default::default(),
            federation: Default::default(),
            topology: None,
            isolation: Default::default(),
            licenses: Default::default(),
            burst_buffer: Default::default(),
            update: Default::default(),
            metrics: Default::default(),
            rest_api: Default::default(),
            hooks: Default::default(),
            devices: Default::default(),
            admission: Default::default(),
            rlimits: Default::default(),
            cgroup: Default::default(),
            mpi: Default::default(),
            health: Default::default(),
            spurd: Default::default(),
            salloc: Default::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_controllers_become_one_endpoint_list() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("spur.conf");
        assert_eq!(endpoints_in(&config), None, "no file");

        std::fs::write(
            &config,
            "cluster_name = \"test\"\n[controller]\nhosts = [\"ctl-1\", \"ctl-2\"]\n",
        )
        .unwrap();
        assert_eq!(
            endpoints_in(&config).as_deref(),
            Some("http://ctl-1:6817,http://ctl-2:6817")
        );
    }
}
