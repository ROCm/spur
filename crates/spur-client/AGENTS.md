# AGENTS.md -- spur-client

Client-side connections to the daemons:

- The crate root dials: service-agnostic, returns a `tonic::transport::Channel`, and attaches nothing.
- `auth` attaches the caller's credential to every RPC of a dialed channel. A first-party client calls `auth::connect`; a daemon with a credential of its own (spurd) dials without it.
- `spur_config` reads the client's `spur.conf` (`$SPUR_CONF`), which decides the auth plugin and the timeouts.

## Pitfalls

- Failover happens only at dial time. Once connected, the `Channel` reconnects to the same endpoint on transport errors and never fails over to another one. To rotate after an RPC failure on an established channel, call `deprioritize` and dial again.
- Use `connect_channel_tracked*` when attributing errors to a host. An earlier endpoint may have failed and the dial fallen through to a later one.
- `ChannelTimeouts` zero values are not uniform:
  - zero `connect`: no connect timeout (unbounded dial).
  - zero `keep_alive_interval`: keepalive disabled, no pings sent.
  - zero `keep_alive_timeout`: not set on the channel, so the tonic/hyper default applies. It does not disable keepalive.
- `endpoint_list` never returns empty, so empty input yields a transport error rather than a silent no-op. Preserve this.
- No TLS or mTLS. `https://` is passed through but nothing configures TLS.
- `load_spur_config` falls back to a default config (`cluster_name = "spur"`) instead of erroring, so a client works with no config file.
- Load the config with `SlurmConfig::parse_for_client`, never `load_from_file`: the latter opens `auth.jwt_key_file`, which only the controller's account can read, so for any other user the whole config would be ignored.
- Take everything one decision needs from one reading of the config. `ControllerEndpoints.named` decides whether the user's credential is sent to `ControllerEndpoints.list`, so the two must describe the same version of the file.
- Native `plugin = "spur"` cannot mint before a `Ping`: the audience and boot epoch come from its reply. `wrap_with_audience` on such a channel therefore fails every RPC; use `wrap_after_controller_ping` or `wrap_after_agent_ping`.
- The interceptor mints on every RPC and blocks while it does, because tonic interceptors are synchronous.

## Security

- A JWT token file (`~/.spur/token`) with any group/other permission bit is skipped with a warning, and the client continues without a credential.
- A token that no header can hold fails every call instead of being dropped, which would send the call as nobody's.
- `plugin = "none"` still sends the user's token: a permissive controller verifies one it is sent even then, so dropping it would take away an identity the user has.

## Testing

- `auth` tests change process-global `SPUR_*` variables: use `#[serial(env_injection)]`, as spur-cli does.
- The stuck-peer keepalive test relies on `#[tokio::test(start_paused = true)]` for determinism; keepalive tests need paused tokio time.
