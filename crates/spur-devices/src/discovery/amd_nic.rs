// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! AMD Pensando Pollara AI NICs: ionic PCI functions with an RDMA device.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use tracing::{debug, info, warn};

use crate::cdi::annotations;
use crate::cdi::spec::{CdiDevice, CdiSpec, ContainerEdits, GENERATED_CDI_VERSION};
use crate::pci::{pci_root, stable_id_from_bdf};
use crate::registry::entry::kind_to_gres_name;
use crate::sysfs::{char_device_node, read_numa_node, read_sysfs_string, under_root};
use crate::topology::DeviceTopology;

const PENSANDO_VENDOR: &str = "0x1dd8";
const IONIC_DRIVER: &str = "ionic";
const POLLARA_TYPE: &str = "pollara400";
pub(crate) const RDMA_CM: &str = "/dev/infiniband/rdma_cm";

/// PCI device id to CDI kind, matching the AMD network device plugin.
fn kind_of(device: &str) -> Option<&'static str> {
    match device {
        "0x1002" => Some("amd.com/nic"),
        "0x1003" => Some("amd.com/vnic"),
        _ => None,
    }
}

/// Why discovery passed over an ionic function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    NoRdmaDevice,
    NoUverbs {
        rdma_device: String,
    },
    UnsupportedAddress,
    /// A physical function with SR-IOV virtual functions enabled. It leaves the
    /// registry, so it is neither scheduled nor RDMA-gated.
    SriovPf {
        vfs: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NicOutcome {
    Claimed,
    Skipped(Skipped),
}

/// What discovery made of one ionic function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicFunction {
    pub bdf: String,
    pub kind: &'static str,
    pub outcome: NicOutcome,
}

/// Every ionic function one scan looked at, in BDF order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NicScan {
    pub functions: Vec<NicFunction>,
}

impl NicScan {
    /// Drops functions of the given gres names, which an on-disk spec supplies.
    pub fn drop_names(&mut self, names: &HashSet<String>) {
        self.functions
            .retain(|f| !names.contains(&kind_to_gres_name(f.kind)));
    }
}

pub struct NicDiscovery {
    pub specs: Vec<CdiSpec>,
    pub scan: NicScan,
}

/// A change worth logging between two scans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NicEvent {
    Claimed(Vec<String>),
    NoneClaimed,
    NoRdmaOnNode(Vec<String>),
    EthernetOnly(String),
    NoUverbs { bdf: String, rdma_device: String },
    UnsupportedAddress(String),
    PfHasVfs { bdf: String, vfs: u32 },
}

/// What was last said about the node's NICs. Discovery reruns every refresh,
/// so only what changed is logged rather than repeating itself each tick.
#[derive(Debug, Default)]
pub struct NicLog {
    claimed: Vec<String>,
    skipped: BTreeMap<String, Skipped>,
    warned_no_rdma: bool,
}

impl NicLog {
    pub fn observe(&mut self, scan: &NicScan) -> Vec<NicEvent> {
        let mut events = Vec::new();
        let claimed: Vec<String> = scan
            .functions
            .iter()
            .filter(|f| f.outcome == NicOutcome::Claimed)
            .map(|f| f.bdf.clone())
            .collect();
        if claimed != self.claimed {
            events.push(if claimed.is_empty() {
                NicEvent::NoneClaimed
            } else {
                NicEvent::Claimed(claimed.clone())
            });
            self.claimed = claimed;
        }

        // Ethernet-only functions are expected; only a node where no ionic
        // function has RDMA points at a missing ionic_rdma.
        let no_rdma_on_node = !scan.functions.is_empty()
            && scan
                .functions
                .iter()
                .all(|f| f.outcome == NicOutcome::Skipped(Skipped::NoRdmaDevice));
        if no_rdma_on_node && !self.warned_no_rdma {
            events.push(NicEvent::NoRdmaOnNode(
                scan.functions.iter().map(|f| f.bdf.clone()).collect(),
            ));
        }
        self.warned_no_rdma = no_rdma_on_node;

        let mut skipped = BTreeMap::new();
        for function in &scan.functions {
            let NicOutcome::Skipped(why) = &function.outcome else {
                continue;
            };
            if self.skipped.get(&function.bdf) != Some(why) {
                events.extend(skip_event(&function.bdf, why, no_rdma_on_node));
            }
            skipped.insert(function.bdf.clone(), why.clone());
        }
        self.skipped = skipped;
        events
    }

    pub fn report(&mut self, scan: &NicScan) {
        for event in self.observe(scan) {
            log_event(&event);
        }
    }
}

fn skip_event(bdf: &str, why: &Skipped, no_rdma_on_node: bool) -> Option<NicEvent> {
    match why {
        Skipped::NoRdmaDevice if no_rdma_on_node => None,
        Skipped::NoRdmaDevice => Some(NicEvent::EthernetOnly(bdf.to_owned())),
        Skipped::NoUverbs { rdma_device } => Some(NicEvent::NoUverbs {
            bdf: bdf.to_owned(),
            rdma_device: rdma_device.clone(),
        }),
        Skipped::UnsupportedAddress => Some(NicEvent::UnsupportedAddress(bdf.to_owned())),
        Skipped::SriovPf { vfs } => Some(NicEvent::PfHasVfs {
            bdf: bdf.to_owned(),
            vfs: *vfs,
        }),
    }
}

fn log_event(event: &NicEvent) {
    match event {
        NicEvent::Claimed(nics) => {
            info!(?nics, "claiming RDMA-enabled ionic functions as AI NICs")
        }
        NicEvent::NoneClaimed => info!("no longer claiming any AI NIC"),
        NicEvent::NoRdmaOnNode(functions) => warn!(
            ?functions,
            "no ionic function on this node has an RDMA device (is ionic_rdma loaded?); \
             not scheduling NICs"
        ),
        NicEvent::EthernetOnly(bdf) => {
            debug!(%bdf, "Ethernet-only ionic function; not scheduling it")
        }
        NicEvent::NoUverbs { bdf, rdma_device } => warn!(
            %bdf,
            %rdma_device,
            "AI NIC has no uverbs node (is ib_uverbs loaded?); not scheduling it"
        ),
        NicEvent::UnsupportedAddress(bdf) => {
            warn!(%bdf, "AI NIC's PCI address cannot be encoded as a device id; not scheduling it")
        }
        NicEvent::PfHasVfs { bdf, vfs } => info!(
            %bdf,
            vfs,
            "AI NIC physical function has virtual functions enabled; not scheduling it"
        ),
    }
}

struct DiscoveredNic {
    bdf: String,
    stable_id: u64,
    rdma_device: String,
    uverbs: String,
    netdev: Option<String>,
    numa_node: Option<u32>,
    pci_root: Option<String>,
}

/// One spec per NIC kind present, devices in BDF order, and what became of
/// every ionic function.
pub(super) fn discover_nic_cdi_from_root(root: &Path) -> NicDiscovery {
    let sysfs = root.join("sys");
    let rdma = rdma_devices_by_function(&sysfs);
    let uverbs = uverbs_by_rdma_device(&sysfs);
    let mut by_kind: BTreeMap<&str, Vec<DiscoveredNic>> = BTreeMap::new();
    let mut scan = NicScan::default();
    let Ok(functions) = std::fs::read_dir(sysfs.join("bus/pci/devices")) else {
        return NicDiscovery {
            specs: Vec::new(),
            scan,
        };
    };
    for function in functions.flatten() {
        let path = function.path();
        let Some(kind) = pollara_kind(&path) else {
            continue;
        };
        let Some(bdf) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let outcome = match discover_nic(root, &path, kind, &bdf, &rdma, &uverbs) {
            Ok(nic) => {
                by_kind.entry(kind).or_default().push(nic);
                NicOutcome::Claimed
            }
            Err(why) => NicOutcome::Skipped(why),
        };
        scan.functions.push(NicFunction { bdf, kind, outcome });
    }
    scan.functions.sort_by(|a, b| a.bdf.cmp(&b.bdf));

    let shared = shared_edits(root);
    let specs = by_kind
        .into_iter()
        .map(|(kind, mut nics)| {
            nics.sort_by(|a, b| a.bdf.cmp(&b.bdf));
            to_spec(kind, &nics, root, &shared)
        })
        .collect();
    NicDiscovery { specs, scan }
}

fn pollara_kind(function: &Path) -> Option<&'static str> {
    if read_sysfs_string(&function.join("vendor"))? != PENSANDO_VENDOR {
        return None;
    }
    let kind = kind_of(&read_sysfs_string(&function.join("device"))?)?;
    let driver = std::fs::read_link(function.join("driver")).ok()?;
    (driver.file_name()? == IONIC_DRIVER).then_some(kind)
}

/// Without an RDMA device and its uverbs node a NIC is no use to a job. The node
/// must exist on the host, not only in sysfs, or a job would be given a NIC it
/// cannot open.
fn discover_nic(
    root: &Path,
    function: &Path,
    kind: &str,
    bdf: &str,
    rdma: &HashMap<String, String>,
    uverbs: &HashMap<String, String>,
) -> Result<DiscoveredNic, Skipped> {
    let rdma_device = rdma.get(bdf).cloned().ok_or(Skipped::NoRdmaDevice)?;
    let uverbs = uverbs
        .get(&rdma_device)
        .filter(|node| under_root(root, &format!("/dev/infiniband/{node}")).exists())
        .cloned()
        .ok_or_else(|| Skipped::NoUverbs {
            rdma_device: rdma_device.clone(),
        })?;
    // As the AMD network device plugin does, a PF that has VFs enabled is left
    // out whatever driver the VFs use. Checked after RDMA so a node without
    // ionic_rdma still reports why it has no NICs.
    if kind == "amd.com/nic" {
        if let Some(vfs) = enabled_vfs(function) {
            return Err(Skipped::SriovPf { vfs });
        }
    }
    Ok(DiscoveredNic {
        stable_id: stable_id_from_bdf(bdf).ok_or(Skipped::UnsupportedAddress)?,
        uverbs,
        netdev: first_entry(&function.join("net")),
        numa_node: read_numa_node(function),
        pci_root: pci_root(function),
        rdma_device,
        bdf: bdf.to_owned(),
    })
}

/// The function's enabled SR-IOV virtual functions, when there are any.
fn enabled_vfs(function: &Path) -> Option<u32> {
    read_sysfs_string(&function.join("sriov_numvfs"))?
        .parse()
        .ok()
        .filter(|&vfs| vfs > 0)
}

/// The RDMA device of each PCI function. `ionic_rdma` may bind an auxiliary
/// device under the function, so the function is the nearest ancestor of the
/// RDMA device's parent that is named like a PCI address.
fn rdma_devices_by_function(sysfs: &Path) -> HashMap<String, String> {
    let Ok(entries) = std::fs::read_dir(sysfs.join("class/infiniband")) else {
        return HashMap::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort();
    let mut by_function = HashMap::new();
    for name in names {
        let Ok(parent) = sysfs
            .join("class/infiniband")
            .join(&name)
            .join("device")
            .canonicalize()
        else {
            continue;
        };
        let function = parent
            .ancestors()
            .filter_map(|p| p.file_name()?.to_str())
            .find(|component| stable_id_from_bdf(component).is_some());
        if let Some(function) = function {
            by_function.entry(function.to_owned()).or_insert(name);
        }
    }
    by_function
}

/// `uverbsN` numbering is independent of the RDMA device's own, so map by `ibdev`.
fn uverbs_by_rdma_device(sysfs: &Path) -> HashMap<String, String> {
    let Ok(entries) = std::fs::read_dir(sysfs.join("class/infiniband_verbs")) else {
        return HashMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let ibdev = read_sysfs_string(&entry.path().join("ibdev"))?;
            Some((ibdev, entry.file_name().to_str()?.to_owned()))
        })
        .collect()
}

fn first_entry(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort();
    names.into_iter().next()
}

fn shared_edits(root: &Path) -> Option<ContainerEdits> {
    under_root(root, RDMA_CM).exists().then(|| ContainerEdits {
        device_nodes: vec![char_device_node(root, RDMA_CM.into())],
        ..Default::default()
    })
}

fn to_spec(
    kind: &str,
    nics: &[DiscoveredNic],
    root: &Path,
    shared: &Option<ContainerEdits>,
) -> CdiSpec {
    let devices = nics
        .iter()
        .enumerate()
        .map(|(index, nic)| CdiDevice {
            name: index.to_string(),
            annotations: nic_annotations(nic),
            container_edits: Some(ContainerEdits {
                device_nodes: vec![char_device_node(
                    root,
                    format!("/dev/infiniband/{}", nic.uverbs),
                )],
                ..Default::default()
            }),
        })
        .collect();
    CdiSpec {
        cdi_version: GENERATED_CDI_VERSION.into(),
        kind: kind.into(),
        annotations: HashMap::from([(annotations::AUTO_DETECTED.into(), "true".into())]),
        devices,
        container_edits: shared.clone(),
    }
}

fn nic_annotations(nic: &DiscoveredNic) -> HashMap<String, String> {
    let mut ann = HashMap::from([
        (annotations::AUTO_DETECTED.into(), "true".into()),
        (annotations::DEVICE_TYPE.into(), POLLARA_TYPE.into()),
        (annotations::RDMA_DEVICE.into(), nic.rdma_device.clone()),
        (annotations::PCI_BDF.into(), nic.bdf.clone()),
        (annotations::STABLE_ID.into(), nic.stable_id.to_string()),
    ]);
    if let Some(netdev) = &nic.netdev {
        ann.insert(annotations::NETDEV.into(), netdev.clone());
    }
    if let Some(numa) = nic.numa_node {
        ann.insert(annotations::NUMA_NODE.into(), numa.to_string());
    }
    let topology = DeviceTopology {
        pci_bdf: Some(nic.bdf.clone()),
        numa_node: nic.numa_node,
        pci_root: nic.pci_root.clone(),
        ..Default::default()
    };
    match serde_json::to_string(&topology) {
        Ok(value) => {
            ann.insert(annotations::TOPOLOGY.into(), value);
        }
        Err(error) => warn!(%error, bdf = %nic.bdf, "cannot serialize NIC topology"),
    }
    ann
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdi::annotations;
    use crate::cdi::cache::CdiCache;
    use crate::gres::GresCache;
    use crate::pci::stable_id_from_bdf;
    use crate::registry::{DeviceClass, DeviceRegistry};
    use std::fs;
    use std::os::unix::fs::symlink;

    struct PciFunction<'a> {
        bdf: &'a str,
        vendor: &'a str,
        device: &'a str,
        driver: Option<&'a str>,
        rdma: Option<&'a str>,
        /// Parent the RDMA device under an auxiliary device, as `ionic_rdma` binds.
        auxiliary: bool,
        netdev: Option<&'a str>,
        numa_node: &'a str,
        /// Empty places the function outside any PCI host bridge.
        host_bridge: &'a str,
        /// `sriov_numvfs` of an SR-IOV capable function; `None` writes no SR-IOV files.
        sriov_numvfs: Option<&'a str>,
    }

    impl<'a> PciFunction<'a> {
        fn pollara(bdf: &'a str, rdma: &'a str, netdev: &'a str) -> Self {
            Self {
                bdf,
                vendor: "0x1dd8",
                device: "0x1002",
                driver: Some("ionic"),
                rdma: Some(rdma),
                auxiliary: false,
                netdev: Some(netdev),
                numa_node: "0",
                host_bridge: "pci0000:00",
                sriov_numvfs: None,
            }
        }

        fn write(&self, root: &Path) {
            let sys = root.join("sys");
            let real = sys.join("devices").join(self.host_bridge).join(self.bdf);
            fs::create_dir_all(&real).unwrap();
            fs::write(real.join("vendor"), format!("{}\n", self.vendor)).unwrap();
            fs::write(real.join("device"), format!("{}\n", self.device)).unwrap();
            fs::write(real.join("numa_node"), format!("{}\n", self.numa_node)).unwrap();
            if let Some(driver) = self.driver {
                let dir = sys.join("bus/pci/drivers").join(driver);
                fs::create_dir_all(&dir).unwrap();
                symlink(&dir, real.join("driver")).unwrap();
            }
            if let Some(rdma) = self.rdma {
                let parent = if self.auxiliary {
                    real.join("ionic.rdma.0")
                } else {
                    real.clone()
                };
                fs::create_dir_all(parent.join("infiniband").join(rdma)).unwrap();
                let class = sys.join("class/infiniband").join(rdma);
                fs::create_dir_all(&class).unwrap();
                symlink(&parent, class.join("device")).unwrap();
            }
            if let Some(netdev) = self.netdev {
                fs::create_dir_all(real.join("net").join(netdev)).unwrap();
            }
            if let Some(numvfs) = self.sriov_numvfs {
                fs::write(real.join("sriov_totalvfs"), "8\n").unwrap();
                fs::write(real.join("sriov_numvfs"), format!("{numvfs}\n")).unwrap();
            }
            let bus = sys.join("bus/pci/devices");
            fs::create_dir_all(&bus).unwrap();
            symlink(&real, bus.join(self.bdf)).unwrap();
        }
    }

    fn uverbs(root: &Path, uverbs: &str, ibdev: &str) {
        let class = root.join("sys/class/infiniband_verbs").join(uverbs);
        fs::create_dir_all(&class).unwrap();
        fs::write(class.join("ibdev"), format!("{ibdev}\n")).unwrap();
        let dev = root.join("dev/infiniband");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join(uverbs), "").unwrap();
    }

    /// Two PFs and a VF, with uverbs numbers that differ from the ionic ones.
    fn pollara_host() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        PciFunction::pollara("0000:85:00.0", "ionic_1", "enp133s0").write(root);
        PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0").write(root);
        PciFunction {
            device: "0x1003",
            numa_node: "1",
            ..PciFunction::pollara("0000:05:00.1", "ionic_2", "enp5s0v0")
        }
        .write(root);
        uverbs(root, "uverbs0", "ionic_1");
        uverbs(root, "uverbs1", "ionic_0");
        uverbs(root, "uverbs2", "ionic_2");
        fs::write(root.join("dev/infiniband/rdma_cm"), "").unwrap();
        dir
    }

    fn device_nodes(spec: &CdiSpec) -> Vec<Vec<String>> {
        spec.devices
            .iter()
            .map(|d| {
                d.container_edits
                    .iter()
                    .flat_map(|e| &e.device_nodes)
                    .map(|n| n.path.clone())
                    .collect()
            })
            .collect()
    }

    fn f(bdf: &str, outcome: NicOutcome) -> NicFunction {
        NicFunction {
            bdf: bdf.into(),
            kind: "amd.com/nic",
            outcome,
        }
    }

    fn scan(functions: Vec<NicFunction>) -> NicScan {
        NicScan { functions }
    }

    const A: &str = "0000:05:00.0";
    const B: &str = "0000:85:00.0";

    fn no_rdma() -> NicOutcome {
        NicOutcome::Skipped(Skipped::NoRdmaDevice)
    }

    fn no_uverbs() -> NicOutcome {
        NicOutcome::Skipped(Skipped::NoUverbs {
            rdma_device: "ionic_0".into(),
        })
    }

    #[test]
    fn an_empty_first_scan_logs_nothing() {
        assert!(NicLog::default().observe(&NicScan::default()).is_empty());
    }

    #[test]
    fn the_claimed_set_is_reported_only_when_it_changes_and_losing_all_is_reported_once() {
        let mut log = NicLog::default();
        let one = scan(vec![f(A, NicOutcome::Claimed)]);
        let two = scan(vec![f(A, NicOutcome::Claimed), f(B, NicOutcome::Claimed)]);
        assert_eq!(log.observe(&one), [NicEvent::Claimed(vec![A.into()])]);
        assert!(log.observe(&one).is_empty());
        assert_eq!(
            log.observe(&two),
            [NicEvent::Claimed(vec![A.into(), B.into()])]
        );
        assert_eq!(log.observe(&NicScan::default()), [NicEvent::NoneClaimed]);
        assert!(log.observe(&NicScan::default()).is_empty());
    }

    #[test]
    fn a_node_whose_ionic_functions_have_no_rdma_warns_once() {
        let mut log = NicLog::default();
        let none = scan(vec![f(A, no_rdma()), f(B, no_rdma())]);
        assert_eq!(
            log.observe(&none),
            [NicEvent::NoRdmaOnNode(vec![A.into(), B.into()])]
        );
        assert!(log.observe(&none).is_empty());
        assert_eq!(
            log.observe(&scan(vec![f(A, NicOutcome::Claimed)])),
            [NicEvent::Claimed(vec![A.into()])]
        );
        assert_eq!(
            log.observe(&scan(vec![f(A, no_rdma())])),
            [
                NicEvent::NoneClaimed,
                NicEvent::NoRdmaOnNode(vec![A.into()])
            ]
        );
    }

    #[test]
    fn an_ethernet_only_function_beside_an_ai_nic_is_not_a_warning() {
        let mut log = NicLog::default();
        let mixed = scan(vec![f(A, NicOutcome::Claimed), f(B, no_rdma())]);
        assert_eq!(
            log.observe(&mixed),
            [
                NicEvent::Claimed(vec![A.into()]),
                NicEvent::EthernetOnly(B.into())
            ]
        );
        assert!(log.observe(&mixed).is_empty());
    }

    #[test]
    fn a_function_that_leaves_and_returns_is_reported_again() {
        let mut log = NicLog::default();
        let broken = scan(vec![f(A, no_uverbs())]);
        let event = NicEvent::NoUverbs {
            bdf: A.into(),
            rdma_device: "ionic_0".into(),
        };
        assert_eq!(log.observe(&broken), std::slice::from_ref(&event));
        assert!(log.observe(&NicScan::default()).is_empty());
        assert_eq!(log.observe(&broken), [event]);
    }

    #[test]
    fn only_names_an_on_disk_spec_supplies_are_dropped_from_the_scan() {
        let mut scan = scan(vec![
            f(A, no_uverbs()),
            NicFunction {
                kind: "amd.com/vnic",
                ..f(B, NicOutcome::Claimed)
            },
        ]);
        scan.drop_names(&HashSet::from(["vnic".to_string()]));
        assert_eq!(
            scan.functions,
            [f(A, no_uverbs())],
            "a kind whose every function was skipped keeps its diagnostics"
        );
    }

    #[test]
    fn discovery_records_a_nic_without_uverbs() {
        let dir = tempfile::tempdir().unwrap();
        PciFunction::pollara(A, "ionic_0", "enp5s0").write(dir.path());
        let found = discover_nic_cdi_from_root(dir.path());
        assert!(found.specs.is_empty());
        assert_eq!(found.scan, scan(vec![f(A, no_uverbs())]));
    }

    #[test]
    fn a_nic_whose_uverbs_node_is_missing_on_the_host_is_not_claimed() {
        let host = pollara_host();
        fs::remove_file(host.path().join("dev/infiniband/uverbs1")).unwrap();
        let found = discover_nic_cdi_from_root(host.path());
        let outcomes: Vec<(&str, &NicOutcome)> = found
            .scan
            .functions
            .iter()
            .map(|f| (f.bdf.as_str(), &f.outcome))
            .collect();
        assert_eq!(
            outcomes,
            vec![
                ("0000:05:00.0", &no_uverbs()),
                ("0000:05:00.1", &NicOutcome::Claimed),
                ("0000:85:00.0", &NicOutcome::Claimed),
            ]
        );
    }

    #[test]
    fn pollara_host_scan_claims_every_function() {
        let host = pollara_host();
        let found = discover_nic_cdi_from_root(host.path());
        let claimed: Vec<(&str, &str, &NicOutcome)> = found
            .scan
            .functions
            .iter()
            .map(|f| (f.bdf.as_str(), f.kind, &f.outcome))
            .collect();
        assert_eq!(
            claimed,
            vec![
                ("0000:05:00.0", "amd.com/nic", &NicOutcome::Claimed),
                ("0000:05:00.1", "amd.com/vnic", &NicOutcome::Claimed),
                ("0000:85:00.0", "amd.com/nic", &NicOutcome::Claimed),
            ]
        );
    }

    #[test]
    fn discovers_pfs_and_vfs_as_separate_kinds() {
        let host = pollara_host();
        let specs = discover_nic_cdi_from_root(host.path()).specs;
        let kinds: Vec<(&str, usize)> = specs
            .iter()
            .map(|s| (s.kind.as_str(), s.devices.len()))
            .collect();
        assert_eq!(kinds, vec![("amd.com/nic", 2), ("amd.com/vnic", 1)]);
    }

    #[test]
    fn uverbs_is_mapped_through_ibdev_not_index() {
        let host = pollara_host();
        let specs = discover_nic_cdi_from_root(host.path()).specs;
        assert_eq!(
            device_nodes(&specs[0]),
            vec![
                vec!["/dev/infiniband/uverbs1".to_string()],
                vec!["/dev/infiniband/uverbs0".to_string()],
            ],
            "PFs in BDF order, each with the uverbs node of its own RDMA device"
        );
        assert_eq!(
            device_nodes(&specs[1]),
            vec![vec!["/dev/infiniband/uverbs2".to_string()]]
        );
    }

    #[test]
    fn each_nic_carries_its_identity_in_annotations() {
        let host = pollara_host();
        let specs = discover_nic_cdi_from_root(host.path()).specs;
        let vf = &specs[1].devices[0].annotations;
        let get = |key: &str| vf.get(key).map(String::as_str);
        assert_eq!(get(annotations::DEVICE_TYPE), Some("pollara400"));
        assert_eq!(get(annotations::RDMA_DEVICE), Some("ionic_2"));
        assert_eq!(get(annotations::NETDEV), Some("enp5s0v0"));
        assert_eq!(get(annotations::PCI_BDF), Some("0000:05:00.1"));
        assert_eq!(get(annotations::NUMA_NODE), Some("1"));
        let stable_id = stable_id_from_bdf("0000:05:00.1").unwrap().to_string();
        assert_eq!(get(annotations::STABLE_ID), Some(stable_id.as_str()));
        assert_eq!(get(annotations::AUTO_DETECTED), Some("true"));
    }

    #[test]
    fn every_kind_shares_the_rdma_connection_manager() {
        let host = pollara_host();
        let specs = discover_nic_cdi_from_root(host.path()).specs;
        assert_eq!(specs.len(), 2);
        for spec in specs {
            let shared: Vec<&str> = spec
                .container_edits
                .iter()
                .flat_map(|e| &e.device_nodes)
                .map(|n| n.path.as_str())
                .collect();
            assert_eq!(shared, vec!["/dev/infiniband/rdma_cm"], "{}", spec.kind);
        }
    }

    #[test]
    fn an_rdma_device_under_an_auxiliary_device_belongs_to_its_function() {
        let dir = tempfile::tempdir().unwrap();
        PciFunction {
            auxiliary: true,
            ..PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0")
        }
        .write(dir.path());
        uverbs(dir.path(), "uverbs3", "ionic_0");
        let specs = discover_nic_cdi_from_root(dir.path()).specs;
        assert_eq!(
            device_nodes(&specs[0]),
            vec![vec!["/dev/infiniband/uverbs3".to_string()]]
        );
        assert_eq!(
            specs[0].devices[0]
                .annotations
                .get(annotations::PCI_BDF)
                .map(String::as_str),
            Some("0000:05:00.0")
        );
    }

    #[test]
    fn ionic_without_rdma_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        PciFunction {
            rdma: None,
            ..PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0")
        }
        .write(dir.path());
        uverbs(dir.path(), "uverbs0", "ionic_0");
        let found = discover_nic_cdi_from_root(dir.path());
        assert!(found.specs.is_empty());
        assert_eq!(found.scan, scan(vec![f(A, no_rdma())]));
    }

    #[test]
    fn only_ionic_bound_pensando_functions_are_nics() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        PciFunction {
            driver: Some("vfio-pci"),
            ..PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0")
        }
        .write(root);
        PciFunction {
            driver: None,
            ..PciFunction::pollara("0000:06:00.0", "ionic_1", "enp6s0")
        }
        .write(root);
        PciFunction {
            vendor: "0x15b3",
            ..PciFunction::pollara("0000:07:00.0", "mlx5_0", "enp7s0")
        }
        .write(root);
        PciFunction {
            device: "0x1000",
            ..PciFunction::pollara("0000:08:00.0", "ionic_3", "enp8s0")
        }
        .write(root);
        uverbs(root, "uverbs0", "ionic_0");
        uverbs(root, "uverbs1", "ionic_1");
        uverbs(root, "uverbs2", "mlx5_0");
        uverbs(root, "uverbs3", "ionic_3");
        let found = discover_nic_cdi_from_root(root);
        assert!(found.specs.is_empty());
        assert!(found.scan.functions.is_empty());
    }

    #[test]
    fn a_nic_without_a_uverbs_node_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0").write(dir.path());
        assert!(discover_nic_cdi_from_root(dir.path()).specs.is_empty());
    }

    #[test]
    fn host_discovery_includes_nics() {
        let host = pollara_host();
        let kinds: Vec<String> = crate::discovery::discover_all_cdi_from_root(host.path())
            .specs
            .into_iter()
            .map(|s| s.kind)
            .collect();
        assert_eq!(kinds, vec!["amd.com/nic", "amd.com/vnic"]);
    }

    #[test]
    fn discovered_nics_register_as_injectable_nic_gres() {
        let host = pollara_host();
        let specs = discover_nic_cdi_from_root(host.path()).specs;
        let mut registry = DeviceRegistry::new();
        registry.populate(
            &CdiCache::load_with(&[], Some(&specs)),
            &GresCache::default(),
        );

        let mut nics: Vec<_> = registry
            .list()
            .iter()
            .filter(|e| e.gres_name == "nic")
            .collect();
        nics.sort_by_key(|e| e.device_id);
        assert_eq!(nics.len(), 2);
        assert!(nics.iter().all(|e| e.is_injectable()
            && e.class() == DeviceClass::Nic
            && e.resource_type.as_deref() == Some("pollara400")
            && e.inject_actions.gpu_visibility_vars.is_empty()));
        assert_eq!(nics[0].rdma_device.as_deref(), Some("ionic_0"));
        assert_eq!(
            nics[0].stable_id,
            stable_id_from_bdf("0000:05:00.0").unwrap()
        );
        assert!(registry.has_injectable("vnic"));
    }

    fn registered_topology(root: &Path) -> HashMap<String, crate::topology::DeviceTopology> {
        let specs = discover_nic_cdi_from_root(root).specs;
        let mut registry = DeviceRegistry::new();
        registry.populate(
            &CdiCache::load_with(&[], Some(&specs)),
            &GresCache::default(),
        );
        registry
            .list()
            .iter()
            .filter_map(|e| Some((e.pci_bdf.clone()?, e.topology.clone()?)))
            .collect()
    }

    #[test]
    fn each_nic_reports_the_pci_root_it_hangs_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        PciFunction {
            host_bridge: "pci0000:80",
            numa_node: "1",
            ..PciFunction::pollara("0000:85:00.0", "ionic_1", "enp133s0")
        }
        .write(root);
        PciFunction {
            device: "0x1003",
            ..PciFunction::pollara("0000:05:00.1", "ionic_2", "enp5s0v0")
        }
        .write(root);
        uverbs(root, "uverbs0", "ionic_1");
        uverbs(root, "uverbs2", "ionic_2");

        let topology = registered_topology(root);
        let pf = &topology["0000:85:00.0"];
        assert_eq!(pf.pci_root.as_deref(), Some("pci0000:80"));
        assert_eq!(pf.pci_bdf.as_deref(), Some("0000:85:00.0"));
        assert_eq!(pf.numa_node, Some(1));
        let vf = &topology["0000:05:00.1"];
        assert_eq!(vf.pci_root.as_deref(), Some("pci0000:00"));
        assert_eq!(vf.numa_node, Some(0));
    }

    #[test]
    fn a_nic_outside_any_host_bridge_still_reports_its_numa_node() {
        let dir = tempfile::tempdir().unwrap();
        PciFunction {
            host_bridge: "",
            numa_node: "1",
            ..PciFunction::pollara("0000:05:00.0", "ionic_0", "enp5s0")
        }
        .write(dir.path());
        uverbs(dir.path(), "uverbs0", "ionic_0");

        let topology = registered_topology(dir.path());
        let nic = &topology["0000:05:00.0"];
        assert_eq!(nic.pci_root, None);
        assert_eq!(nic.numa_node, Some(1));
    }

    /// A PF with `numvfs` virtual functions enabled, and one of them.
    fn sriov_card(numvfs: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        PciFunction {
            sriov_numvfs: Some(numvfs),
            ..PciFunction::pollara(A, "ionic_0", "enp5s0")
        }
        .write(root);
        PciFunction {
            device: "0x1003",
            ..PciFunction::pollara("0000:05:00.1", "ionic_2", "enp5s0v0")
        }
        .write(root);
        uverbs(root, "uverbs0", "ionic_0");
        uverbs(root, "uverbs2", "ionic_2");
        dir
    }

    fn vf(bdf: &str, outcome: NicOutcome) -> NicFunction {
        NicFunction {
            kind: "amd.com/vnic",
            ..f(bdf, outcome)
        }
    }

    #[test]
    fn a_physical_function_with_virtual_functions_enabled_is_not_claimed() {
        let card = sriov_card("4");
        let found = discover_nic_cdi_from_root(card.path());
        let kinds: Vec<(&str, usize)> = found
            .specs
            .iter()
            .map(|s| (s.kind.as_str(), s.devices.len()))
            .collect();
        assert_eq!(kinds, vec![("amd.com/vnic", 1)]);
        assert_eq!(
            found.scan,
            scan(vec![
                f(A, NicOutcome::Skipped(Skipped::SriovPf { vfs: 4 })),
                vf("0000:05:00.1", NicOutcome::Claimed),
            ])
        );
    }

    #[test]
    fn a_physical_function_with_no_virtual_functions_enabled_is_claimed() {
        let card = sriov_card("0");
        let found = discover_nic_cdi_from_root(card.path());
        assert_eq!(
            found.scan,
            scan(vec![
                f(A, NicOutcome::Claimed),
                vf("0000:05:00.1", NicOutcome::Claimed),
            ])
        );
    }

    #[test]
    fn a_physical_function_with_virtual_functions_does_not_register_as_a_nic() {
        let card = sriov_card("2");
        let specs = discover_nic_cdi_from_root(card.path()).specs;
        let mut registry = DeviceRegistry::new();
        registry.populate(
            &CdiCache::load_with(&[], Some(&specs)),
            &GresCache::default(),
        );
        assert!(!registry.has_injectable("nic"));
        assert!(registry.has_injectable("vnic"));
    }

    #[test]
    fn a_node_without_ionic_rdma_still_warns_when_a_pf_has_vfs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        PciFunction {
            rdma: None,
            sriov_numvfs: Some("4"),
            ..PciFunction::pollara(A, "ionic_0", "enp5s0")
        }
        .write(root);
        PciFunction {
            device: "0x1003",
            rdma: None,
            ..PciFunction::pollara("0000:05:00.1", "ionic_2", "enp5s0v0")
        }
        .write(root);
        let found = discover_nic_cdi_from_root(root);
        assert_eq!(
            found.scan,
            scan(vec![f(A, no_rdma()), vf("0000:05:00.1", no_rdma())])
        );
        assert_eq!(
            NicLog::default().observe(&found.scan),
            [NicEvent::NoRdmaOnNode(vec![
                A.into(),
                "0000:05:00.1".into()
            ])]
        );
    }

    #[test]
    fn a_physical_function_gaining_and_losing_virtual_functions_is_reported_each_time() {
        let mut log = NicLog::default();
        let split = scan(vec![
            f(A, NicOutcome::Skipped(Skipped::SriovPf { vfs: 4 })),
            vf("0000:05:00.1", NicOutcome::Claimed),
        ]);
        assert_eq!(
            log.observe(&split),
            [
                NicEvent::Claimed(vec!["0000:05:00.1".into()]),
                NicEvent::PfHasVfs {
                    bdf: A.into(),
                    vfs: 4
                },
            ]
        );
        assert!(log.observe(&split).is_empty());
        assert_eq!(
            log.observe(&scan(vec![f(A, NicOutcome::Claimed)])),
            [NicEvent::Claimed(vec![A.into()])]
        );
    }
}
