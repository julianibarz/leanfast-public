# Independent review: Hetzner bootstrap and Hugging Face Space

Verdict: REQUEST CHANGES before using this Space for production submissions.
Hetzner: the fresh-workspace layout fits the shared pipeline, but cold bootstrap, reuse validation, and the runbook need fixes.
Space: isolation and no-retention gaps remain; deployment compatibility is conditional. Findings: 0 critical, 5 high, 5 medium, 0 low.

## Findings, ranked by severity

### H1 — High: the no-sandbox fallback cannot satisfy the production security contract

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:65`, `:107`, `:112`, `:165`; `deploy-kit/hf-space/rootfs/opt/lts-space/nosandbox/bwrap:8`.

**What is wrong:** Setting `LTS_ALLOW_NO_SANDBOX=1` replaces the checker's isolation with an argument-stripping shim and runs leanfastd directly as the gateway's uid. This exposes the audit key, workspace, job database, other submissions, and network to compile-time code. Removing `keys.json` after gateway health is only a partial mitigation: it does not protect the audit key or database, and initially the API key file is readable too. Root ownership alone does not protect `store/crash` in this mode: its writable parent permits uid 1000 to rename the empty root-owned directory and replace it before the next restart-time check.

**Concrete failure:** On a runtime without namespaces, an operator enables the documented fallback. Submitted compile-time code that gets past lint can read the audit key, change stored verdicts, retain a copy in a writable directory, or send it over the network. An initially empty crash directory does not prevent deliberate retention. The README acknowledges much of this; documentation does not make the mode meet the requested contract.

**Suggested fix:** Remove this fallback from the production deployment path, or make it a separate explicitly trusted-input product that never receives production credentials or private submissions. For an untrusted-input Space, use an isolation mechanism supported by that runtime, potentially an external checking worker. Keep failure closed when isolation is unavailable. No lint bypass was developed or executed in this review; the impact assumes the compile-time execution threat model already stated in the README.

### H2 — High: even the real daemon sandbox exposes every active job's source files

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:107`–`:110`; `deploy-kit/hf-space/Dockerfile:138`–`:143`.

**What is wrong:** The daemon gets a read-only view of the entire container root. `/srv/lts/api` and the audit key are masked, but `/srv/lts/state/work` is not. All processes use the same underlying uid 1000, so mode-700 job directories and mode-600 submitted files do not separate the compiler from the gateway/checker. Both original and audited copies are present there; see `deploy-kit/hetzner/files/srv/lts/bin/lts-check:192`, `:212`, `:752`, and `:790`.

**Concrete failure:** While jobs A and B run concurrently, compile-time code in A can enumerate the work tree and read B's unpublished proof. A read-only mount prevents modification, not disclosure. A can emit B's text into its own diagnostics or save it in the daemon's writable state. The hidden audit key itself is not exposed by this particular path, but audited files and their per-check markers are. Whether a particular IO tactic passes current upstream lint is unverified; the filesystem exposure is definite and should not depend on lint correctness.

**Suggested fix:** Give untrusted compilation a minimal filesystem containing only trusted toolchain/dependency paths and the input it needs. Hide the shared work tree, then supply the individual request through a private mount or an in-memory protocol. If the daemon needs filename paths, redesign that access rather than exposing all jobs to a long-lived shared sandbox. Preserve the API and audit-key masks.

### H3 — High: clearing source content does not erase source-bearing diagnostics

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:151`; `deploy-kit/hf-space/Dockerfile:115`–`:117`; shared checker `deploy-kit/hetzner/files/srv/lts/bin/lts-check:835`, `:860`–`:868`.

**What is wrong:** The unchanged checker returns compiler output in `result.log`, including diagnostics that can quote submitted expressions, identifiers, and theorem statements. The gateway stores the complete result in `jobs.result` and in event bodies, even when it clears `jobs.content`. The local gateway source shows this at `lts-api/src/main.rs:848`–`:857`, `:366`–`:378`, and `:1472`–`:1474`; its housekeeping retains results/events for seven days. The bundled gateway contains the corresponding result-update and event-update SQL literals. This is inherited pipeline behavior, not solely a Space regression, but it violates the requested stronger no-submitted-text-retained requirement.

There is another output sink: the shipped release's `libexec/leanfastd-run.sh:125` appends daemon stdout/stderr to `/var/lib/leanfast/state/log/leanfastd.log`. Direct compile-time process output can therefore persist independently of the Lean result cache. The Space neither sanitizes that stream nor confines it to transient memory. `no_retention: true`, `result_cache: false`, and an empty crash mount do not govern all these sinks.

**Concrete failure:** A lint-clean proof fails type checking on an expression containing a distinctive private identifier or statement. Lean includes it in an error, the checker includes the error in its verdict, and the gateway saves the verdict and event. After the work directory and source column are cleared, submitted text remains in SQLite. Where compile-time direct IO is possible, printing source-derived text to the daemon's stderr also leaves it in its log.

**Suggested fix:** Persist only an allowlist of source-independent verdict metadata. Deliver necessary diagnostics transiently without storing them in jobs, events, or webhook backing records; account for source-derived fields beyond `log`, including reasons, lint errors, and axiom names. Remove or sanitize raw compiler-process logging. Add a retention test with a marker in an actual diagnostic, rather than only a comment that normally never reaches output. If the intended policy permits source snippets in results, document that narrower policy explicitly; it is weaker than this task's requirement.

### H4 — High: the Space omits production's swap protection and never verifies an equivalent

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:38`–`:56`; `deploy-kit/hf-space/rootfs/opt/lts-space/shims/systemd-run:10`.

**What is wrong:** The entrypoint disables core dumps, but never checks swap or its cgroup's swap policy. The systemd shim discards `MemorySwapMax=0`. Production explicitly runs `swapoff -a` in `deploy-kit/hetzner/install.sh:31`–`:33`, and its checking/prebuild scopes also disable swap. The Space loses these controls while still processing private text in memory.

**Concrete failure:** On a host/cgroup that permits swapping, memory pressure moves pages containing submitted code or gateway buffers to swap. Deleting the job's files and clearing SQLite does not clear that copy. The runtime can remain apparently healthy and all existing script checks pass.

**Suggested fix:** Require and verify a host/cgroup configuration that prohibits swapping for all relevant processes before accepting traffic. An unprivileged container should fail closed if it cannot establish the guarantee, rather than attempt host-wide `swapoff`. A tmpfs alone is not sufficient when its pages may swap. I have not verified whether the selected Hugging Face tier already provides an equivalent guarantee; the current deployment does not establish one.

### H5 — High, conditional deployment blocker: there is no supported secure startup path when the Space runtime denies namespaces

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:55`–`:68`; `deploy-kit/hf-space/README.md:61`–`:68`.

**What is wrong:** Startup requires `unshare(CLONE_FS)` and bubblewrap's `--unshare-all`. The image has no alternate secure backend for a runtime that denies those calls. The only bubblewrap fallback is H1, and even that does not bypass the earlier unconditional `CLONE_FS` probe. Docker/host seccomp and AppArmor options shown in the README cannot be enabled by this Dockerfile or a normal Space variable.

**Concrete failure:** A Space under a policy denying the namespace calls exits before opening port 7860. Setting `LTS_ALLOW_NO_SANDBOX=1` still cannot start it if `CLONE_FS` is denied; if that call is allowed, the flag permits startup only by dropping isolation. Thus the restricted-runtime deployment has either no service or an unsuitable security model.

**Suggested fix:** Qualify this deployment on the actual intended Hugging Face runtime and record the exact supported isolation configuration before recommending cutover. If the required calls are unavailable, move checking to a supported worker/runtime or implement an appropriate alternative. Do not silently weaken the probes. **Uncertainty:** this is a definite incompatibility under a namespace-denying policy, not a claim that every current Hugging Face tier denies these calls; no live runtime verification was permitted or performed.

### M1 — Medium: existing workspaces are reused without checking their FC revision or completeness

**Location:** `deploy-kit/hetzner/install.sh:109`–`:110`; equivalent reuse test at `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:46`.

**What is wrong:** The revision check proves only that `/mnt/oma/fc` matches root's `fc_rev`. The subsequent reuse test trusts any `fcmain` symlink or base containing a `.lake` directory, without checking that workspace's sources, build, package link, or library configuration. Neither bootstrap records a base revision stamp. `lts-fcsync` inherits FC sources from the selected workspace rather than recopying them from `/mnt/oma/fc` (`deploy-kit/hetzner/files/srv/lts/bin/lts-fcsync:147`, `:176`–`:190`).

**Concrete failure:** After an FC revision change, an operator rebuilds `/mnt/oma/fc` with `toolchain` and reruns `bootstrap`. The checkout comparison succeeds, but old snapshots/base are reused. The workspace still contains old FC sources while root's `fc_rev` advertises the new revision; the checker's catalog-vs-configuration comparison cannot detect this. An incomplete prior transfer with only `.lake` present is another false-positive reuse. A dangling `fcmain` symlink also prevents fresh creation and leaves retries failing at `no workspace`.

**Suggested fix:** Record and validate the FC revision and bootstrap schema in the base and snapshots, plus required build/package/library invariants. Reject incompatible or incomplete state with an actionable error, or construct a new versioned workspace safely. Do not overwrite live snapshots in place. For unchanged valid state, retain the current cheap reuse behavior. This does not claim a clean first run at the current pin selects the wrong revision.

### M2 — Medium: VM bootstrap omits the partial-clone blob prefetch used by the Space

**Location:** `deploy-kit/hetzner/install.sh:94`, `:138`–`:139`; shared `deploy-kit/hetzner/files/srv/lts/bin/lts-fcsync:196`.

**What is wrong:** The VM fallback clones OMA with `--filter=blob:none` and then bootstraps through `git archive` without materializing the selected source blobs first. The Space already addresses this exact problem with a sparse checkout at `deploy-kit/hf-space/rootfs/opt/lts-space/bootstrap.sh:35`–`:43`: archive can lazily retrieve missing blobs individually. The first VM bootstrap therefore risks a huge number of separate fetches instead of one batch.

**Concrete failure:** On a new machine with no copied OMA objects, generating the first snapshot archives tens of thousands of files. Lazy retrieval dominates startup, creates many network failure opportunities, and makes the installer's “minutes” expectation unreliable. Fetching the main ref alone does not fetch the missing blobs. Exact timing and GitHub behavior were not benchmarked here.

**Suggested fix:** Reuse the Space's sparse-checkout prefetch approach for the required trees before the first VM `lts-fcsync`, with bounded operations and reliable worktree cleanup. Keep the temporary snapshot unpublished until archive/update succeed, as the shared script already does.

### M3 — Medium: smoke can report success without proving that Lean acceptance works

**Location:** `deploy-kit/hf-space/smoke.py:52`–`:55`, `:76`–`:78`, `:94`, `:105`.

**What is wrong:** A 400 or 403 skips the only acceptance case, but does not make the final result incomplete or unsuccessful. The broken-proof case accepts any rejection stage (`failed_check=None`). The health request checks only that HTTP returns; gateway health is not a daemon readiness check. Two early rejections can therefore give exit 0 without successful compilation, guard, audit, or a working acceptance path.

**Concrete failure:** Run smoke with a key outside `LTS_SHADOW_KEYS`. The shadow case is skipped. If the broken fixture is now rejected by lint, or its path has become an already-proved problem on moving main, the two remaining rejections satisfy the current checks even when leanfastd cannot serve or the parity gate blocks every acceptance.

**Suggested fix:** Require an authorized acceptance fixture for a full smoke pass, or return a distinct incomplete/nonzero result when it is skipped. Require `compile` for the broken-proof failure and assert acceptance traversed compile/guard/audit with a pinned environment and the intended parity state. Keep fixture assumptions tied to a known main revision or refresh them deliberately.

### M4 — Medium: background warm-up permanently skips chunks interrupted by live checks

**Location:** `deploy-kit/hf-space/rootfs/opt/lts-space/start.sh:140`–`:144`; shared `deploy-kit/hetzner/files/srv/lts/bin/lts-prebuild:88`–`:90`, `:141`–`:150`.

**What is wrong:** Warm-up advances to the next chunk after every `lts-prebuild queued` invocation. That mode deliberately stops for live checks and can return without completing its modules, but it does not propagate the internal build status as a reliable process failure: its last command logs the outcome. The wrapper does not inspect which modules actually built and nevertheless reports chunks as passed and eventually done.

**Concrete failure:** A job needs a module build while warm-up holds the lock. Prebuild yields and stops its Lake process, leaving much of the 200-module chunk unbuilt. Warm-up advances permanently; normal queued-feed activity builds only modules referenced by queued jobs, so it does not finish the abandoned global warm-up. Repeated traffic can leave most of the advertised prebuild incomplete.

**Suggested fix:** Recompute unbuilt modules in the current snapshot after each attempt and retry deferred chunks with backoff. Distinguish completion, preemption, movement, and genuine module failures. Report completed build counts, and only report global completion when no intended work remains.

### M5 — Medium: the documented VM fallback still skips the newly required bootstrap step

**Location:** `deploy-kit/hetzner/CUTOVER.md:54`–`:56`; `deploy-kit/README.md:9`–`:12`; installer message at `deploy-kit/hetzner/install.sh:103`.

**What is wrong:** CUTOVER's no-copy path still goes from `toolchain` directly to `finish`, and the top-level README says bootstrap has not been written. The toolchain completion message incorrectly says `lts-fcsync` will make the first snapshot from the empty state. It cannot create the base: it explicitly requires `CUR/.lake` (`deploy-kit/hetzner/files/srv/lts/bin/lts-fcsync:148`).

**Concrete failure:** An operator follows the designated CUTOVER guide on a new VM without the old server. Services start with no workspace; fcsync fails and checks fault despite the new bootstrap implementation being present.

**Suggested fix:** Document `base -> toolchain -> bootstrap -> finish` as the complete no-copy path, update the stale status and completion message, and identify the expected first-snapshot/prebuild wait. Keep the copied-data path separate and unchanged.

## Bootstrap/layout assessment

For a **fresh install at the current pin**, I found no direct path or generated-TOML mismatch in the new VM bootstrap:

- It creates the lts-owned base under `/srv/lts/state`, copies FC root sources without `.git`/`.lake`, copies its build, and shares the root-owned package tree through the expected absolute symlink.
- Both added `lean_lib` stanzas have matching names/globs and set both `autoImplicit` and `relaxedAutoImplicit` to true. I parsed the generated stanza form successfully with Python's TOML parser. Existing entries are detected by a string check, however; their options are not validated or repaired on reuse.
- Creating `state/snap` before fcsync selects snapshot mode. The shared script chooses `fcmain.base`, populates `.oma` and the merged `S_`/`R_` sources through lts-snap, creates readiness/use/build locks, and atomically flips `state/fcmain` and `state/omamain`. The `/srv/lts` flip links and `lean_path_fcmain` match what lts-check resolves and pins.
- Fresh construction uses a temporary base and publishes it only after successful shell completion. Archive/update failure cannot publish a half-ready snapshot. Repeating an unchanged, valid bootstrap is structurally safe; M1 covers invalid or incompatible reused state. Bootstrap itself is not protected against two concurrent installer invocations sharing `fcmain.base.new`; serialize installation.
- The Space mirrors the same layout and adds batched OMA prefetch. Its recursive `chmod u+w` acts on copied files; GNU chmod's normal recursive behavior does not traverse the encountered packages symlink into the root-owned dependencies.

The actual pinned FC checkout and upstream OMA `tools/check.sh` are not materialized in this workspace. Their exact current lakefile, imported-build behavior after relocation, and parity with the upstream options were therefore not independently executed or verified. The report does not treat a syntactically valid stanza as an end-to-end Lean proof of correctness.

## Other deployment observations and verification limits

- Default listening is correctly `0.0.0.0:7860`, matching `EXPOSE` and the README metadata. Runtime processes are configured as uid 1000; root-owned configuration, scripts, toolchain, and the sandboxed crash mount have the intended ownership structure.
- API secret validation avoids printing the secret, writes mode 600, and re-executes without `LTS_KEYS_JSON`. The daemon and checker environments are explicitly cleared. In sandbox mode the daemon masks the API directory and audit-key path; the checker masks its audit-key path. These controls are useful but do not fix H1–H4.
- The code expects a writable ephemeral container filesystem in numerous paths. It does not support a generally read-only root filesystem without providing writable mounts for state, API, runtime, home/config needs, and temporary files. No state is placed under `/data`; attaching persistent `/data` storage alone will not preserve the job database or warm builds. Ephemeral queue loss is documented, so this is not counted as a separate finding.
- The checked-in Space README explicitly records a main `tools/check.sh` version absent from the parity allowlist (`README.md:74`–`:77`). If that remains the synced version, otherwise successful submissions fault. Keep the gate; review the upstream change before adding its hash. I did not query current remote main, so this is a documented unresolved acceptance prerequisite rather than an independently verified new finding.
- Build time, image size, build-runner disk limits, actual tier availability, actual HF namespace/seccomp policy, host swap, and live service readiness were not tested. Large toolchain/build copies, OMA checkout, and runtime overlay copy-up warrant measuring build and writable-disk usage on the selected tier; advertised runtime disk does not by itself prove build-runner capacity. No claim of a successful HF build or startup is made.
- The checkout HEAD is `605c8514d5dc770aacf76161db40eba380b9108e`, read from `.git/HEAD`. Git commands are unavailable locally because Apple's command-line tools are missing; no remote Git operation was attempted.
- `bash -n` passed for `hetzner/install.sh`, `start.sh`, `bootstrap.sh`, `as-lts`, both systemd shims, and the no-sandbox shim. Python compilation in memory passed for `smoke.py` and `lts-snap`; no bytecode files were created. `shellcheck` is not installed.
- All ten upstream-manifest entries match their corresponding Hetzner bundled artifacts, including the gateway binary. The locally available `lts-api/deploy` script copies also match; that directory lacks `lts-timing.py`, and its separate `lts-api/bin/lts-api` binary differs from the manifest-pinned/bundled binary. Accordingly, local Rust source was used as corroborating context, not assumed to be a byte-identical source provenance proof for the shipped binary. Relevant persisted-result SQL literals were independently found in the bundled binary. No remote source was fetched.
- No server, Lean check, network install, Docker build/run, or live smoke was performed. Only this report was written. Review assumes the requested security/no-retention contract applies to production submissions, including source fragments in diagnostics; transient working inputs are distinguished from data retained after a job finishes.

**Final verdict:** REQUEST CHANGES. **Counts:** critical 0; high 5; medium 5; low 0.
