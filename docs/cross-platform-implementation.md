# Cross-platform implementation status

This is the execution record for the architecture plan accepted on 9 November
2026. Baseline: `ebbfd152b562515bbf265f13e78d1420c36cc080` (v1.8.1).

## A — Seamless sharing

Merged to main in PR #18, with v1.9.0 release preparation merged in PR #20:

- Application-owned sharing broker wraps the existing Nearby and guest engines.
- Transfer queues files until Send. Files-view uploads still copy immediately
  into the shared workspace, independently of the Transfer recipient.
- Share link / QR is always available. It preserves the queue, requires an
  explicit connection choice when no provider is ready, waits for verification,
  and grants only downloads of the selected files. It does not grant workspace,
  clipboard or upload access. Legacy bidirectional guest sessions remain.
- Invitations are revoked on cancellation and become unavailable after expiry,
  provider changes, replaced sessions or tunnel recovery. Copy validates current
  state rather than trusting the displayed URL.
- Nearby accepts positively on-link IPv4/IPv6 endpoints, including public campus
  subnets. Link-local IPv6 uses the interface scope. Container/VPN interfaces,
  loopback, multicast and off-link targets are excluded from discovery hints.
- A dual-stack listener prefers TCP 53318, with an ephemeral fallback on conflict
  and a configurable port. Existing version-1 peers still use the advertised port.
- Paired endpoints are persisted as hints, checked again for current on-link
  reachability and authenticated with the existing certificate pin before use.
- Probe concurrency is bounded and renaming only restarts discovery.

`scripts/test-sharing-networks.sh` is a disposable-VM acceptance harness. It
tests two network namespaces on a normal LAN, multicast filtering followed by a
restart with a cached authenticated endpoint, and denied peer TCP with a separate
simulated permitted relay. The relay fixture is not a Cloudflare acceptance test
and does not establish that any real school's policy permits a public tunnel.

No subnet scan, mDNS reflector, institutional configuration change or filtering
bypass is introduced. LAN guest links still use HTTP; on an untrusted network use
a permitted HTTPS provider. A local gateway probe does not establish remote LAN
reachability, and the UI says so.

## Architecture and ownership

`desktop/main.js` owns the broker, existing Nearby/Devices lifecycles. The sandboxed renderer receives sanitized snapshots through
the guarded preload IPC; it never spawns helpers or gets identity keys. File
paths must come from main-process file selection/drag authorization. Existing
background backend/installer ownership remains with the existing installation.

`lib/sharing/broker.js` exposes `snapshot()`, `send({recipientId,sources,retryId})`,
`startInvitation({sources,direction,provider})`, `stopInvitation()`,
`invitationLink()` and `stop()`. Current recipient records have `id`, `name`,
`kind`, `availability`, `trust`, `lastUsed` and `routes`. A route records
`transport`, route `id`, availability, `requiresAcceptance`,
`requiresNetworkChange` and `supportsResume`. Linux recipients use key fingerprints. Matching display names never merges identities or trust.

| Boundary | Ownership / persistence |
| --- | --- |
| `lib/nearby.js`, `lib/peer-store.js` | mDNS/Linux identity, TLS pairing and pinning, explicit per-peer auto-accept, last authenticated endpoint hints, existing resumable chunk journals/history |
| `lib/devices.js`, `lib/device-share.js` | Existing local/provider state, workspace connection, gateway lifecycle and existing transfer engine |
| `lib/internet-connection.js`, `lib/tailscale-connection.js`, `lib/connection-service.js` | Existing Cloudflare/Tailscale/relay connection authentication and health; no new account or tunnel configuration flow |
| `lib/guest-share.js` | Revocable bounded guest session/token, selected file staging and download/upload grants; broker invitations default download-only |
| `lib/sharing/broker.js` | Recipient selection, provider choice and generation-bound invitation ownership; no duplicated native transfer journal |
| `desktop/{renderer,nearby-ui,sharing-ui}.js`, preload/main | Existing picker and file queue, consent/progress/cancel/completion, scoped invitation UI; no cosmetic redesign |

Linux transfers retain chunk verification and resume. Browser invitations have a separate, short-lived session and validity checks.

## User journeys

- Linux → Linux: choose files, select reachable paired recipient, Send. First
  contact compares pairing codes on both machines. Receive prompts honor the
  existing explicit per-peer auto-accept choice. Offline paired devices remain
  visible; retry retains native resume semantics.
- Phones and tablets use Share link / QR in their browser.
- School/client-isolated or different networks: retain selected files, choose
  Share link / QR, explicitly select a permitted HTTPS provider if needed, wait
  for verification, scan/send the scoped expiring link. Local HTTP is separately
  disclosed and requires direct reachability. If policy blocks every route, say
  so and preserve the queue; do not promise that a tunnel evades policy.
- Completion/cancel/retry: existing progress/history/notifications remain;
  Linux transfers can resume and stopping an invitation revokes its link.
