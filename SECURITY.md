# Security policy

## Supported versions

Security fixes are prioritized for the latest published stable MIR Core release
and the default branch. Older pre-release or stable versions are not guaranteed
to receive backports. Upgrade when a fix is available.

## Reporting a vulnerability

Use GitHub's [private vulnerability reporting](https://github.com/G1rmmr/mir-core/security/advisories/new)
for this repository. If private reporting is temporarily unavailable, open an
issue requesting a private contact channel **without** describing the
vulnerability.

Do not publish exploit details, credentials, private configuration, or affected
user data in issues, discussions, pull requests, or public logs.

Include the affected version or commit, platform/backend, affected component,
impact, prerequisites, and a minimal, sanitized reproduction. Indicate whether
the issue has been disclosed elsewhere. Do not test against systems or data
without authorization.

The maintainer will triage reports, coordinate remediation and, where appropriate,
publish a GitHub Security Advisory after a fix is available. Response and fix
times depend on severity and maintainer availability. Please coordinate public
disclosure with the maintainer.

This policy covers MIR Core, its CLI, player, server, web runtime, script
compiler/runtime, and shipped dependencies and release assets. It does not cover
the separately maintained MIR Editor interface.
