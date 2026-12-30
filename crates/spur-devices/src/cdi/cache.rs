// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::cdi::spec::{CdiDevice, CdiSpec};
use crate::discovery::NicLog;
use crate::registry::entry::kind_to_gres_name;

pub const DEFAULT_SPEC_DIRS: &[&str] = &["/etc/cdi", "/var/run/cdi"];

#[derive(Clone, Debug)]
pub struct CachedDevice {
    pub qualified_name: String,
    pub device: CdiDevice,
    pub kind: String,
    pub shared_edits: Option<crate::cdi::spec::ContainerEdits>,
    pub source_path: String,
    pub priority: i32,
}

#[derive(Clone, Debug, Default)]
pub struct CacheErrors {
    pub errors: HashMap<String, Vec<String>>,
}

impl CacheErrors {
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn add(&mut self, path: &str, err: String) {
        self.errors.entry(path.to_owned()).or_default().push(err);
    }
}

impl std::fmt::Display for CacheErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (path, errs) in &self.errors {
            for err in errs {
                writeln!(f, "{}: {}", path, err)?;
            }
        }
        Ok(())
    }
}

pub struct CdiCache {
    devices: HashMap<String, CachedDevice>,
    errors: CacheErrors,
    on_disk_names: HashSet<String>,
    skipped_discovery: BTreeSet<String>,
}

impl CdiCache {
    pub fn new() -> Self {
        Self {
            devices: HashMap::new(),
            errors: CacheErrors::default(),
            on_disk_names: HashSet::new(),
            skipped_discovery: BTreeSet::new(),
        }
    }

    /// NIC outcomes go to `nic_log` except for gres names an on-disk spec supplies,
    /// since that spec replaces what discovery found for them. A kind whose every
    /// NIC was skipped has no spec but still reports why.
    pub fn load(cdi_spec_dirs: &[String], auto_detect: bool, nic_log: &mut NicLog) -> Self {
        let mut cdi_dirs: Vec<PathBuf> = DEFAULT_SPEC_DIRS.iter().map(PathBuf::from).collect();
        for extra in cdi_spec_dirs {
            cdi_dirs.push(PathBuf::from(extra));
        }
        let Some(mut live) = auto_detect.then(crate::discovery::discover_all_cdi) else {
            return Self::load_with(&cdi_dirs, None);
        };
        let cache = Self::load_with(&cdi_dirs, Some(&live.specs));
        live.nics.drop_names(cache.on_disk_names());
        nic_log.report(&live.nics);
        cache
    }

    /// Gres names an on-disk spec supplies, whatever live discovery found.
    pub fn on_disk_names(&self) -> &HashSet<String> {
        &self.on_disk_names
    }

    /// Gres names live discovery found devices for but did not add, because an
    /// on-disk spec already supplies devices of that name.
    pub fn skipped_discovery(&self) -> &BTreeSet<String> {
        &self.skipped_discovery
    }

    /// Load specs from exactly `cdi_dirs`, then merge `live` discovery when given.
    pub(crate) fn load_with(cdi_dirs: &[PathBuf], live: Option<&[CdiSpec]>) -> Self {
        let mut cache = Self::new();
        let errors = cache.load_from_dirs(cdi_dirs);
        if !errors.is_empty() {
            warn!("CDI spec loading errors:\n{}", errors);
        }

        if let Some(live) = live {
            cache.merge_live(live);
        }

        info!(
            cached_devices = cache.len(),
            vendors = ?cache.list_vendors(),
            "CDI cache initialized"
        );

        cache
    }

    /// On-disk specs stay authoritative per gres name, the unit jobs are given
    /// devices by: two kinds of one name would describe the same devices twice.
    /// Live discovery only refreshes their topology; names no on-disk spec
    /// supplies come from discovery.
    fn merge_live(&mut self, live: &[CdiSpec]) {
        let on_disk: HashSet<String> = self
            .devices
            .values()
            .map(|d| kind_to_gres_name(&d.kind))
            .collect();
        let (present, absent): (Vec<CdiSpec>, Vec<CdiSpec>) = live
            .iter()
            .cloned()
            .partition(|spec| on_disk.contains(&kind_to_gres_name(&spec.kind)));
        self.skipped_discovery = present
            .iter()
            .filter(|spec| !spec.devices.is_empty())
            .map(|spec| kind_to_gres_name(&spec.kind))
            .collect();
        // Before adding discovered kinds: it rewrites every cached GPU's topology.
        self.refresh_topology(&present);
        self.add_specs(&absent);
        self.on_disk_names = on_disk;
    }

    fn refresh_topology(&mut self, live: &[CdiSpec]) {
        use crate::cdi::annotations::{DeviceMetadata, TOPOLOGY};
        use crate::topology::{
            DeviceTopology, FabricObservation, ObservationIssueKind::Unavailable,
        };

        let live_devices: HashMap<_, _> = live
            .iter()
            .filter(|spec| spec.kind == "amd.com/gpu")
            .flat_map(|spec| &spec.devices)
            .filter_map(|device| {
                let metadata = DeviceMetadata::from_annotations(&device.annotations);
                Some((
                    render_path(device)?,
                    (metadata.topology?, metadata.stable_id),
                ))
            })
            .collect();
        for cached in self
            .devices
            .values_mut()
            .filter(|cached| cached.kind == "amd.com/gpu")
        {
            let meta = DeviceMetadata::from_annotations(&cached.device.annotations);
            let observed = render_path(&cached.device).and_then(|path| live_devices.get(path));
            // Keep administrator-provided injection edits, but never freeze fabric
            // membership; only a device that had fabric evidence becomes unavailable.
            let lost = meta
                .topology
                .and_then(|t| t.fabric)
                .map(|f| FabricObservation::unavailable(&f.source, "device", Unavailable));
            let topology = observed
                .filter(|(topology, stable_id)| {
                    (meta.pci_bdf.is_none() || meta.pci_bdf == topology.pci_bdf)
                        && (meta.stable_id.filter(|&id| id != 0).is_none()
                            || meta.stable_id == *stable_id)
                })
                .map(|(topology, _)| topology.clone())
                .unwrap_or_else(|| DeviceTopology {
                    pci_bdf: meta.pci_bdf,
                    fabric: lost,
                    ..Default::default()
                });
            match serde_json::to_string(&topology) {
                Ok(value) => {
                    cached.device.annotations.insert(TOPOLOGY.into(), value);
                }
                Err(error) => warn!(%error, "cannot serialize live device topology"),
            }
        }
    }

    pub fn add_specs(&mut self, specs: &[CdiSpec]) {
        for spec in specs {
            self.index_spec(spec, "", 0);
        }
    }

    pub fn load_from_dirs(&mut self, dirs: &[PathBuf]) -> &CacheErrors {
        self.errors = CacheErrors::default();

        for (i, dir) in dirs.iter().enumerate() {
            let priority = (i as i32) + 1;
            let resolved = match dir.canonicalize() {
                Ok(p) => p,
                Err(_) => {
                    debug!(dir = %dir.display(), "CDI spec directory not found, skipping");
                    continue;
                }
            };
            self.load_dir(&resolved, priority);
        }

        &self.errors
    }

    pub fn get_device(&self, qualified_name: &str) -> Option<&CachedDevice> {
        self.devices.get(qualified_name)
    }

    pub fn list_devices(&self) -> Vec<String> {
        let mut names: Vec<String> = self.devices.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn list_vendors(&self) -> Vec<String> {
        let mut vendors: Vec<String> = self
            .devices
            .values()
            .filter_map(|d| d.kind.split_once('/').map(|(v, _)| v.to_owned()))
            .collect();
        vendors.sort();
        vendors.dedup();
        vendors
    }

    pub fn list_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.devices.values().map(|d| d.kind.clone()).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    pub fn get_errors(&self) -> &CacheErrors {
        &self.errors
    }

    pub fn len(&self) -> usize {
        self.devices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &CachedDevice)> {
        self.devices.iter()
    }

    fn load_dir(&mut self, dir: &Path, priority: i32) {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                debug!(dir = %dir.display(), error = %e, "cannot read CDI spec directory");
                return;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !is_cdi_spec_file(&path) {
                continue;
            }

            match CdiSpec::read_file(&path) {
                Ok(spec) => {
                    if let Err(e) = spec.validate() {
                        self.errors
                            .add(&path.display().to_string(), format!("validation: {}", e));
                        warn!(path = %path.display(), error = %e, "invalid CDI spec, skipping");
                        continue;
                    }
                    let path_str = path.display().to_string();
                    self.index_spec(&spec, &path_str, priority);
                    debug!(
                        path = %path.display(),
                        kind = %spec.kind,
                        devices = spec.devices.len(),
                        "loaded CDI spec"
                    );
                }
                Err(e) => {
                    self.errors
                        .add(&path.display().to_string(), format!("parse: {}", e));
                    warn!(path = %path.display(), error = %e, "failed to parse CDI spec");
                }
            }
        }
    }

    fn index_spec(&mut self, spec: &CdiSpec, source_path: &str, priority: i32) {
        // DRA drivers write one spec per allocated claim under the vendor
        // `k8s.<driver>`. Those devices belong to a pod, not to the inventory.
        if spec.kind.starts_with("k8s.") {
            debug!(kind = %spec.kind, "CDI spec of a DRA driver, skipping");
            return;
        }
        for device in &spec.devices {
            let qname = spec.qualified_name(&device.name);

            if let Some(existing) = self.devices.get(&qname) {
                if existing.priority > priority {
                    continue;
                }
            }

            self.devices.insert(
                qname.clone(),
                CachedDevice {
                    qualified_name: qname,
                    device: device.clone(),
                    kind: spec.kind.clone(),
                    shared_edits: spec.container_edits.clone(),
                    source_path: source_path.to_owned(),
                    priority,
                },
            );
        }
    }
}

fn render_path(device: &CdiDevice) -> Option<&str> {
    device
        .container_edits
        .as_ref()?
        .device_nodes
        .iter()
        .map(|node| node.effective_host_path())
        .find(|path| {
            path.strip_prefix("/dev/dri/renderD")
                .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
        })
}

impl Default for CdiCache {
    fn default() -> Self {
        Self::new()
    }
}

fn is_cdi_spec_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext, "json" | "yaml" | "yml"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn render_path_reuse_cannot_attach_fabric_to_a_different_device_identity() {
        use crate::cdi::annotations::DeviceMetadata;
        use crate::topology::{DeviceTopology, FabricObservation, ObservationStatus};
        let mut spec = make_amd_spec(&["0"]);
        let mut metadata = DeviceMetadata::from_annotations(&Default::default());
        metadata.stable_id = Some(128);
        metadata.topology = Some(DeviceTopology {
            fabric: Some(FabricObservation {
                status: ObservationStatus::Consistent,
                ..Default::default()
            }),
            ..Default::default()
        });
        spec.devices[0].annotations = metadata.to_annotations();
        let mut cache = CdiCache::new();
        cache.add_specs(&[spec.clone()]);
        metadata.stable_id = Some(129);
        spec.devices[0].annotations = metadata.to_annotations();
        cache.refresh_topology(&[spec]);
        let metadata = DeviceMetadata::from_annotations(
            &cache
                .get_device("amd.com/gpu=0")
                .unwrap()
                .device
                .annotations,
        );
        assert_eq!(metadata.stable_id, Some(128));
        assert_eq!(
            metadata.topology.unwrap().fabric.unwrap().status,
            ObservationStatus::Unavailable
        );
    }

    #[test]
    fn live_topology_overlays_static_cdi_without_changing_injection() {
        use crate::cdi::annotations::{DeviceMetadata, TOPOLOGY};
        use crate::topology::{DeviceTopology, FabricObservation, ObservationStatus};
        let mut spec = make_amd_spec(&["0"]);
        let mut meta = DeviceMetadata::from_annotations(&spec.devices[0].annotations);
        meta.topology = Some(DeviceTopology {
            fabric: Some(FabricObservation {
                source: "amd-ualink".into(),
                status: ObservationStatus::Consistent,
                fabric_domain_id: Some("15".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        spec.devices[0].annotations = meta.to_annotations();
        let original_edits = serde_json::to_value(&spec.devices[0].container_edits).unwrap();
        let mut cache = CdiCache::new();
        cache.add_specs(&[spec.clone()]);
        meta.topology
            .as_mut()
            .unwrap()
            .fabric
            .as_mut()
            .unwrap()
            .fabric_domain_id = Some("16".into());
        spec.devices[0].annotations = meta.to_annotations();
        spec.devices[0].name = "renamed".into();
        cache.refresh_topology(&[spec]);
        let device = cache.get_device("amd.com/gpu=0").unwrap();
        assert_eq!(
            DeviceMetadata::from_annotations(&device.device.annotations).topology,
            meta.topology
        );
        assert_eq!(
            serde_json::to_value(&device.device.container_edits).unwrap(),
            original_edits
        );
        assert!(device.device.annotations.contains_key(TOPOLOGY));
        cache.refresh_topology(&[]);
        let meta = DeviceMetadata::from_annotations(
            &cache
                .get_device("amd.com/gpu=0")
                .unwrap()
                .device
                .annotations,
        );
        let observation = meta.topology.unwrap().fabric.unwrap();
        assert_eq!(observation.status, ObservationStatus::Unavailable);
        assert_eq!(observation.source, "amd-ualink");
        assert!(observation.fabric_domain_id.is_none());
    }

    #[test]
    fn unmatched_device_without_fabric_evidence_stays_plain() {
        use crate::cdi::annotations::DeviceMetadata;
        let mut cache = CdiCache::new();
        cache.add_specs(&[make_amd_spec(&["0"])]);
        cache.refresh_topology(&[]);
        let device = cache.get_device("amd.com/gpu=0").unwrap();
        let topology = DeviceMetadata::from_annotations(&device.device.annotations).topology;
        assert!(topology.unwrap().fabric.is_none());
    }

    use super::*;
    use crate::cdi::spec::{CdiDevice, CdiSpec, ContainerEdits, DeviceNode};

    fn make_amd_spec(device_names: &[&str]) -> CdiSpec {
        CdiSpec {
            cdi_version: "0.6.0".into(),
            kind: "amd.com/gpu".into(),
            annotations: HashMap::new(),
            devices: device_names
                .iter()
                .map(|name| CdiDevice {
                    name: name.to_string(),
                    annotations: HashMap::new(),
                    container_edits: Some(ContainerEdits {
                        device_nodes: vec![DeviceNode {
                            path: format!(
                                "/dev/dri/renderD{}",
                                128 + name.parse::<u32>().unwrap_or(0)
                            ),
                            host_path: None,
                            r#type: None,
                            major: None,
                            minor: None,
                            file_mode: None,
                            permissions: None,
                            uid: None,
                            gid: None,
                        }],
                        ..Default::default()
                    }),
                })
                .collect(),
            container_edits: None,
        }
    }

    #[test]
    fn test_add_in_memory_specs() {
        let mut cache = CdiCache::new();
        cache.add_specs(&[make_amd_spec(&["0", "1", "2"])]);

        assert_eq!(cache.len(), 3);
        assert!(cache.get_device("amd.com/gpu=0").is_some());
        assert!(cache.get_device("amd.com/gpu=1").is_some());
        assert!(cache.get_device("amd.com/gpu=2").is_some());
        assert!(cache.get_device("amd.com/gpu=99").is_none());
    }

    #[test]
    fn test_list_devices_sorted() {
        let mut cache = CdiCache::new();
        cache.add_specs(&[make_amd_spec(&["2", "0", "1"])]);

        let names = cache.list_devices();
        assert_eq!(
            names,
            vec!["amd.com/gpu=0", "amd.com/gpu=1", "amd.com/gpu=2"]
        );
    }

    #[test]
    fn test_list_vendors() {
        let mut cache = CdiCache::new();
        cache.add_specs(&[make_amd_spec(&["0"])]);

        let nvidia_spec = CdiSpec {
            cdi_version: "0.6.0".into(),
            kind: "nvidia.com/gpu".into(),
            annotations: HashMap::new(),
            devices: vec![CdiDevice {
                name: "0".into(),
                annotations: HashMap::new(),
                container_edits: None,
            }],
            container_edits: None,
        };
        cache.add_specs(&[nvidia_spec]);

        let vendors = cache.list_vendors();
        assert_eq!(vendors, vec!["amd.com", "nvidia.com"]);
    }

    #[test]
    fn test_list_kinds() {
        let mut cache = CdiCache::new();
        cache.add_specs(&[make_amd_spec(&["0"])]);

        let kinds = cache.list_kinds();
        assert_eq!(kinds, vec!["amd.com/gpu"]);
    }

    #[test]
    fn test_load_from_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);
        assert!(cache.is_empty());
        assert!(cache.get_errors().is_empty());
    }

    #[test]
    fn test_load_from_nonexistent_dir() {
        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[PathBuf::from("/nonexistent/cdi/dir")]);
        assert!(cache.is_empty());
        assert!(cache.get_errors().is_empty());
    }

    #[test]
    fn test_load_json_spec_from_dir() {
        let dir = tempfile::tempdir().unwrap();
        let spec = make_amd_spec(&["0", "1"]);
        spec.write_json(&dir.path().join("amd.json")).unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);

        assert_eq!(cache.len(), 2);
        assert!(cache.get_device("amd.com/gpu=0").is_some());
        assert!(cache.get_device("amd.com/gpu=1").is_some());
    }

    #[test]
    fn test_load_yaml_spec_from_dir() {
        let dir = tempfile::tempdir().unwrap();
        let spec = make_amd_spec(&["0"]);
        spec.write_yaml(&dir.path().join("amd.yaml")).unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);

        assert_eq!(cache.len(), 1);
        assert!(cache.get_device("amd.com/gpu=0").is_some());
    }

    /// Specs the AMD DRA driver v1.0.1 writes to `/var/run/cdi`, captured on
    /// an MI325X node: one for all claims and one for an allocated claim.
    const DRA_DRIVER_SPECS: [(&str, &str); 2] = [
        (
            "k8s.gpu.amd.com-gpu_common.yaml",
            "---
cdiVersion: 0.3.0
kind: k8s.gpu.amd.com/gpu
devices:
    - name: common
      containerEdits:
        env:
            - KUBERNETES_NODE_NAME=gpu-node-1
            - DRA_RESOURCE_DRIVER_NAME=gpu.amd.com
",
        ),
        (
            "k8s.gpu.amd.com-gpu_e199550c.yaml",
            "---
cdiVersion: 0.5.0
kind: k8s.gpu.amd.com/gpu
devices:
    - name: e199550c-a316-45ef-b741-147c2fa45509-gpu-1-129
      containerEdits:
        deviceNodes:
            - path: /dev/kfd
              hostPath: /dev/kfd
              type: c
              major: 237
              permissions: rwm
            - path: /dev/dri/renderD129
              hostPath: /dev/dri/renderD129
              type: c
              major: 226
              minor: 129
              permissions: rwm
",
        ),
    ];

    #[test]
    fn dra_driver_specs_are_not_inventory() {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in DRA_DRIVER_SPECS {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        make_amd_spec(&["1"])
            .write_json(&dir.path().join("amd.json"))
            .unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);

        assert!(cache.get_errors().is_empty());
        assert_eq!(cache.list_devices(), vec!["amd.com/gpu=1"]);
    }

    #[test]
    fn test_non_spec_files_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readme.txt"), "not a spec").unwrap();
        std::fs::write(dir.path().join("config.toml"), "[section]").unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_invalid_spec_logged_but_continues() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.json"), "{ not valid json }").unwrap();

        let good = make_amd_spec(&["0"]);
        good.write_json(&dir.path().join("good.json")).unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir.path().to_path_buf()]);

        assert_eq!(cache.len(), 1);
        assert!(!cache.get_errors().is_empty());
    }

    #[test]
    fn test_priority_later_dir_wins() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        let spec1 = CdiSpec {
            cdi_version: "0.6.0".into(),
            kind: "amd.com/gpu".into(),
            annotations: HashMap::new(),
            devices: vec![CdiDevice {
                name: "0".into(),
                annotations: [("marker".into(), "dir1".into())].into(),
                container_edits: None,
            }],
            container_edits: None,
        };
        spec1.write_json(&dir1.path().join("amd.json")).unwrap();

        let spec2 = CdiSpec {
            cdi_version: "0.6.0".into(),
            kind: "amd.com/gpu".into(),
            annotations: HashMap::new(),
            devices: vec![CdiDevice {
                name: "0".into(),
                annotations: [("marker".into(), "dir2".into())].into(),
                container_edits: None,
            }],
            container_edits: None,
        };
        spec2.write_json(&dir2.path().join("amd.json")).unwrap();

        let mut cache = CdiCache::new();
        cache.load_from_dirs(&[dir1.path().to_path_buf(), dir2.path().to_path_buf()]);

        let dev = cache.get_device("amd.com/gpu=0").unwrap();
        assert_eq!(dev.device.annotations.get("marker").unwrap(), "dir2");
    }

    #[test]
    fn on_disk_specs_win_over_live_discovery() {
        let dir = tempfile::tempdir().unwrap();
        make_amd_spec(&["0"])
            .write_json(&dir.path().join("amd.json"))
            .unwrap();
        let live = [make_amd_spec(&["0", "1"])];

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&live));
        assert_eq!(cache.len(), 1);
        assert!(cache.get_device("amd.com/gpu=0").is_some());
    }

    #[test]
    fn an_on_disk_spec_of_another_kind_for_the_same_gres_turns_its_discovery_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut site = make_amd_spec(&["0", "1"]);
        site.kind = "hpc.example.org/gpu".into();
        site.write_json(&dir.path().join("site-gpu.json")).unwrap();
        let live = [make_amd_spec(&["0", "1"])];

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&live));

        assert_eq!(cache.len(), 2, "only the site's GPUs, not a second copy");
        assert!(cache.get_device("amd.com/gpu=0").is_none());
        assert_eq!(
            cache.skipped_discovery(),
            &BTreeSet::from(["gpu".to_string()])
        );
    }

    #[test]
    fn an_on_disk_spec_of_another_gres_leaves_gpu_discovery_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut vnic = make_amd_spec(&["0"]);
        vnic.kind = "amd.com/vnic".into();
        vnic.write_json(&dir.path().join("vnic.json")).unwrap();
        let live = [make_amd_spec(&["0", "1"])];

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&live));

        assert!(cache.get_device("amd.com/gpu=1").is_some());
        assert!(cache.skipped_discovery().is_empty());
    }

    #[test]
    fn a_live_kind_missing_on_disk_is_added_beside_on_disk_kinds() {
        let dir = tempfile::tempdir().unwrap();
        make_amd_spec(&["0"])
            .write_json(&dir.path().join("amd.json"))
            .unwrap();
        let mut live_nic = make_amd_spec(&["0", "1"]);
        live_nic.kind = "amd.com/nic".into();
        let live = [make_amd_spec(&["0", "1"]), live_nic];

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&live));
        assert!(cache.get_device("amd.com/gpu=0").is_some());
        assert!(
            cache.get_device("amd.com/gpu=1").is_none(),
            "the on-disk GPU spec stays authoritative for its kind"
        );
        assert!(cache.get_device("amd.com/nic=0").is_some());
        assert!(cache.get_device("amd.com/nic=1").is_some());
    }

    #[test]
    fn on_disk_names_are_the_gres_names_on_disk_specs_supply() {
        let dir = tempfile::tempdir().unwrap();
        let mut on_disk_nic = make_amd_spec(&["0"]);
        on_disk_nic.kind = "amd.com/nic".into();
        on_disk_nic
            .write_json(&dir.path().join("nic.json"))
            .unwrap();
        let mut live_nic = make_amd_spec(&["0", "1"]);
        live_nic.kind = "amd.com/nic".into();
        let mut live_vnic = make_amd_spec(&["0"]);
        live_vnic.kind = "amd.com/vnic".into();

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&[live_nic, live_vnic]));
        assert_eq!(cache.on_disk_names(), &HashSet::from(["nic".to_string()]));
    }

    #[test]
    fn live_discovery_fills_an_empty_spec_dir() {
        let dir = tempfile::tempdir().unwrap();
        let live = [make_amd_spec(&["0", "1"])];

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&live));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn a_discovered_gpu_keeps_its_live_topology() {
        use crate::cdi::annotations::DeviceMetadata;
        use crate::topology::DeviceTopology;
        let topology = DeviceTopology {
            pci_bdf: Some("0002:00:01.0".into()),
            numa_node: Some(0),
            pci_root: Some("pci0002:00".into()),
            vram_bytes: Some(309_220_868_096),
            fabric: None,
        };
        let mut live = make_amd_spec(&["0"]);
        let meta = DeviceMetadata {
            pci_bdf: topology.pci_bdf.clone(),
            topology: Some(topology.clone()),
            stable_id: Some(33_556_480),
            ..DeviceMetadata::from_annotations(&HashMap::new())
        };
        live.devices[0].annotations = meta.to_annotations();
        let dir = tempfile::tempdir().unwrap();

        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], Some(&[live]));
        let cached = cache.get_device("amd.com/gpu=0").unwrap();
        assert_eq!(
            DeviceMetadata::from_annotations(&cached.device.annotations).topology,
            Some(topology)
        );
    }

    #[test]
    fn an_empty_spec_dir_and_no_live_discovery_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let cache = CdiCache::load_with(&[dir.path().to_path_buf()], None);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_shared_edits_propagated() {
        let spec = CdiSpec {
            cdi_version: "0.6.0".into(),
            kind: "amd.com/gpu".into(),
            annotations: HashMap::new(),
            devices: vec![CdiDevice {
                name: "0".into(),
                annotations: HashMap::new(),
                container_edits: None,
            }],
            container_edits: Some(ContainerEdits {
                device_nodes: vec![DeviceNode {
                    path: "/dev/kfd".into(),
                    host_path: None,
                    r#type: None,
                    major: None,
                    minor: None,
                    file_mode: None,
                    permissions: None,
                    uid: None,
                    gid: None,
                }],
                ..Default::default()
            }),
        };

        let mut cache = CdiCache::new();
        cache.add_specs(&[spec]);

        let dev = cache.get_device("amd.com/gpu=0").unwrap();
        assert!(dev.shared_edits.is_some());
        assert_eq!(dev.shared_edits.as_ref().unwrap().device_nodes.len(), 1);
        assert_eq!(
            dev.shared_edits.as_ref().unwrap().device_nodes[0].path,
            "/dev/kfd"
        );
    }
}
