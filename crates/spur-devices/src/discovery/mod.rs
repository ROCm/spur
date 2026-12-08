// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Live device discovery: each vendor/kind module reads sysfs and emits CDI specs.

mod amd_gpu;

use std::path::Path;

use crate::cdi::spec::CdiSpec;

pub(crate) use amd_gpu::kfd_nodes_by_render_minor;
pub use amd_gpu::{
    discover_gpu_cdi, discover_sharing_identities, sharing_identities_from, SharingIdentity,
};

/// Every device kind discovered on this host, one CDI spec per kind present.
pub fn discover_all_cdi() -> Vec<CdiSpec> {
    discover_all_cdi_from_root(Path::new("/"))
}

pub(crate) fn discover_all_cdi_from_root(root: &Path) -> Vec<CdiSpec> {
    amd_gpu::discover_gpu_cdi_from_root(root)
}
