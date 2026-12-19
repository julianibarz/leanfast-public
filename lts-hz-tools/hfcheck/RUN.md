# Running probe.sh on HF Jobs

The probe is read-only and prints one JSON object on stdout; progress goes to stderr. Run it with the `hf` CLI from huggingface_hub, from this repo's root. It bills the `Left-To-Solve` org.

## 1. cpu-basic: network, sandbox, CPU and memory (no download; the 50 GB disk is too small for the inputs)
```
hf jobs run --namespace Left-To-Solve --flavor cpu-basic --timeout 20m \
  -e PROBE_DOWNLOAD=0 \
  ubuntu:24.04 bash -c "$(cat hfcheck/probe.sh)"
```
Token scope: only the launcher's own login, with permission to run Jobs in the Left-To-Solve namespace. The job gets no secret.

## 2. cpu-xl: the same checks, plus the time to download, verify and extract the prebuild inputs
Inputs: bucket `Left-To-Solve/hz1-prebuild-in`, path `inputs/420662172898a7b55d9279749c86ac2a14bfa924/`. That is 6 files, 7,600,238,055 bytes in all:
- `toolchain-v4.33.1.tar.zst`
- `fc-9097e2f.tar.zst`
- `snap-<sha>.tar.zst`
- `snap-<sha>-build.tar.zst`
- `inputs.sha256`
- `inputs.env`

The probe checks the tarballs against `inputs.sha256`, then extracts them into `/work/root`, never `/`.
```
printf 'HF_TOKEN=%s\n' "<read-only token>" > probe.secrets    # (or use your secret store; never commit this file)
hf jobs run --namespace Left-To-Solve --flavor cpu-xl --timeout 2h \
  -e PROBE_DOWNLOAD=1 --secrets-file probe.secrets \
  -v hf://buckets/Left-To-Solve/hz1-prebuild-in:/in:ro \
  ubuntu:24.04 bash -c "$(cat hfcheck/probe.sh)"
rm -f probe.secrets
```
- Token scope (`HF_TOKEN` in the job): **read-only** access to the Left-To-Solve bucket `hz1-prebuild-in`, nothing else. Use a fine-grained token if you can. The launcher needs permission to run Jobs in the namespace.
- The `-v … :/in:ro` mount is optional. With it, the probe also times a plain copy from the mounted bucket (`mount_copy_s`) next to the API download (`download_s`).
- `--timeout 2h` is an upper bound for the run, not an estimate.

## Fields to send back
The whole JSON line. The fields that decide the plan:
- `https_lefttosolve_com_code`, `https_github_com_code`
- `bwrap_root`, `bwrap_user`, `unshare_U_*`
- `nproc`, `cpu_model`, `cgroup_memory_max`, `hf_env_memory`
- `download_s`, `mount_copy_s`, `sha256_s`, `extract_s`, `extracted_bytes`
