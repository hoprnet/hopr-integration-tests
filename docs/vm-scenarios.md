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

Exit codes: 0 all steps passed, 1 a step failed or timed out, 2 usage, 3 the VM never got ready, 4 collect failed,
5 transport error. `--out` must be empty or absent, so a run never mixes with an older one (the default is `./vm-run-<vmid>-<epoch>`).

## Tests

`scripts/vm/test-vm-run.sh` runs the runner against a fake `ssh` that plays the Proxmox host, so it needs no host. It covers
the argument quoting (a readiness command and a collect path with spaces), the result files, every exit code, `--keep-going`,
the timeout record, a transport error that is not a timeout, and the output directory rules. It does not cover the real
guest agent, the real kill inside a VM, or the Proxmox API with a token (that needs `VM.GuestAgent.Unrestricted`); those
are checked on a Proxmox host.
