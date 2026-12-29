// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Keeps the node's credential mint socket out of containers that were not granted it.

use spur_core::native_mint::resolve_socket_path;

/// Refuse at submission a `--container-mounts` source that would bind the node's
/// mint socket into a container that was not granted it. The check is lexical and
/// uses this host's socket path, so the agent keeps its own check against the
/// resolved paths on the compute node as a backstop.
pub fn refuse_ungranted_socket_mounts(mounts: &[String], granted: bool) -> anyhow::Result<()> {
    if granted || mounts.is_empty() {
        return Ok(());
    }
    let cluster = spur_client::auth::native_cluster_name().unwrap_or_default();
    let Ok(socket) = resolve_socket_path(&cluster) else {
        return Ok(());
    };
    let entries = spur_core::container_mount::split(mounts)
        .map_err(|e| anyhow::anyhow!("--container-mounts: {e}"))?;
    for m in entries {
        let source = m.split(':').next().unwrap_or_default().trim();
        if spur_core::native_mint::mount_source_exposes_socket(source, &socket) {
            anyhow::bail!(
                "--container-mounts entry '{m}' would expose the credential socket {}, which \
                 --container-auth-socket makes available; drop the mount or pass the flag",
                socket.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test because `$SPUR_AUTH_SOCKET` is process-global; serial because other tests
    /// clear every `SPUR_*` variable.
    #[test]
    #[serial_test::serial(env_injection)]
    fn ungranted_mounts_of_the_socket_are_refused_at_submission() {
        let prev = std::env::var_os("SPUR_AUTH_SOCKET");
        unsafe { std::env::set_var("SPUR_AUTH_SOCKET", "/run/spur/c1/auth.sock") };
        let mounts = |m: &[&str]| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let refused = refuse_ungranted_socket_mounts(&mounts(&["/run/spur:/run/spur"]), false);
        let socket_ro =
            refuse_ungranted_socket_mounts(&mounts(&["/run/spur/c1/auth.sock:/s:ro"]), false);
        let granted = refuse_ungranted_socket_mounts(&mounts(&["/run/spur:/run/spur"]), true);
        let unrelated = refuse_ungranted_socket_mounts(&mounts(&["/data:/data"]), false);
        let second_listed =
            refuse_ungranted_socket_mounts(&mounts(&["/data:/data, /run/spur : /s"]), false);
        let sbatch = crate::sbatch::build_sbatch_job_spec(
            <crate::sbatch::SbatchArgs as clap::Parser>::parse_from([
                "sbatch",
                "--container-image=img.sqsh",
                "--container-mounts=/run/spur:/run/spur",
                "--wrap=true",
            ]),
            None,
            "sbatch",
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("SPUR_AUTH_SOCKET", v),
                None => std::env::remove_var("SPUR_AUTH_SOCKET"),
            }
        }
        assert!(refused
            .unwrap_err()
            .to_string()
            .contains("--container-auth-socket"));
        assert!(socket_ro.is_err());
        assert!(granted.is_ok(), "the flag allows the mount");
        assert!(unrelated.is_ok());
        let second_listed = second_listed.unwrap_err().to_string();
        assert!(
            second_listed.contains("'/run/spur : /s'"),
            "{second_listed}"
        );
        assert!(sbatch.is_err(), "sbatch refuses it before submitting");
    }
}
