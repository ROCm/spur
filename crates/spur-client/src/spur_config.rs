// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

use spur_core::config::SlurmConfig;

fn config_path() -> PathBuf {
    std::env::var_os("SPUR_CONF").map_or_else(|| "/etc/spur/spur.conf".into(), PathBuf::from)
}

/// The config file, if there is one this user can load.
pub(crate) fn loaded_config() -> Option<SlurmConfig> {
    SlurmConfig::load_for_client(&config_path()).ok()
}

/// Where a config file puts the controllers.
#[derive(Debug, PartialEq)]
pub struct ControllerEndpoints {
    /// Comma-separated, as [`connect`](crate::auth::connect) takes them.
    pub list: String,
    /// Whether the file says so, rather than leaving it at the default of localhost.
    pub named: bool,
}

/// The configured controllers, if there is a config file to read them from.
pub fn controller_endpoints() -> Option<ControllerEndpoints> {
    endpoints_in(&config_path())
}

fn endpoints_in(config: &Path) -> Option<ControllerEndpoints> {
    let controller = SlurmConfig::load_for_client(config).ok()?.controller;
    let list = controller.endpoints().join(",");
    (!list.is_empty()).then(|| ControllerEndpoints {
        list,
        named: SlurmConfig::names_controllers(config),
    })
}

pub fn load_spur_config() -> SlurmConfig {
    match loaded_config() {
        Some(config) => config,
        None => SlurmConfig {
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

    /// The key file is the controller's own: here it is missing, elsewhere a user cannot read it.
    #[test]
    fn a_client_needs_no_access_to_the_signing_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("spur.conf");
        std::fs::write(
            &config,
            "cluster_name = \"test\"\n[controller]\nhosts = [\"ctl-1\"]\n\
             [auth]\nplugin = \"jwt\"\nmode = \"required\"\n\
             jwt_key_file = \"/nonexistent/jwt.key\"\n",
        )
        .unwrap();
        assert_eq!(endpoints_in(&config), found("http://ctl-1:6817", true));
    }

    fn found(list: &str, named: bool) -> Option<ControllerEndpoints> {
        Some(ControllerEndpoints {
            list: list.into(),
            named,
        })
    }

    #[test]
    fn a_config_names_the_controllers_only_if_it_sets_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("spur.conf");
        assert_eq!(endpoints_in(&config), None, "no file");

        let endpoints = |controller: &str| {
            let text = format!("cluster_name = \"test\"\n[controller]\n{controller}\n");
            std::fs::write(&config, text).unwrap();
            endpoints_in(&config)
        };
        assert_eq!(
            endpoints("hosts = [\"ctl-1\", \"ctl-2\"]"),
            found("http://ctl-1:6817,http://ctl-2:6817", true)
        );
        assert_eq!(
            endpoints("listen_addr = \"[::]:7000\""),
            found("http://localhost:7000", false)
        );
    }
}
