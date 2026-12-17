# lts-check deploy kit

Installs the Lean checking server (gateway lts-api + leanfast 0.2.0-rc9w-lake-noret) on a plain x86-64 Ubuntu 24.04/26.04
machine with root and systemd. Start with `hetzner/CUTOVER.md`; the installer is `hetzner/install.sh`.
Without the old server's data: `install.sh base`, then `toolchain`, then `bootstrap` (first workspace + snapshot), then `finish`.
A Hugging Face Docker Space version is in `hf-space/` (see its README).
`RUNBOOK-handover.md` is the operator handover (what runs, retention guarantees, what to check after a boot).

The leanfast release archives `install.sh` expects in `hetzner/releases/` are on the GitHub release
`lts-check-20261213` of this repository:

    mkdir -p hetzner/releases && cd hetzner/releases
    curl -fLO https://github.com/julianibarz/leanfast-public/releases/download/lts-check-20261213/0.2.0-rc9w-lake-noret.tgz
    curl -fLO https://github.com/julianibarz/leanfast-public/releases/download/lts-check-20261213/0.2.0-rc9w-lake.tgz
    sha256sum -c <<'S'
    9b4f27641e890696a27cfd223a56a0d56deb9357358db41f9237f7a669f00ebf  0.2.0-rc9w-lake-noret.tgz
    43dd1fd8762c06518bf20eeca28fdc7171946676f0767c53031d94aa282de6dd  0.2.0-rc9w-lake.tgz
    S

Status, 2026-12-15:
- The old server (lts-check-1) was stopped at 16:02Z and its address 34.125.25.42 was released. `transfer.sh` and
  `cutover-secrets.sh`, and the rollback in CUTOVER.md, need that server started again by its owner (with a new address).
- Without the old server's data: `install.sh bootstrap` (new, 2026-12-17) creates the first workspace
  `/srv/lts/state/fcmain.base` and the first snapshot. Merged-library modules then build on demand (slow at first);
  a full prebuild (`systemctl start lts-prebuild`) takes about a day.
- Main's tools/check.sh 403ed63a is not yet in `parity_checksh`: until it is reviewed and added, would-be accepts
  come back as faults (rejects are unaffected).
- This does not run as is in a container without root and systemd, such as a Hugging Face Space. It also uses bubblewrap
  (user namespaces), sudo, systemd memory scopes and about 80 GB of persistent disk.
- `hetzner/swarm.pub` is a placeholder. The key put there gets passwordless sudo on the machine.
- keys.json and audit.key are not here. `install.sh finish` creates an empty keys.json, so no client can call yet.
- The two smoke scripts need LTS_BASE, LTS_KEYFILE and LTS_SMOKE_DIR; the smoke inputs are not included.
