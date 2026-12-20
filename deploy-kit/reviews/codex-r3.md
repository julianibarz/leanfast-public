# Deploy-kit round-3 review

**Verdict: APPROVE the reviewed critical/high fixes at `3c688f18fa9d4a766394795088990f3cc29d7106`. Remaining critical/high KIT defects: 0 critical, 0 high.** Earlier medium findings remain outside this short re-review; this verdict does not certify live HF compatibility or absolute zero-text retention.

## Critical/high findings carried from round 2

| Finding | Status | Evidence and assessment |
| --- | --- | --- |
| N1 — shipped commented configuration aborts startup | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:19`–`:21` extracts the numeric setting without parsing comments as JSON and still rejects missing/invalid thresholds. The shipped `leanfast.json:37` yields 28/24; the Dockerfile-style rewrite yields 110/106. `deploy-kit/hf-space/tests/warmup-test.sh:72`–`:81` now tests the actual shipped file. Independently verified initialization with warm-up disabled and with explicit threshold overrides; the unconditional startup initialization at `start.sh:157` succeeds. |
| H2 — daemon can read other jobs and audited inputs in work/c | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:179`–`:183` masks the entire work tree, with no work/c rebind. The client runs outside that sandbox (`deploy-kit/hetzner/files/srv/lts/bin/lts-check:808`–`:809`), after entering the snapshot at `:625`; hiding its input pathname from the daemon therefore does not hide the required working directory. The supplied `CheckMsg.contents` protocol explanation and shipped client's `cannot read the file:` / `content_bytes` literals corroborate client-side input reading. **Correction to round 2:** production parity was an incorrect justification for exposing work/c: the VM creates work as mode 0700 owned by lts (`deploy-kit/hetzner/install.sh:91`), while its daemon runs as lf (`deploy-kit/hetzner/files/etc/systemd/system/leanfastd.service:6`–`:7`). The exposure was a kit defect; this commit removes it. |
| H1 — unsafe unsandboxed fallback | **RESOLVED** | Remains fixed: mandatory probes at `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:129`–`:137`, wrapper PATH at `:140`, and no fallback branch. |
| H4 — missing swap protection | **RESOLVED** | `deploy-kit/hf-space/rootfs/opt/lts-space/guards.sh:5`–`:7` now locates this process's cgroup, including a host cgroup namespace. `:14`–`:23` requires no swap devices or this cgroup's zero swap limit; `start.sh:137` makes refusal fatal. Tests cover root and nested cgroup paths. |

H3 and H5 remain below, separately from the kit-defect count.

## Commit regression check

No new critical/high kit regression confirmed in the executable changes from `a471c0d` to `3c688f1`.

- VM cloning again uses `--filter=blob:none` (`deploy-kit/hetzner/install.sh:35`), retaining historical trees needed by `lts-prebuild all` (`deploy-kit/hetzner/files/srv/lts/bin/lts-prebuild:46`). Batch blob prefetch and cleanup remain at `install.sh:44`–`:56`; the regression test now requires historical trees (`deploy-kit/hetzner/tests/bootstrap-prefetch-test.sh:63`). This closes the history-tree regression identified in the other round-2 review.
- Prebuild memory accounting uses the same own-cgroup lookup (`deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:29`). Guards are sourced before initialization (`:133`, `:157`). API/audit-key masks and read-only crash/commands mounts survive the work-tree change (`:180`–`:182`).
- The setting extractor deliberately supports the shipped one-setting-per-line format and the Dockerfile's numeric substitution, rather than general JSONC. That scope does not reproduce N1 for the shipped configuration.

## Decisions, not kit defects

**H3 — NOT RESOLVED against literal zero-submitted-text retention; inherited API/runtime behavior.** Diagnostics still enter results (`deploy-kit/hetzner/files/srv/lts/bin/lts-check:835`, `:860`–`:868`), and the corroborating local gateway source persists results and event bodies (`lts-api/src/main.rs:856`, `:1472`–`:1474`, `:375`–`:378`). Clearing original content does not erase source fragments in `lts.db`. Keep the round-2 judgment: changing that retention is an API/privacy decision, not a new kit defect. The separate inherited daemon log sink also remains: bundled release member `0.2.0-rc9w-lake-noret/libexec/leanfastd-run.sh:125` appends raw output to `leanfastd.log`. Absolute zero-text retention cannot be claimed without addressing these sinks and writable daemon state.

**H5 — NOT RESOLVED as HF runtime qualification; external capability decision.** Required namespace probes remain fail-closed (`deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:129`–`:137`). A passing Ubuntu bubblewrap test does not establish that the intended HF tier allows those calls. Preserve the round-2 judgment: live HF support remains unverified, not a demonstrated critical/high kit defect.

## Verification and limits

- Passed portable guards (14 checks), sandbox wrapper (4), and warm-up (31), plus direct shipped-config initialization with warm-up disabled/threshold overrides. All seven changed shell files pass individual `bash -n` checks.
- Git is unavailable because Apple's Command Line Tools are missing. Read HEAD and the parent diff from local Git objects; actual branch is `deploy-kit-fix`, with the requested HEAD. The bootstrap-prefetch test stops at its working-Git prerequisite. No remote operation was attempted.
- Ubuntu 24.04/real-bubblewrap success is supplied task evidence, not independently repeated here. No Docker build, live Lean submission or HF deployment was run. The referenced protocol source branch is not materialized locally; protocol details rely on the supplied explanation with the shipped-client corroboration above.
- Only this report was written as a deliverable. Test files were cleaned; sandbox restrictions prevented removal of empty test directories.
