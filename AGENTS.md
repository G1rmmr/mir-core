# MIR Core agent instructions

## Cross-platform real-device verification

These rules apply to the core engine and player. Editor-only changes belong to the editor repository.

- Before implementing a feature that needs native graphics, operating-system input, IME, audio, gamepads, touch, filesystem behavior, or hardware-dependent timing, identify the required target OS, backend, and actual devices. Verify access before treating the task as executable end-to-end.
- Prefer the development Mac as the coordinator, Windows and Linux as independent SSH verification hosts, and GitHub-hosted CI for the public repository. Do not depend on remote-desktop mouse/keyboard automation as the sole execution path.
- Use a dedicated non-administrator/non-root verification account with a separate checkout and SSH public-key authentication. Restrict inbound SSH to the trusted coordinator through a private network or an explicitly limited LAN firewall rule. Do not expose SSH to the public Internet, copy private keys to the target hosts, add credentials to the repository, or change security/network settings without user authorization.
- Keep host aliases, SSH keys, actual addresses, machine-specific paths, and machine configuration outside the public repository. Local configuration and temporary evidence may live under the ignored `.local/` directory.
- If `.local/remote-qa/ssh_config` exists on the coordinator, use `ssh -F .local/remote-qa/ssh_config mir-win hostname` and the corresponding `mir-linux` command for the preflight. The config is intentionally ignored; use its verified aliases instead of guessing addresses. Remote verification checkouts live under each verification user's `qa/mir-core` directory. Fetch and detach at the exact reviewed commit before each verification; never reset a dirty checkout.

### Preflight checklist

1. From the coordinator, run `ssh -o BatchMode=yes -o ConnectTimeout=5 mir-win hostname` and `ssh -o BatchMode=yes -o ConnectTimeout=5 mir-linux hostname` (aliases are examples; use configured names). Verify the first connection's host-key fingerprint independently. Do not bypass host-key checks.
2. On each required host, record OS/architecture, available disk space, Git revision, Rust toolchain, enabled graphics backend, and attached devices relevant to the task. Verify the target is the intended physical machine, not a CI image or an unrelated remote host.
3. Confirm the verification account has access to its separate build directory and relevant devices. Confirm an active desktop session when testing GUI, windowing, IME, or real input; SSH/CI/service sessions alone may not have an interactive desktop or GPU.
4. For unavailable hosts/devices, record the specific blocker before starting device-dependent validation. Continue independent tests; request the minimum missing access or hardware, not passwords.

### Execution paths

- For MIR QA, consult `.local/remote-qa/MIR-QA-Runbook.md` when available. Start with the deterministic CLI. Safe mode skips Windows input. Run attended Windows IME only in the authorized QA desktop and run Linux GUI checks in their own Xvfb and D-Bus session. An optional Cua Driver fixture result proves only the tested control and delivery path. Keep it separate from product, browser and device evidence.
- On a working Mac, limit automation to the dedicated nonactivating fixture. Use background AXConfirm only on an explicitly supporting button. Check a stock NSButton separately with Computer Use by its unique accessibility element. Keep the interfering Cua Driver AXPress path disabled. Do not fall back to foreground input, screen coordinates, global keys, desktop capture or the system clipboard. Stop on focus changes. After a timeout, check the matching run ID and callback counts before considering another trial. Never resend uncertain input.

- Windows: OpenSSH Server (`sshd`) for terminal commands, builds, logs, and file transfer. For interactive native windows use a fixed, user-approved test launcher in a logged-in desktop session (for example, a Task Scheduler task configured to run only while that user is logged on). Windows App is optional for observation. If remote UI automation fails, switch to SSH/launcher rather than repeatedly retrying the same failing UI path.
- Desktop workers must reject non-interactive Windows Session 0, prevent duplicate workers from consuming the same queue, and validate a live process and heartbeat against the verification host's own clock. Only send input to a verified test fixture in the dedicated foreground session. Keep the private automation kit, host inventory and test logs ignored.
- Linux: OpenSSH Server for the same terminal functions. Interactive graphics and device input require a launcher or agent running in the intended local X11/Wayland desktop session with the relevant GPU/device permissions; do not assume an SSH session has that access. Do not weaken desktop security or device permissions to make a test pass.
- macOS: run native verification in a logged-in graphical session when necessary. A headless run or a missing GPU adapter does not establish native graphics compatibility.
- Browser: use actual supported browsers and real input/device APIs where applicable; Node, mocked APIs, headless browsers, and virtual devices are regression evidence, not physical confirmation.
- Virtual controllers may exercise the normal OS input path without physical motors when accepted for the feature. Use a narrowly scoped virtual-device fixture on Linux; never relax permissions on all input devices, install unapproved drivers, disable browser sandboxing, or bypass driver signing. Treat a virtual GPU, software renderer, or API translation layer as a separate coverage category, not native physical-GPU evidence.
- For any physical controller/touch/IME/audio behavior, test the real device/output when the acceptance criteria require it. A remote-desktop forwarded event or simulated input does not prove the local device path. Actual vibration/audio output may need a human observer.
- Use a separate verification checkout at an exact reviewed commit and the real native build commands. Avoid changing the user's active checkout, deleting data, or running unreviewed remote code.
- Keep GitHub-hosted CI for public MIR Core. Do not attach a persistent personal self-hosted runner to a public repository that can execute untrusted fork/workflow code. For private automation use an isolated, restricted runner and reviewed source revisions; keep GUI/device verification separate from service-mode CI.

### Completion and evidence

- Define OS coverage by the affected feature, not by habit. Windows and macOS physical verification are the default for cross-platform native input/graphics changes; Linux physical verification may be deferred with explicit approval and Linux CI coverage. Linux-specific changes require Linux evidence. For web behavior, test the relevant supported browsers (including Chrome/Safari when applicable).
- Distinguish **static analysis**, **CI**, **headless/automated execution**, **interactive native execution**, and **physical device confirmation**. Never mark a later category as passed based only on an earlier one.
- Record exact commit, OS/architecture, build/test command, backend, device details without personal identifiers, result, and reproducible evidence. A failed, unavailable, or deferred test is not a pass.
- When device-dependent acceptance criteria are unverified, keep the issue open/in review and do not merge on the basis of CI alone unless the user explicitly approves the deferral. Record the scope, reason, and remaining checks in the designated GitHub issue/project, not by duplicating task status in this file.
- Preserve deterministic replay/checkpoint hashes and the runtime zero-allocation policy where affected. Run the tests appropriate to the changed path, and remove only temporary outputs created by the current verification.

## Dependency updates

- Keep scheduled Dependabot version PRs disabled for the Cargo workspace, the standalone headless runner and GitHub Actions. Set `open-pull-requests-limit: 0` for those entries in `.github/dependabot.yml`. Preserve security updates and the web runtime's npm configuration.
- For routine updates, open a maintainer PR for review. Sign each commit and include the author's DCO sign-off. Refresh affected lockfiles and generated notices as described in CONTRIBUTING.md.

## Commit and release signing

- Use both Developer Certificate of Origin sign-off and cryptographic signing for every new contribution commit (`git commit -s -S`). These are distinct requirements.
- Use the configured SSH signing identity on the development Mac, including in temporary checkouts. Verify the signing configuration before committing, and confirm GitHub reports the pushed commit as Verified before treating it as ready for protected-branch integration.
- Sign annotated release tags (`git tag -s`). Never copy private signing keys to QA hosts or the repository, disable signing to bypass protection, or ask for signing-key passphrases in chat.
- For pre-existing unsigned commits, preserve the original work and prepare a reviewed signed integration branch. Do not rewrite or force-push existing history without explicit authorization.
