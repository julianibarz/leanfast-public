# Deploy-kit round-2 review of fixes to Codex round-1 findings

Verdict: REQUEST CHANGES — the new prebuild initialization prevents the Space from starting with its shipped configuration.
Remaining critical/high findings for this kit: **0 critical, 1 high** (N1 below); the unsafe fallback and missing swap check are fixed.
Inherited result/log retention and shared-daemon input access remain separate production-policy questions; HF namespace compatibility remains unverified, with startup correctly failing closed.

## Round-1 findings

Statuses describe the original finding, including any deliberately unchanged part. The critical/high count above counts actionable kit defects, not unchanged production policies or an untested host capability. In particular, **NOT RESOLVED does not mean the inherited privacy behavior has become safe**, and this report does not certify the literal requirement that no submitted text can persist.

| Round-1 finding | Status | Current evidence and assessment |
| --- | --- | --- |
| H1 — High: unsandboxed fallback | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:131`–`:139` unconditionally requires the sandbox guard and installs the real-bwrap wrapper on PATH. `deploy-kit/hf-space/rootfs/opt/lts-space/guards.sh:22`–`:24` returns the namespace probe's status. `deploy-kit/hf-space/Dockerfile:179` copies `sandbox/`; the old `nosandbox/` directory is gone. There is no `LTS_ALLOW_NO_SANDBOX` startup branch. API-directory masking is injected immediately after the root bind by `deploy-kit/hf-space/rootfs/opt/lts-space/sandbox/bwrap:10`–`:16`. |
| H2 — High: daemon sees every job's private work directory | **PARTLY** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:178`–`:182` overlays the shared work tree with tmpfs, then exposes only read-only `work/c`. This removes the Space-specific exposure of per-job originals, output logs and metadata. The content-addressed audited inputs remain shared, as on production; see the work/c judgment below. The original stronger per-submission isolation recommendation has not been implemented, but that inherited architecture is not a remaining kit-specific high. |
| H3 — High: diagnostics and raw daemon output can retain submitted text | **NOT RESOLVED** | The checker still includes diagnostics in `log` (`deploy-kit/hetzner/files/srv/lts/bin/lts-check:835`, `:860`–`:868`). Gateway result/event persistence is unchanged: corroborating local source is `lts-api/src/main.rs:856`, `:1472`–`:1474`, `:375`–`:378`, with seven-day housekeeping at `:84`, `:1656`–`:1659`. Raw daemon logging is also unchanged: `deploy-kit/hf-space/rootfs/etc/leanfast/leanfastd-run-ro:7` invokes the release runner, whose `libexec/leanfastd-run.sh:125` appends server stdout/stderr to a file. These are inherited production behaviors, not new kit regressions. They still contradict literal zero-submitted-text retention; see (a), including the separate logging caveat. |
| H4 — High: swap policy not checked | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/guards.sh:7`–`:17` accepts no active swap, or active swap with cgroup-v2 `memory.swap.max=0`, and otherwise refuses. `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:135` makes refusal fatal before serving. The fake-based tests cover the positive, negative and missing-file cases. This is a startup check of the mounted runtime policy, not a claim that HF has been qualified or that an administrator cannot later change host policy. |
| H5 — High, conditional: namespace-denying runtime cannot start securely | **PARTLY** | The secure failure behavior is now correct: `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:127`–`:135` refuses missing `CLONE_FS`, missing bubblewrap namespaces, or unsafe swap. Actual HF support remains untested. A host capability question is not a demonstrated kit high; N1 is a separate, locally reproduced startup defect even on a namespace-capable host. |
| M1 — Medium: reuse accepts stale/incomplete workspaces | **NOT RESOLVED** | The reuse predicates still accept a symlink or just `.lake`: `deploy-kit/hetzner/install.sh:150`, `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:52`. There is still no base-revision/completeness stamp. The new prefetch test deliberately seeds only `.lake` (`deploy-kit/hetzner/tests/bootstrap-prefetch-test.sh:72`–`:74`), so it does not validate that invariant. |
| M2 — Medium: VM cold bootstrap lacks batch blob prefetch | **RESOLVED** | `deploy-kit/hetzner/install.sh:46`–`:59` adds a temporary sparse worktree and cleanup, and `:178` invokes it before fcsync at `:180`. Clone setup at `:24`–`:44` fetches history without historical trees, then supplies the tip's tree pack. `deploy-kit/hetzner/tests/bootstrap-prefetch-test.sh:94`–`:96` checks the selected blobs are present at entry to fcsync. Code-reviewed here; the local test cannot run because Git is unavailable. A failed prefetch deliberately warns and falls back to lazy fetching, so the performance improvement is not guaranteed during a network failure. |
| M3 — Medium: smoke can pass without an acceptance | **NOT RESOLVED** | `deploy-kit/hf-space/smoke.py:76`–`:78` still skips unauthorized acceptance, `:54` accepts a rejection from any stage for the broken proof, and `:105` can return success for the remaining early rejections. No live smoke was run. |
| M4 — Medium: preempted warm-up chunks skipped forever | **PARTLY** | `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemd-run:38`–`:48` recovers the queued build's logged status; `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:59`–`:84` retries four transient codes and serializes through the shim. It still advances after five failed attempts or a nontransient failure, and reports “passed”/“done” without verifying all intended modules were built. The bounded behavior is now documented and tested, but full completion is not established. |
| M5 — Medium: VM fallback runbook omits bootstrap | **NOT RESOLVED** | `deploy-kit/hetzner/CUTOVER.md:54`–`:56` still proceeds from toolchain to finish; `deploy-kit/README.md:9`–`:12` still says bootstrap does not exist; `deploy-kit/hetzner/install.sh:142` still implies fcsync can initialize the empty state. The bootstrap function exists but the designated cold-install instructions remain incomplete. |

## New findings, ranked by severity

### N1 — High: strict JSON parsing of the shipped commented configuration aborts every default Space start

**Locations:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:18`–`:19`, `:155`; `deploy-kit/hf-space/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json:1`–`:5`; `deploy-kit/hf-space/Dockerfile:138`, `:170`–`:174`.

The newly added `prebuild_init` uses `jq -er` to read `memory_soft_gb`. The configuration shipped to `/etc/leanfast` contains `//` comments, beginning on its first line. `jq` requires strict JSON and rejects it. The Dockerfile copies this file verbatim and only substitutes numeric values; it does not remove the comments.

`prebuild_init` consequently returns 1, and the unconditional call at `start.sh:155` calls `die`. The daemon loop and gateway are launched later, so neither starts and port 7860 never opens. This occurs after successful sandbox/swap/bootstrap checks and is independent of HF namespace policy. `LTS_PREBUILD_ALL=0` does not help, because it is checked only in `prebuild_warmup`. Setting both pause/resume thresholds does not help either, because the JSON parse happens first.

**Cheap reproduction, without starting any service:**

```sh
jq -er '.memory_soft_gb | select(type == "number" and . > 4) | floor' \
  deploy-kit/hf-space/rootfs/etc/leanfast/0.2.0-rc9w-lake-noret/leanfast.json
```

Observed: `jq: parse error: Invalid numeric literal at line 1, column 3` (exit 5 with the local jq). Sourcing `start.sh` and calling `prebuild_init` with `LTS_PREBUILD_CONFIG` pointing at that file returns 1, including with warm-up disabled and both thresholds supplied. Sourcing executes only the function definitions because of the existing source guard.

**Why the added test passes:** `deploy-kit/hf-space/tests/warmup-test.sh:72` generates the comment-free fixture `{"memory_soft_gb":110}`. It never initializes from the shipped configuration.

**Fix:** Read the configuration using its supported comment-aware syntax, or normalize the shipped runtime configuration to strict JSON during the build. Add an initialization check against the actual shipped file, including the warm-up-disabled case. Do not turn initialization failure into a silent loss of memory protection.

No additional new critical/high security regression was confirmed in the diff. The API mask follows the root bind for the actual callers, the daemon still masks the audit-key file, and crash/commands are read-only mount points inside the daemon sandbox (`deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:179`–`:181`). The remaining writable daemon state and output sinks mean these controls must not be described as proof of absolute no-retention.

## (a) Seven-day gateway results and source-bearing diagnostics

**Judgment: inherited production/API behavior, not a separate remaining critical/high defect introduced by this kit. H3 nevertheless remains NOT RESOLVED against the literal zero-text requirement.**

The premise that production has used the same behavior since December 5 is supplied by this task; no production VM was contacted. The unchanged checker and gateway are consistent with that premise. Finalization clears the original `content` column but intentionally keeps the result, and events contain the same result. Diagnostics can quote submission text; clearing the source column therefore does not prove that no submitted text remains. Local Rust source corroborates this behavior but is not asserted to be a byte-identical provenance proof for the bundled gateway binary.

Removing diagnostics/results from storage would change the site's delayed-result API, so that is a product/privacy decision across production and the kit, not a prerequisite to treating the Space-specific isolation fixes as fixed. If the absolute requirement “no submitted file text may persist” is mandatory, this exception cannot simply be waived: that requirement is still unmet, and an API-compatible design or an explicitly narrower retention policy is required before making that guarantee.

**Additional unchanged H3 sink:** the release runner appends server stdout/stderr to `/var/lib/leanfast/state/log/leanfastd.log` (`deploy-kit/hetzner/releases/0.2.0-rc9w-lake-noret.tgz`, member `0.2.0-rc9w-lake-noret/libexec/leanfastd-run.sh:36`, `:125`). The Space keeps that state writable (`deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:179`), and production invokes the same runner (`deploy-kit/hetzner/files/etc/systemd/system/leanfastd.service:10`). Source-derived direct process output could persist there independently of result.log. This is inherited too, but is not justified by the site's need to read completed results. A strict no-retention decision must address this sink and arbitrary writes available to compile-time code in writable daemon state. No lint bypass or source-bearing daemon output was executed in this review.

## (b) HF runtime namespace support

**Judgment: unverifiable runtime qualification question, not an established remaining critical/high kit defect.**

The image still requires `unshare(CLONE_FS)` and unprivileged namespace support. Without deploying on the intended HF tier, this review cannot establish whether HF permits them. Startup now fails closed if either is unavailable, which is the correct security behavior; a secure alternative runtime/worker would be a separate deployment decision if HF rejects them. Preserve those probes. N1 must be fixed before an otherwise compatible host can serve, but fixing it would not itself qualify HF.

## Shared work/c access

**Judgment: inherited shared-daemon input access, not a remaining kit-specific high. The stronger cross-job confidentiality property is still absent.**

`start.sh:181` hides the broader job tree and rebinds `work/c` read-only. The checker stages the audited file there and sends that path to leanfastd (`deploy-kit/hetzner/files/srv/lts/bin/lts-check:766`–`:792`, `:808`–`:809`). Thus the new mount does not prevent the daemon from opening files staged after it starts. It also does not separate simultaneous submissions: code running inside the shared daemon can potentially enumerate and read other active content-addressed inputs, including their appended audit markers. Calling these “copies” does not make their content nonprivate.

The provided production baseline intentionally gives user `lf` access to those same inputs. Correcting that architecture requires per-job compilation isolation or a protocol/worker redesign across production and the kit; it is not a Space regression after hiding the private job directories. Normal cleanup removes the last user's content directory (`lts-check:203`–`:210`), with killed-job cleanup in `deploy-kit/hetzner/files/srv/lts/bin/lts-kill:19`–`:28`. Visibility while a job is active is distinct from retention afterward. Under a newly required promise that one untrusted submission cannot read another concurrent submission, this remains a security gap in both deployments and must be evaluated separately.

## Verification and limits

- Reviewed `605c851` through `a471c0d6a3a1c9ff6ecc10cca8aa8ab2bec2d98b`, including both merged fix branches, and the complete diff under `deploy-kit/hf-space` and `deploy-kit/hetzner`. The local branch name is `deploy-kit-fix`; its HEAD matches the requested commit. Git itself fails with Apple's missing CommandLineTools/xcrun error, so history and the diff were reconstructed read-only from local Git objects without fetching anything.
- Passed the non-`--real` `guards-test.sh` (11 checks), `sandbox-wrapper-test.sh` (4 checks), and `warmup-test.sh` (30 checks). These validate their fake-based cases, not a live Space. The supplied Ubuntu/real-bubblewrap result is task context, not independently repeated here.
- Attempted `bootstrap-prefetch-test.sh`; it exits at the working-Git prerequisite. Its empty temporary directory scaffold could not be removed because the local sandbox denied directory removal; no test files remain in it. All other test scratch files were cleaned up.
- Reproduced N1 with the actual shipped configuration and with the sourced initialization function. Syntax checks passed for the entrypoint, guards, bootstrap, wrapper, shims, as-lts and installer; no bytecode files were created. No Docker, server, deployment, network install, remote Git operation or credential read was performed.
- Only this report was added as a deliverable. Remaining round-1 medium items are recorded above; they are not new findings and do not alter the **0 critical / 1 high kit-defect** count. Absolute zero-text retention, per-job confidentiality and actual HF runtime compatibility are explicitly not certified.
