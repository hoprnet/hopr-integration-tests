# VM scenarios

Scenarios that run inside a dynamic-vms VM (a Gnosis VPN client on a Proxmox host) once the client is active, with the
results brought back out. The VMs are created by the `GvpnFleet` API of the `hoprnet/gitops` repo (Crossplane, decision
D44 and D45 there). This repo owns the scenarios and the runner; `gitops` owns the infrastructure.

## The model

A client entry of a `GvpnFleet` carries a scenario (not built yet in the fleet operator; this is the agreed shape):

```yaml
clients:
  - name: alpha
    role: gnosis_vpn-client
    count: 1
    version: "1.3.0"
    scenario:
      ready: gnosis_vpn-ctl status | grep -qi connected   # a command that must succeed once the client is active
      timeoutSeconds: 120                                  # per step
      steps:                                               # ordered; a single script is a one-item list
        - name: reach-internet
          run: |                                           # the content of the script, not a path
            #!/bin/bash
            curl -fsS --max-time 20 https://example.org >/dev/null
        - name: collect-logs
          run: |
            #!/bin/bash
            mkdir -p /tmp/out && journalctl -u gnosisvpn --no-pager > /tmp/out/gnosisvpn.log
      collect: /tmp/out                                    # a directory brought back
```

- The script travels as **file content in the claim**, so a scenario needs no image or repo access inside the VM. A list
  of items (steps) covers the single-file case and lets a result be reported per step.
- The operator runs the steps through the QEMU guest agent after `ready` succeeds and stores, per step, the exit code,
  stdout, stderr and the seconds, plus the collected files. A step that fails or times out stops the scenario (the
  runner has `--keep-going`).
- There is no network path into the VM (the host is the channel), so this works while the client's full tunnel is up.
- Limits: the guest agent output is size-limited, so large artifacts need another path (collect fails instead of
  truncating). Content in a claim is visible to anyone who can read the claim, so it carries no secrets.

## Running one by hand

`scripts/vm/vm-run.sh` is the reference for what the operator does, over ssh to the Proxmox host:

```
scripts/vm/vm-run.sh --host root@100.64.0.20 --vmid 100 \
  --ready-cmd 'gnosis_vpn-ctl status | grep -qi connected' --ready-timeout 300 \
  --script step1.sh --script step2.sh --timeout 120 --collect /tmp/out --out ./results
```

Exit codes: 0 all steps passed, 1 a step failed or timed out, 3 the VM never got ready, 4 collect failed.

## Verified

On `proxmox-01`, a clone of the client template, 2026-12-01 (this was the first version of the script in `gitops`, one step): output, exit code
and a collected directory came back; a readiness command that never succeeds gave exit 3; a step over its timeout gave
`timeout`; a missing collect directory gave exit 4. The multi-step form here was not run: the host was unreachable
when it was written. Not verified with a real client (no config or identity yet) or through the Proxmox API with a token
(it needs `VM.GuestAgent.Unrestricted`).
