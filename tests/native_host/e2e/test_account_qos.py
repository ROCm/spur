# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""E2E tests for account-level DefaultQOS and AllowedQOS.

Proves that QOS can be set on accounts (not just user associations) and
that the scheduler resolves a job without --qos through the chain:
  the association's default (the user's own, else the account default
  inherited down the account tree) → the only QOS on the list → cluster
  default.
A default only fills in a job that names no QOS; it never permits a QOS the
association's list leaves out.

Requires Postgres on node 0 (the accounting_cluster fixture, which skips
when Docker is unavailable).
"""

import time

import pytest

from cluster import parse_job_id, wait_job_state


_BASE_CONFIG = {
    "partitions": [
        {
            "name": "default",
            "state": "UP",
            "default": True,
            "nodes": "ALL",
            "max_time": "24:00:00",
            "default_time": "10:00",
        }
    ],
    "auth": {"plugin": "none", "allow_root_jobs": True},
}

_CACHE_SETTLE = 15


class TestAccountDefaultQos:
    """sacctmgr add/modify account with defaultqos= and qos= fields."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _BASE_CONFIG

    def test_add_account_with_defaultqos(self, accounting_cluster):
        """sacctmgr add account accepts defaultqos= and qos= fields."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=acctqos1"])
        c.sacctmgr([
            "add", "account", "name=acctdef1",
            "defaultqos=acctqos1", "qos=acctqos1",
        ])

        out = c.sacctmgr(["show", "account", "format=Account,DefQOS,QOS", "-n"])
        assert "acctdef1" in out
        assert "acctqos1" in out

    def test_modify_account_defaultqos(self, accounting_cluster):
        """sacctmgr modify account set defaultqos= updates the stored value."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=modqos1"])
        c.sacctmgr(["add", "qos", "name=modqos2"])
        c.sacctmgr([
            "add", "account", "name=acctmod1",
            "defaultqos=modqos1", "qos=modqos1,modqos2",
        ])

        out = c.sacctmgr(["show", "account", "format=Account,DefQOS", "-n", "-P"])
        assert "acctmod1|modqos1" in out

        c.sacctmgr([
            "modify", "account", "name=acctmod1",
            "set", "defaultqos=modqos2",
        ])

        out = c.sacctmgr(["show", "account", "format=Account,DefQOS", "-n", "-P"])
        assert "acctmod1|modqos2" in out

    def test_modify_account_defaultqos_not_in_allowlist_rejected(self, accounting_cluster):
        """The server refuses an account default that is off its own list."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=allowed1"])
        c.sacctmgr(["add", "qos", "name=notallowed1"])
        out = c.cli_allow_fail([
            "sacctmgr", "add", "account", "name=acctbad1",
            "defaultqos=notallowed1", "qos=allowed1",
        ])
        assert "would not have access to their default QOS" in out, out
        listed = c.sacctmgr(["show", "account", "format=Account", "-n", "-P"])
        assert "acctbad1" not in listed, listed

        c.sacctmgr(["add", "account", "name=acctbad2", "qos=allowed1"])
        out = c.cli_allow_fail([
            "sacctmgr", "modify", "account", "name=acctbad2",
            "set", "defaultqos=notallowed1",
        ])
        assert "would not have access to their default QOS" in out, out

    def test_add_account_unknown_defaultqos_rejected(self, accounting_cluster):
        """The server rejects an account defaultqos= naming a missing QOS."""
        c = accounting_cluster
        out = c.cli_allow_fail([
            "sacctmgr", "add", "account", "name=acctbadqos1", "defaultqos=nosuchqos1",
        ])
        assert "does not exist" in out, out
        out = c.cli_allow_fail([
            "sacctmgr", "add", "account", "name=acctbadqos2", "qos=nosuchqos2",
        ])
        assert "does not exist" in out, out
        listed = c.sacctmgr(["show", "account", "format=Account", "-n", "-P"])
        assert "acctbadqos" not in listed, listed

    def test_modify_account_set_default_and_clear_allowlist(self, accounting_cluster):
        """modify account set defaultqos=X qos= sets the default and clears the list."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=clrqos1"])
        c.sacctmgr(["add", "qos", "name=clrqos2"])
        c.sacctmgr([
            "add", "account", "name=acctclr1",
            "defaultqos=clrqos1", "qos=clrqos1",
        ])
        c.sacctmgr([
            "modify", "account", "name=acctclr1",
            "set", "defaultqos=clrqos2", "qos=",
        ])

        out = c.sacctmgr(["show", "account", "format=Account,DefQOS,QOS", "-n", "-P"])
        assert "acctclr1|clrqos2|" in out, out


class TestAccountQosResolution:
    """The scheduler must fall back to the account's DefaultQOS when the
    user-association has no default of its own."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _BASE_CONFIG

    def test_job_inherits_account_default_qos(self, accounting_cluster):
        """A job submitted without --qos inherits the account's DefaultQOS
        when the user association has no default set."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=acctdefault"])
        c.sacctmgr([
            "add", "account", "name=teamqos",
            "defaultqos=acctdefault", "qos=acctdefault",
        ])
        c.sacctmgr([
            "add", "user", f"name={c.nodes[0].user}", "account=teamqos",
        ])
        time.sleep(_CACHE_SETTLE)

        script = c.write_file("acctqos-inherit.sh", "#!/bin/bash\nsleep 5\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "acctqos-inherit", "-A", "teamqos", script])
        )
        assert job_id is not None
        wait_job_state(c, job_id, "R", timeout=30)

        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=acctdefault" in show, (
            f"job should inherit account's DefaultQOS 'acctdefault':\n{show}"
        )
        c.cli_allow_fail(["scancel", str(job_id)])

    def test_user_default_qos_overrides_account_default(self, accounting_cluster):
        """A user-association DefaultQOS takes precedence over the account's."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=acctlevel"])
        c.sacctmgr(["add", "qos", "name=userlevel"])
        c.sacctmgr([
            "add", "account", "name=teamover",
            "defaultqos=acctlevel", "qos=acctlevel,userlevel",
        ])
        c.sacctmgr([
            "add", "user", f"name={c.nodes[0].user}", "account=teamover",
            "defaultqos=userlevel", "qos=acctlevel,userlevel",
        ])
        time.sleep(_CACHE_SETTLE)

        script = c.write_file("userqos-override.sh", "#!/bin/bash\nsleep 5\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "userqos-override", "-A", "teamover", script])
        )
        assert job_id is not None
        wait_job_state(c, job_id, "R", timeout=30)

        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=userlevel" in show, (
            f"user-level default should override account default:\n{show}"
        )
        c.cli_allow_fail(["scancel", str(job_id)])

    def test_user_list_excluding_the_account_default_is_refused(self, accounting_cluster):
        """A user list that leaves out the default they inherit is refused,
        as Slurm refuses an association without access to its default."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=usernormal"])
        c.sacctmgr(["add", "qos", "name=accthigh"])
        c.sacctmgr(["add", "account", "name=teamscope", "defaultqos=accthigh"])
        out = c.cli_allow_fail([
            "sacctmgr", "add", "user", f"name={c.nodes[0].user}",
            "account=teamscope", "qos=usernormal",
        ])
        assert "would not have access to their default QOS" in out, out

    def test_inherited_default_off_the_list_is_skipped(self, accounting_cluster):
        """A sub-account default inherited from above but off the
        sub-account's own list is neither assigned nor authorized."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=subnormal"])
        c.sacctmgr(["add", "qos", "name=subhigh"])
        c.sacctmgr(["add", "account", "name=scopetop"])
        c.sacctmgr([
            "add", "account", "name=scopeleaf", "parent=scopetop", "qos=subnormal",
        ])
        c.sacctmgr(["add", "user", f"name={c.nodes[0].user}", "account=scopeleaf"])
        # Like released Slurm (through 25.11), a write to the parent does not
        # re-check sub-accounts.
        c.sacctmgr([
            "modify", "account", "name=scopetop", "set", "defaultqos=subhigh",
        ])
        time.sleep(_CACHE_SETTLE)

        script = c.write_file("acctqos-scope.sh", "#!/bin/bash\nsleep 5\n")
        rc, out = c.sbatch_with_exit([
            "-J", "acctqos-scope", "-A", "scopeleaf", "-q", "subhigh", script,
        ])
        assert rc != 0 and "not permitted" in out, out

        job_id = parse_job_id(
            c.sbatch(["-J", "acctqos-scope", "-A", "scopeleaf", script])
        )
        assert job_id is not None
        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=subnormal" in show, (
            f"a default off the list must be skipped for the list's only QOS:\n{show}"
        )
        c.cli_allow_fail(["scancel", str(job_id)])


class TestAccountAllowedQos:
    """Account-level AllowedQOS gates which QOS a user can submit with."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _BASE_CONFIG

    def test_account_allowed_qos_permits_listed(self, accounting_cluster):
        """A user can submit with a listed QOS other than the account default."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=permitted1"])
        c.sacctmgr(["add", "qos", "name=permitteddef1"])
        c.sacctmgr([
            "add", "account", "name=teamallow",
            "qos=permitted1,permitteddef1", "defaultqos=permitteddef1",
        ])
        c.sacctmgr([
            "add", "user", f"name={c.nodes[0].user}", "account=teamallow",
        ])
        time.sleep(_CACHE_SETTLE)

        script = c.write_file("allow-listed.sh", "#!/bin/bash\nsleep 5\n")
        job_id = parse_job_id(
            c.sbatch([
                "-J", "allow-listed", "-A", "teamallow",
                "-q", "permitted1", script,
            ])
        )
        assert job_id is not None
        wait_job_state(c, job_id, "R", timeout=30)

        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=permitted1" in show, (
            f"QOS in account allow-list should be accepted:\n{show}"
        )
        c.cli_allow_fail(["scancel", str(job_id)])

    def test_account_allowed_qos_rejects_unlisted(self, accounting_cluster):
        """A QOS outside the account's AllowedQOS is rejected at submit."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=listed2"])
        c.sacctmgr(["add", "qos", "name=unlisted2"])
        c.sacctmgr(["add", "account", "name=teamdeny", "qos=listed2"])
        c.sacctmgr([
            "add", "user", f"name={c.nodes[0].user}", "account=teamdeny",
        ])
        time.sleep(_CACHE_SETTLE)

        script = c.write_file("allow-unlisted.sh", "#!/bin/bash\nsleep 5\n")
        rc, out = c.sbatch_with_exit([
            "-J", "allow-unlisted", "-A", "teamdeny", "-q", "unlisted2", script,
        ])
        assert rc != 0 and "not permitted" in out, out

    def test_account_default_does_not_narrow_explicit_qos(self, accounting_cluster):
        """With an account default and no allow-list, any QOS is still accepted,
        and show assoc lists the inherited default."""
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=opendef3"])
        c.sacctmgr(["add", "qos", "name=openother3"])
        c.sacctmgr(["add", "account", "name=teamopen", "defaultqos=opendef3"])
        user = c.nodes[0].user
        c.sacctmgr(["add", "user", f"name={user}", "account=teamopen"])
        time.sleep(_CACHE_SETTLE)

        assoc = c.sacctmgr([
            "show", "association", "account=teamopen",
            "format=User,Account,DefaultQOS", "-n", "-P",
        ])
        rows = assoc.strip().splitlines()
        assert "|teamopen|opendef3" in rows, assoc
        assert f"{user}|teamopen|opendef3" in rows, assoc

        script = c.write_file("open-explicit.sh", "#!/bin/bash\nsleep 5\n")
        job_id = parse_job_id(
            c.sbatch([
                "-J", "open-explicit", "-A", "teamopen", "-q", "openother3", script,
            ])
        )
        assert job_id is not None
        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=openother3" in show, (
            f"an account default must not restrict explicit --qos:\n{show}"
        )
        c.cli_allow_fail(["scancel", str(job_id)])


class TestShowAccountQosFields:
    """sacctmgr show account displays DefQOS and QOS columns."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _BASE_CONFIG

    def test_show_account_displays_qos_columns(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=showqos1"])
        c.sacctmgr(["add", "qos", "name=showqos2"])
        c.sacctmgr([
            "add", "account", "name=showacct",
            "defaultqos=showqos1", "qos=showqos1,showqos2",
        ])

        out = c.sacctmgr([
            "show", "account", "format=Account,DefQOS,QOS", "-P",
        ])
        lines = [line for line in out.strip().split("\n") if "showacct" in line]
        assert len(lines) == 1, f"expected one showacct row:\n{out}"
        fields = lines[0].split("|")
        assert fields[0] == "showacct"
        assert fields[1] == "showqos1"
        assert set(fields[2].split(",")) == {"showqos1", "showqos2"}
