// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::cdi::spec::{ContainerEdits, DeviceNode, Mount};
use crate::discovery::kfd_nodes_by_render_minor;
use crate::registry::entry::{DeviceClass, DeviceEntry};

#[derive(Clone, Debug, Default)]
pub struct InjectActions {
    pub gpu_visibility_vars: HashSet<String>,
}

impl InjectActions {
    pub fn merge(&mut self, other: &Self) {
        self.gpu_visibility_vars
            .extend(other.gpu_visibility_vars.iter().cloned());
    }
}

#[derive(Clone, Debug, Default)]
pub struct MergedEdits {
    pub device_edits: ContainerEdits,
    pub shared_edits: ContainerEdits,
    pub inject_actions: InjectActions,
}

impl MergedEdits {
    pub fn all_device_paths(&self) -> Vec<&str> {
        self.device_edits
            .device_nodes
            .iter()
            .chain(self.shared_edits.device_nodes.iter())
            .map(|dn| dn.effective_host_path())
            .collect()
    }

    pub fn all_env(&self) -> Vec<&str> {
        self.device_edits
            .env
            .iter()
            .chain(self.shared_edits.env.iter())
            .map(|s| s.as_str())
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BindMountPlan {
    pub source: String,
    pub target: String,
    pub readonly: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceNodePlan {
    pub host_path: String,
    pub container_path: String,
    pub dev_type: Option<String>,
    pub major: Option<i64>,
    pub minor: Option<i64>,
    pub permissions: String,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HookPlan {
    pub hook_name: String,
    pub path: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
}

/// Persisted in a supervisor's launch.json, so every field must default when an
/// older or newer build wrote the file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContainerInjectionPlan {
    pub device_nodes: Vec<DeviceNodePlan>,
    pub mounts: Vec<BindMountPlan>,
    pub env: HashMap<String, String>,
    pub hooks: Vec<HookPlan>,
    pub additional_gids: Vec<u32>,
}

/// Persisted in a supervisor's launch.json, so every field must default when an
/// older or newer build wrote the file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostInjectionPlan {
    pub env: HashMap<String, String>,
    pub visible_devices: Vec<String>,
    pub device_paths: Vec<String>,
    /// The plan's GPU ids in the order the GPU runtimes number them inside a
    /// device fence; see `rocr_ordered_gpu_ids`.
    #[serde(default)]
    pub gpu_ids: Vec<u32>,
}

/// Merge container edits and inject actions from resolved registry entries.
pub fn merge_edits_from_devices(devices: &[&DeviceEntry]) -> MergedEdits {
    let mut result = MergedEdits::default();
    // Keyed by content, not kind: two specs of one kind (or GRES entries, which
    // share one internal kind) can each carry their own shared edits.
    let mut shared_applied: Vec<&ContainerEdits> = Vec::new();

    for dev in devices {
        result.device_edits.append(&dev.device_edits);

        if !dev.shared_edits.is_empty() && !shared_applied.contains(&&dev.shared_edits) {
            result.shared_edits.append(&dev.shared_edits);
            shared_applied.push(&dev.shared_edits);
        }

        // Visibility vars list GPU ids; from another kind they would come out
        // empty and hide the job's GPUs.
        if dev.class() == crate::registry::entry::DeviceClass::Gpu {
            result.inject_actions.merge(&dev.inject_actions);
        }
    }

    result
}

pub(crate) fn device_ids_for_gres(devices: &[&DeviceEntry], gres_name: &str) -> Vec<u32> {
    devices
        .iter()
        .filter(|d| d.gres_name == gres_name)
        .map(|d| d.device_id)
        .collect()
}

/// The ids of the `gres_name` GPUs in the order ROCr numbers them, which is the
/// order of their KFD topology nodes under `sysfs`. If that order is not known
/// for each of them (no KFD, as on other vendors' GPUs), the ids keep the order
/// of `devices`, which is the order of `SPUR_JOB_GPUS`.
pub(crate) fn rocr_ordered_gpu_ids(
    devices: &[&DeviceEntry],
    gres_name: &str,
    sysfs: &Path,
) -> Vec<u32> {
    let kfd_nodes = kfd_nodes_by_render_minor(sysfs);
    let by_kfd_node: Option<Vec<(u32, u32)>> = devices
        .iter()
        .filter(|d| d.gres_name == gres_name)
        .map(|d| Some((*kfd_nodes.get(&render_minor(d)?)?, d.device_id)))
        .collect();
    let Some(mut by_kfd_node) = by_kfd_node else {
        let ids = device_ids_for_gres(devices, gres_name);
        if !kfd_nodes.is_empty() {
            debug!(?ids, "a GPU has no KFD node; ranking in allocation order");
        }
        return ids;
    };
    by_kfd_node.sort_unstable();
    by_kfd_node.into_iter().map(|(_, id)| id).collect()
}

fn render_minor(device: &DeviceEntry) -> Option<u32> {
    device.device_edits.device_nodes.iter().find_map(|node| {
        node.effective_host_path()
            .strip_prefix("/dev/dri/renderD")?
            .parse()
            .ok()
    })
}

fn format_device_id_list(ids: &[u32]) -> String {
    ids.iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Set job-scoped device env vars from resolved registry entries.
pub(crate) fn apply_spur_job_device_env(
    env: &mut HashMap<String, String>,
    devices: &[&DeviceEntry],
) {
    let gpu_ids = device_ids_for_gres(devices, "gpu");
    if !gpu_ids.is_empty() {
        env.insert("SPUR_JOB_GPUS".into(), format_device_id_list(&gpu_ids));
    }
    apply_nic_env(env, devices);
}

/// Prefix of the AMD network device plugin's per-kind NIC address variables.
pub const PCIDEVICE_ENV_PREFIX: &str = "PCIDEVICE_";

/// The entries of a job's device env that a node hook needs to act on the
/// job's devices: `PCIDEVICE_*`, the PCI addresses of its NICs.
pub fn device_identity_env(env: &HashMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| key.starts_with(PCIDEVICE_ENV_PREFIX))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

const NCCL_IB_HCA: &str = "NCCL_IB_HCA";

/// Whether `apply_nic_env` writes `key`. A launch narrowed to its own NICs drops
/// these from what it inherits, so a kind it does not hold reads as unset.
pub fn is_nic_env_key(key: &str) -> bool {
    let nic_list = || {
        key.strip_prefix("SPUR_JOB_")
            .and_then(|rest| rest.strip_suffix('S'))
            .is_some_and(|name| DeviceClass::of(&name.to_ascii_lowercase()) == DeviceClass::Nic)
    };
    key == NCCL_IB_HCA || key.starts_with(PCIDEVICE_ENV_PREFIX) || nic_list()
}

/// NCCL/RCCL HCA selection, the AMD network device plugin's `PCIDEVICE_*`,
/// and Spur's own positional list per NIC kind.
fn apply_nic_env(env: &mut HashMap<String, String>, devices: &[&DeviceEntry]) {
    let mut indices: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    let mut bdfs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut hcas: Vec<&str> = Vec::new();
    for nic in devices.iter().filter(|d| d.class() == DeviceClass::Nic) {
        indices
            .entry(&nic.gres_name)
            .or_default()
            .push(nic.device_id);
        if let Some(bdf) = &nic.pci_bdf {
            bdfs.entry(&nic.kind).or_default().push(bdf);
        }
        hcas.extend(nic.rdma_device.as_deref());
    }
    for (gres, ids) in indices {
        env.insert(
            format!("SPUR_JOB_{}S", gres.to_uppercase()),
            format_device_id_list(&ids),
        );
    }
    for (kind, list) in bdfs {
        let name = kind.to_uppercase().replace(['.', '/', '-'], "_");
        env.insert(format!("{PCIDEVICE_ENV_PREFIX}{name}"), list.join(","));
    }
    if !hcas.is_empty() {
        // A leading "=" makes NCCL match names exactly instead of by prefix.
        env.insert(NCCL_IB_HCA.into(), format!("={}", hcas.join(",")));
    }
}

pub fn build_injection_plans(
    devices: &[&DeviceEntry],
    job_uid: u32,
    job_gid: u32,
) -> (HostInjectionPlan, ContainerInjectionPlan) {
    let edits = merge_edits_from_devices(devices);
    let gpu_ids = device_ids_for_gres(devices, "gpu");
    let mut host_plan = HostInjector::plan(&edits, &gpu_ids);
    host_plan.gpu_ids = rocr_ordered_gpu_ids(devices, "gpu", Path::new("/sys"));
    let mut container_plan = ContainerInjector::plan(&edits, &gpu_ids, job_uid, job_gid);
    apply_spur_job_device_env(&mut host_plan.env, devices);
    apply_spur_job_device_env(&mut container_plan.env, devices);
    (host_plan, container_plan)
}

pub fn gpu_visibility_for_vendor(vendor: Option<&str>) -> HashSet<String> {
    match vendor {
        Some("amd") => HashSet::from(["ROCR_VISIBLE_DEVICES".into()]),
        Some("nvidia") => HashSet::from(["CUDA_VISIBLE_DEVICES".into()]),
        Some("intel") => HashSet::from(["ZE_AFFINITY_MASK".into()]),
        _ => HashSet::new(),
    }
}

/// Keep the first device node per container path (per-device edits before shared edits).
fn unique_device_nodes<'a>(
    device_nodes: impl IntoIterator<Item = &'a DeviceNode>,
    shared_nodes: impl IntoIterator<Item = &'a DeviceNode>,
) -> Vec<&'a DeviceNode> {
    let mut seen = HashSet::new();
    device_nodes
        .into_iter()
        .chain(shared_nodes)
        .filter(|dn| seen.insert(dn.path.clone()))
        .collect()
}

/// Keep the first mount per container target path (per-device edits before shared edits).
fn unique_mounts<'a>(
    device_mounts: impl IntoIterator<Item = &'a Mount>,
    shared_mounts: impl IntoIterator<Item = &'a Mount>,
) -> Vec<&'a Mount> {
    let mut seen = HashSet::new();
    device_mounts
        .into_iter()
        .chain(shared_mounts)
        .filter(|m| seen.insert(m.container_path.clone()))
        .collect()
}

pub struct ContainerInjector;

impl ContainerInjector {
    pub fn plan(
        edits: &MergedEdits,
        device_ids: &[u32],
        job_uid: u32,
        job_gid: u32,
    ) -> ContainerInjectionPlan {
        let mut plan = ContainerInjectionPlan::default();

        for dn in unique_device_nodes(
            &edits.device_edits.device_nodes,
            &edits.shared_edits.device_nodes,
        ) {
            plan.device_nodes.push(DeviceNodePlan {
                host_path: dn.effective_host_path().to_owned(),
                container_path: dn.path.clone(),
                dev_type: dn.r#type.clone(),
                major: dn.major,
                minor: dn.minor,
                permissions: dn.permissions.clone().unwrap_or_else(|| "rw".into()),
                uid: dn.uid.or(Some(job_uid)),
                gid: dn.gid.or(Some(job_gid)),
            });
        }

        let mut mount_list: Vec<BindMountPlan> =
            unique_mounts(&edits.device_edits.mounts, &edits.shared_edits.mounts)
                .into_iter()
                .map(|m| {
                    let readonly = m
                        .options
                        .as_ref()
                        .is_some_and(|opts| opts.iter().any(|o| o == "ro"));
                    BindMountPlan {
                        source: m.host_path.clone(),
                        target: m.container_path.clone(),
                        readonly,
                    }
                })
                .collect();
        mount_list.sort_by_key(|m| m.target.matches('/').count());
        plan.mounts = mount_list;

        for env_str in edits.all_env() {
            if let Some((key, value)) = env_str.split_once('=') {
                plan.env.insert(key.to_owned(), value.to_owned());
            }
        }

        apply_gpu_visibility(&mut plan.env, &edits.inject_actions, device_ids);

        for hook in edits
            .device_edits
            .hooks
            .iter()
            .chain(edits.shared_edits.hooks.iter())
        {
            plan.hooks.push(HookPlan {
                hook_name: hook.hook_name.clone(),
                path: hook.path.clone(),
                args: hook.args.clone().unwrap_or_default(),
                env: hook.env.clone().unwrap_or_default(),
            });
        }

        let mut gids: Vec<u32> = edits
            .device_edits
            .additional_gids
            .iter()
            .chain(edits.shared_edits.additional_gids.iter())
            .copied()
            .filter(|g| *g > 0)
            .collect();
        gids.sort_unstable();
        gids.dedup();
        plan.additional_gids = gids;

        debug!(
            device_nodes = plan.device_nodes.len(),
            mounts = plan.mounts.len(),
            env_vars = plan.env.len(),
            hooks = plan.hooks.len(),
            "built container injection plan"
        );

        plan
    }
}

pub struct HostInjector;

impl HostInjector {
    pub fn plan(edits: &MergedEdits, device_ids: &[u32]) -> HostInjectionPlan {
        let mut plan = HostInjectionPlan::default();

        for env_str in edits.all_env() {
            if let Some((key, value)) = env_str.split_once('=') {
                plan.env.insert(key.to_owned(), value.to_owned());
            }
        }

        apply_gpu_visibility(&mut plan.env, &edits.inject_actions, device_ids);

        plan.visible_devices = edits
            .device_edits
            .device_nodes
            .iter()
            .map(|dn| dn.effective_host_path().to_owned())
            .filter(|p| Path::new(p).exists())
            .collect();

        plan.device_paths = edits
            .all_device_paths()
            .into_iter()
            .map(|s| s.to_owned())
            .collect();

        debug!(
            env_vars = plan.env.len(),
            visible_devices = plan.visible_devices.len(),
            "built host injection plan"
        );

        plan
    }
}

fn apply_gpu_visibility(
    env: &mut HashMap<String, String>,
    actions: &InjectActions,
    device_ids: &[u32],
) {
    let value = format_device_id_list(device_ids);
    for var in &actions.gpu_visibility_vars {
        env.insert(var.clone(), value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdi::spec::{ContainerEdits, DeviceNode, Hook, Mount};

    fn amd_inject_actions() -> InjectActions {
        InjectActions {
            gpu_visibility_vars: HashSet::from(["ROCR_VISIBLE_DEVICES".into()]),
        }
    }

    fn make_amd_edits() -> MergedEdits {
        MergedEdits {
            device_edits: ContainerEdits {
                device_nodes: vec![
                    DeviceNode {
                        path: "/dev/dri/renderD128".into(),
                        host_path: None,
                        r#type: Some("c".into()),
                        major: Some(226),
                        minor: Some(128),
                        file_mode: None,
                        permissions: Some("rw".into()),
                        uid: None,
                        gid: None,
                    },
                    DeviceNode {
                        path: "/dev/dri/renderD129".into(),
                        host_path: None,
                        r#type: Some("c".into()),
                        major: Some(226),
                        minor: Some(129),
                        file_mode: None,
                        permissions: Some("rw".into()),
                        uid: None,
                        gid: None,
                    },
                ],
                env: vec!["ROCR_VISIBLE_DEVICES=0,1".into()],
                ..Default::default()
            },
            shared_edits: ContainerEdits {
                device_nodes: vec![DeviceNode {
                    path: "/dev/kfd".into(),
                    host_path: None,
                    r#type: Some("c".into()),
                    major: None,
                    minor: None,
                    file_mode: None,
                    permissions: Some("rw".into()),
                    uid: None,
                    gid: None,
                }],
                mounts: vec![Mount {
                    host_path: "/opt/rocm/lib".into(),
                    container_path: "/opt/rocm/lib".into(),
                    r#type: None,
                    options: Some(vec![
                        "ro".into(),
                        "nosuid".into(),
                        "nodev".into(),
                        "bind".into(),
                    ]),
                }],
                ..Default::default()
            },
            inject_actions: amd_inject_actions(),
        }
    }

    #[test]
    fn test_container_plan_device_nodes() {
        let edits = make_amd_edits();
        let plan = ContainerInjector::plan(&edits, &[0, 1], 1000, 1000);

        assert_eq!(plan.device_nodes.len(), 3);
        assert_eq!(plan.device_nodes[0].host_path, "/dev/dri/renderD128");
        assert_eq!(plan.device_nodes[1].host_path, "/dev/dri/renderD129");
        assert_eq!(plan.device_nodes[2].host_path, "/dev/kfd");
    }

    #[test]
    fn test_container_plan_uid_gid_fallback() {
        let edits = make_amd_edits();
        let plan = ContainerInjector::plan(&edits, &[0], 1000, 1000);

        assert_eq!(plan.device_nodes[0].uid, Some(1000));
        assert_eq!(plan.device_nodes[0].gid, Some(1000));
    }

    #[test]
    fn test_container_plan_mounts_sorted() {
        let edits = make_amd_edits();
        let plan = ContainerInjector::plan(&edits, &[0], 1000, 1000);

        assert_eq!(plan.mounts.len(), 1);
        assert_eq!(plan.mounts[0].source, "/opt/rocm/lib");
        assert!(plan.mounts[0].readonly);
    }

    #[test]
    fn test_container_plan_env_vars_amd() {
        let edits = make_amd_edits();
        let plan = ContainerInjector::plan(&edits, &[0, 1], 1000, 1000);

        assert_eq!(plan.env.get("ROCR_VISIBLE_DEVICES").unwrap(), "0,1");
        assert!(!plan.env.contains_key("SPUR_JOB_GPUS"));
        assert!(!plan.env.contains_key("CUDA_VISIBLE_DEVICES"));
    }

    fn gpu_device_entry(device_id: u32) -> DeviceEntry {
        use crate::registry::entry::{DeviceCapability, DeviceEntry};
        DeviceEntry {
            gres_name: "gpu".into(),
            resource_type: None,
            kind: "amd.com/gpu".into(),
            device_id,
            capability: DeviceCapability::Injectable,
            pci_bdf: None,
            vendor: Some("amd".into()),
            inject_actions: InjectActions::default(),
            capacity: 1,
            device_edits: ContainerEdits::default(),
            shared_edits: ContainerEdits::default(),
            topology: None,
            stable_id: 0,
            rdma_device: None,
            numa_node: None,
            cores: None,
        }
    }

    #[test]
    fn a_non_gpu_kind_with_gpu_actions_sets_no_gpu_visibility() {
        let mut accel = gpu_device_entry(0);
        accel.gres_name = "accel".into();
        accel.kind = "spur.internal/gres".into();
        accel.inject_actions = amd_inject_actions();

        let (host, container) = build_injection_plans(&[&accel], 1000, 1000);

        assert!(
            !host.env.contains_key("ROCR_VISIBLE_DEVICES"),
            "an empty ROCR list would hide the job's GPUs"
        );
        assert!(!container.env.contains_key("ROCR_VISIBLE_DEVICES"));
        assert!(!host.env.contains_key("SPUR_JOB_GPUS"));
    }

    #[test]
    fn test_apply_spur_job_device_env_gpu_only() {
        let gpu_devices: Vec<DeviceEntry> = vec![gpu_device_entry(0), gpu_device_entry(1)];
        let gpu_refs: Vec<&DeviceEntry> = gpu_devices.iter().collect();
        let mut env = HashMap::new();
        apply_spur_job_device_env(&mut env, &gpu_refs);
        assert_eq!(env.get("SPUR_JOB_GPUS").unwrap(), "0,1");
    }

    #[test]
    fn test_apply_spur_job_device_env_skips_non_gpu() {
        let mut nic = gpu_device_entry(2);
        nic.gres_name = "nic".into();
        let devices = [nic];
        let refs: Vec<&DeviceEntry> = devices.iter().collect();
        let mut env = HashMap::new();
        apply_spur_job_device_env(&mut env, &refs);
        assert!(!env.contains_key("SPUR_JOB_GPUS"));
    }

    fn nic_entry(gres: &str, device_id: u32, rdma: &str, bdf: &str) -> DeviceEntry {
        DeviceEntry {
            gres_name: gres.into(),
            kind: format!("amd.com/{gres}"),
            rdma_device: Some(rdma.into()),
            pci_bdf: Some(bdf.into()),
            ..gpu_device_entry(device_id)
        }
    }

    fn device_env(devices: &[DeviceEntry]) -> HashMap<String, String> {
        let refs: Vec<&DeviceEntry> = devices.iter().collect();
        let mut env = HashMap::new();
        apply_spur_job_device_env(&mut env, &refs);
        env
    }

    #[test]
    fn nic_env_uses_exact_match_hca_list() {
        let env = device_env(&[
            nic_entry("nic", 0, "ionic_1", "0000:05:00.0"),
            nic_entry("nic", 1, "ionic_10", "0000:85:00.0"),
        ]);
        assert_eq!(env["NCCL_IB_HCA"], "=ionic_1,ionic_10");
    }

    #[test]
    fn nic_env_sets_pcidevice_like_the_k8s_plugin() {
        let env = device_env(&[
            nic_entry("nic", 0, "ionic_0", "0000:05:00.0"),
            nic_entry("nic", 1, "ionic_1", "0000:85:00.0"),
            nic_entry("vnic", 0, "ionic_2", "0000:05:00.1"),
        ]);
        assert_eq!(env["PCIDEVICE_AMD_COM_NIC"], "0000:05:00.0,0000:85:00.0");
        assert_eq!(env["PCIDEVICE_AMD_COM_VNIC"], "0000:05:00.1");
        assert_eq!(env["NCCL_IB_HCA"], "=ionic_0,ionic_1,ionic_2");
    }

    #[test]
    fn nic_env_lists_positional_nics_per_kind() {
        let env = device_env(&[
            nic_entry("nic", 1, "ionic_1", "0000:85:00.0"),
            nic_entry("vnic", 0, "ionic_2", "0000:05:00.1"),
        ]);
        assert_eq!(env["SPUR_JOB_NICS"], "1");
        assert_eq!(env["SPUR_JOB_VNICS"], "0");
    }

    #[test]
    fn every_key_the_nic_env_writes_is_a_nic_env_key() {
        let env = device_env(&[
            nic_entry("nic", 0, "ionic_0", "0000:05:00.0"),
            nic_entry("vnic", 0, "ionic_1", "0000:05:00.1"),
        ]);
        assert_eq!(env.len(), 5, "{env:?}");
        for key in env.keys() {
            assert!(is_nic_env_key(key), "{key}");
        }
        for key in [
            "SPUR_JOB_GPUS",
            "ROCR_VISIBLE_DEVICES",
            "SPUR_JOB_ID",
            "NCCL_DEBUG",
        ] {
            assert!(!is_nic_env_key(key), "{key}");
        }
    }

    #[test]
    fn a_nic_without_rdma_or_pci_identity_sets_only_its_index() {
        let nic = DeviceEntry {
            gres_name: "nic".into(),
            kind: "spur.internal/gres".into(),
            ..gpu_device_entry(3)
        };
        let env = device_env(&[nic]);
        assert_eq!(
            env,
            HashMap::from([("SPUR_JOB_NICS".to_string(), "3".to_string())])
        );
    }

    #[test]
    fn nic_only_selection_sets_no_gpu_visibility() {
        let nics = [
            nic_entry("nic", 0, "ionic_0", "0000:05:00.0"),
            nic_entry("nic", 1, "ionic_1", "0000:85:00.0"),
        ];
        let refs: Vec<&DeviceEntry> = nics.iter().collect();
        let (host, container) = build_injection_plans(&refs, 1000, 1000);
        for env in [&host.env, &container.env] {
            let gpu_vars: Vec<&String> = env
                .keys()
                .filter(|k| k.contains("VISIBLE_DEVICES") || *k == "SPUR_JOB_GPUS")
                .collect();
            assert!(gpu_vars.is_empty(), "{gpu_vars:?}");
            assert_eq!(env["NCCL_IB_HCA"], "=ionic_0,ionic_1");
        }
    }

    #[test]
    fn a_gpu_and_nic_job_gets_both_envs() {
        let mut gpu = gpu_device_entry(0);
        gpu.inject_actions = InjectActions {
            gpu_visibility_vars: HashSet::from(["ROCR_VISIBLE_DEVICES".into()]),
        };
        let devices = [gpu, nic_entry("nic", 0, "ionic_0", "0000:05:00.0")];
        let refs: Vec<&DeviceEntry> = devices.iter().collect();
        let (host, _) = build_injection_plans(&refs, 1000, 1000);
        assert_eq!(host.env["ROCR_VISIBLE_DEVICES"], "0");
        assert_eq!(host.env["SPUR_JOB_GPUS"], "0");
        assert_eq!(host.env["SPUR_JOB_NICS"], "0");
        assert_eq!(host.env["NCCL_IB_HCA"], "=ionic_0");
    }

    #[test]
    fn test_container_plan_nvidia_env_vars() {
        let edits = MergedEdits {
            device_edits: ContainerEdits::default(),
            shared_edits: ContainerEdits::default(),
            inject_actions: InjectActions {
                gpu_visibility_vars: HashSet::from(["CUDA_VISIBLE_DEVICES".into()]),
            },
        };
        let plan = ContainerInjector::plan(&edits, &[0, 1], 1000, 1000);

        assert_eq!(plan.env.get("CUDA_VISIBLE_DEVICES").unwrap(), "0,1");
        assert!(!plan.env.contains_key("ROCR_VISIBLE_DEVICES"));
    }

    #[test]
    fn test_container_plan_dedup_device_nodes() {
        let edits = MergedEdits {
            device_edits: ContainerEdits {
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
            },
            shared_edits: ContainerEdits {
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
            },
            inject_actions: InjectActions::default(),
        };

        let plan = ContainerInjector::plan(&edits, &[], 0, 0);
        assert_eq!(plan.device_nodes.len(), 1);
    }

    #[test]
    fn test_container_plan_hooks() {
        let mut edits = make_amd_edits();
        edits.shared_edits.hooks.push(Hook {
            hook_name: "createContainer".into(),
            path: "/usr/bin/vendor-hook".into(),
            args: Some(vec!["vendor-hook".into(), "update-ldcache".into()]),
            env: None,
            timeout: None,
        });

        let plan = ContainerInjector::plan(&edits, &[0], 1000, 1000);
        assert_eq!(plan.hooks.len(), 1);
        assert_eq!(plan.hooks[0].hook_name, "createContainer");
        assert_eq!(plan.hooks[0].path, "/usr/bin/vendor-hook");
    }

    #[test]
    fn test_container_plan_additional_gids() {
        let mut edits = make_amd_edits();
        edits.shared_edits.additional_gids = vec![44, 109, 44];

        let plan = ContainerInjector::plan(&edits, &[0], 1000, 1000);
        assert_eq!(plan.additional_gids, vec![44, 109]);
    }

    #[test]
    fn test_host_plan_env_vars_amd() {
        let edits = make_amd_edits();
        let plan = HostInjector::plan(&edits, &[0, 1]);

        assert_eq!(plan.env.get("ROCR_VISIBLE_DEVICES").unwrap(), "0,1");
        assert!(!plan.env.contains_key("SPUR_JOB_GPUS"));
        assert!(!plan.env.contains_key("CUDA_VISIBLE_DEVICES"));
    }

    #[test]
    fn test_host_plan_hides_gpus_when_no_devices() {
        let edits = MergedEdits {
            inject_actions: amd_inject_actions(),
            ..Default::default()
        };
        let plan = HostInjector::plan(&edits, &[]);
        assert_eq!(plan.env.get("ROCR_VISIBLE_DEVICES").unwrap(), "");
    }

    #[test]
    fn test_host_plan_visible_devices() {
        let edits = make_amd_edits();
        let plan = HostInjector::plan(&edits, &[0, 1]);

        assert!(plan
            .device_paths
            .contains(&"/dev/dri/renderD128".to_string()));
        assert!(plan
            .device_paths
            .contains(&"/dev/dri/renderD129".to_string()));
        assert!(plan.device_paths.contains(&"/dev/kfd".to_string()));
    }

    /// A GPU with render node `renderD{128 + 8 * id}`, as on an 8-GPU node.
    fn gpu_with_render_node(device_id: u32) -> DeviceEntry {
        let mut entry = gpu_device_entry(device_id);
        entry.device_edits.device_nodes.push(DeviceNode {
            path: format!("/dev/dri/renderD{}", 128 + 8 * device_id),
            host_path: None,
            r#type: None,
            major: None,
            minor: None,
            file_mode: None,
            permissions: None,
            uid: None,
            gid: None,
        });
        entry
    }

    /// Writes a KFD topology with two CPU nodes, then the GPU render minors
    /// in the order of `render_minors`, from node 2 on.
    fn write_kfd_topology(sysfs: &Path, render_minors: &[u32]) {
        let nodes = sysfs.join("class/kfd/kfd/topology/nodes");
        let cpu = "cpu_cores_count 96\nsimd_count 0\nvendor_id 0\n".to_string();
        let gpu = |minor| {
            format!("cpu_cores_count 0\nsimd_count 304\nvendor_id 4098\ndrm_render_minor {minor}\n")
        };
        let properties = [cpu.clone(), cpu]
            .into_iter()
            .chain(render_minors.iter().map(gpu));
        for (node, text) in properties.enumerate() {
            let dir = nodes.join(node.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("properties"), text).unwrap();
        }
    }

    #[test]
    fn rocr_order_follows_the_kfd_nodes_not_the_gpu_ids() {
        let sysfs = tempfile::tempdir().unwrap();
        write_kfd_topology(sysfs.path(), &[144, 152, 160, 168, 176, 184, 128, 136]);
        let gpus: Vec<DeviceEntry> = (0..8).map(gpu_with_render_node).collect();
        let all: Vec<&DeviceEntry> = gpus.iter().collect();

        let order = rocr_ordered_gpu_ids(&all, "gpu", sysfs.path());
        assert_eq!(order, [2, 3, 4, 5, 6, 7, 0, 1]);
        let order = rocr_ordered_gpu_ids(&[&gpus[1], &gpus[2]], "gpu", sysfs.path());
        assert_eq!(order, [2, 1]);
        let order = rocr_ordered_gpu_ids(&[&gpus[3], &gpus[2]], "gpu", sysfs.path());
        assert_eq!(order, [2, 3]);
    }

    #[test]
    fn rocr_order_is_the_allocation_order_without_a_kfd_node_for_each_gpu() {
        let gpus: Vec<DeviceEntry> = (0..3).map(gpu_with_render_node).collect();
        let no_topology = tempfile::tempdir().unwrap();
        let order = rocr_ordered_gpu_ids(&[&gpus[2], &gpus[1]], "gpu", no_topology.path());
        assert_eq!(order, [2, 1]);

        let partial = tempfile::tempdir().unwrap();
        write_kfd_topology(partial.path(), &[144, 128]);
        let order = rocr_ordered_gpu_ids(&[&gpus[2], &gpus[1]], "gpu", partial.path());
        assert_eq!(order, [2, 1]);

        let order = rocr_ordered_gpu_ids(&[&gpu_device_entry(1), &gpus[0]], "gpu", partial.path());
        assert_eq!(order, [1, 0]);
    }

    #[test]
    fn test_apply_gpu_visibility() {
        let mut env = HashMap::new();
        let actions = InjectActions {
            gpu_visibility_vars: HashSet::from([
                "CUDA_VISIBLE_DEVICES".into(),
                "ROCR_VISIBLE_DEVICES".into(),
                "ZE_AFFINITY_MASK".into(),
                "GPU_DEVICE_ORDINAL".into(),
            ]),
        };
        apply_gpu_visibility(&mut env, &actions, &[0, 1]);

        assert_eq!(env.get("CUDA_VISIBLE_DEVICES").unwrap(), "0,1");
        assert_eq!(env.get("ROCR_VISIBLE_DEVICES").unwrap(), "0,1");
        assert_eq!(env.get("ZE_AFFINITY_MASK").unwrap(), "0,1");
        assert_eq!(env.get("GPU_DEVICE_ORDINAL").unwrap(), "0,1");
    }

    #[test]
    fn test_apply_gpu_visibility_no_devices() {
        let mut env = HashMap::new();
        let actions = InjectActions {
            gpu_visibility_vars: HashSet::from(["ROCR_VISIBLE_DEVICES".into()]),
        };
        apply_gpu_visibility(&mut env, &actions, &[]);
        assert_eq!(env.get("ROCR_VISIBLE_DEVICES").unwrap(), "");
    }

    #[test]
    fn test_apply_gpu_visibility_no_actions() {
        let mut env = HashMap::new();
        apply_gpu_visibility(&mut env, &InjectActions::default(), &[0]);
        assert!(env.is_empty());
    }

    #[test]
    fn test_gpu_visibility_for_vendor() {
        assert!(gpu_visibility_for_vendor(Some("amd")).contains("ROCR_VISIBLE_DEVICES"));
        assert!(gpu_visibility_for_vendor(Some("nvidia")).contains("CUDA_VISIBLE_DEVICES"));
        assert!(gpu_visibility_for_vendor(Some("intel")).contains("ZE_AFFINITY_MASK"));
        assert!(gpu_visibility_for_vendor(None).is_empty());
    }

    #[test]
    fn test_inject_actions_merge() {
        let mut a = InjectActions {
            gpu_visibility_vars: HashSet::from(["ROCR_VISIBLE_DEVICES".into()]),
        };
        let b = InjectActions {
            gpu_visibility_vars: HashSet::from(["CUDA_VISIBLE_DEVICES".into()]),
        };
        a.merge(&b);
        assert_eq!(a.gpu_visibility_vars.len(), 2);
        assert!(a.gpu_visibility_vars.contains("ROCR_VISIBLE_DEVICES"));
        assert!(a.gpu_visibility_vars.contains("CUDA_VISIBLE_DEVICES"));
    }

    #[test]
    fn host_plan_missing_fields_deserializes_to_defaults() {
        let plan: HostInjectionPlan = serde_json::from_str(r#"{"env":{"A":"1"}}"#)
            .expect("a persisted host plan missing newer fields must load");
        assert_eq!(plan.env.get("A").map(String::as_str), Some("1"));
        assert!(plan.visible_devices.is_empty());
        assert!(plan.device_paths.is_empty());
    }

    #[test]
    fn container_plan_missing_fields_deserializes_to_defaults() {
        let plan: ContainerInjectionPlan = serde_json::from_str(r#"{"device_nodes":[]}"#)
            .expect("a persisted container plan missing newer fields must load");
        assert!(plan.mounts.is_empty());
        assert!(plan.env.is_empty());
        assert!(plan.hooks.is_empty());
        assert!(plan.additional_gids.is_empty());
    }
}
